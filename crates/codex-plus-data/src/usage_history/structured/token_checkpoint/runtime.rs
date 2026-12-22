use super::{
    disk_full,
    historical::{EvidenceOverlay, EvidenceVerifier, Historical},
    scan::{RECLAIM_BATCH, Scan},
    store::{
        Store,
        archive::{ArchiveKey, Recovered, archive_cache_bytes, prune_cache},
        executions::{DetailQuery, ExecutionQuery},
        projection::{ArchiveAnswer, classification_lookback_ms},
    },
};
use crate::usage_history::{
    Query, TOKEN_INDEX_DB, database_bytes, protected_database_bytes,
    structured::{Index, RequestEvidence, index_budget::MAX_RETAINED_BYTES, live_receipts, read_history_settings},
};
use anyhow::{Context, Result, ensure};
use chrono::{Days, Local, NaiveDate};
use codex_plus_core::settings::USAGE_HISTORY_MAX_PRECISE_DAYS;
use rusqlite::{Connection, OpenFlags};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;

const HISTORICAL_CLASSIFICATION_WINDOWS_PER_ROUND: usize = 2;

struct RecentClassification {
    latest: i64,
    before: i64,
    older_next: bool,
    tail_preempted: bool,
}

pub(in super::super) struct Runtime {
    storage: PathBuf,
    settings: PathBuf,
    store: Option<Store>,
    scan: Scan,
    retry_full: bool,
    evidence: Index,
    evidence_cursor: usize,
    evidence_before: BTreeMap<String, RecentClassification>,
    historical_queue: VecDeque<(String, i64)>,
    historical_loaded: bool,
    historical_limited: BTreeSet<String>,
    historical: Option<Arc<Historical>>,
    historical_verifier: Arc<Mutex<EvidenceVerifier>>,
}

#[derive(Default)]
pub(in super::super) struct ReadState {
    provider_names: BTreeMap<String, String>,
    requests: Vec<RequestEvidence>,
    classification_error: Option<String>,
    storage_error: Option<String>,
    wal_reclamation_blocked: bool,
    failed_sources: usize,
    retention_days: Option<u64>,
    historical: Option<Arc<Historical>>,
    historical_error: Option<String>,
    historical_verifier: Arc<Mutex<EvidenceVerifier>>,
}

pub(in super::super) type HistoryReader = Arc<Mutex<Connection>>;

pub(in super::super) struct RefreshReaders {
    summary: HistoryReader,
    detail: HistoryReader,
}

impl RefreshReaders {
    pub(in super::super) fn reader(&self, detailed: bool) -> HistoryReader {
        Arc::clone(if detailed { &self.detail } else { &self.summary })
    }
}

fn pin_reader(db: &Connection) -> Result<i64> {
    db.execute_batch("BEGIN")?;
    Ok(db.query_row("SELECT revision FROM token_revision", [], |row| row.get(0))?)
}

fn open_database(storage: &Path, write: bool) -> Result<Connection> {
    if write {
        fs::create_dir_all(storage)?;
    }
    let storage = fs::canonicalize(storage)?;
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let file = storage.join(format!("{TOKEN_INDEX_DB}{suffix}"));
        match fs::symlink_metadata(&file) {
            Ok(metadata) => ensure!(metadata.is_file(), "Token index path is not a regular file"),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    let flags = if write {
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE
    } else {
        OpenFlags::SQLITE_OPEN_READ_ONLY
    };
    let db = Connection::open_with_flags(
        storage.join(TOKEN_INDEX_DB),
        flags | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    // 冷备份切换 WAL 需要等前台读事务结束；后台写者不沿用前台的短等待。
    db.busy_timeout(if write {
        Duration::from_secs(5)
    } else {
        Duration::from_millis(50)
    })?;
    if !write {
        Store::checked_version(&db)?;
    }
    Ok(db)
}

impl Runtime {
    pub(in super::super) fn new(storage: PathBuf, settings: PathBuf) -> Self {
        Self {
            evidence: Index {
                storage_dir: Some(storage.clone()),
                ..Index::default()
            },
            storage,
            settings,
            store: None,
            scan: Scan::default(),
            retry_full: false,
            evidence_cursor: 0,
            evidence_before: BTreeMap::new(),
            historical_queue: VecDeque::new(),
            historical_loaded: false,
            historical_limited: BTreeSet::new(),
            historical: None,
            historical_verifier: Arc::default(),
        }
    }

    pub(in super::super) fn update(&mut self, home: &Path) -> ReadState {
        self.update_with_request_log(home, &codex_plus_core::request_log::request_log_path())
    }

    pub(in super::super) fn initial_state(&self) -> ReadState {
        ReadState {
            historical_verifier: Arc::clone(&self.historical_verifier),
            ..ReadState::default()
        }
    }

    pub(in super::super) fn pin_refresh_readers(&self) -> Result<Option<RefreshReaders>> {
        self.pin_refresh_readers_with(|| {})
    }

    fn pin_refresh_readers_with(
        &self,
        mut between_pins: impl FnMut(),
    ) -> Result<Option<RefreshReaders>> {
        // 旧进程可能在入库与分类之间退出，冷启动先完成本轮刷新。
        if self.store.is_none() {
            return Ok(None);
        }
        let capacity = u64::from(read_history_settings(&self.settings)?.storage_mib) << 20;
        let budget = capacity.saturating_sub(protected_database_bytes(&self.storage)?);
        let used = working_index_bytes(&self.storage)?;
        if used == 0 || used >= budget * 3 / 4 || self.retry_full {
            return Ok(None);
        }
        // 在写者启动前固定同一版本，趋势读取不会让前台摘要排队；
        // 若打开两个读取器之间恰好发生并发写者提交，重试一次，仍不一致则放弃固定而不让前台查询不可用。
        for _ in 0..2 {
            let summary = open_database(&self.storage, false)?;
            // A read transaction must not block the first transition to WAL.
            if summary.pragma_query_value(None, "journal_mode", |row| row.get::<_, String>(0))?
                != "wal"
            {
                return Ok(None);
            }
            let revision = pin_reader(&summary)?;
            between_pins();
            let detail = open_database(&self.storage, false)?;
            if pin_reader(&detail)? == revision {
                return Ok(Some(RefreshReaders {
                    summary: Arc::new(Mutex::new(summary)),
                    detail: Arc::new(Mutex::new(detail)),
                }));
            }
        }
        Ok(None)
    }

    fn update_with_request_log(&mut self, home: &Path, request_log: &Path) -> ReadState {
        let mut state = self.initial_state();
        let limits = match read_history_settings(&self.settings).and_then(|limits| {
            ensure!(
                (1..=USAGE_HISTORY_MAX_PRECISE_DAYS).contains(&limits.precise_days),
                "用量明细保留天数超出范围"
            );
            Ok(limits)
        }) {
            Ok(limits) => limits,
            Err(error) => {
                state.storage_error = Some(format!("{error:#}"));
                return state;
            }
        };
        let today = Local::now().date_naive();
        state.retention_days = Some(limits.precise_days);
        let cutoff = today - Days::new(limits.precise_days - 1);
        let proof_cutoff = today - chrono::Duration::days(super::super::RETENTION_DAYS - 1);
        // 明细保留期与证明缓存分开；缩短明细不迁移或裁剪已有供应商证明。
        let (_, evidence_available) = self.evidence.load_evidence(home, proof_cutoff, request_log);
        self.evidence.refresh_provider_profiles(&self.settings);
        self.evidence.request_evidence.refresh(request_log);
        state
            .provider_names
            .clone_from(&self.evidence.provider_names);
        match self.refresh(
            home,
            cutoff,
            u64::from(limits.storage_mib) * 1024 * 1024,
            &mut state,
        ) {
            Ok(true) if evidence_available => {
                if let Err(error) =
                    self.classify_retained(home, proof_cutoff, MAX_RETAINED_BYTES, request_log, &mut state)
                {
                    self.retry_full = disk_full(&error);
                    state.classification_error = Some(format!("{error:#}"));
                }
            }
            Ok(_) if !evidence_available => {
                state.classification_error = Some("usage evidence cache unavailable".into());
            }
            Ok(_) => {}
            Err(error) => {
                self.retry_full = disk_full(&error);
                state.storage_error = Some(format!("{error:#}"));
            }
        }
        if let Some(store) = &mut self.store {
            match Historical::refresh(
                self.historical.as_ref(),
                store,
                &self.historical_verifier,
                &self.settings,
            ) {
                Ok(evidence) => {
                    self.historical = evidence;
                    state.historical.clone_from(&self.historical);
                }
                Err(error) => state.historical_error = Some(format!("{error:#}")),
            }
        }
        state
            .requests
            .clone_from(&self.evidence.request_evidence.records);
        for request in &mut state.requests {
            let evidence = &self.evidence.request_evidence;
            if evidence.captured_id_check_error.is_some() || evidence.captured_rejected.contains(&request.id)
            {
                request.success = false;
            }
        }
        state
    }

    fn classify_retained(
        &mut self,
        home: &Path,
        cutoff: NaiveDate,
        byte_budget: usize,
        request_log: &Path,
        state: &mut ReadState,
    ) -> Result<()> {
        // 扫描期间完成的网关请求也应参与本轮归属，避免已到达的回执要等下一轮。
        self.evidence.request_evidence.refresh(request_log);
        let store = self
            .store
            .as_mut()
            .expect("successful scan owns a usage index");
        let recent_since = Local::now().timestamp_millis() - super::RECENT_CLASSIFICATION_MS;
        let sessions = store.recent_sessions(recent_since)?;
        let active: BTreeSet<_> = sessions.iter().map(|(id, _)| id).collect();
        let paired_only = self.scan.paired_only;
        if !paired_only {
            // 未读来源期间只能应用独立终态证明，完整范围恢复后再校验这些旧会话。
            store.classification_rechecks.append(&mut self.historical_limited);
        }
        store.classification_rechecks.extend(
            self.evidence_before
                .keys()
                .filter(|id| !active.contains(*id))
                .cloned(),
        );
        self.evidence_before.retain(|id, _| active.contains(id));
        // 已完成的旧会话也可能因来源重投影或范围恢复重新需要补证。
        // 只在冷启动遍历一次全部历史，随后按实际变化重排对应会话。
        if !self.historical_loaded {
            self.historical_queue = store.historical_sessions(recent_since)?.into();
            self.historical_loaded = true;
            store.classification_rechecks.clear();
        } else {
            let mut rechecks = std::mem::take(&mut store.classification_rechecks);
            self.historical_queue.retain(|(session, _)| {
                if active.contains(session) {
                    return false;
                }
                // 保留本轮游标，到达最旧一页后再从头核对期间发生的变化。
                if let Some(changed) = rechecks.take(session) {
                    store.classification_rechecks.insert(changed);
                }
                true
            });
            for session in rechecks {
                if !active.contains(&session)
                    && let Some(at) = store.classification_before(&session, recent_since)?
                {
                    self.historical_queue.push_back((session, at));
                }
            }
        }
        let slots = sessions.len() + usize::from(!self.historical_queue.is_empty());
        if slots == 0 {
            return Ok(());
        }
        let offset = self.evidence_cursor % slots;
        self.evidence_cursor = offset + 1;
        let index = &mut self.evidence;
        let mut classify_page = |store: &mut Store, session: &str, from, to, shares: usize, remaining: &mut usize| {
            if *remaining == 0 {
                return Ok(None);
            }
            // 每轮首个窗口可完整读取竞争记录，后续窗口共享剩余预算。
            let available = if *remaining == byte_budget {
                usize::MAX
            } else {
                *remaining
            };
            let Some((window, bytes)) =
                store.classification_page(session, from, to, *remaining / shares, available)?
            else {
                return Ok(None);
            };
            *remaining = remaining.saturating_sub(bytes);
            let start = window.start;
            store.reclassify_window(
                session,
                Some(window),
                bytes,
                self.scan.scoped_count_gaps(),
                self.scan.sealed_pending(),
                self.scan.paired_only,
                |events, aliases, scope| {
                    ensure!(
                        index.native_evidence.observe_count_conflicts(events, true),
                        "native count conflict has an invalid timestamp"
                    );
                    index.request_evidence.supplement_captured_scoped(
                        events,
                        aliases,
                        &index.provider_cache,
                        Some(scope),
                    );
                    index.request_evidence.attribute_with_cache_scoped(
                        events,
                        &mut state.provider_names,
                        aliases,
                        &index.provider_cache,
                        Some(scope),
                    );
                    if let Some(error) = &index.request_evidence.captured_id_check_error {
                        anyhow::bail!("captured request validation failed: {error}");
                    }
                    index.native_evidence.attribute(
                        || super::super::native_endpoints::log_paths_for_home(home),
                        events,
                        &index.provider_endpoints,
                        index.provider_endpoint_since,
                        aliases,
                        &index.provider_cache,
                        super::super::native_endpoints::ScanCoverage::Complete,
                        Some(scope),
                    );
                    index.native_evidence.apply_count_conflicts(events);
                    index.request_evidence.infer_scoped(events, &mut state.provider_names, aliases, scope)?;
                    Ok(())
                },
            )?;
            Ok::<_, anyhow::Error>(Some(start))
        };
        let mut failure = None;
        let mut remaining = byte_budget;
        for step in 0..slots {
            let slot = (offset + step) % slots;
            let shares = slots - step;
            if let Some((session, latest)) = sessions.get(slot) {
                let cursor = self.evidence_before.get(session);
                let preempt_old = cursor.is_some_and(|cursor| {
                    cursor.older_next && !cursor.tail_preempted && *latest > cursor.latest
                });
                let older = match cursor.filter(|cursor| cursor.older_next && !preempt_old) {
                    Some(cursor) => store.classification_before(session, cursor.before)?,
                    None => None,
                };
                // 新尾部可抢占一次旧页；下次兑现旧页，持续追加也不会饿死历史校验。
                let (from, to) = match (cursor, older) {
                    (_, Some(at)) => (i64::MIN, at),
                    (Some(cursor), None) => (
                        cursor
                            .latest
                            .min(*latest)
                            .saturating_sub(classification_lookback_ms()),
                        *latest,
                    ),
                    (None, None) => (recent_since, *latest),
                };
                match classify_page(store, session, from, to, shares, &mut remaining) {
                    Ok(Some(start)) => {
                        let before = match cursor {
                            Some(cursor) if !cursor.older_next || preempt_old => cursor.before,
                            _ => start,
                        };
                        self.evidence_before.insert(
                            session.clone(),
                            RecentClassification {
                                latest: match (cursor, older) {
                                    (Some(cursor), Some(_)) => cursor.latest,
                                    _ => *latest,
                                },
                                before,
                                older_next: older.is_none(),
                                tail_preempted: preempt_old,
                            },
                        );
                    }
                    Ok(None) => {}
                    Err(error) => {
                        failure.get_or_insert(error);
                    }
                }
            } else {
                for left in (1..=HISTORICAL_CLASSIFICATION_WINDOWS_PER_ROUND).rev() {
                    let Some((session, at)) = self.historical_queue.front().cloned() else {
                        break;
                    };
                    match classify_page(store, &session, i64::MIN, at, shares * left, &mut remaining) {
                        Ok(Some(start)) => {
                            if paired_only {
                                self.historical_limited.insert(session.clone());
                            }
                            let previous = store.classification_before(&session, start)?;
                            self.historical_queue.pop_front();
                            if let Some(previous) = previous {
                                // 同一长会话也按页轮转，其他待补证会话不必等待它全部处理完。
                                self.historical_queue.push_back((session, previous));
                            }
                        }
                        Ok(None) => break,
                        Err(error) => {
                            failure.get_or_insert(error);
                            break;
                        }
                    }
                }
            }
        }
        // 旧页可以用完本轮份额，但已入库的新尾不能因此等待下一轮。
        // 独立份额仍逐页读写，不同时保留新旧窗口。
        let mut live_remaining = byte_budget;
        for (step, (session, latest)) in sessions
            .iter()
            .cycle()
            .skip(offset)
            .take(sessions.len())
            .enumerate()
        {
            let Some(cursor) = self
                .evidence_before
                .get_mut(session)
                .filter(|cursor| cursor.latest < *latest)
            else {
                continue;
            };
            let from = cursor.latest.saturating_sub(classification_lookback_ms());
            match classify_page(
                store, session, from, *latest, sessions.len() - step, &mut live_remaining,
            ) {
                Ok(Some(_)) => {
                    cursor.latest = *latest;
                    cursor.tail_preempted = cursor.older_next;
                    cursor.older_next = true;
                }
                Ok(None) => {}
                Err(error) => {
                    failure.get_or_insert(error);
                }
            }
        }
        index
            .provider_cache
            .save(&index.request_evidence.verified, &BTreeMap::new())?;
        let (_, available) = index
            .native_evidence
            .save_bounded(&self.storage, cutoff, &[])?;
        ensure!(available, "native count evidence has an unresolved global conflict");
        if let Some(error) = failure {
            return Err(error);
        }
        Ok(())
    }

    fn refresh(
        &mut self,
        home: &Path,
        cutoff: NaiveDate,
        capacity: u64,
        state: &mut ReadState,
    ) -> Result<bool> {
        let budget = capacity.saturating_sub(protected_database_bytes(&self.storage)?);
        if self.store.is_none() {
            let db = open_database(&self.storage, true).context("opening usage index")?;
            let pages = db.pragma_query_value(None, "page_count", |row| row.get::<_, u64>(0))?;
            if pages == 0 {
                // WITHOUT ROWID 的逐笔 JSON 在 4 KiB 页上容易产生溢出页。
                db.pragma_update(None, "page_size", 8192)?;
                db.pragma_update(None, "auto_vacuum", "INCREMENTAL")?;
            }
            db.pragma_update(None, "synchronous", "FULL")?;
            self.store = Some(Store::open(db).context("initializing usage index")?);
        }
        let store = self.store.as_mut().expect("usage index is open");
        let precise_from: String = store.db.query_row(
            "SELECT precise_from FROM token_revision WHERE singleton=1",
            [],
            |row| row.get(0),
        )?;
        let mut cutoff = if precise_from.is_empty() {
            cutoff
        } else {
            cutoff.max(NaiveDate::parse_from_str(&precise_from, "%Y-%m-%d")?)
        };
        let page_size: u64 = store
            .db
            .pragma_query_value(None, "page_size", |row| row.get(0))?;
        // 给 WAL 留出余量；按目标回收，而不是用页数硬配额阻止新记录入库。
        let page_limit = budget * 3 / 4 / page_size;
        prune_cache(&self.storage, archive_cache_allowance(&self.storage, budget)?)?;
        let mut wal_checkpoint =
            checkpoint_wal_if_needed(&store.db, &self.storage, budget, self.retry_full)?;
        let (allocated, _) = allocated_pages(&store.db)?;
        if !wal_checkpoint.within_budget || allocated >= page_limit || self.retry_full {
            let batch = RECLAIM_BATCH * 16;
            let pending = self.scan.maintain_batch(store, cutoff, batch)?;
            let (allocated, free) = allocated_pages(&store.db)?;
            if !pending && (allocated - free >= page_limit || self.retry_full && free == 0) {
                // 已过期的明细先回收；仍不足时只向前移动最早的完整本地日。
                if let Some(day) = store.oldest_detail_day(cutoff, Local::now().date_naive())? {
                    cutoff = day.succ_opt().context("Token retention date overflow")?;
                    self.scan.maintain_batch(store, cutoff, batch)?;
                } else {
                    store.evict_execution_days(cutoff, RECLAIM_BATCH)?;
                }
            }
            let (allocated, free) = allocated_pages(&store.db)?;
            // 物理磁盘写满时，即使用量库没到设定容量，也要把空闲页还给磁盘。
            let reclaimable = if self.retry_full {
                free
            } else {
                free.min(allocated.saturating_sub(page_limit))
            };
            let vacuum_pages = reclaimable.min(u64::from(batch));
            if vacuum_pages != 0 {
                let mut vacuum = store.db.prepare(&format!("PRAGMA incremental_vacuum({vacuum_pages})"))?;
                let mut rows = vacuum.query([])?;
                while rows.next()?.is_some() {}
            }
            wal_checkpoint =
                checkpoint_wal_if_needed(&store.db, &self.storage, budget, self.retry_full)?;
        }
        state.wal_reclamation_blocked = wal_checkpoint.busy;
        store
            .db
            .pragma_update(None, "journal_size_limit", budget / 8)?;
        self.retry_full = false;
        let report = self.scan.round(
            store,
            home,
            cutoff,
            &state.provider_names,
            MAX_RETAINED_BYTES,
        );
        state.failed_sources = report.errors.len();
        if let Some(error) = report.maintenance_error {
            return Err(error.context("maintaining usage index"));
        }
        if let Some((_, error)) = report
            .errors
            .into_iter()
            .find(|(_, error)| disk_full(error))
        {
            return Err(error.context("writing usage index"));
        }
        Ok(report.can_classify)
    }
}

fn allocated_pages(db: &Connection) -> Result<(u64, u64)> {
    Ok((
        db.pragma_query_value(None, "page_count", |row| row.get(0))?,
        db.pragma_query_value(None, "freelist_count", |row| row.get(0))?,
    ))
}

fn working_index_bytes(storage: &Path) -> Result<u64> {
    Ok(database_bytes(storage, TOKEN_INDEX_DB)? + archive_cache_bytes(storage)?)
}

fn archive_cache_allowance(storage: &Path, budget: u64) -> Result<u64> {
    Ok((budget / 4).min(budget.saturating_sub(database_bytes(storage, TOKEN_INDEX_DB)?)))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct WalCheckpoint {
    within_budget: bool,
    // 长读事务阻止 WAL 截断（占用达到/超过预算，或磁盘满后重试回收）；与正常软超额区分。
    busy: bool,
}

fn checkpoint_wal_if_needed(
    db: &Connection,
    storage: &Path,
    budget: u64,
    retry_full: bool,
) -> Result<WalCheckpoint> {
    // 长读事务只推迟 WAL 回收；写入仍使用自身的忙等待设置。
    if retry_full || working_index_bytes(storage)? >= budget {
        let timeout: u64 = db.pragma_query_value(None, "busy_timeout", |row| row.get(0))?;
        db.pragma_update(None, "busy_timeout", 0)?;
        let checkpoint = db.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
            row.get::<_, u32>(0)
        });
        db.pragma_update(None, "busy_timeout", timeout)?;
        let busy = checkpoint? != 0;
        let over_budget = working_index_bytes(storage)? >= budget;
        return Ok(WalCheckpoint {
            within_budget: !busy && !over_budget,
            busy: busy && (over_budget || retry_full),
        });
    }
    Ok(WalCheckpoint {
        within_budget: true,
        busy: false,
    })
}

impl ReadState {
    pub(in super::super) fn open_reader(storage: &Path) -> Result<HistoryReader> {
        let db = open_database(storage, false)?;
        pin_reader(&db)?;
        Ok(Arc::new(Mutex::new(db)))
    }

    pub(in super::super) fn read_executions(
        &self,
        storage: &Path,
        request: &ExecutionQuery,
        processing: bool,
    ) -> Value {
        match open_database(storage, false).and_then(|mut db| {
            Store::read_execution_page(
                &mut db,
                request,
                Local::now().timestamp_millis(),
                processing,
                self.storage_error.as_deref(),
            )
        }) {
            Ok(response) => response,
            Err(error) => json!({
                "status":if processing {"partial"} else {"unavailable"},
                "message":error.to_string(), "complete":false,
                "items":[], "nextCursor":null, "coverage":{"complete":false},
                "scan":{"processing":processing,"storageError":self.storage_error}
            }),
        }
    }

    #[cfg(test)]
    pub(in super::super) fn read(
        &self,
        storage: &Path,
        options: &Query,
        request: &Value,
        scope_session: Option<&str>,
        processing: bool,
    ) -> Value {
        self.read_with_archive(
            storage, Self::open_reader(storage), options, request, scope_session, processing, &[],
        ).0
    }

    pub(in super::super) fn read_with_archive(
        &self,
        storage: &Path,
        reader: Result<HistoryReader>,
        options: &Query,
        request: &Value,
        scope_session: Option<&str>,
        processing: bool,
        archive: &[&ArchiveAnswer],
    ) -> (Value, Option<ArchiveKey>) {
        let (mut response, schedule) = match reader.and_then(|reader| {
            let db = reader.lock().map_err(|_| anyhow::anyhow!("usage snapshot reader panicked"))?;
            Store::read_snapshot(
                &db,
                options,
                request,
                scope_session,
                &self.provider_names,
                archive,
                self.historical.as_deref(),
            )
        }) {
            Ok(answer) => answer,
            Err(error) => (
                json!({
                    "status":if processing {"partial"} else {"unavailable"},
                    "complete":false, "message":error.to_string(),
                    "scan":{"ready":false,"discoveryFinished":false},
                }),
                None,
            ),
        };
        response["scan"]["processing"] = json!(processing);
        response["scan"]["failedSources"] = json!(self.failed_sources);
        if let Some(days) = self.retention_days {
            response["scan"]["retentionDays"] = json!(days);
        }
        if let Some(error) = &self.historical_error {
            response["historicalClassificationError"] = json!(error);
        }
        if let Some(error) = &self.classification_error {
            response["scan"]["classificationError"] = json!(error);
        }
        if self.classification_error.is_some() || self.storage_error.is_some() {
            if let Some(status) = response.get_mut("classificationStatus") {
                status["complete"] = json!(false);
            }
            if let Some(scope) = response.get_mut("scopedUsage") {
                scope["classificationStatus"]["complete"] = json!(false);
            }
        }
        if self.wal_reclamation_blocked {
            response["scan"]["storageBlocked"] = json!(true);
        }
        if let Some(error) = &self.storage_error {
            response["scan"]["storageError"] = json!(error);
            response["scan"]["storageBlocked"] = json!(true);
            response["status"] = json!("partial");
            response["complete"] = json!(false);
            if let Some(status) = response.get_mut("countStatus") {
                status["complete"] = json!(false);
            }
            if let Some(scope) = response.get_mut("scopedUsage") {
                scope["complete"] = json!(false);
                scope["countStatus"]["complete"] = json!(false);
            }
        }
        response["liveAttributions"] = if request["liveReceipts"].is_array()
            && let Some(aliases) = response.get("sessionAliases")
        {
            let aliases =
                BTreeMap::deserialize(aliases).expect("snapshot emits a session alias map");
            live_receipts::match_captured_receipts(
                storage,
                &self.requests,
                &aliases,
                &request["liveReceipts"],
            )
        } else {
            json!([])
        };
        (response, schedule)
    }
}

pub(in super::super) fn read_execution_detail(
    storage: &Path,
    home: &Path,
    request: &DetailQuery,
) -> Value {
    match open_database(storage, false).and_then(|mut db| {
        Store::read_execution_detail(&mut db, home, request, || Local::now().timestamp_millis())
    }) {
        Ok(response) => response,
        Err(error) => json!({"status":"unavailable","message":error.to_string()}),
    }
}

pub(in super::super) fn recover_archive(
    key: ArchiveKey,
    home: &Path,
    storage: &Path,
    settings: &Path,
    snapshot: &ReadState,
    cancelled: &AtomicBool,
    previous: Option<&ArchiveAnswer>,
) -> ArchiveAnswer {
    let answer = (|| -> Result<(ArchiveKey, Recovered)> {
        let db = open_database(storage, false)?;
        let reused = match previous {
            Some((cached, Ok(recovered))) if cached == &key => recovered.reuse(&db, &key)?,
            _ => None,
        };
        let reused = match reused {
            Some(recovered) => Some((key.clone(), recovered)),
            None => Recovered::load_for(&db, storage, &key)?,
        };
        let needs_save = reused.is_none();
        let (covered, mut recovered) = if let Some(recovered) = reused {
            recovered
        } else {
            let mut replay = key.replay(&db, home, snapshot.provider_names.clone())?;
            loop {
                ensure!(
                    !cancelled.load(Ordering::Relaxed),
                    "archive replay cancelled"
                );
                if replay.step()? {
                    break (key.clone(), replay.finish(&db)?);
                }
                std::thread::yield_now();
            }
        };
        ensure!(
            !cancelled.load(Ordering::Relaxed),
            "archive recovery cancelled"
        );
        recovered.evidence = Some(
            EvidenceOverlay::for_archive(
                &snapshot.historical_verifier,
                settings,
                &recovered.events,
                covered.session.is_some(),
            )
            .map_err(|error| format!("{error:#}")),
        );
        if needs_save {
            let save = read_history_settings(settings)
                .and_then(|policy| {
                    let capacity = u64::from(policy.storage_mib) << 20;
                    let budget = capacity.saturating_sub(protected_database_bytes(storage)?);
                    archive_cache_allowance(storage, budget)
                })
                .and_then(|cache_budget| recovered.save(&key, storage, cache_budget));
            if let Err(error) = save {
                eprintln!("Usage archive cache write failed: {error:#}");
            }
        }
        Ok((covered, recovered))
    })()
    .map_err(|error| format!("{error:#}"));
    match answer {
        Ok((covered, recovered)) => (covered, Ok(recovered)),
        Err(error) => (key, Err(error)),
    }
}

#[cfg(test)]
mod classification_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn newer_usage_index_refuses_reads_and_writes_without_switching_its_journal() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join(TOKEN_INDEX_DB);
        let db = Connection::open(&path)?;
        db.execute_batch(
            "PRAGMA journal_mode=DELETE;
             PRAGMA user_version=999;
             CREATE TABLE future_index(v TEXT);
             INSERT INTO future_index VALUES('future data');",
        )?;
        drop(db);
        let original = fs::read(&path)?;
        assert!(Store::open(open_database(root.path(), true)?).is_err());
        // 此处用原生连接核查，让读者的拒绝逻辑无法遮住写者的错误。
        let check = Connection::open(&path)?;
        assert_eq!(check.pragma_query_value(None, "journal_mode", |row| row.get::<_, String>(0))?, "delete");
        assert_eq!(check.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))?, 999);
        assert_eq!(check.query_row("SELECT v FROM future_index", [], |r| r.get::<_, String>(0))?, "future data");
        drop(check);
        assert_eq!(fs::read(&path)?, original);
        assert!(open_database(root.path(), false).is_err());
        Ok(())
    }

    #[test]
    fn cold_seed_writer_waits_for_a_foreground_reader_before_enabling_wal() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::open(open_database(root.path(), true).unwrap()).unwrap();
        store
            .db
            .execute("UPDATE token_revision SET revision=6245", [])
            .unwrap();
        store.db.pragma_update(None, "journal_mode", "DELETE").unwrap();
        drop(store);

        let storage = root.path().to_owned();
        let settings = root.path().join("settings.json");
        fs::write(&settings, r#"{"usageHistoryEnabled":true,"usageExecutionDetailEnabled":true}"#).unwrap();
        assert!(Runtime::new(storage.clone(), settings).pin_refresh_readers().unwrap().is_none());
        let (pinned, ready) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || {
            let mut db = open_database(&storage, false).unwrap();
            let read = db.transaction().unwrap();
            let revision: i64 = read
                .query_row("SELECT revision FROM token_revision", [], |row| row.get(0))
                .unwrap();
            pinned.send(revision).unwrap();
            std::thread::sleep(Duration::from_millis(250));
            read.commit().unwrap();
        });
        assert_eq!(ready.recv().unwrap(), 6245);
        let opened = Store::open(open_database(root.path(), true).unwrap());
        reader.join().unwrap();
        let store = opened.expect("writer must wait for the foreground read to finish");
        assert_eq!(
            store
                .db
                .pragma_query_value(None, "journal_mode", |row| row.get::<_, String>(0))
                .unwrap(),
            "wal"
        );
        assert_eq!(read_revision(root.path()), 6245);
        store
            .db
            .execute("UPDATE token_revision SET revision=revision+1", [])
            .unwrap();
        assert_eq!(read_revision(root.path()), 6246);
    }

    #[test]
    fn storage_policy_applies_to_the_live_writer_without_rewinding_retained_history() {
        let root = tempfile::tempdir().unwrap();
        let settings = root.path().join("settings.json");
        let storage = root.path().join("index");
        let log = root.path().join("requests.jsonl");
        let home = root.path().join("home");
        fs::create_dir_all(home.join("sessions")).unwrap();
        let today = Local::now().date_naive();
        let mut runtime = Runtime::new(storage.clone(), settings.clone());
        let update = |runtime: &mut Runtime, mib: u64, days: u64| {
            fs::write(
                &settings,
                json!({
                    "usageHistoryEnabled": true,
                    "usageExecutionDetailEnabled": true,
                    "usageHistoryStorageMiB": mib,
                    "usageHistoryPreciseDays": days,
                })
                .to_string(),
            )
            .unwrap();
            let state = runtime.update_with_request_log(&home, &log);
            let request = json!({"period":"today","includeFingerprints":false});
            let query = Query::parse(&request, today).unwrap();
            assert!(state.storage_error.is_none(), "{:?}", state.storage_error);
            let read = state.read(&storage, &query, &request, None, false);
            assert_eq!(read["scan"]["retentionDays"], days);
            let db = &runtime.store.as_ref().unwrap().db;
            let page_size: u64 = db
                .pragma_query_value(None, "page_size", |row| row.get(0))
                .unwrap();
            let mode: u64 = db
                .pragma_query_value(None, "auto_vacuum", |row| row.get(0))
                .unwrap();
            assert_eq!(page_size, 8192);
            assert_eq!(mode, 2);
            read["scan"]["preciseFrom"].clone()
        };
        assert_eq!(
            update(&mut runtime, 1, 60),
            (today - Days::new(59)).to_string()
        );
        assert_eq!(
            update(&mut runtime, 128, 7),
            (today - Days::new(6)).to_string()
        );
        assert_eq!(
            update(&mut runtime, 65_537, 60),
            (today - Days::new(6)).to_string()
        );
    }

    #[test]
    fn page_pressure_reclaims_old_tool_rows_without_changing_token_or_source_state() {
        let root = tempfile::tempdir().unwrap();
        let settings = root.path().join("settings.json");
        let storage = root.path().join("index");
        let log = root.path().join("requests.jsonl");
        let home = root.path().join("home");
        fs::create_dir_all(home.join("sessions")).unwrap();
        fs::write(&settings, r#"{"usageHistoryEnabled":true,"usageExecutionDetailEnabled":true}"#).unwrap();
        let mut runtime = Runtime::new(storage, settings);
        assert!(
            runtime
                .update_with_request_log(&home, &log)
                .storage_error
                .is_none()
        );
        let store = runtime.store.as_mut().unwrap();
        let today = Local::now().date_naive();
        let cutoff = today - Days::new(59);
        let oldest = cutoff.pred_opt().unwrap().to_string();
        store
            .db
            .execute(
                "WITH RECURSIVE n(id) AS (VALUES(1) UNION ALL SELECT id+1 FROM n WHERE id<2048)
             INSERT INTO token_sessions SELECT id, printf('fixture-%i',id) FROM n",
                [],
            )
            .unwrap();
        store
            .db
            .execute(
                "INSERT INTO execution_daily SELECT ?1,id,2,0,0,2,0 FROM token_sessions",
                [oldest.as_str()],
            )
            .unwrap();
        store
            .db
            .execute(
                "INSERT INTO execution_daily VALUES(?1,1,3,0,0,3,0)",
                [cutoff.to_string()],
            )
            .unwrap();
        let (allocated, free) = allocated_pages(&store.db).unwrap();
        let page_size: u64 = store
            .db
            .pragma_query_value(None, "page_size", |r| r.get(0))
            .unwrap();
        let budget = (allocated - free) * page_size * 4 / 3
            + protected_database_bytes(&runtime.storage).unwrap();
        // The first below-cap maintenance round must actually delete at most one batch.
        let mut state = runtime.initial_state();
        let _first = runtime.refresh(&home, cutoff, budget, &mut state);
        let store = runtime.store.as_mut().unwrap();
        let remaining: u32 = store
            .db
            .query_row(
                "SELECT count(*) FROM execution_daily WHERE day=?1",
                [oldest.as_str()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(remaining, 2048 - RECLAIM_BATCH);
        assert_eq!(
            store
                .db
                .query_row("SELECT through_day FROM execution_evicted", [], |r| r
                    .get::<_, String>(0))
                .unwrap(),
            oldest
        );
        assert_eq!(
            store
                .db
                .query_row(
                    "SELECT tool FROM execution_daily WHERE day=?1",
                    [cutoff.to_string()],
                    |r| r.get::<_, u64>(0)
                )
                .unwrap(),
            3
        );
        assert_eq!(
            store
                .db
                .query_row("SELECT count(*) FROM token_sessions", [], |r| r
                    .get::<_, u64>(0))
                .unwrap(),
            2048
        );
    }

    #[test]
    fn capacity_pressure_expires_oldest_day_and_keeps_ingesting_after_reopen() -> Result<()> {
        use chrono::TimeZone;
        use std::io::Write;

        let root = tempfile::tempdir()?;
        let settings = root.path().join("settings.json");
        let storage = root.path().join("index");
        let home = root.path().join("home");
        fs::create_dir_all(home.join("sessions"))?;
        let home = home.canonicalize()?;
        let source = home.join("sessions/rollout-capacity.jsonl");
        fs::write(&settings, r#"{"usageHistoryEnabled":true,"usageExecutionDetailEnabled":true}"#)?;
        let today = Local::now().date_naive();
        let middle = today.pred_opt().unwrap();
        let oldest = middle.pred_opt().unwrap();
        let cutoff = oldest.pred_opt().unwrap();
        let timestamp = |day: NaiveDate, second: u64| {
            Local.from_local_datetime(&day.and_hms_opt(0, 0, 0).unwrap())
                .earliest().unwrap() + chrono::Duration::seconds(second as i64)
        };
        let mut runtime = Runtime::new(storage.clone(), settings.clone());
        let mut state = runtime.initial_state();
        runtime.refresh(&home, cutoff, 64 << 20, &mut state)?;
        let db = &runtime.store.as_ref().unwrap().db;
        db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")?;
        let page_size: u64 = db.pragma_query_value(None, "page_size", |row| row.get(0))?;
        let budget = (working_index_bytes(&storage)? + page_size) * 4 / 3;

        let mut file = fs::File::create(&source)?;
        writeln!(file, "{}", json!({"type":"session_meta","timestamp":timestamp(oldest, 0).to_rfc3339(),
            "payload":{"id":"00000000-0000-4000-8000-000000000001","model_provider":"fixture-relay"}}))?;
        let append_count = |file: &mut fs::File, day, n| -> io::Result<()> {
            writeln!(file, "{}", json!({"type":"event_msg","timestamp":timestamp(day,n).to_rfc3339(),
                "payload":{"type":"token_count","info":{
                    "total_token_usage":{"input_tokens":n*100,"cached_input_tokens":n*20,"output_tokens":n*10},
                    "last_token_usage":{"input_tokens":100,"cached_input_tokens":20,"output_tokens":10}
                }}}))
        };
        for n in 1..=256 {
            append_count(&mut file, oldest, n)?;
        }
        append_count(&mut file, middle, 257)?;
        append_count(&mut file, today, 258)?;
        file.flush()?;

        // A single batch may exceed the soft page target without failing or waiting for a retry.
        runtime.refresh(&home, cutoff, budget, &mut state)?;
        let store = runtime.store.as_ref().unwrap();
        let (allocated, _) = allocated_pages(&store.db)?;
        assert!(allocated > budget * 3 / 4 / page_size);
        store.db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")?;
        let main_file = storage.join(TOKEN_INDEX_DB);
        let allocated_bytes = fs::metadata(&main_file)?.len();
        // Evidence and the previous summary store count toward the same target but
        // must never be pruned to make room for the reclaimable index.
        let evidence = storage.join("usage-provider-cache.sqlite");
        fs::write(&evidence, [0; 4096])?;
        let budget = budget + 4096;
        let day_counts = |runtime: &mut Runtime| -> Result<Vec<(NaiveDate, u64, u64)>> {
            let mut days = Vec::new();
            Store::read_days(&mut runtime.store.as_mut().unwrap().db, oldest,
                today.succ_opt().unwrap(), |_, day, groups| {
                    days.push((day, groups[0].totals.records, groups[0].totals.counts.0.total_tokens));
                    Ok(())
                })?;
            Ok(days)
        };
        assert_eq!(day_counts(&mut runtime)?, [(oldest, 256, 28160), (middle, 1, 110), (today, 1, 110)]);
        append_count(&mut file, today, 259)?;
        file.flush()?;
        runtime.refresh(&home, cutoff, budget, &mut state)?;
        let precise_from = |runtime: &Runtime| -> Result<String> {
            Ok(runtime.store.as_ref().unwrap().db.query_row(
                "SELECT precise_from FROM token_revision", [], |row| row.get(0),
            )?)
        };
        assert_eq!(precise_from(&runtime)?, middle.to_string());
        assert_eq!(day_counts(&mut runtime)?, [(oldest, 256, 28160), (middle, 1, 110), (today, 2, 220)]);
        let details = |runtime: &Runtime, day: NaiveDate| -> Result<u64> {
            Ok(runtime.store.as_ref().unwrap().db.query_row(
                "SELECT count(*) FROM token_resolved WHERE day=?1", [day.to_string()], |row| row.get(0),
            )?)
        };
        assert_eq!(details(&runtime, oldest)?, 0);
        assert_eq!(details(&runtime, middle)?, 1);
        assert_eq!(details(&runtime, today)?, 2);
        let raw_details: u64 = runtime.store.as_ref().unwrap().db.query_row(
            "SELECT count(*) FROM token_observations
             WHERE json_extract(CAST(payload AS TEXT), '$.date') = ?1",
            [oldest.to_string()], |row| row.get(0),
        )?;
        assert_eq!(raw_details, 0);
        runtime.store.as_ref().unwrap().db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")?;
        assert!(fs::metadata(&main_file)?.len() < allocated_bytes);
        drop(runtime);

        // 即使容量小于当天及永久汇总的必要空间，重开后也继续写最新记录。
        let mut runtime = Runtime::new(storage.clone(), settings);
        append_count(&mut file, today, 260)?;
        file.flush()?;
        runtime.refresh(&home, cutoff, 64 * 1024, &mut state)?;
        assert_eq!(precise_from(&runtime)?, today.to_string());
        assert_eq!(day_counts(&mut runtime)?, [(oldest, 256, 28160), (middle, 1, 110), (today, 3, 330)]);
        assert_eq!(details(&runtime, middle)?, 0);
        let pinned = open_database(&storage, false)?;
        let revision = pin_reader(&pinned)?;
        runtime.store.as_ref().unwrap().db.execute(
            "UPDATE token_revision SET updated_at = updated_at + 1",
            [],
        )?;
        assert!(working_index_bytes(&storage)? >= 64 * 1024);
        append_count(&mut file, today, 261)?;
        file.flush()?;
        runtime.refresh(&home, cutoff, 64 * 1024, &mut state)?;
        assert_eq!(details(&runtime, today)?, 4);
        assert_eq!(pinned.query_row("SELECT revision FROM token_revision", [], |row| row.get::<_, i64>(0))?, revision);
        assert_eq!(day_counts(&mut runtime)?, [(oldest, 256, 28160), (middle, 1, 110), (today, 4, 440)]);
        assert_eq!(fs::read(evidence)?, [0; 4096]);
        Ok(())
    }

    #[test]
    fn capacity_reclaims_free_pages_before_reaching_the_working_budget() -> Result<()> {
        let root = tempfile::tempdir()?;
        let storage = root.path().join("index");
        let home = root.path().join("home");
        fs::create_dir_all(home.join("sessions"))?;
        let cutoff = Local::now().date_naive();
        let mut runtime = Runtime::new(storage.clone(), root.path().join("settings.json"));
        let mut state = runtime.initial_state();
        runtime.refresh(&home, cutoff, 64 << 20, &mut state)?;
        let db = &runtime.store.as_ref().unwrap().db;
        db.execute_batch(
            "CREATE TABLE capacity_fixture(payload BLOB);
             INSERT INTO capacity_fixture VALUES (zeroblob(1048576));
             DROP TABLE capacity_fixture;
             PRAGMA wal_checkpoint(TRUNCATE)",
        )?;
        let (allocated, free) = allocated_pages(db)?;
        let page_size: u64 = db.pragma_query_value(None, "page_size", |row| row.get(0))?;
        // The file fits the total budget, but free pages still occupy the WAL allowance.
        let budget = working_index_bytes(&storage)? + page_size;
        let target = budget * 3 / 4 / page_size;
        assert!(allocated > target && allocated - free < target);
        runtime.refresh(&home, cutoff, budget, &mut state)?;
        let db = &runtime.store.as_ref().unwrap().db;
        db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")?;
        assert!(allocated_pages(db)?.0 <= target);
        assert!(fs::metadata(storage.join(TOKEN_INDEX_DB))?.len() <= target * page_size);
        Ok(())
    }

    #[test]
    fn disk_full_reclaims_unused_pages_below_configured_capacity() -> Result<()> {
        let root = tempfile::tempdir()?;
        let storage = root.path().join("index");
        let home = root.path().join("home");
        fs::create_dir_all(home.join("sessions"))?;
        let cutoff = Local::now().date_naive();
        let mut runtime = Runtime::new(storage.clone(), root.path().join("settings.json"));
        let mut state = runtime.initial_state();
        let budget = 64 << 20;
        runtime.refresh(&home, cutoff, budget, &mut state)?;
        let db = &runtime.store.as_ref().unwrap().db;
        db.execute_batch(
            "PRAGMA wal_autocheckpoint=0;
             CREATE TABLE capacity_fixture(payload BLOB);
             INSERT INTO capacity_fixture VALUES (zeroblob(1048576));
             DROP TABLE capacity_fixture;
             PRAGMA wal_checkpoint(TRUNCATE);
             UPDATE token_revision SET updated_at = updated_at + 1",
        )?;
        let main = storage.join(TOKEN_INDEX_DB);
        let before = fs::metadata(&main)?.len();
        assert!(allocated_pages(db)?.1 > 0);
        assert!(working_index_bytes(&storage)? < budget * 3 / 4);

        // Exercise recovery after SQLite reports FULL, without filling the host volume.
        runtime.retry_full = true;
        runtime.refresh(&home, cutoff, budget, &mut state)?;
        assert!(fs::metadata(&main)?.len() < before);
        Ok(())
    }

    #[test]
    fn working_budget_defers_wal_reclamation_without_invalidating_reads() {
        let root = tempfile::tempdir().unwrap();
        let db = open_database(root.path(), true).unwrap();
        let store = Store::open(db).unwrap();
        store
            .db
            .pragma_update(None, "wal_autocheckpoint", 0)
            .unwrap();
        store
            .db
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
            .unwrap();
        let mut read = open_database(root.path(), false).unwrap();
        let pin = read.transaction().unwrap();
        let snapshot: i64 = pin
            .query_row("SELECT revision FROM token_revision", [], |row| row.get(0))
            .unwrap();
        let budget = fs::metadata(root.path().join(TOKEN_INDEX_DB))
            .unwrap()
            .len()
            + 64 * 1024;
        for _ in 0..64 {
            store
                .db
                .execute("UPDATE token_revision SET revision = revision + 1", [])
                .unwrap();
        }
        let blocked = checkpoint_wal_if_needed(&store.db, root.path(), budget, false).unwrap();
        assert!(!blocked.within_budget && blocked.busy);
        assert_eq!(
            store.db.pragma_query_value(None, "busy_timeout", |row| row.get::<_, u64>(0)).unwrap(),
            5_000
        );
        assert_eq!(
            pin.query_row("SELECT revision FROM token_revision", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            snapshot,
        );
        assert_eq!(read_revision(root.path()), snapshot + 64,);
        pin.commit().unwrap();
        let cleared = checkpoint_wal_if_needed(&store.db, root.path(), budget, false).unwrap();
        assert!(cleared.within_budget && !cleared.busy);
        assert_eq!(read_revision(root.path()), snapshot + 64);
    }

    #[test]
    fn unrelated_v0_and_versioned_databases_are_rejected_without_modification() -> Result<()> {
        for (version, with_table) in [
            (0_i64, true),
            (1_i64, true),
            (1_i64, false),
            (2_i64, true),
            (2_i64, false),
        ] {
            let root = tempfile::tempdir()?;
            let path = root.path().join(TOKEN_INDEX_DB);
            let db = Connection::open(&path)?;
            let mut setup = format!(
                "PRAGMA journal_mode=DELETE;
                 PRAGMA user_version={version};"
            );
            if with_table {
                setup.push_str(
                    "CREATE TABLE unrelated_notes(body TEXT);
                     INSERT INTO unrelated_notes VALUES('keep untouched');",
                );
            }
            db.execute_batch(&setup)?;
            drop(db);
            let original = fs::read(&path)?;

            assert!(
                Store::open(open_database(root.path(), true)?).is_err(),
                "version={version} with_table={with_table}"
            );
            assert!(
                open_database(root.path(), false).is_err(),
                "version={version} with_table={with_table}"
            );

            let settings = root.path().join("settings.json");
            let home = root.path().join("home");
            let log = root.path().join("requests.jsonl");
            fs::create_dir_all(home.join("sessions"))?;
            fs::write(
                &settings,
                r#"{"usageHistoryEnabled":true,"usageExecutionDetailEnabled":true}"#,
            )?;
            let mut runtime = Runtime::new(root.path().to_path_buf(), settings);
            let state = runtime.update_with_request_log(&home, &log);
            assert!(
                state.storage_error.is_some(),
                "version={version} with_table={with_table}"
            );

            let check = Connection::open(&path)?;
            assert_eq!(
                check.pragma_query_value(None, "journal_mode", |row| row.get::<_, String>(0))?,
                "delete"
            );
            assert_eq!(
                check.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))?,
                version
            );
            let has_revision: bool = check.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'token_revision')",
                [],
                |row| row.get(0),
            )?;
            assert!(!has_revision, "version={version} with_table={with_table}");
            if with_table {
                assert_eq!(
                    check.query_row("SELECT body FROM unrelated_notes", [], |r| {
                        r.get::<_, String>(0)
                    })?,
                    "keep untouched"
                );
            }
            drop(check);
            assert_eq!(
                fs::read(&path)?,
                original,
                "version={version} with_table={with_table}"
            );
        }
        Ok(())
    }

    #[test]
    fn pinned_reader_blocking_wal_reclamation_reports_storage_blocked() -> Result<()> {
        let root = tempfile::tempdir()?;
        let storage = root.path().join("index");
        let settings = root.path().join("settings.json");
        let home = root.path().join("home");
        fs::create_dir_all(home.join("sessions"))?;
        fs::write(
            &settings,
            r#"{"usageHistoryEnabled":true,"usageExecutionDetailEnabled":true}"#,
        )?;
        let today = Local::now().date_naive();
        let cutoff = today - Days::new(7);
        let request = json!({"period":"today","includeFingerprints":false});
        let query = Query::parse(&request, today).unwrap();

        let mut runtime = Runtime::new(storage.clone(), settings);
        let mut initial = runtime.initial_state();
        runtime.refresh(&home, cutoff, 64 << 20, &mut initial)?;
        let db = &runtime.store.as_ref().unwrap().db;
        db.pragma_update(None, "wal_autocheckpoint", 0)?;
        db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")?;
        let base_bytes = working_index_bytes(&storage)?;
        let tight_budget = base_bytes + 64 * 1024;

        // 正常软超额（无固定读事务阻挡 WAL 截断）不得上报 storageBlocked。
        let mut soft_state = runtime.initial_state();
        runtime.refresh(&home, cutoff, base_bytes, &mut soft_state)?;
        assert!(!soft_state.wal_reclamation_blocked);
        let soft_view = soft_state.read(&storage, &query, &request, None, false);
        assert_eq!(soft_view["scan"]["storageBlocked"], false);

        // 固定读事务后持续写 WAL 直到超过预算，WAL 截断被阻塞，必须上报 scan.storageBlocked = true。
        let mut pinned = open_database(&storage, false)?;
        let tx = pinned.transaction()?;
        let _rev: i64 = tx.query_row("SELECT revision FROM token_revision", [], |r| r.get(0))?;
        let store_db = &runtime.store.as_ref().unwrap().db;
        for _ in 0..64 {
            store_db.execute("UPDATE token_revision SET updated_at = updated_at + 1", [])?;
        }
        assert!(working_index_bytes(&storage)? >= tight_budget);

        let mut blocked_state = runtime.initial_state();
        runtime.refresh(&home, cutoff, tight_budget, &mut blocked_state)?;
        assert!(blocked_state.storage_error.is_none());
        assert!(blocked_state.wal_reclamation_blocked);
        let blocked_view = blocked_state.read(&storage, &query, &request, None, false);
        assert_eq!(blocked_view["scan"]["storageBlocked"], true);

        // 读事务释放后下一轮成功截断 WAL，storageBlocked 恢复为 false。
        tx.commit()?;
        drop(pinned);
        let mut recovered_state = runtime.initial_state();
        runtime.refresh(&home, cutoff, tight_budget, &mut recovered_state)?;
        assert!(!recovered_state.wal_reclamation_blocked);
        let recovered_view = recovered_state.read(&storage, &query, &request, None, false);
        assert_eq!(recovered_view["scan"]["storageBlocked"], false);

        // 即使低于配置预算，磁盘满后的 retry_full WAL 截断被固定读事务阻塞时也必须上报 storageBlocked = true。
        let mut pinned_retry = open_database(&storage, false)?;
        let retry_tx = pinned_retry.transaction()?;
        let _rev: i64 =
            retry_tx.query_row("SELECT revision FROM token_revision", [], |r| r.get(0))?;
        runtime
            .store
            .as_ref()
            .unwrap()
            .db
            .execute("UPDATE token_revision SET updated_at = updated_at + 1", [])?;
        let generous_budget = 64 << 20;
        assert!(working_index_bytes(&storage)? < generous_budget);
        runtime.retry_full = true;
        let mut retry_blocked_state = runtime.initial_state();
        runtime.refresh(&home, cutoff, generous_budget, &mut retry_blocked_state)?;
        assert!(retry_blocked_state.storage_error.is_none());
        assert!(retry_blocked_state.wal_reclamation_blocked);
        let retry_blocked_view =
            retry_blocked_state.read(&storage, &query, &request, None, false);
        assert_eq!(retry_blocked_view["scan"]["storageBlocked"], true);

        retry_tx.commit()?;
        drop(pinned_retry);
        runtime.retry_full = true;
        let mut retry_cleared_state = runtime.initial_state();
        runtime.refresh(&home, cutoff, generous_budget, &mut retry_cleared_state)?;
        assert!(!retry_cleared_state.wal_reclamation_blocked);
        let retry_cleared_view =
            retry_cleared_state.read(&storage, &query, &request, None, false);
        assert_eq!(retry_cleared_view["scan"]["storageBlocked"], false);
        Ok(())
    }

    #[test]
    fn pin_refresh_readers_handles_concurrent_revision_bump_gracefully() -> Result<()> {
        let root = tempfile::tempdir()?;
        let storage = root.path().join("index");
        let settings = root.path().join("settings.json");
        let home = root.path().join("home");
        fs::create_dir_all(home.join("sessions"))?;
        fs::write(
            &settings,
            r#"{"usageHistoryEnabled":true,"usageExecutionDetailEnabled":true}"#,
        )?;
        let mut runtime = Runtime::new(storage.clone(), settings);
        let mut state = runtime.initial_state();
        runtime.refresh(&home, Local::now().date_naive(), 64 << 20, &mut state)?;
        let before = read_revision(&storage);

        // 首次打开两个读取器之间发生一次并发版本推进：重试一次后应在同一新版本上固定成功。
        let bump_once = open_database(&storage, true)?;
        let mut calls = 0usize;
        let retried = runtime
            .pin_refresh_readers_with(|| {
                calls += 1;
                if calls == 1 {
                    bump_once
                        .execute("UPDATE token_revision SET revision = revision + 1", [])
                        .unwrap();
                }
            })?
            .expect("single concurrent bump should succeed on retry");
        assert_eq!(calls, 2);
        let summary_rev: i64 = retried
            .reader(false)
            .lock()
            .unwrap()
            .query_row("SELECT revision FROM token_revision", [], |r| r.get(0))?;
        let detail_rev: i64 = retried
            .reader(true)
            .lock()
            .unwrap()
            .query_row("SELECT revision FROM token_revision", [], |r| r.get(0))?;
        assert_eq!(summary_rev, before + 1);
        assert_eq!(detail_rev, before + 1);
        drop(retried);

        // 连续两次都撞上并发提交：返回 Ok(None) 而非 Err，避免前台查询返回 unavailable。
        let mut continuous = 0usize;
        let skipped = runtime.pin_refresh_readers_with(|| {
            continuous += 1;
            bump_once
                .execute("UPDATE token_revision SET revision = revision + 1", [])
                .unwrap();
        })?;
        assert_eq!(continuous, 2);
        assert!(skipped.is_none());
        Ok(())
    }

    fn read_revision(storage: &Path) -> i64 {
        open_database(storage, false)
            .unwrap()
            .query_row("SELECT revision FROM token_revision", [], |row| row.get(0))
            .unwrap()
    }

    #[test]
    fn cold_historical_attribution_is_batched_and_preserves_counts_and_conflicts() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        fs::create_dir_all(home.join("sessions")).unwrap();
        let home = fs::canonicalize(home).unwrap();
        let settings = root.path().join("settings.json");
        fs::write(&settings, r#"{"usageHistoryEnabled":true,"usageExecutionDetailEnabled":true}"#).unwrap();
        let request_log = root.path().join("requests.jsonl");
        let now = Local::now();
        let at = now - chrono::Duration::days(3);
        let stamp = at.to_rfc3339();
        let usage = json!({"input_tokens":100,"cached_input_tokens":20,"output_tokens":10});
        let mut log = String::new();
        for i in 1..=4 {
            let session = format!("00000000-0000-4000-8000-{i:012}");
            let model = format!("gpt-fixture-{i}");
            let meta = json!({"type":"session_meta","timestamp":stamp,
                "payload":{"id":session,"model_provider":"custom","source":"vscode"}});
            let turn = json!({"type":"turn_context","timestamp":stamp,
                "payload":{"turn_id":"test-turn","model":model}});
            let count = json!({"type":"event_msg","timestamp":stamp,"payload":{
                "type":"token_count","info":{"total_token_usage":usage,"last_token_usage":usage}}});
            fs::write(
                home.join(format!("sessions/rollout-{i}.jsonl")),
                format!("{meta}\n{turn}\n{count}\n"),
            )
            .unwrap();
            let mut proof = json!({"id":format!("proof-{i}"),"threadId":session,"model":model,
                "upstreamModel":model,"relayId":"fixture-relay","relayName":"Fixture",
                "success":true,"state":"success","statusCode":200,"timestampMs":at.timestamp_millis(),
                "startedAtMs":at.timestamp_millis()-100,"attempts":1,"autoRetries":0,
                "usage":{"inputTokens":100,"cachedTokens":20,"outputTokens":10}});
            log.push_str(&format!("{proof}\n"));
            if i == 4 {
                proof["id"] = json!("competing-proof");
                proof["relayId"] = json!("competing-relay");
                log.push_str(&format!("{proof}\n"));
            }
        }
        fs::write(&request_log, log).unwrap();
        let day = at.date_naive().to_string();
        let request = json!({"from":day,"to":day});
        let query = Query::parse(&request, now.date_naive()).unwrap();
        let exact_models = |result: &Value| {
            let mut models: Vec<_> = result["days"][0]["breakdowns"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|row| row["classificationEvidence"] == "request-log-exact")
                .map(|row| row["model"].as_str().unwrap().to_owned())
                .collect();
            models.sort_unstable();
            models
        };
        // 冷启动按文件修改时间摄取，使有竞争证明的会话分别落在第二批、第一批。
        for (order, expected_first) in [
            ([1, 2, 3, 4], &["gpt-fixture-1", "gpt-fixture-2"][..]),
            ([3, 4, 1, 2], &["gpt-fixture-3"][..]),
        ] {
            for (rank, i) in order.iter().enumerate() {
                let path = home.join(format!("sessions/rollout-{i}.jsonl"));
                let modified =
                    std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000 - rank as u64 * 60);
                fs::File::options()
                    .write(true)
                    .open(path)
                    .unwrap()
                    .set_modified(modified)
                    .unwrap();
            }
            let storage = root.path().join(format!("history-{}", order[0]));
            let mut worker = Runtime::new(storage.clone(), settings.clone());
            let pass = |worker: &mut Runtime| {
                let state = worker.update_with_request_log(&home, &request_log);
                assert!(
                    state.classification_error.is_none(),
                    "{:?}",
                    state.classification_error
                );
                state.read(&storage, &query, &request, None, false)
            };
            let first = pass(&mut worker);
            assert_eq!(exact_models(&first), expected_first, "{first}");
            assert_eq!(worker.historical_queue.len(), 2);
            let second = pass(&mut worker);
            assert_eq!(
                exact_models(&second),
                ["gpt-fixture-1", "gpt-fixture-2", "gpt-fixture-3"],
                "{second}"
            );
            assert_eq!(second["days"][0]["usage"], first["days"][0]["usage"]);
            let usage = &second["days"][0]["usage"];
            assert_eq!(usage["inputTokens"], 400);
            assert_eq!(usage["cachedInputTokens"], 80);
            assert_eq!(usage["outputTokens"], 40);
            assert_eq!(usage["totalTokens"], 440);
            assert_eq!(second["days"][0]["recordCount"], 4);
            assert_eq!(second["classificationStatus"]["uncertainEvents"], 1);
            let complete = pass(&mut worker);
            assert!(worker.historical_queue.is_empty());
            assert_eq!(complete["revision"], second["revision"]);
            drop(worker);
            let reopened = pass(&mut Runtime::new(storage.clone(), settings.clone()));
            assert_eq!(reopened["days"], second["days"]);
            assert_eq!(reopened["revision"], second["revision"]);
        }
    }

    #[test]
    fn late_gateway_attribution_with_an_unrelated_count_gap_survives_restart() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        fs::create_dir_all(home.join("sessions")).unwrap();
        let home = fs::canonicalize(home).unwrap();
        let settings = root.path().join("settings.json");
        fs::write(
            &settings,
            r#"{"usageHistoryEnabled":true,"usageExecutionDetailEnabled":true,"relayProfiles":[]}"#,
        )
        .unwrap();
        let request_log = root.path().join("requests.jsonl");
        let storage = root.path().join("history");
        let session = "00000000-0000-4000-8000-000000000001";
        let now = Local::now();
        let head = json!({"type":"session_meta","timestamp":now.to_rfc3339(),
            "payload":{"id":session,"model_provider":"custom"}});
        let context = json!({"type":"turn_context","timestamp":now.to_rfc3339(),
            "payload":{"turn_id":"test-turn","model":"gpt-fixture"}});
        let usage = json!({"input_tokens":100,"cached_input_tokens":20,"output_tokens":10});
        let event = json!({"type":"event_msg","timestamp":now.to_rfc3339(),
            "payload":{"type":"token_count","info":{"total_token_usage":usage,"last_token_usage":usage}}});
        fs::write(
            home.join("sessions/rollout-01.jsonl"),
            format!("{head}\n{context}\n{event}\n"),
        )
        .unwrap();
        let mut unrelated = head;
        unrelated["payload"]["id"] = json!("00000000-0000-4000-8000-000000000002");
        let mut malformed = event;
        malformed["payload"]["info"]["total_token_usage"]["input_tokens"] = json!("invalid");
        fs::write(
            home.join("sessions/rollout-02.jsonl"),
            format!("{unrelated}\n{malformed}\n"),
        )
        .unwrap();
        let request = json!({"period":"today","includeSessionCursors":true});
        let query = Query::parse(&request, now.date_naive()).unwrap();
        let mut worker = Runtime::new(storage.clone(), settings.clone());
        let before = worker
            .update_with_request_log(&home, &request_log)
            .read(&storage, &query, &request, None, false);
        assert_eq!(before["days"][0]["usage"]["totalTokens"], 110);
        assert_eq!(before["scan"]["sourceIssues"], 1);
        assert!(before["scan"].get("malformedRecords").is_none());
        assert_eq!(before["countStatus"]["complete"], false);
        let row = json!({"id":"test-proof","threadId":session,"model":"gpt-fixture","upstreamModel":"gpt-fixture",
            "relayId":"fixture-relay","relayName":"Fixture Relay","success":true,"state":"success",
            "statusCode":200,"timestampMs":now.timestamp_millis(),"startedAtMs":now.timestamp_millis()-100,
            "attempts":1,"autoRetries":0,"usage":{"inputTokens":100,"cachedTokens":20,"outputTokens":10}});
        fs::write(&request_log, format!("{row}\n")).unwrap();
        let after = worker
            .update_with_request_log(&home, &request_log)
            .read(&storage, &query, &request, None, false);
        assert_eq!(
            after["days"][0]["breakdowns"][0]["provider"], "fixture-relay",
            "{after}"
        );
        assert_eq!(
            after["days"][0]["breakdowns"][0]["classificationEvidence"],
            "request-log-exact"
        );
        assert_eq!(after["days"][0]["usage"], before["days"][0]["usage"]);
        assert_eq!(after["sessionCursors"], before["sessionCursors"]);
        drop(worker);
        fs::write(&request_log, "").unwrap();
        let mut worker = Runtime::new(storage.clone(), settings);
        let cold = worker
            .update_with_request_log(&home, &request_log)
            .read(&storage, &query, &request, None, false);
        assert_eq!(cold["days"], after["days"]);
        assert_eq!(cold["revision"], after["revision"]);
    }

    #[test]
    fn sealed_queued_sources_allow_gateway_evidence_and_a_new_or_replaced_archive_withdraws_it() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let sources = home.join("sessions");
        fs::create_dir_all(&sources).unwrap();
        let home = fs::canonicalize(home).unwrap();
        let settings = root.path().join("settings.json");
        fs::write(&settings, r#"{"usageHistoryEnabled":true,"usageExecutionDetailEnabled":true}"#).unwrap();
        let log = root.path().join("requests.jsonl");
        let storage = root.path().join("history");
        let now = Local::now();
        let session = "00000000-0000-4000-8000-000000000001";
        let other = "00000000-0000-4000-8000-000000000002";
        let head = |id: &str| {
            json!({"type":"session_meta","timestamp":now.to_rfc3339(),
                                     "payload":{"id":id,"model_provider":"custom"}})
        };
        let turn = json!({"type":"turn_context","timestamp":now.to_rfc3339(),
                          "payload":{"turn_id":"turn","model":"gpt-fixture"}});
        let usage = json!({"input_tokens":100,"cached_input_tokens":20,"output_tokens":10});
        let mut count = json!({"type":"event_msg","timestamp":now.to_rfc3339(),"payload":{
            "type":"token_count","info":{"total_token_usage":usage,"last_token_usage":usage}}});
        fs::write(
            sources.join("rollout-000.jsonl"),
            format!("{}\n{turn}\n{count}\n", head(session)),
        )
        .unwrap();
        for i in 1..super::super::scan::SOURCES_PER_ROUND + 10 {
            fs::write(
                sources.join(format!("rollout-{i:03}.jsonl")),
                format!("{}\n", head(other)),
            )
            .unwrap();
        }
        count["payload"]["info"]["total_token_usage"]["input_tokens"] = json!("invalid");
        let archived = sources.join("rollout-last.jsonl.zst");
        let data = format!("{}\n{count}\n", head(other));
        fs::write(
            &archived,
            zstd::stream::encode_all(data.as_bytes(), 1).unwrap(),
        )
        .unwrap();
        let oldest = std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        fs::File::options()
            .write(true)
            .open(&archived)
            .unwrap()
            .set_modified(oldest)
            .unwrap();
        let request = json!({"period":"today","includeSessionCursors":true});
        let query = Query::parse(&request, now.date_naive()).unwrap();
        let pass = |worker: &mut Runtime| {
            let state = worker.update_with_request_log(&home, &log);
            assert!(state.storage_error.is_none(), "{:?}", state.storage_error);
            assert!(
                state.classification_error.is_none(),
                "{:?}",
                state.classification_error
            );
            state.read(&storage, &query, &request, None, false)
        };
        let mut worker = Runtime::new(storage.clone(), settings.clone());
        pass(&mut worker);
        let native = pass(&mut worker);
        assert_eq!(native["days"][0]["recordCount"], 1);
        assert_eq!(native["scan"]["sourceIssues"], 1);
        let proof = json!({"id":"test-proof","threadId":session,"model":"gpt-fixture",
            "upstreamModel":"gpt-fixture","relayId":"fixture-relay","relayName":"Fixture",
            "success":true,"state":"success","statusCode":200,"timestampMs":now.timestamp_millis(),
            "startedAtMs":now.timestamp_millis()-100,"attempts":1,"autoRetries":0,
            "usage":{"inputTokens":100,"cachedTokens":20,"outputTokens":10}});
        fs::write(&log, format!("{proof}\n")).unwrap();
        drop(worker);
        let exact = |view: &Value| {
            view["days"][0]["breakdowns"][0]["classificationEvidence"] == "request-log-exact"
        };
        for case in ["new", "replaced"] {
            let mut worker = Runtime::new(storage.clone(), settings.clone());
            let known = pass(&mut worker);
            assert!(known["scan"]["pendingFiles"].as_u64().unwrap() > 0);
            assert_eq!(known["countStatus"]["complete"], false);
            assert!(
                exact(&known),
                "{case}: sealed backlog must allow exact evidence"
            );
            drop(worker);
            let disturb = if case == "new" {
                sources.join("rollout-new-last.jsonl.zst")
            } else {
                archived.clone()
            };
            let fresh = format!("{}\n", head(other));
            fs::write(
                &disturb,
                zstd::stream::encode_all(fresh.as_bytes(), 1).unwrap(),
            )
            .unwrap();
            fs::File::options()
                .write(true)
                .open(&disturb)
                .unwrap()
                .set_modified(oldest)
                .unwrap();
            let mut worker = Runtime::new(storage.clone(), settings.clone());
            let unverified = pass(&mut worker);
            assert!(unverified["scan"]["pendingFiles"].as_u64().unwrap() > 0);
            assert!(
                exact(&unverified),
                "{case}: unrelated queued work must retain a previously verified proof"
            );
            assert_eq!(unverified["days"][0]["usage"], native["days"][0]["usage"]);
            assert_eq!(unverified["sessionCursors"], native["sessionCursors"]);
            assert!(
                exact(&pass(&mut worker)),
                "{case}: resolved backlog must recover"
            );
        }
        use std::io::Write;
        let mut active = fs::OpenOptions::new()
            .append(true)
            .open(sources.join("rollout-000.jsonl"))
            .unwrap();
        active.write_all(b"{").unwrap();
        let mut worker = Runtime::new(storage.clone(), settings.clone());
        let partial = pass(&mut worker);
        assert!(partial["scan"]["pendingFiles"].as_u64().unwrap() > 0);
        assert!(
            exact(&partial),
            "an unpublished same-session tail must not withdraw an existing proof"
        );
        assert_eq!(partial["days"][0]["usage"], native["days"][0]["usage"]);
        active
            .write_all(b"\"type\":\"fixture-ignored\",\"payload\":{}}\n")
            .unwrap();
        drop(active);
        drop(worker);
        let mut reopened = Runtime::new(storage.clone(), settings);
        assert!(exact(&pass(&mut reopened)));
    }
}
