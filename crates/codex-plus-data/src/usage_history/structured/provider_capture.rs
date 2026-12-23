//! 供应商证据随记录功能持续采集，缓存与采集锁保存在管理器状态目录。
use super::native_endpoints::timestamp_ms;
use super::*;
use codex_plus_core::request_log::RequestLogCapture;
use rusqlite::{Connection, OptionalExtension, params};
use std::sync::mpsc;

const INTERVAL: Duration = Duration::from_secs(10);
const ID_WINDOW: i64 = 131_072;
const ROW_LIMIT: usize = 4_096;
const LOCK_DIAGNOSTIC_INTERVAL: Duration = Duration::from_secs(60);

pub struct ProviderCollector {
    stop: mpsc::Sender<()>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for ProviderCollector {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

pub fn start_provider_collector(
    home: PathBuf,
    sqlite_home: PathBuf,
    settings_path: PathBuf,
    request_log: PathBuf,
    retention: Option<RequestLogCapture>,
) -> io::Result<ProviderCollector> {
    let (stop, receiver) = mpsc::channel();
    let thread = std::thread::Builder::new().name("supplier-evidence".into()).spawn(move || {
        let mut collector = Collector { retention, ..Collector::default() };
        let mut owner = None;
        let mut failed = false;
        let mut last_lock_diagnostic = None;
        loop {
            if owner.is_none() && home.is_dir() {
                match acquire(&home, &settings_path, &mut collector.retention) {
                    Ok(lock) => owner = Some(lock),
                    Err(error) => {
                        if should_log_lock_error(&error, &mut last_lock_diagnostic, Instant::now()) {
                            let _ = codex_plus_core::diagnostic_log::append_diagnostic_log(
                                "usage.provider_capture.lock_failed",
                                json!({"kind":format!("{:?}", error.kind()),"message":error.to_string()}),
                            );
                        }
                    }
                }
            }
            let mut pending = false;
            if owner.is_some() {
                match collector.tick(&home, &sqlite_home, &settings_path, &request_log) {
                    Ok(backlog) => { pending = backlog; failed = false; },
                    Err(error) => {
                        // 短暂锁库或半写配置下次重试；不影响请求转发或页面。
                        collector.settings_stamp = None;
                        if !failed {
                            if let Err(log_error) = codex_plus_core::diagnostic_log::append_diagnostic_log(
                                "usage.provider_capture.retry",
                                json!({"reason":"local evidence temporarily unavailable","message":format!("{error:#}")}),
                            ) {
                                eprintln!("supplier evidence capture failed: {error:#}; diagnostic log failed: {log_error}");
                            }
                        }
                        failed = true;
                    }
                }
            }
            let delay = if pending { Duration::from_millis(250) } else { INTERVAL };
            if receiver.recv_timeout(delay) != Err(mpsc::RecvTimeoutError::Timeout) {
                // 只做最后一个有界批次，避免退出后还留有后台写入。
                if owner.is_some()
                    && let Err(error) = collector.tick(&home, &sqlite_home, &settings_path, &request_log)
                {
                    if let Err(log_error) = codex_plus_core::diagnostic_log::append_diagnostic_log(
                        "usage.provider_capture.stop_failed",
                        json!({"message":format!("{error:#}")}),
                    ) {
                        eprintln!("supplier evidence final capture failed: {error:#}; diagnostic log failed: {log_error}");
                    }
                }
                return;
            }
        }
    })?;
    Ok(ProviderCollector {
        stop,
        thread: Some(thread),
    })
}

fn acquire(
    home: &Path,
    settings_path: &Path,
    retention: &mut Option<RequestLogCapture>,
) -> io::Result<File> {
    use fs2::FileExt;
    let storage = provider_cache::storage_dir(home, settings_path);
    fs::create_dir_all(&storage)?;
    let path = storage.join("usage-provider-collector.lock");
    if fs::symlink_metadata(&path).is_ok_and(|m| !m.is_file()) {
        return Err(io::Error::other(
            "supplier collector lock is not a regular file",
        ));
    }
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)?;
    file.try_lock_exclusive().map_err(|error| {
        if error.raw_os_error().is_some()
            && error.raw_os_error() == fs2::lock_contended_error().raw_os_error()
        {
            // 只有确认另一采集器持锁才交出保护；目录和锁文件的 I/O 错误要保留到重试。
            *retention = None;
            io::Error::new(
                io::ErrorKind::WouldBlock,
                "supplier collector is already owned",
            )
        } else {
            error
        }
    })?;
    Ok(file)
}

fn should_log_lock_error(error: &io::Error, last: &mut Option<Instant>, now: Instant) -> bool {
    if error.kind() == io::ErrorKind::WouldBlock {
        return false;
    }
    if last.is_some_and(|last| now.duration_since(last) < LOCK_DIAGNOSTIC_INTERVAL) {
        return false;
    }
    *last = Some(now);
    true
}

#[derive(Default)]
struct Collector {
    cache: provider_cache::ProviderCache,
    retention: Option<RequestLogCapture>,
    settings_stamp: Option<native_endpoints::ConfigStamp>,
    endpoints: BTreeMap<String, Option<String>>,
    since: i64,
    requests: RequestEvidenceCache,
    sources: BTreeMap<PathBuf, Source>,
}

#[derive(Default)]
struct Source {
    identity: String,
    position: i64,
    anchor: String,
    floor: i64,
    stamp: Vec<Option<(u64, Option<SystemTime>, Option<(u64, u64)>)>>,
    pending: bool,
}

impl Source {
    fn seal(
        &self,
        cache: &mut provider_cache::ProviderCache,
        observed_at: i64,
    ) -> anyhow::Result<()> {
        if self.identity.is_empty() {
            return Ok(());
        }
        cache.capture_native(
            &self.identity,
            self.position,
            &[],
            true,
            if self.pending {
                self.floor.max(observed_at)
            } else {
                self.floor
            },
            &self.anchor,
        )
    }
}

fn stamp(path: &Path) -> Option<(u64, Option<SystemTime>, Option<(u64, u64)>)> {
    fs::symlink_metadata(path)
        .ok()
        .filter(|m| m.is_file())
        .map(|m| (m.len(), m.modified().ok(), file_identity(&m)))
}

fn cursor_anchor(db: &Connection, position: i64) -> anyhow::Result<String> {
    if position == 0 {
        return Ok("start".into());
    }
    let row: Option<(i64, i64, Option<String>)> = db
        .query_row(
            "SELECT ts,ts_nanos,target FROM logs WHERE id=?1",
            [position],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    Ok(match row {
        Some(row) => serde_json::to_string(&row)?,
        None => String::new(),
    })
}

fn verify_source(path: &Path, opened: &File, identity: &str) -> anyhow::Result<()> {
    use codex_plus_core::codex_sqlite::opened_file_identity;
    anyhow::ensure!(
        opened_file_identity(opened)? == opened_file_identity(&File::open(path)?)?
            && native_endpoints::source_identity(path)? == identity,
        "native log source changed during capture",
    );
    Ok(())
}

fn gap_floor(at: Option<i64>, observed_at: i64) -> i64 {
    at.filter(|at| *at > 0)
        .map(|at| at - 1)
        .unwrap_or(observed_at)
}

impl Collector {
    fn tick(
        &mut self,
        home: &Path,
        sqlite_home: &Path,
        settings: &Path,
        request_log: &Path,
    ) -> anyhow::Result<bool> {
        // 已取得采集所有权；首次开库失败和后续重试期间也不能丢弃未提交的回执。
        if self.retention.is_none() {
            self.retention = Some(RequestLogCapture::new(request_log.to_owned())?);
        }
        let cutoff = Local::now().date_naive() - Days::days(RETENTION_DAYS - 1);
        self.cache
            .open(&provider_cache::storage_dir(home, settings), cutoff)?;
        // 两种日志独立采集，代理日志不可读时仍推进原生回执。
        match (self.capture_requests(request_log), self.capture_native_logs(sqlite_home, settings)) {
            (Ok(proxy), Ok(native)) => Ok(proxy || native),
            (Err(proxy), Err(native)) => Err(native.context(format!("proxy capture failed: {proxy:#}"))),
            (Err(error), _) | (_, Err(error)) => Err(error),
        }
    }

    fn capture_requests(&mut self, request_log: &Path) -> anyhow::Result<bool> {
        // 代理完成日志已实时落盘；在轮转前留存其最小匹配元数据。
        let before = self.requests.reads;
        if let Err(error) = self.requests.refresh_log(request_log, true) {
            if error.kind() == io::ErrorKind::InvalidInput {
                self.retention = None;
                self.requests.stamp = None;
            }
            return Err(error.into());
        }
        let retention = self.retention.as_ref().expect("registered request log capture");
        let mut proxy_pending = false;
        if self.requests.reads != before && self.requests.stamp.is_some() {
            if let Err(error) = self
                .cache
                .capture_proxy_log(
                    &self.requests.records, self.requests.replay_window, self.requests.capture_gap,
                )
            {
                self.requests.stamp = None;
                self.requests.capture_snapshot = None;
                return Err(error);
            }
            if let Some(snapshot) = self.requests.capture_snapshot.take() {
                match retention.commit(&snapshot) {
                    Ok(pending) => {
                        proxy_pending = pending;
                        if pending || self.requests.stamp.is_some_and(|(len, _, _)| len > self.requests.bytes_read) {
                            self.requests.stamp = None;
                        }
                    }
                    Err(error) => {
                        self.requests.stamp = None;
                        return Err(error.into());
                    }
                }
            }
        }
        Ok(proxy_pending)
    }

    fn capture_native_logs(&mut self, sqlite_home: &Path, settings: &Path) -> anyhow::Result<bool> {
        let current = native_endpoints::config_stamp(settings);
        if self.settings_stamp.as_ref() != Some(&current) || self.since == 0 {
            // 配置读取失败不能继续沿用旧映射。
            self.endpoints.clear();
            self.settings_stamp = None;
            self.since = 0;
            if current.iter().any(Option::is_some) {
                let profiles = native_endpoints::profiles(settings)?;
                if native_endpoints::config_stamp(settings) != current {
                    anyhow::bail!("supplier settings changed during read");
                }
                self.endpoints = native_endpoints::endpoints(&profiles);
                self.since = self.cache.endpoint_binding_since(&self.endpoints)?;
                self.settings_stamp = Some(current);
            }
        }
        if self.since == 0 {
            return Ok(false);
        }
        let paths = native_endpoints::log_paths(sqlite_home)?;
        let observed_at = Local::now().timestamp_millis();
        let disappeared: Vec<_> = self
            .sources
            .keys()
            .filter(|path| !paths.contains(path))
            .cloned()
            .collect();
        for path in disappeared {
            self.sources[&path].seal(&mut self.cache, observed_at)?;
            self.sources.remove(&path);
        }
        let identities: anyhow::Result<HashSet<_>> = paths
            .iter()
            .map(|path| native_endpoints::source_identity(path))
            .collect();
        // 启动时也封存进程中断前遗留的孤儿 cursor；读取身份失败不能当作源已消失。
        let mut pending = false;
        if let Ok(identities) = identities {
            pending |= self.cache.retire_native_sources(&identities, observed_at)?;
        }
        // 一个损坏的数据库不能阻止其他版本的日志继续采集。
        let mut failed = false;
        for path in paths {
            match self.read_source(&path) {
                Ok(backlog) => pending |= backlog,
                Err(_) => {
                    if let Some(source) = self.sources.get_mut(&path) {
                        source.stamp.clear();
                        source.pending = true;
                    }
                    failed = true;
                }
            }
        }
        if failed {
            anyhow::bail!("native supplier evidence temporarily unavailable");
        }
        Ok(pending)
    }

    fn read_source(&mut self, path: &Path) -> anyhow::Result<bool> {
        let observed_at = Local::now().timestamp_millis();
        let sidecars = codex_plus_core::codex_sqlite::codex_sqlite_sidecar_paths(path);
        // 仅比对主库与 -wal：WAL 模式下无活跃写者时只读打开 SQLite 会刷新 -shm 的 mtime，
        // 若把 -shm 纳入变化签名会导致无新日志时每轮误触发重开（#3925）。
        let current: Vec<_> = sidecars[..2].iter().map(|p| stamp(p)).collect();
        if current[0].is_none() {
            return Ok(false);
        }
        // 保持文件句柄存活，避免路径替换后旧文件 ID 被立即复用。
        let opened = File::open(path)?;
        let source_id = native_endpoints::source_identity(path)?;
        let source = self.sources.entry(path.to_owned()).or_default();
        // 主库与 -wal 签名未变且无积压时直接跳过，避免无谓打开 logs_2.sqlite 触发 -shm 变更。
        if source.identity == source_id && source.stamp == current && !source.pending {
            return Ok(false);
        }
        let db = native_endpoints::open_log(path)?;
        // high、旧锚点和本批数据必须来自同一个 SQLite 读快照。
        let snapshot = db.unchecked_transaction()?;
        let high: i64 =
            snapshot.query_row("SELECT coalesce(max(id),0) FROM logs", [], |row| row.get(0))?;
        verify_source(path, &opened, &source_id)?;
        let mut discontinuity = false;
        let mut legacy_at = None;
        let mut had_persisted_cursor = true;
        let mut persisted_complete = !source.pending;
        let mut cursor_mutated = false;
        if source.identity != source_id {
            // 完整来源轮转不构成已知缺口；未读尾部丢失才抬高覆盖边界。
            discontinuity = !source.identity.is_empty() && source.pending;
            source.seal(&mut self.cache, observed_at)?;
            source.identity = source_id;
            let persisted = self.cache.capture_cursor(&source.identity)?;
            had_persisted_cursor = persisted.is_some();
            let (position, anchor, floor, legacy, complete) =
                persisted.unwrap_or((0, "start".into(), 0, None, false));
            legacy_at = legacy;
            persisted_complete = complete;
            source.position = position;
            source.anchor = anchor;
            source.floor = floor;
            source.stamp.clear();
        }
        let anchor = cursor_anchor(&snapshot, source.position)?;
        if source.position < 0
            || high < source.position
            || source.floor < 0
            || anchor.is_empty()
            || anchor != source.anchor
        {
            // 原文件 DELETE/重建后 high 可能更大；冲突必须重读旧 cursor 前的全部 ID。
            source.position = 0;
            source.anchor = "start".into();
            source.floor = source.floor.max(legacy_at.unwrap_or(0));
            source.stamp.clear();
            discontinuity = true;
            cursor_mutated = true;
        } else if legacy_at.is_some() {
            // 旧锚点仍对应同一来源；从实际第一行重读旧版可能截断的完成正文。
            source.position = 0;
            source.anchor = "start".into();
            cursor_mutated = true;
        }
        if source.stamp == current && !source.pending && source.position == high {
            return Ok(false);
        }
        let mut position = source.position;
        let mut anchor = source.anchor.clone();
        // 连续的 1..high（含空前缀）没有未扫描 ID；不能把配置 epoch 当覆盖边界。
        // 查询侧会再叠加缓存保留期限，旧映射请求仍以 provider=None 参与歧义判断。
        let mut floor = source.floor;
        let mut requests = Vec::new();
        if high > position {
            let first: i64 = snapshot.query_row(
                "SELECT id FROM logs WHERE id>?1 ORDER BY id LIMIT 1",
                [position],
                |row| row.get(0),
            )?;
            // 数字 ID 大缺口直接跳到首个真实行，每轮扫描一个主键窗口。
            let upper = high.min(first.saturating_add(ID_WINDOW - 1));
            let mut checkpoint = upper;
            let mut last_target = position;
            let mut statement = snapshot.prepare(
                "SELECT id,ts,ts_nanos,
                feedback_log_body,thread_id
                FROM logs WHERE id>?1 AND id<=?2 AND target='codex_http_client::client'
                ORDER BY id LIMIT ?3",
            )?;
            let rows =
                statement.query_map(params![position, upper, (ROW_LIMIT + 1) as i64], |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, Option<String>>(3)?,
                        row.get::<_, Option<String>>(4)?,
                    ))
                })?;
            for (offset, row) in rows.enumerate() {
                let (id, seconds, nanos, body, session) = row?;
                if offset == ROW_LIMIT {
                    checkpoint = last_target;
                    break;
                }
                last_target = id;
                let (Some(body), Some(session)) = (body, session) else {
                    continue;
                };
                let Some(row) = native_endpoints::request(
                    &body,
                    &session,
                    (seconds, nanos),
                    &self.endpoints,
                    self.since,
                    &source.identity,
                    id,
                ) else {
                    continue;
                };
                let key =
                    Sha256::digest(serde_json::to_vec(&(&source.identity, id, row.at))?).into();
                requests.push((key, row));
            }
            drop(statement);
            // 只扫本预算内的元数据，检测内部缺口并把锚点落在真实的 checkpoint 行。
            let mut statement = snapshot.prepare(
                "SELECT id,ts,ts_nanos,target FROM logs WHERE id>?1 AND id<=?2 ORDER BY id",
            )?;
            let rows = statement.query_map(params![position, checkpoint], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, Option<String>>(3)?,
                ))
            })?;
            for row in rows {
                let (id, seconds, nanos, target) = row?;
                if discontinuity || id > position.saturating_add(1) {
                    floor = floor.max(gap_floor(timestamp_ms(seconds, nanos), observed_at));
                }
                discontinuity = false;
                position = id;
                anchor = serde_json::to_string(&(seconds, nanos, target))?;
            }
        }
        // 重建后仍为空时还没有后区首条日志，先用观测时间保守界定真实缺口。
        if discontinuity {
            floor = floor.max(observed_at);
            cursor_mutated = true;
        }
        verify_source(path, &opened, &source.identity)?;
        // 先释放读快照与只读连接，再刷新主库与 -wal 的文件签名，
        // 避免首次只读打开 WAL 库时新建 0 字节 -wal 导致下一轮误判文件变化（#3925）。
        drop(snapshot);
        drop(db);
        let pending = position < high;
        // 游标位置、锚点、覆盖边界与完成态均未前进且无新记录时，跳过缓存写入避免反复刷盘。
        let unchanged = had_persisted_cursor
            && persisted_complete
            && legacy_at.is_none()
            && !cursor_mutated
            && requests.is_empty()
            && position == source.position
            && anchor == source.anchor
            && floor == source.floor
            && !pending
            && !source.pending;
        if !unchanged {
            self.cache.capture_native(
                &source.identity,
                position,
                &requests,
                !pending,
                floor,
                &anchor,
            )?;
        }
        source.position = position;
        source.anchor = anchor;
        source.floor = floor;
        source.stamp = sidecars[..2].iter().map(|p| stamp(p)).collect();
        source.pending = pending;
        Ok(source.pending)
    }
}

#[cfg(test)]
mod backend_recovery_tests {
    use super::*;

    #[test]
    fn collector_resumes_a_large_native_completion_batch() {
        let root = tempfile::tempdir().unwrap();
        let log_path = root.path().join("logs_1.sqlite");
        let db = Connection::open(&log_path).unwrap();
        db.execute_batch("CREATE TABLE logs(id INTEGER PRIMARY KEY, ts, ts_nanos, feedback_log_body, thread_id, target)").unwrap();
        let at = Local::now().timestamp_millis();
        let session = "large-batch-session";
        let url = "https://relay.example/v1/responses";
        let body = format!(
            "{{thread.id={session} turn.id=turn model=model}}: Request completed method=POST url={url} status=200 headers={{}}"
        );
        db.execute(
            "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<?1)
             INSERT INTO logs SELECT i,?2,?3,?4,?5,'codex_http_client::client' FROM n",
            params![4097, at / 1000, at % 1000 * 1_000_000, body, session],
        ).unwrap();
        drop(db);
        let mut collector = Collector {
            endpoints: BTreeMap::from([(url.to_owned(), Some("supplier-b".into()))]),
            since: at - 1,
            ..Default::default()
        };
        collector.cache.open(&root.path().join("cache"), Local::now().date_naive()).unwrap();
        assert!(collector.read_source(&log_path).unwrap());
        let first = collector.cache.captured_native(session, at - 1, at).unwrap();
        assert_eq!(first.rows.len(), 4096);
        assert!(!first.complete);
        assert!(!collector.read_source(&log_path).unwrap());
        let complete = collector.cache.captured_native(session, at - 1, at).unwrap();
        assert_eq!(complete.rows.len(), 4097);
        assert!(complete.complete);
    }

    #[test]
    fn first_database_open_failure_keeps_proxy_log_until_retry() {
        use codex_plus_core::request_log::{RequestLogEntry, append_request_log_at};
        let root = tempfile::tempdir().unwrap();
        let home = root.path();
        let settings = home.join("settings.json");
        fs::write(&settings, r#"{"relayProfiles":[]}"#).unwrap();
        let log = home.join("requests.jsonl");
        let storage = provider_cache::storage_dir(home, &settings);
        fs::create_dir_all(&storage).unwrap();
        let db = provider_cache::database_path(&storage).unwrap();
        fs::create_dir(&db).unwrap();
        let mut collector = Collector::default();
        let at = Local::now().timestamp_millis();
        let mut row: RequestLogEntry = serde_json::from_value(json!({
            "id":"first","threadId":"session-a","model":"model","upstreamModel":"model",
            "relayId":"supplier","relayName":"Supplier","success":true,"state":"success",
            "method":"POST","path":"/v1/responses","stream":false,"wireApi":"responses",
            "statusCode":200,"startedAtMs":at,"timestampMs":at,"durationMs":0,
            "attempts":1,"autoRetries":0,"usage":{"inputTokens":100,"outputTokens":10}
        })).unwrap();
        assert!(collector.tick(home, home, &settings, &log).is_err());
        append_request_log_at(&log, &row).unwrap();
        let lock_path = storage.join("usage-provider-collector.lock");
        fs::create_dir(&lock_path).unwrap();
        let error = acquire(home, &settings, &mut collector.retention).unwrap_err();
        assert_ne!(error.kind(), io::ErrorKind::WouldBlock);
        assert!(collector.retention.is_some());
        row.id = "padding".into();
        row.relay_name = "x".repeat(2 * 1024 * 1024);
        append_request_log_at(&log, &row).unwrap();
        fs::remove_dir(&lock_path).unwrap();
        let _owner = acquire(home, &settings, &mut collector.retention).unwrap();
        assert!(collector.tick(home, home, &settings, &log).is_err());
        row.id = "last".into();
        row.relay_name = "Supplier".into();
        append_request_log_at(&log, &row).unwrap();
        assert!(fs::metadata(&log).unwrap().len() > 2 * 1024 * 1024);
        fs::remove_dir(&db).unwrap();
        collector.tick(home, home, &settings, &log).unwrap();
        let count: i64 = Connection::open(db).unwrap().query_row(
            "SELECT count(*) FROM completed_proxy_requests WHERE id IN ('first','last')",
            [], |row| row.get(0),
        ).unwrap();
        assert_eq!(count, 2);
    }

    #[test]
    fn oversized_proxy_batch_is_retained_until_capture_commits() {
        use std::io::Write;

        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let sqlite = root.path().join("sqlite");
        fs::create_dir(&home).unwrap();
        fs::create_dir(&sqlite).unwrap();
        let settings = root.path().join("settings.json");
        fs::write(&settings, r#"{"relayProfiles":[]}"#).unwrap();
        let request_log = root.path().join("requests.jsonl");
        let mut collector = Collector::default();
        collector.tick(&home, &sqlite, &settings, &request_log).unwrap();

        let at = Local::now().timestamp_millis();
        let padding = "p".repeat(64 * 1024);
        let mut log = File::create(&request_log).unwrap();
        for index in 0..40 {
            let interrupted = index == 0;
            let row = json!({
                "id": format!("request-{index}"), "threadId": "session-a",
                "model": "model-a", "upstreamModel": "model-a",
                "relayId": "supplier-a", "relayName": "Supplier A",
                "success": !interrupted, "state": if interrupted { "failed" } else { "success" },
                "statusCode": 200,
                "startedAtMs": at - 100, "timestampMs": at,
                "attempts": 1, "autoRetries": 0, "appendedAtMs": at + index,
                "usage": {"inputTokens": 100, "outputTokens": 10, "cachedTokens": 20, "cachedTokensKnown": true,
                          "reasoningTokens": if interrupted { 7 } else { 9 }},
                "displayOnly": padding
            });
            writeln!(log, "{row}").unwrap();
        }
        drop(log);
        let len = fs::metadata(&request_log).unwrap().len();
        assert!(len > 2 * 1024 * 1024);
        let storage = provider_cache::storage_dir(&home, &settings);
        let db = Connection::open(provider_cache::database_path(&storage).unwrap()).unwrap();
        db.execute_batch(
            "CREATE TRIGGER fail_capture BEFORE INSERT ON completed_proxy_requests
             WHEN NEW.id='request-20' BEGIN SELECT RAISE(ABORT, 'test capture failure'); END;",
        ).unwrap();
        assert!(collector.tick(&home, &sqlite, &settings, &request_log).is_err());
        assert_eq!(fs::metadata(&request_log).unwrap().len(), len);
        let count = || db.query_row("SELECT count(*) FROM completed_proxy_requests", [], |row| row.get::<_, i64>(0)).unwrap();
        assert_eq!(count(), 0);
        db.execute_batch("DROP TRIGGER fail_capture;").unwrap();
        collector.tick(&home, &sqlite, &settings, &request_log).unwrap();
        assert_eq!(count(), 40);
        assert!(fs::metadata(&request_log).unwrap().len() <= 1024 * 1024);
        drop(collector);
        let mut collector = Collector::default();
        collector.tick(&home, &sqlite, &settings, &request_log).unwrap();
        assert_eq!(count(), 40);
        let rejected: i64 = db.query_row("SELECT count(*) FROM rejected_proxy_ids", [], |row| row.get(0)).unwrap();
        assert_eq!(rejected, 0);
        let saved = collector.cache.captured_proxy("session-a", at, at).unwrap();
        let interrupted = saved.rows.iter().find(|row| row.id == "request-0").unwrap();
        assert_eq!(interrupted.state, "failed");
        assert_eq!(interrupted.relay_id, "supplier-a");
        assert_eq!(interrupted.usage.unwrap().input_tokens, Some(100));
        assert_eq!(interrupted.usage.unwrap().output_tokens, Some(10));
        assert_eq!(interrupted.usage.unwrap().reasoning_tokens, Some(7));
        assert_eq!(interrupted.known_cached(), Some(20));
        assert!(!interrupted.valid_capture(), "metered failure is not a successful receipt");
        let completed = saved.rows.iter().find(|row| row.id == "request-1").unwrap();
        assert_eq!(completed.usage.unwrap().reasoning_tokens, Some(9));
        assert!(completed.valid_capture());
        let old = completed.legacy_projection();
        assert_eq!(old.usage.unwrap().reasoning_tokens, None);
        let enriched = old.merge_observation(completed).unwrap();
        assert_eq!(enriched.usage.unwrap().reasoning_tokens, Some(9));
        assert_eq!(enriched.known_cached(), completed.known_cached());
        let mut partial = serde_json::to_value(completed).unwrap();
        partial["usage"]["reasoningTokens"] = json!(0);
        let partial = serde_json::from_value::<RequestEvidence>(partial).unwrap();
        assert_eq!(partial.usage.unwrap().reasoning_tokens, None);
        assert!(completed.merge_observation(&partial).unwrap().as_ref() == completed);
        let mut conflict = completed.clone();
        conflict.usage.as_mut().unwrap().reasoning_tokens = Some(8);
        assert!(completed.merge_observation(&conflict).is_none());

        let mut before = completed.clone();
        before.id = "before".into();
        before.timestamp_ms = at + 10;
        let mut failed_neighbor = interrupted.clone();
        failed_neighbor.id = "failed-neighbor".into();
        failed_neighbor.timestamp_ms = at + 20;
        let mut after = completed.clone();
        after.id = "after".into();
        after.timestamp_ms = at + 50;
        collector.cache.capture_proxy(&[before, failed_neighbor, after]).unwrap();
        let neighbors = collector.cache.captured_proxy_context("session-a", at + 30, at + 40, true).unwrap();
        assert_eq!(neighbors.rows.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(), ["after", "before"]);
    }

    #[test]
    fn a_request_larger_than_the_copy_batch_is_still_committed() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let sqlite = root.path().join("sqlite");
        fs::create_dir(&home).unwrap();
        fs::create_dir(&sqlite).unwrap();
        let log = root.path().join("requests.jsonl");
        let settings = root.path().join("settings.json");
        let at = Local::now().timestamp_millis();
        let row = json!({
            "id":"large","threadId":"session-a","model":"model","upstreamModel":"model",
            "relayId":"supplier-a","success":true,"state":"success","statusCode":200,
            "startedAtMs":at-1,"timestampMs":at,"appendedAtMs":at,"attempts":1,"autoRetries":0,
            "displayOnly":"p".repeat(17 * 1024 * 1024)
        });
        fs::write(&log, format!("{row}\n")).unwrap();
        let mut collector = Collector::default();
        collector.tick(&home, &sqlite, &settings, &log).unwrap();
        let saved = collector.cache.captured_proxy("session-a", at, at).unwrap();
        assert_eq!(saved.rows[0].id, "large");
        assert_eq!(saved.rows[0].relay_id, "supplier-a");
        assert!(fs::metadata(log).unwrap().len() > 16 * 1024 * 1024);
    }

    #[test]
    fn overflow_gap_does_not_claim_complete_coverage_after_reopen() {
        let temp = tempfile::tempdir().unwrap();
        let now = Local::now();
        let at = now.timestamp_millis();
        let log = format!("{}\n", json!({ "captureGapBeforeMs": at }));
        let (rows, replay, gap) = RequestEvidenceCache::parse_log(log.as_bytes());
        assert!(rows.is_empty());
        assert_eq!(gap, Some(at));
        let mut cache = provider_cache::ProviderCache::default();
        cache.open(temp.path(), now.date_naive()).unwrap();
        cache.capture_proxy_log(&rows, replay, gap).unwrap();
        drop(cache);
        let mut cache = provider_cache::ProviderCache::default();
        cache.open(temp.path(), now.date_naive()).unwrap();
        assert_eq!(cache.proxy_coverage().unwrap(), [(at + 1, i64::MAX)]);
    }

    #[test]
    fn history_and_supplier_readers_accept_large_valid_configs() {
        let root = tempfile::tempdir().unwrap();
        let settings = root.path().join("settings.json");
        let padding = "p".repeat(8 * 1024 * 1024);
        let relay = json!({"id":"relay-a","name":"Relay A","baseUrl":"https://a.example/v1"});
        let gateway = json!({"id":"gateway-b","name":"Gateway B","baseUrl":"https://b.example/v1"});
        fs::write(
            &settings,
            json!({"padding":padding,"usageHistoryEnabled":true,"usageExecutionDetailEnabled":true,"relayProfiles":[relay]})
                .to_string(),
        )
        .unwrap();
        fs::write(
            root.path().join("gateway.json"),
            json!({"padding":padding,"providers":[{"relay":gateway}]}).to_string(),
        )
        .unwrap();

        require_history_enabled(&settings).unwrap();
        let profiles = native_endpoints::profiles(&settings).unwrap();
        let endpoints = native_endpoints::endpoints(&profiles);
        assert_eq!(
            endpoints["https://a.example/v1/responses"].as_deref(),
            Some("relay-a")
        );
        assert_eq!(
            endpoints["https://b.example/v1/responses"].as_deref(),
            Some("gateway-b")
        );

        fs::write(&settings, "{").unwrap();
        let error = require_history_enabled(&settings).unwrap_err();
        assert_eq!(error["status"], "unavailable");
        assert!(
            error["message"]
                .as_str()
                .is_some_and(|message| !message.is_empty())
        );
        assert!(error.get("enabled").is_none());
    }

    #[test]
    fn collector_captures_completion_from_fifth_native_log_database() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let sqlite = root.path().join("sqlite");
        fs::create_dir(&home).unwrap();
        fs::create_dir(&sqlite).unwrap();
        let settings = root.path().join("settings.json");
        let request_log = root.path().join("requests.jsonl");
        fs::write(
            &settings,
            json!({"relayProfiles":[{
                "id":"supplier-b","name":"Supplier B","baseUrl":"https://b.example/v1"
            }]})
            .to_string(),
        )
        .unwrap();
        let mut collector = Collector::default();
        collector
            .tick(&home, &sqlite, &settings, &request_log)
            .unwrap();
        let at = Local::now().timestamp_millis();
        let session = "fifth-log-session";
        for number in 1..=5 {
            let db = Connection::open(sqlite.join(format!("logs_{number}.sqlite"))).unwrap();
            db.execute_batch("CREATE TABLE logs(id INTEGER PRIMARY KEY, ts, ts_nanos, feedback_log_body, thread_id, target)").unwrap();
            if number == 5 {
                let body = format!(
                    "{{thread.id={session} turn.id=turn model=model}}: Request completed method=POST url=https://b.example/v1/responses status=200 headers={{}}"
                );
                db.execute(
                    "INSERT INTO logs VALUES(1,?1,?2,?3,?4,'codex_http_client::client')",
                    params![at / 1000, at % 1000 * 1_000_000, body, session],
                )
                .unwrap();
            }
        }
        fs::create_dir(&request_log).unwrap();
        let error = collector.tick(&home, &sqlite, &settings, &request_log).unwrap_err();
        assert!(error.to_string().contains("not a regular file"));
        assert!(collector.retention.is_none());
        let captured = collector
            .cache
            .captured_native(session, at - 1, at)
            .unwrap();
        assert!(captured.complete);
        assert_eq!(captured.rows.len(), 1);
        assert_eq!(
            serde_json::to_value(&captured.rows[0]).unwrap()["provider"],
            "supplier-b"
        );
    }

    #[test]
    fn collector_persists_long_completion_before_marking_its_window_complete() {
        let root = tempfile::tempdir().unwrap();
        let log_path = root.path().join("logs_1.sqlite");
        let db = Connection::open(&log_path).unwrap();
        db.execute_batch("CREATE TABLE logs(id INTEGER PRIMARY KEY, ts, ts_nanos, feedback_log_body, thread_id, target)").unwrap();
        let at = Local::now().timestamp_millis();
        let session = "long-log-session";
        let url = format!("https://relay.example/{}/responses", "p".repeat(2_100));
        let turn = "t".repeat(300);
        let body = format!(
            "{} {{thread.id={session} turn.id={turn} model=model}}: Request completed method=POST url={url} status=200 headers={{}}",
            "x".repeat(17_000)
        );
        db.execute(
            "INSERT INTO logs VALUES(1,?1,?2,?3,?4,'codex_http_client::client')",
            params![at / 1000, at % 1000 * 1_000_000, body, session],
        )
        .unwrap();
        let old_anchor = cursor_anchor(&db, 1).unwrap();
        drop(db);
        let mut collector = Collector {
            endpoints: BTreeMap::from([(url, Some("supplier-b".into()))]),
            since: at - 1,
            ..Default::default()
        };
        let storage = root.path().join("cache");
        let today = Local::now().date_naive();
        collector.cache.open(&storage, today).unwrap();
        let source = native_endpoints::source_identity(&log_path).unwrap();
        let old = Connection::open(provider_cache::database_path(&storage).unwrap()).unwrap();
        old.execute(
            "INSERT INTO native_capture_cursors VALUES(?1,1,?2,1,0,?3)",
            params![source, at, old_anchor],
        )
        .unwrap();
        drop(old);
        let before = collector
            .cache
            .captured_native(session, at - 1, at)
            .unwrap();
        assert_eq!(before.floor, at);
        assert!(before.rows.is_empty());
        assert!(!collector.read_source(&log_path).unwrap());
        drop(collector);
        let mut cache = provider_cache::ProviderCache::default();
        cache.open(&storage, today).unwrap();
        let captured = cache.captured_native(session, at - 1, at).unwrap();
        assert!(captured.complete);
        assert_eq!(captured.floor, provider_cache::ProviderCache::since(today));
        assert_eq!(cache.native_legacy_until().unwrap(), at);
        assert_eq!(captured.rows.len(), 1);
        let saved = serde_json::to_value(&captured.rows[0]).unwrap();
        assert_eq!(saved["turn"], turn);
        assert_eq!(saved["provider"], "supplier-b");
    }

    #[test]
    fn gateway_only_changes_refresh_collector_and_invalid_config_clears_binding() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let sqlite = root.path().join("sqlite");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&sqlite).unwrap();
        let settings = root.path().join("settings.json");
        fs::write(&settings, json!({"relayProfiles": []}).to_string()).unwrap();
        let request_log = root.path().join("requests.jsonl");
        let mut collector = Collector::default();
        collector
            .tick(&home, &sqlite, &settings, &request_log)
            .unwrap();
        assert!(collector.endpoints.is_empty());
        let gateway = root.path().join("gateway.json");
        fs::write(
            &gateway,
            json!({"providers": [{"relay": {
                "id": "gateway-a", "name": "Gateway A", "baseUrl": "https://gateway.example/v1"
            }}]})
            .to_string(),
        )
        .unwrap();
        collector
            .tick(&home, &sqlite, &settings, &request_log)
            .unwrap();
        assert_eq!(
            collector.endpoints["https://gateway.example/v1/responses"].as_deref(),
            Some("gateway-a")
        );
        fs::write(&gateway, "{").unwrap();
        assert!(
            collector
                .tick(&home, &sqlite, &settings, &request_log)
                .is_err()
        );
        assert!(collector.endpoints.is_empty());
        assert_eq!(collector.since, 0);
        assert!(collector.settings_stamp.is_none());
        fs::write(&gateway, json!({"providers": []}).to_string()).unwrap();
        collector
            .tick(&home, &sqlite, &settings, &request_log)
            .unwrap();
        assert!(collector.endpoints.is_empty());
        assert!(collector.settings_stamp.is_some());
    }

    #[test]
    fn unchanged_wal_log_skips_reopen_and_cache_writes() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let sqlite = root.path().join("sqlite");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&sqlite).unwrap();
        let settings = root.path().join("settings.json");
        let request_log = root.path().join("requests.jsonl");
        fs::write(
            &settings,
            json!({"relayProfiles":[{
                "id":"supplier-a","name":"Supplier A","baseUrl":"https://a.example/v1"
            }]})
            .to_string(),
        )
        .unwrap();
        let log_path = sqlite.join("logs_2.sqlite");
        let at = Local::now().timestamp_millis();
        let session = "wal-idle-session";
        let body = format!(
            "{{thread.id={session} turn.id=turn-1 model=model}}: Request completed method=POST url=https://a.example/v1/responses status=200 headers={{}}"
        );
        let db = Connection::open(&log_path).unwrap();
        db.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE logs(id INTEGER PRIMARY KEY, ts, ts_nanos, feedback_log_body, thread_id, target)",
        )
        .unwrap();
        db.execute(
            "INSERT INTO logs VALUES(1,?1,?2,?3,?4,'codex_http_client::client')",
            params![at / 1000, at % 1000 * 1_000_000, body, session],
        )
        .unwrap();
        drop(db);

        let mut collector = Collector::default();
        assert!(!collector.tick(&home, &sqlite, &settings, &request_log).unwrap());

        let storage = provider_cache::storage_dir(&home, &settings);
        let cache_path = provider_cache::database_path(&storage).unwrap();
        let observer = Connection::open_with_flags(
            &cache_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        let version_after_first: i64 = observer
            .pragma_query_value(None, "data_version", |row| row.get(0))
            .unwrap();

        // 变更 -shm 不应触发重开 logs_2.sqlite 或写入 usage-provider-cache.sqlite。
        let shm_path = codex_plus_core::codex_sqlite::codex_sqlite_sidecar_paths(&log_path)[2].clone();
        let sentinel = b"sentinel-shm-untouched";
        fs::write(&shm_path, sentinel).unwrap();
        assert!(!collector.tick(&home, &sqlite, &settings, &request_log).unwrap());
        assert_eq!(fs::read(&shm_path).unwrap(), sentinel);
        let version_after_second: i64 = observer
            .pragma_query_value(None, "data_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version_after_second, version_after_first);

        // 即使主库本身大小与 mtime 发生变化（无新日志行），也不应重复写入缓存数据库。
        let _ = fs::remove_file(&shm_path);
        let db = Connection::open(&log_path).unwrap();
        db.execute_batch("CREATE TABLE noop(x BLOB); INSERT INTO noop VALUES(zeroblob(16384));")
            .unwrap();
        drop(db);
        assert!(!collector.tick(&home, &sqlite, &settings, &request_log).unwrap());
        let version_after_noop: i64 = observer
            .pragma_query_value(None, "data_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version_after_noop, version_after_first);

        // 真正写入新完成日志（保持 WAL 连接打开使 -wal 增长）后应正常采集并更新缓存。
        let db = Connection::open(&log_path).unwrap();
        let body2 = format!(
            "{{thread.id={session} turn.id=turn-2 model=model}}: Request completed method=POST url=https://a.example/v1/responses status=200 headers={{}}"
        );
        db.execute(
            "INSERT INTO logs VALUES(2,?1,?2,?3,?4,'codex_http_client::client')",
            params![(at + 1000) / 1000, (at + 1000) % 1000 * 1_000_000, body2, session],
        )
        .unwrap();
        assert!(!collector.tick(&home, &sqlite, &settings, &request_log).unwrap());
        drop(db);
        let version_after_new: i64 = observer
            .pragma_query_value(None, "data_version", |row| row.get(0))
            .unwrap();
        assert_ne!(version_after_new, version_after_first);
        let captured = collector
            .cache
            .captured_native(session, at - 1, at + 2000)
            .unwrap();
        assert_eq!(captured.rows.len(), 2);
    }
}

#[cfg(test)]
mod lifecycle_tests {
    use super::*;

    #[test]
    fn drop_joins_collector_and_releases_single_writer_lock() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let sqlite = root.path().join("sqlite");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&sqlite).unwrap();
        let settings = root.path().join("settings.json");
        let request_log = root.path().join("requests.jsonl");
        fs::write(&settings, r#"{"relayProfiles":[]}"#).unwrap();
        fs::write(&request_log, "").unwrap();
        let collector =
            start_provider_collector(home.clone(), sqlite, settings.clone(), request_log, None)
                .unwrap();
        let cache =
            provider_cache::storage_dir(&home, &settings).join("usage-provider-cache.sqlite");
        let deadline = Instant::now() + Duration::from_secs(5);
        // 缓存只在采集器持锁后创建，避免测试先抢到锁而触发采集器退避。
        while !cache.is_file() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            cache.is_file(),
            "collector did not initialize its isolated cache"
        );
        assert!(
            matches!(acquire(&home, &settings, &mut None), Err(error) if error.kind() == io::ErrorKind::WouldBlock),
            "collector did not acquire its isolated writer lock"
        );
        drop(collector);
        let lock = acquire(&home, &settings, &mut None).expect("Drop must join before releasing ownership");
        drop(lock);
    }

    #[test]
    fn distinct_homes_have_independent_writer_locks() {
        let root = tempfile::tempdir().unwrap();
        let settings = root.path().join("settings.json");
        let home_a = root.path().join("home-a");
        let home_b = root.path().join("home-b");
        fs::create_dir_all(&home_a).unwrap();
        fs::create_dir_all(&home_b).unwrap();
        let first = acquire(&home_a, &settings, &mut None).unwrap();
        let second = acquire(&home_b, &settings, &mut None).unwrap();
        let mut waiting = Some(RequestLogCapture::new(root.path().join("requests.jsonl")).unwrap());
        assert!(
            matches!(acquire(&home_a, &settings, &mut waiting), Err(error) if error.kind() == io::ErrorKind::WouldBlock)
        );
        assert!(waiting.is_none());
        drop(first);
        drop(second);
        assert!(acquire(&home_a, &settings, &mut None).is_ok());
    }

    #[test]
    fn lock_contention_is_silent_and_real_failures_are_rate_limited() {
        let mut last = None;
        let at = Instant::now();
        assert!(!should_log_lock_error(
            &io::ErrorKind::WouldBlock.into(),
            &mut last,
            at
        ));
        assert!(last.is_none());
        let error = io::ErrorKind::PermissionDenied.into();
        assert!(should_log_lock_error(&error, &mut last, at));
        assert!(!should_log_lock_error(
            &error,
            &mut last,
            at + Duration::from_secs(1)
        ));
        assert!(should_log_lock_error(
            &error,
            &mut last,
            at + LOCK_DIAGNOSTIC_INTERVAL
        ));
    }
}
