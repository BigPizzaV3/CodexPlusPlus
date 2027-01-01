use super::*;
use crate::backup::{preflight_retention_disk_space, rollout_file_identity, sync_directory};
use crate::provider_sync::{
    known_session_index_candidate, preflight_restore_session_index_entries,
    remove_backed_up_index_entries, remove_local_retention_sidebar, retention_sidebar_paths,
    snapshot_local_retention_sidebar, validate_thread_sidebar_snapshot,
};
use crate::retention_state::{
    MAX_RETENTION_RECORDS, RetentionRecord, RetentionRecordStatus, RetentionState,
    RetentionStateStore, SweepStatus, SweepSummary, UndoInspection, UndoPartInspection, UndoStatus,
    checked_entry, metadata_is_link, now_ms, valid_normalized_id,
};
use anyhow::{Context, ensure};
use codex_plus_core::codex_sqlite::{checked_session_db_paths_from_home, retention_writable_db_paths};
use codex_plus_core::session_retention::{
    DEFAULT_RETENTION_QUIET_MS, DEFAULT_UNDO_PROTECTION_MS, SessionRetentionPolicy,
    session_source_rules_match_digest, validate_session_retention_policies,
};
use codex_plus_core::session_retention_guard::{
    NativeWriterLockProtocolStatus, acquire_retention_maintenance_lock, check_global_codex_idle,
    native_writer_lock_protocol_status,
};
use codex_plus_core::session_sources::{SessionSourceRule, resolve_session_source_group};
use codex_plus_core::settings::SettingsStore;
use rusqlite::{TransactionBehavior, params_from_iter};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::time::Duration;
use uuid::Uuid;

const DAY_MS: i64 = 86_400_000;
const MAX_LINE_BYTES: u64 = 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetentionSweepLimits {
    pub max_deletes: usize,
    pub max_backup_bytes: u64,
}

impl Default for RetentionSweepLimits {
    fn default() -> Self {
        Self {
            max_deletes: 5,
            max_backup_bytes: 256 * 1024 * 1024,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CopyRow {
    db: PathBuf,
    raw_id: String,
    source: Option<String>,
    originator: Option<String>,
    archived: Option<i64>,
    updated: Option<i64>,
    rollout: Option<String>,
    visible: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Candidate {
    id: String,
    group: String,
    updated: i64,
    copies: Vec<CopyRow>,
}

#[derive(Debug, Default)]
struct Plan {
    scanned: u64,
    candidates: Vec<Candidate>,
    skipped: BTreeMap<String, u64>,
}

fn skip(skips: &mut BTreeMap<String, u64>, reason: &str) {
    *skips.entry(reason.into()).or_default() += 1;
}

fn open_read(path: &Path) -> anyhow::Result<Connection> {
    let db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    db.busy_timeout(Duration::ZERO)?;
    Ok(db)
}

fn plan(
    home: &Path,
    paths: &[PathBuf],
    policies: &[SessionRetentionPolicy],
    rules: &[SessionSourceRule],
    now: i64,
) -> anyhow::Result<Plan> {
    let writable = retention_writable_db_paths(home)?;
    let mut by_id = BTreeMap::<String, Vec<CopyRow>>::new();
    let mut unknown_schema = false;
    for path in paths {
        let native = writable.contains(&fs::canonicalize(path)?);
        let db = open_read(path)?;
        if !has_table(&db, "threads")? {
            continue;
        }
        let columns = table_columns(&db, "threads")?;
        let has = |name: &str| columns.iter().any(|column| column == name);
        let updated = if has("updated_at_ms") {
            "updated_at_ms"
        } else if has("updated_at") {
            "CASE WHEN typeof(updated_at) = 'integer' THEN updated_at * 1000 END"
        } else {
            "NULL"
        };
        let complete = ["id", "source", "originator", "archived", "rollout_path"]
            .into_iter()
            .all(has)
            && updated != "NULL";
        unknown_schema |= !complete;
        ensure!(has("id"), "unverified threads schema without an ID column");
        let field = |name: &'static str| if has(name) { name } else { "NULL" };
        let filter = codex_thread_filter(&db)?;
        let visible = filter.strip_prefix("WHERE ").unwrap_or("1");
        let mut stmt = db.prepare(&format!(
            "SELECT id, {}, {}, {}, {updated}, {}, ({visible}) FROM threads",
            field("source"),
            field("originator"),
            field("archived"),
            field("rollout_path"),
        ))?;
        let mut query = stmt.query([])?;
        while let Some(row) = query.next()? {
            let raw_id: String = row.get(0).context("unverified thread ID in dataset")?;
            let id = normalize_codex_thread_id(&raw_id);
            let source = row.get::<_, Option<String>>(1);
            let originator = row.get::<_, Option<String>>(2);
            let archived = row.get::<_, Option<i64>>(3);
            let verified = complete
                && source.is_ok()
                && originator.is_ok()
                && archived.is_ok()
                && valid_normalized_id(&id);
            unknown_schema |= !verified;
            by_id.entry(id).or_default().push(CopyRow {
                db: path.clone(),
                raw_id,
                source: source.unwrap_or_default(),
                originator: originator.unwrap_or_default(),
                archived: archived.unwrap_or_default(),
                updated: row.get(4).unwrap_or_default(),
                rollout: row.get(5).unwrap_or_default(),
                visible: native && verified && row.get::<_, bool>(6)?,
            });
        }
    }
    let mut result = Plan::default();
    let mut groups = BTreeMap::<String, Vec<Candidate>>::new();
    let mut uncertain = BTreeSet::new();
    for (id, copies) in by_id {
        if copies.iter().all(|copy| !copy.visible) {
            // If schema/fields are missing, all count-based groups remain uncertain.
            continue;
        }
        result.scanned += 1;
        let first = &copies[0];
        let membership = |copy: &CopyRow| {
            resolve_session_source_group(copy.source.as_deref(), copy.originator.as_deref(), rules)
                .key
        };
        let group = membership(first);
        if copies.iter().any(|copy| {
            !copy.visible
                || copy.raw_id != id
                || copy.source != first.source
                || copy.originator != first.originator
                || copy.archived != first.archived
        }) || copies
            .iter()
            .map(|copy| &copy.db)
            .collect::<BTreeSet<_>>()
            .len()
            != copies.len()
        {
            uncertain.extend(copies.iter().map(membership));
            skip(&mut result.skipped, "ambiguous_copies");
            continue;
        }
        let Some(policy) = policies
            .iter()
            .find(|policy| policy.enabled && policy.group_key == group)
        else {
            continue;
        };
        match first.archived {
            Some(1) if !policy.include_archived => continue,
            Some(0 | 1) => {}
            _ => {
                uncertain.insert(group);
                skip(&mut result.skipped, "archive_status_unverified");
                continue;
            }
        }
        if copies
            .iter()
            .any(|copy| copy.updated.is_none_or(|at| at <= 0 || at > now))
        {
            uncertain.insert(group);
            skip(&mut result.skipped, "timestamp_unverified");
            continue;
        }
        let updated = copies
            .iter()
            .filter_map(|copy| copy.updated)
            .max()
            .context("missing verified thread timestamp")?;
        groups.entry(group.clone()).or_default().push(Candidate {
            id,
            group,
            updated,
            copies,
        });
    }
    for (group, mut rows) in groups {
        let policy = policies
            .iter()
            .find(|policy| policy.enabled && policy.group_key == group)
            .context("missing enabled retention policy for group")?;
        if policy.keep_latest_count.is_some() && (unknown_schema || uncertain.contains(&group)) {
            *result
                .skipped
                .entry("ranking_unverified".into())
                .or_default() += rows.len() as u64;
            continue;
        }
        rows.sort_unstable_by(|a, b| b.updated.cmp(&a.updated).then_with(|| b.id.cmp(&a.id)));
        for (index, item) in rows.into_iter().enumerate() {
            if (policy.older_than_days.is_some() || policy.keep_latest_count.is_some())
                && policy
                    .older_than_days
                    .is_none_or(|days| item.updated < now.saturating_sub(i64::from(days) * DAY_MS))
                && policy
                    .keep_latest_count
                    .is_none_or(|n| index + 1 > n as usize)
            {
                result.candidates.push(item);
            }
        }
    }
    result
        .candidates
        .sort_unstable_by(|a, b| a.updated.cmp(&b.updated).then_with(|| a.id.cmp(&b.id)));
    Ok(result)
}

/// The caller supplies a fresh probe for in-process collaboration tasks. Unknown activity defers.
pub fn run_retention_sweep(
    codex_home: &Path,
    settings: &SettingsStore,
    state_store: &RetentionStateStore,
    limits: RetentionSweepLimits,
    in_process_tasks_active: impl Fn() -> anyhow::Result<bool>,
) -> anyhow::Result<SweepSummary> {
    let codex_home = fs::canonicalize(codex_home)?;
    run_sweep(
        &codex_home,
        settings,
        state_store,
        limits,
        || {
            check_global_codex_idle(&codex_home, &in_process_tasks_active)
                .map_err(anyhow::Error::from)
        },
        || Ok(()),
    )
}

fn run_sweep(
    home: &Path,
    settings: &SettingsStore,
    store: &RetentionStateStore,
    limits: RetentionSweepLimits,
    idle: impl Fn() -> anyhow::Result<()>,
    after_cleanup: impl Fn() -> anyhow::Result<()>,
) -> anyhow::Result<SweepSummary> {
    store.check_home(home)?;
    store.load()?;
    let start = now_ms();
    let (revision, rules, policies) = settings.with_revision_lock(|revision, settings| {
        Ok((
            revision.to_owned(),
            settings.session_source_rules.clone(),
            settings.session_retention_policies.clone(),
        ))
    })?;
    let mut summary = SweepSummary {
        started_at_ms: start,
        finished_at_ms: start,
        status: SweepStatus::Disabled,
        deferred_reason: None,
        scanned: 0,
        eligible: 0,
        deleted: 0,
        skipped: BTreeMap::new(),
        failed: 0,
        backup_bytes: 0,
        operation_ids: Vec::new(),
    };
    if !policies.iter().any(|policy| policy.enabled) {
        return Ok(summary);
    }
    validate_session_retention_policies(&policies, &rules)?;
    if !matches!(
        native_writer_lock_protocol_status(home),
        NativeWriterLockProtocolStatus::Verified
    ) {
        defer(&mut summary, "native_writer_protocol_unverified");
        return save_summary(store, summary);
    }
    let _lifecycle = match retention_lifecycle(home) {
        Ok(guard) => guard,
        Err(_) => {
            defer(&mut summary, "session_mutation_busy");
            return Ok(summary);
        }
    };
    if crate::provider_sync::ensure_no_pending_recovery(home).is_err() {
        defer(&mut summary, "provider_sync_recovery_pending");
        return save_summary(store, summary);
    }
    if idle().is_err() {
        defer(&mut summary, "codex_not_idle");
        return save_summary(store, summary);
    }
    let databases = checked_session_db_paths_from_home(home)?;
    let sidebar_paths = retention_sidebar_paths(home)?;
    let backups = BackupStore::new(store.backup_root());
    let backup_lock = backups.lock_writes()?;
    let mut state = store.load()?;
    if state
        .records
        .iter()
        .any(|record| record.status == RetentionRecordStatus::Pending)
    {
        let old_partial = state
            .records
            .iter()
            .filter(|r| r.status == RetentionRecordStatus::Partial)
            .count();
        reconcile_locked(home, store, &backups, &databases, &sidebar_paths)?;
        state = store.load()?;
        if state
            .records
            .iter()
            .filter(|r| r.status == RetentionRecordStatus::Partial)
            .count()
            > old_partial
        {
            fail(&mut summary, "retention_recovery_partial");
            summary.status = SweepStatus::Partial;
            return save_summary(store, summary);
        }
    }
    // Running GC before capacity checks permits settled, expired recoveries to age out,
    // even if no new backup can be written while the state is at capacity.
    backups.prune_retained_backups(None)?;
    let mut initial = plan(home, &databases, &policies, &rules, start)?;
    summary.status = SweepStatus::Completed;
    summary.scanned = initial.scanned;
    summary.eligible = initial.candidates.len() as u64;
    summary.skipped = std::mem::take(&mut initial.skipped);
    let digest = session_source_rules_match_digest(&rules);
    for candidate in initial.candidates {
        if summary.deleted as usize >= limits.max_deletes {
            defer(&mut summary, "retention_batch_limit");
            break;
        }
        if let Some(reason) = safety_veto(&state, &candidate, start) {
            skip(&mut summary.skipped, reason);
            continue;
        }
        if state.records.len() >= MAX_RETENTION_RECORDS {
            state = store.update(|persisted| {
                evict_settled(persisted, &backups, &databases);
                Ok(persisted.clone())
            })?;
            if state.records.len() >= MAX_RETENTION_RECORDS {
                defer(&mut summary, "retention_record_capacity_full");
                break;
            }
        }
        if idle().is_err() {
            defer(&mut summary, "codex_not_idle");
            break;
        }
        let Ok(_native) = acquire_retention_maintenance_lock(home, &candidate.id) else {
            skip(&mut summary.skipped, "native_writer_lock_unavailable");
            continue;
        };
        let remaining = limits.max_backup_bytes.saturating_sub(summary.backup_bytes);
        let prepared = match prepare(
            home,
            &databases,
            &sidebar_paths,
            &candidate,
            start,
            limits.max_backup_bytes,
        ) {
            Ok(prepared) => prepared,
            Err(error) => {
                if let Some(reason) = error.downcast_ref::<SkipCandidate>() {
                    skip(&mut summary.skipped, reason.as_str());
                } else {
                    skip(&mut summary.skipped, "candidate_unverified");
                }
                continue;
            }
        };
        let needed = match preflight_retention_disk_space(
            store.backup_root(),
            &prepared.parts,
            &prepared.catalog_dbs,
        ) {
            Ok(bytes) => bytes,
            Err(_) => {
                fail(&mut summary, "retention_disk_space_unverified");
                break;
            }
        };
        if needed > limits.max_backup_bytes {
            skip(&mut summary.skipped, SkipCandidate::Budget.as_str());
            continue;
        }
        if needed > remaining {
            defer(&mut summary, "retention_backup_byte_limit");
            break;
        }
        let tokens = prepared
            .parts
            .iter()
            .map(|_| backups.reserve_token())
            .collect::<Vec<_>>();
        let snapshot = (|| -> anyhow::Result<(Vec<Value>, u64)> {
            let mut manifests = Vec::new();
            let mut published_bytes = 0_u64;
            for ((db, tables, files), token) in prepared.parts.iter().zip(&tokens) {
                backups
                    .clone()
                    .with_file_byte_limit(needed.saturating_sub(published_bytes))
                    .publish_reserved(
                        &backup_lock,
                        token,
                        &candidate.id,
                        db,
                        tables.clone(),
                        files,
                    )?;
                let (inspection, manifest) = backups.inspect_manifest(token, &databases);
                let manifest = manifest.with_context(|| inspection.reason.unwrap_or_default())?;
                published_bytes = published_bytes
                    .checked_add(fs::metadata(backups.path_for(token))?.len())
                    .context("manifest size overflow")?;
                for file in manifest["tables"]["__files"]
                    .as_array()
                    .into_iter()
                    .flatten()
                {
                    published_bytes = published_bytes
                        .checked_add(file["size_bytes"].as_u64().context("missing blob size")?)
                        .context("backup size overflow")?;
                }
                ensure!(
                    published_bytes <= needed,
                    "retention backup exceeded preflight size"
                );
                manifests.push(manifest);
            }
            Ok((manifests, published_bytes))
        })();
        let (manifests, published_bytes) = match snapshot {
            Ok(snapshot) => snapshot,
            Err(_) => {
                fail(&mut summary, "retention_backup_failed");
                break;
            }
        };
        summary.backup_bytes = summary
            .backup_bytes
            .checked_add(published_bytes)
            .context("sweep backup budget overflow")?;
        let record = RetentionRecord {
            operation_id: Uuid::new_v4().to_string(),
            thread_id: candidate.id.clone(),
            group_key: candidate.group.clone(),
            created_at_ms: now_ms(),
            tokens,
            status: RetentionRecordStatus::Pending,
        };
        store.update(|state| {
            ensure!(
                state.records.len() < MAX_RETENTION_RECORDS,
                "retention_record_capacity_full"
            );
            state.records.push(record.clone());
            Ok(())
        })?;
        let mut may_have_committed = false;
        let result = settings.with_revision_lock(|live_revision, live| {
            if live_revision != revision
                || session_source_rules_match_digest(&live.session_source_rules) != digest
                || !live.session_retention_policies.iter().any(|policy| {
                    policy.enabled
                        && policy.group_key == candidate.group
                        && policy.approved_rules_digest.as_deref() == Some(digest.as_str())
                })
            {
                return Err(SkipCandidate::SettingsChanged.into());
            }
            idle().map_err(|_| SkipCandidate::Busy)?;
            let live_paths = checked_session_db_paths_from_home(home)?;
            let live_sidebar = retention_sidebar_paths(home)?;
            if live_paths != databases || live_sidebar != sidebar_paths {
                return Err(SkipCandidate::Changed.into());
            }
            let current_state = store.load()?;
            if is_protected(&current_state, &candidate.id, now_ms()) {
                return Err(SkipCandidate::Protected.into());
            }
            let current_plan = plan(
                home,
                &live_paths,
                &live.session_retention_policies,
                &live.session_source_rules,
                start,
            )?;
            if !current_plan.candidates.contains(&candidate) {
                if !candidate_rows_still_exist(&candidate)? {
                    return Err(SkipCandidate::Vanished.into());
                }
                return Err(SkipCandidate::Changed.into());
            }
            let current = prepare(
                home,
                &databases,
                &sidebar_paths,
                &candidate,
                start,
                remaining,
            )?;
            if current != prepared {
                return Err(SkipCandidate::Changed.into());
            }
            commit_delete(
                home,
                &databases,
                &sidebar_paths,
                &record,
                &backups,
                &manifests,
                &mut may_have_committed,
            )
        });
        if may_have_committed {
            // A failure (including a crash) before the next state write leaves Pending durable.
            after_cleanup()?;
        }
        match result {
            Ok(()) => {
                update_record(
                    store,
                    &record.operation_id,
                    Some(RetentionRecordStatus::Deleted),
                )?;
                summary.deleted += 1;
                summary.operation_ids.push(record.operation_id);
            }
            Err(error) if !may_have_committed => {
                update_record(store, &record.operation_id, None)?;
                if let Some(reason) = error.downcast_ref::<SkipCandidate>() {
                    skip(&mut summary.skipped, reason.as_str());
                    if matches!(reason, SkipCandidate::SettingsChanged | SkipCandidate::Busy) {
                        defer(&mut summary, reason.as_str());
                        break;
                    }
                } else {
                    fail(&mut summary, "retention_final_recheck_failed");
                    break;
                }
            }
            Err(_) => {
                update_record(
                    store,
                    &record.operation_id,
                    Some(RetentionRecordStatus::Partial),
                )?;
                summary.operation_ids.push(record.operation_id);
                summary.status = SweepStatus::Partial;
                summary.deferred_reason = Some("retention_delete_partial".into());
                summary.failed += 1;
                break;
            }
        }
        state = store.load()?;
    }
    save_summary(store, summary)
}

fn defer(summary: &mut SweepSummary, reason: &str) {
    summary.status = SweepStatus::Deferred;
    summary.finished_at_ms = now_ms();
    summary.deferred_reason = Some(reason.into());
}

fn retention_lifecycle(home: &Path) -> anyhow::Result<crate::ProviderSyncLifecycleGuard> {
    let home = fs::canonicalize(home)?;
    let dir = home.join("tmp");
    checked_entry(&dir, true)?;
    checked_entry(&dir.join("provider-sync.lifecycle.lock"), false)?;
    let legacy = dir.join("provider-sync.lock");
    checked_entry(&legacy, true)?;
    checked_entry(&legacy.join("owner.json"), false)?;
    session_mutation_guard(&home)
}

fn fail(summary: &mut SweepSummary, reason: &str) {
    summary.status = if summary.deleted == 0 {
        SweepStatus::Failed
    } else {
        SweepStatus::Partial
    };
    summary.deferred_reason = Some(reason.into());
    summary.failed += 1;
}

fn save_summary(
    store: &RetentionStateStore,
    mut summary: SweepSummary,
) -> anyhow::Result<SweepSummary> {
    summary.finished_at_ms = now_ms();
    store.update(|state| {
        state.last_sweep = Some(summary.clone());
        Ok(())
    })?;
    Ok(summary)
}

fn is_protected(state: &RetentionState, id: &str, now: i64) -> bool {
    state.pending_restore_ids.contains(id)
        || state
            .protected_until_ms
            .get(id)
            .is_some_and(|until| *until > now)
}

fn safety_veto(state: &RetentionState, candidate: &Candidate, now: i64) -> Option<&'static str> {
    if is_protected(state, &candidate.id, now) {
        Some("undo_protected")
    } else if state.records.iter().any(|record| {
        record.thread_id == candidate.id
            && matches!(
                record.status,
                RetentionRecordStatus::Pending | RetentionRecordStatus::Partial
            )
    }) {
        Some("unsettled_operation")
    } else if candidate.updated >= now.saturating_sub(DEFAULT_RETENTION_QUIET_MS) {
        Some("quiet_buffer")
    } else {
        None
    }
}

fn evict_settled(state: &mut RetentionState, backups: &BackupStore, databases: &[PathBuf]) {
    state.records.retain(|record| {
        state.pending_restore_ids.contains(&record.thread_id)
            || match record.status {
                RetentionRecordStatus::Restored => false,
                RetentionRecordStatus::Deleted => !record.tokens.iter().all(|token| {
                    backups.inspect_backup_token(token, databases).status == UndoStatus::Missing
                }),
                RetentionRecordStatus::Pending | RetentionRecordStatus::Partial => true,
            }
    });
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
enum SkipCandidate {
    #[error("the thread row vanished")]
    Vanished,
    #[error("the candidate changed")]
    Changed,
    #[error("settings revision changed")]
    SettingsChanged,
    #[error("Codex is active")]
    Busy,
    #[error("undo protection is active")]
    Protected,
    #[error("rollout or manifest exceeds the batch byte budget")]
    Budget,
    #[error("sidebar host is remote or unverified")]
    SidebarHost,
}

impl SkipCandidate {
    fn as_str(self) -> &'static str {
        match self {
            Self::Vanished => "vanished",
            Self::Changed => "candidate_changed",
            Self::SettingsChanged => "settings_revision_changed",
            Self::Busy => "codex_not_idle",
            Self::Protected => "undo_protected",
            Self::Budget => "retention_backup_byte_limit",
            Self::SidebarHost => "sidebar_host_unverified",
        }
    }
}

#[derive(PartialEq, Eq)]
struct Prepared {
    parts: Vec<(PathBuf, Value, Vec<BackupFileSource>)>,
    catalog_dbs: Vec<PathBuf>,
}

fn prepare(
    home: &Path,
    databases: &[PathBuf],
    sidebar_paths: &[PathBuf],
    candidate: &Candidate,
    now: i64,
    remaining: u64,
) -> anyhow::Result<Prepared> {
    let mut parts = Vec::new();
    let mut seen = HashSet::new();
    let mut rollouts = Vec::new();
    let mut bytes = 0_u64;
    for copy in &candidate.copies {
        let db = open_read(&copy.db)?;
        let tables = codex_thread_backup_rows(&db, &candidate.id, DeleteIntent::Retention)?;
        let rows = tables["threads"]
            .as_array()
            .context("missing backed-up threads array")?;
        if rows.is_empty() {
            return Err(SkipCandidate::Vanished.into());
        }
        ensure!(rows.len() == 1, "ambiguous local thread");
        let path = rows[0]["rollout_path"]
            .as_str()
            .context("missing rollout path")?;
        if Some(path) != copy.rollout.as_deref() {
            return Err(SkipCandidate::Changed.into());
        }
        let mut owned = Vec::new();
        let path = checked_rollout_path(home, path)?;
        let metadata = checked_entry(&path, false)?.context("retention rollout missing")?;
        if seen.insert(fs::canonicalize(&path)?) {
            ensure!(
                rollout_file_identity(&path)?.links == 1,
                "aliased rollout file"
            );
            bytes = bytes
                .checked_add(metadata.len())
                .context("rollout byte count overflow")?;
            if bytes > remaining {
                return Err(SkipCandidate::Budget.into());
            }
            let modified = i64::try_from(
                metadata
                    .modified()?
                    .duration_since(std::time::UNIX_EPOCH)?
                    .as_millis(),
            )?;
            ensure!(
                modified < now.saturating_sub(DEFAULT_RETENTION_QUIET_MS),
                "rollout modified within quiet buffer"
            );
            ensure!(
                Uuid::parse_str(&candidate.id)? == strict_rollout_meta(&path)?.0,
                "rollout ID mismatch"
            );
            verify_turn_ended(&path)?;
            let file = BackupFileSource {
                original_path: path.to_str().context("non-UTF-8 rollout path")?.into(),
                path,
            };
            rollouts.push(file.clone());
            owned.push(file);
        }
        parts.push((copy.db.clone(), Value::Object(tables), owned));
    }
    // 原生分页库和独立的派生关系库也参与复核。分页正文不在自动清理可备份、
    // 可写入的范围内，即使最后一轮已完成，也不能只删除主表和 rollout。
    let local_id = format!("local:{}", candidate.id);
    for path in databases {
        let db = open_read(path)?;
        for (table, column) in [
            ("thread_spawn_edges", "parent_thread_id"),
            ("thread_spawn_edges", "child_thread_id"),
            ("thread_turns", "thread_id"),
            ("thread_items", "thread_id"),
            ("automation_runs", "thread_id"),
            ("inbox_items", "thread_id"),
        ] {
            // 主库自身的子边随会话一起备份、删除。独立关系库是只读的，不能留下孤边。
            if column == "child_thread_id" && candidate.copies.iter().any(|copy| copy.db == *path) {
                continue;
            }
            if has_table(&db, table)? {
                let associated: bool = db.query_row(
                    &format!("SELECT EXISTS(SELECT 1 FROM {table} WHERE {column} IN (?1, ?2))"),
                    [&candidate.id, &local_id],
                    |row| row.get(0),
                )?;
                ensure!(!associated, "thread is referenced by {table}");
            }
        }
        if has_table(&db, "threads")? {
            ensure!(
                find_history_base_dependent(
                    Some(&db),
                    Some(home),
                    &candidate.id,
                    &rollouts,
                    DeleteIntent::Retention,
                    Vec::new(),
                )?
                .is_none(),
                "another rollout depends on this thread"
            );
        }
    }
    let sidebar =
        snapshot_local_retention_sidebar(home, sidebar_paths, &candidate.id).map_err(|error| {
            if error.to_string() == "sidebar_host_unverified" {
                anyhow::Error::from(SkipCandidate::SidebarHost)
            } else {
                error
            }
        })?;
    let catalog_dbs: Vec<_> = sidebar["catalog"]
        .as_array()
        .context("missing sidebar catalog array")?
        .iter()
        .map(|entry| {
            entry["db_path"]
                .as_str()
                .context("missing sidebar catalog db_path")
                .map(PathBuf::from)
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    let writable = retention_writable_db_paths(home)?;
    ensure!(
        catalog_dbs.iter().all(|path| writable.contains(path)),
        "unverified sidebar database"
    );
    let index = strict_index_lines(home, &candidate.id)?;
    ensure!(
        index.len() <= 1,
        "duplicate index entries cannot be restored exactly"
    );
    parts[0].1["__session_index"] = json!(index);
    parts[0].1["__sidebar"] = sidebar;
    Ok(Prepared { parts, catalog_dbs })
}

fn checked_rollout_path(home: &Path, path: &str) -> anyhow::Result<PathBuf> {
    let path = PathBuf::from(path);
    ensure!(
        path.is_absolute()
            && !path
                .components()
                .any(|c| c == std::path::Component::ParentDir),
        "invalid native rollout path"
    );
    let home = fs::canonicalize(home)?;
    let target = if checked_entry(&path, false)?.is_some() {
        fs::canonicalize(&path)?
    } else {
        // The parent can still be resolved for a deleted file.
        fs::canonicalize(path.parent().context("rollout has no parent")?)?
            .join(path.file_name().context("rollout has no name")?)
    };
    ensure!(
        ["sessions", "archived_sessions"]
            .into_iter()
            .any(|name| target.starts_with(home.join(name))),
        "rollout is outside local session roots"
    );
    ensure!(
        rollout_uuid_from_path(&path).is_some(),
        "unverified rollout filename"
    );
    Ok(path)
}

fn rollout_reader(path: &Path) -> anyhow::Result<BufReader<Box<dyn Read>>> {
    let file = File::open(path)?;
    let reader: Box<dyn Read> = if path.extension().is_some_and(|ext| ext == "zst") {
        Box::new(zstd::stream::read::Decoder::new(file)?)
    } else {
        Box::new(file)
    };
    Ok(BufReader::new(reader))
}

fn strict_line(reader: &mut impl BufRead, line: &mut String) -> anyhow::Result<bool> {
    line.clear();
    let len = reader.take(MAX_LINE_BYTES).read_line(line)?;
    ensure!(
        len < MAX_LINE_BYTES as usize && (len == 0 || line.ends_with('\n')),
        "incomplete rollout line"
    );
    Ok(len != 0)
}

pub(super) fn strict_rollout_meta(path: &Path) -> anyhow::Result<(Uuid, Option<Uuid>)> {
    let mut reader = rollout_reader(path)?;
    let mut line = String::new();
    ensure!(
        strict_line(&mut reader, &mut line)?,
        "missing rollout header"
    );
    let value: Value = serde_json::from_str(&line)?;
    ensure!(value["type"] == "session_meta", "invalid rollout header");
    let id = Uuid::parse_str(
        value["payload"]["id"]
            .as_str()
            .context("missing rollout ID")?,
    )?;
    let base = &value["payload"]["history_base"];
    let base = if base.is_null() {
        None
    } else {
        Some(Uuid::parse_str(
            base["thread_id"]
                .as_str()
                .context("unverified history base")?,
        )?)
    };
    Ok((id, base))
}

fn verify_turn_ended(path: &Path) -> anyhow::Result<()> {
    let mut reader = rollout_reader(path)?;
    let mut line = String::new();
    let mut open = HashSet::new();
    let mut ended = false;
    let mut read = 0_u64;
    while strict_line(&mut reader, &mut line)? {
        read = read
            .checked_add(line.len() as u64)
            .context("rollout scan size overflow")?;
        ensure!(
            read <= RetentionSweepLimits::default().max_backup_bytes,
            "rollout scan size limit"
        );
        let value: Value = serde_json::from_str(&line)?;
        if value["type"] != "event_msg" {
            continue;
        }
        let payload = &value["payload"];
        match payload["type"].as_str() {
            Some("task_started" | "turn_started") => {
                open.insert(
                    payload["turn_id"]
                        .as_str()
                        .context("unknown active turn ID")?
                        .to_owned(),
                );
                ended = false;
            }
            Some(
                "task_complete" | "turn_complete" | "turn_completed" | "turn_aborted"
                | "task_failed",
            ) => {
                if let Some(id) = payload["turn_id"].as_str() {
                    open.remove(id);
                    ended = true;
                }
            }
            _ => {}
        }
    }
    ensure!(
        ended && open.is_empty(),
        "rollout has no verified ended turn"
    );
    Ok(())
}

pub(super) fn collect_retention_rollouts(
    dir: &Path,
    seen: &mut HashSet<PathBuf>,
    out: &mut Vec<(Option<String>, PathBuf)>,
) -> anyhow::Result<()> {
    if checked_entry(dir, true)?.is_none() {
        return Ok(());
    }
    let mut pending = vec![dir.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(dir)? {
            let path = entry?.path();
            let meta = fs::symlink_metadata(&path)?;
            ensure!(!metadata_is_link(&meta), "linked entry in rollout tree");
            if meta.is_dir() {
                pending.push(path);
            } else if path.extension().is_some_and(|ext| ext == "jsonl")
                || path.extension().is_some_and(|ext| ext == "zst")
                    && path
                        .file_stem()
                        .and_then(|stem| Path::new(stem).extension())
                        .is_some_and(|ext| ext == "jsonl")
            {
                ensure!(meta.is_file(), "non-regular rollout file");
                if seen.insert(fs::canonicalize(&path)?) {
                    out.push((None, path));
                }
            }
        }
    }
    Ok(())
}

fn strict_index_lines(home: &Path, id: &str) -> anyhow::Result<Vec<String>> {
    let path = home.join("session_index.jsonl");
    if checked_entry(&path, false)?.is_none() {
        return Ok(Vec::new());
    }
    let mut lines = Vec::new();
    for line in BufReader::new(File::open(path)?).lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let value: Value = serde_json::from_str(&line)?;
        let entry = value["id"]
            .as_str()
            .context("session index entry has no ID")?;
        if entry.trim() == id {
            ensure!(
                known_session_index_candidate(&line).is_some(),
                "unverified session index entry shape"
            );
            lines.push(line);
        } else {
            ensure!(
                !entry.trim()
                    .strip_suffix(id)
                    .is_some_and(|prefix| prefix.ends_with(':')),
                "unverified session index host"
            );
        }
    }
    Ok(lines)
}

fn candidate_rows_still_exist(candidate: &Candidate) -> anyhow::Result<bool> {
    for copy in &candidate.copies {
        let db = open_read(&copy.db)?;
        if !db
            .query_row(
                "SELECT 1 FROM threads WHERE id = ?1",
                [&candidate.id],
                |_| Ok(()),
            )
            .optional()?
            .is_some()
        {
            return Ok(false);
        }
    }
    Ok(true)
}

fn commit_delete(
    home: &Path,
    databases: &[PathBuf],
    sidebar_paths: &[PathBuf],
    record: &RetentionRecord,
    backups: &BackupStore,
    manifests: &[Value],
    may_have_committed: &mut bool,
) -> anyhow::Result<()> {
    let id = &record.thread_id;
    let targets = validate_record_manifests(home, record, manifests)?;
    for file in &targets.files {
        backups.source_file_unchanged(file)?;
    }
    let mut dbs = Vec::new();
    for manifest in manifests {
        let path = manifest["source_db"]
            .as_str()
            .context("missing manifest source_db")?;
        let db = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        db.busy_timeout(Duration::ZERO)?;
        db.pragma_update(None, "foreign_keys", "ON")?;
        dbs.push(db);
    }
    // Stage all DB changes before committing any of them. A mismatch drops every transaction.
    let mut staged = Vec::new();
    for (db, manifest) in dbs.iter_mut().zip(manifests) {
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let actual = codex_thread_backup_rows(&tx, id, DeleteIntent::Retention)?;
        let expected = manifest["tables"]
            .as_object()
            .context("missing manifest tables object")?;
        if actual["threads"]
            .as_array()
            .context("missing actual threads array")?
            .is_empty()
        {
            return Err(SkipCandidate::Vanished.into());
        }
        if !actual.iter().eq(expected
            .iter()
            .filter(|(table, _)| !table.starts_with("__")))
        {
            return Err(SkipCandidate::Changed.into());
        }
        let row = expected["threads"]
            .as_array()
            .and_then(|rows| rows.first())
            .and_then(Value::as_object)
            .context("missing expected thread row")?;
        let conditions = row
            .keys()
            .map(|column| format!("\"{}\" COLLATE BINARY IS ?", column.replace('"', "\"\"")))
            .collect::<Vec<_>>()
            .join(" AND ");
        let values = row.values().map(json_to_sql_value);
        let old_changes: u64 = tx.query_row("SELECT total_changes()", [], |row| row.get(0))?;
        delete_codex_thread_related_rows(&tx, id, Some(expected))?;
        let changed = tx.execute(
            &format!("DELETE FROM threads WHERE {conditions}"),
            params_from_iter(values),
        )?;
        if changed != 1 {
            return Err(if changed == 0 {
                SkipCandidate::Vanished
            } else {
                SkipCandidate::Changed
            }
            .into());
        }
        let mut expected_changes = 0_u64;
        for rows in actual.values() {
            expected_changes += rows
                .as_array()
                .context("invalid actual backup rows")?
                .len() as u64;
        }
        let changes: u64 = tx.query_row("SELECT total_changes()", [], |row| row.get(0))?;
        ensure!(
            changes - old_changes == expected_changes,
            "unexpected SQLite retention side effects"
        );
        staged.push(tx);
    }
    for tx in staged {
        *may_have_committed = true;
        tx.commit()?;
    }
    ensure!(
        snapshot_local_retention_sidebar(home, sidebar_paths, id)? == *targets.sidebar,
        "sidebars changed after database commit"
    );
    for file in &targets.files {
        let path = checked_rollout_path(
            home,
            file["path"].as_str().context("missing backup file path")?,
        )?;
        backups.source_file_unchanged(file)?;
        fs::remove_file(&path)?;
        sync_directory(
            path.parent()
                .context("rollout path has no parent directory")?,
        )?;
    }
    remove_backed_up_index_entries(home, id, Some(&json!(targets.index)))?;
    remove_local_retention_sidebar(home, sidebar_paths, id, targets.sidebar)?;
    ensure!(
        record_presence(home, databases, sidebar_paths, record, backups, manifests)?
            == Presence::Removed,
        "retention deletion could not be verified"
    );
    Ok(())
}

fn update_record(
    store: &RetentionStateStore,
    operation: &str,
    status: Option<RetentionRecordStatus>,
) -> anyhow::Result<()> {
    store.update(|state| {
        let index = state
            .records
            .iter()
            .position(|record| record.operation_id == operation)
            .context("retention record disappeared")?;
        if let Some(status) = status {
            state.records[index].status = status;
        } else {
            state.records.remove(index);
        }
        Ok(())
    })
}

struct RecordTargets<'a> {
    files: Vec<&'a Value>,
    index: Vec<String>,
    sidebar: &'a Value,
}

fn validate_record_manifests<'a>(
    home: &Path,
    record: &RetentionRecord,
    manifests: &'a [Value],
) -> anyhow::Result<RecordTargets<'a>> {
    ensure!(
        manifests.len() == record.tokens.len(),
        "retention backup batch incomplete"
    );
    let mut databases = HashSet::new();
    let mut rollout_paths = HashSet::new();
    let mut owned = HashSet::new();
    let mut files = Vec::new();
    let mut sidebar = None;
    let mut index = Vec::new();
    for (token, manifest) in record.tokens.iter().zip(manifests) {
        ensure!(
            manifest["version"] == 2
                && manifest["token"].as_str() == Some(token)
                && manifest["session_id"].as_str() == Some(&record.thread_id)
                && databases.insert(
                    manifest["source_db"]
                        .as_str()
                        .context("missing source DB")?
                ),
            "manifest does not match the retention record"
        );
        let tables = manifest["tables"]
            .as_object()
            .context("invalid retention tables")?;
        let rows = tables
            .get("threads")
            .and_then(Value::as_array)
            .context("missing backed-up thread")?;
        ensure!(
            rows.len() == 1 && rows[0]["id"].as_str() == Some(&record.thread_id),
            "retention backup thread mismatch"
        );
        let rollout = rows[0]["rollout_path"]
            .as_str()
            .context("missing backed-up rollout")?;
        rollout_paths.insert(rollout_key(&checked_rollout_path(home, rollout)?)?);
        for (table, entries) in tables {
            match table.as_str() {
                "threads" => {}
                "__files" => {
                    for file in entries
                        .as_array()
                        .context("invalid rollout backup entries")?
                    {
                        ensure!(
                            file["path"].as_str() == Some(rollout),
                            "rollout is not owned by this DB part"
                        );
                        ensure!(
                            owned.insert(rollout_key(&checked_rollout_path(home, rollout)?)?),
                            "duplicate rollout ownership"
                        );
                        files.push(file);
                    }
                }
                "__sidebar" => {
                    ensure!(
                        sidebar.is_none()
                            && entries["local_only"] == true
                            && entries["thread_id"].as_str() == Some(&record.thread_id),
                        "invalid local sidebar snapshot"
                    );
                    sidebar = Some(entries);
                    index = tables
                        .get("__session_index")
                        .and_then(Value::as_array)
                        .context("missing retention index snapshot")?
                        .iter()
                        .map(|line| {
                            let line = line.as_str().context("invalid retention index line")?;
                            let value: Value = serde_json::from_str(line)?;
                            ensure!(
                                value["id"]
                                    .as_str()
                                    .is_some_and(|id| id.trim() == record.thread_id),
                                "index snapshot ID mismatch"
                            );
                            Ok(line.to_owned())
                        })
                        .collect::<anyhow::Result<Vec<_>>>()?;
                    ensure!(
                        index.len() <= 1,
                        "duplicate backed-up session index entries"
                    );
                }
                "__session_index" => ensure!(
                    tables.contains_key("__sidebar"),
                    "unexpected index snapshot owner"
                ),
                other => {
                    let expected = match other {
                        "thread_dynamic_tools" | "thread_goals" | "stage1_outputs" => "thread_id",
                        "thread_spawn_edges" => "child_thread_id",
                        "agent_job_items" => "assigned_thread_id",
                        _ => anyhow::bail!("unexpected retention backup table"),
                    };
                    for row in entries.as_array().context("invalid related backup rows")? {
                        ensure!(
                            row[expected].as_str() == Some(&record.thread_id),
                            "unrelated row in retention backup"
                        );
                    }
                }
            }
        }
    }
    ensure!(
        !owned.is_empty() && owned == rollout_paths,
        "missing rollout backup owner"
    );
    Ok(RecordTargets {
        files,
        index,
        sidebar: sidebar.context("missing retention sidebar snapshot")?,
    })
}

fn rollout_key(path: &Path) -> anyhow::Result<PathBuf> {
    if checked_entry(path, false)?.is_some() {
        Ok(fs::canonicalize(path)?)
    } else {
        Ok(
            fs::canonicalize(path.parent().context("rollout has no parent")?)?
                .join(path.file_name().context("rollout has no name")?),
        )
    }
}

#[derive(PartialEq, Eq)]
enum Presence {
    Original,
    Removed,
    Mixed,
}

// 清理可能停在任意一次提交之后。即使主行已删，也要读取关联表，包含备份时为空的表。
fn retention_db_rows(
    db: &Connection,
    id: &str,
    manifest: Option<&Value>,
) -> anyhow::Result<Map<String, Value>> {
    let mut tables = Map::new();
    if has_table(db, "threads")? {
        let rows = select_retention_dicts(
            db,
            "SELECT * FROM threads WHERE id IN (?1, ?2)",
            &[&id, &format!("local:{id}")],
        )?;
        tables.insert("threads".into(), Value::Array(rows));
    } else {
        ensure!(manifest.is_none(), "source threads table disappeared");
    }
    for (table, clause) in CODEX_THREAD_RELATED_ROWS {
        if has_table(db, table)? {
            let rows = select_retention_dicts(
                db,
                &format!("SELECT * FROM {table} WHERE {clause}"),
                &[&id],
            )?;
            tables.insert(table.into(), Value::Array(rows));
        } else {
            ensure!(
                manifest.is_none_or(|m| m["tables"].get(table).is_none()),
                "backed-up table disappeared"
            );
        }
    }
    Ok(tables)
}

// 逐条核对备份的全部字段和重复次数。迁移新增的列由 SQLite 在 INSERT 时补默认值，
// 重试及写后复核只投影到旧列，缺列、旧值变化或多出的行仍算冲突。
pub(crate) fn missing_rows(expected: &[Value], present: &[Value]) -> Option<Vec<Value>> {
    use std::borrow::Cow;

    let columns = expected.first().and_then(Value::as_object);
    let mut counts = std::collections::HashMap::new();
    for row in present {
        let row = match (columns, row.as_object()) {
            (Some(columns), Some(current)) if current.len() > columns.len() => {
                let mut projected = Map::new();
                for key in columns.keys() {
                    projected.insert(key.clone(), current.get(key)?.clone());
                }
                Cow::Owned(Value::Object(projected))
            }
            _ => Cow::Borrowed(row),
        };
        *counts.entry(row).or_insert(0usize) += 1;
    }
    let mut missing = Vec::new();
    for row in expected {
        match counts.get_mut(row) {
            Some(count) if *count > 0 => *count -= 1,
            _ => missing.push(row.clone()),
        }
    }
    counts.values().all(|count| *count == 0).then_some(missing)
}

// None 表示存在多余行或行内容已变。不要用通用撤销的近似键判断同一线程下的多条记录。
fn missing_db_rows(
    db: &Connection,
    manifest: &Value,
) -> anyhow::Result<Option<Map<String, Value>>> {
    let id = manifest["session_id"]
        .as_str()
        .context("missing session ID")?;
    let mut missing = Map::new();
    for (table, rows) in retention_db_rows(db, id, Some(manifest))? {
        let present = rows
            .as_array()
            .context("invalid present retention table rows")?;
        let expected = manifest["tables"][&table]
            .as_array()
            .map_or(&[][..], Vec::as_slice);
        let Some(remaining) = missing_rows(expected, present) else {
            return Ok(None);
        };
        if !remaining.is_empty() {
            missing.insert(table, Value::Array(remaining));
        }
    }
    Ok(Some(missing))
}

pub(super) fn verify_partial_restore_rows(
    db: &Connection,
    manifest: &Value,
    planned: &Map<String, Value>,
) -> anyhow::Result<()> {
    let missing = missing_db_rows(db, manifest)?.context("retention restore row conflict")?;
    ensure!(
        missing
            .iter()
            .eq(planned.iter().filter(|(table, _)| !table.starts_with("__"))),
        "retention restore rows changed after inspection"
    );
    Ok(())
}

fn original_rollout(backups: &BackupStore, path: &Path, file: &Value) -> anyhow::Result<bool> {
    let identity = rollout_file_identity(path)?;
    ensure!(identity.links == 1, "aliased rollout file");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(path)?.permissions().mode();
        if file["unix_mode"].as_u64() != Some(u64::from(mode)) {
            return Ok(false);
        }
    }
    Ok(file["size_bytes"].as_u64() == Some(identity.bytes)
        && backups.source_file_unchanged(file).is_ok())
}

fn record_presence(
    home: &Path,
    databases: &[PathBuf],
    sidebar_paths: &[PathBuf],
    record: &RetentionRecord,
    backups: &BackupStore,
    manifests: &[Value],
) -> anyhow::Result<Presence> {
    let targets = validate_record_manifests(home, record, manifests)?;
    let id = &record.thread_id;
    let mut original = true;
    let mut removed = true;
    for path in databases {
        let db = open_read(path)?;
        let path_str = path.to_str().context("non-UTF-8 database path")?;
        let manifest = manifests
            .iter()
            .find(|manifest| manifest["source_db"].as_str() == Some(path_str));
        for (table, rows) in retention_db_rows(&db, id, manifest)? {
            let rows = rows
                .as_array()
                .context("invalid database retention table rows")?;
            let expected = manifest.and_then(|m| m["tables"][&table].as_array());
            removed &= rows.is_empty();
            original &= expected.map_or(rows.is_empty(), |expected| {
                expected.len() == rows.len() && missing_rows(expected, rows).is_some()
            });
        }
    }
    for file in &targets.files {
        let path = Path::new(file["path"].as_str().context("missing backup file path")?);
        let present = checked_entry(path, false)?.is_some();
        removed &= !present;
        original &= present && original_rollout(backups, path, file)?;
    }
    let index = strict_index_lines(home, id)?;
    let sidebar = snapshot_local_retention_sidebar(home, sidebar_paths, id)?;
    let mut remaining = targets.sidebar.clone();
    original &= index == targets.index
        && subtract_sidebar(&mut remaining, &sidebar)
        && remaining["catalog"].as_array().is_some_and(Vec::is_empty)
        && remaining["global_state"].as_object().is_some_and(Map::is_empty);
    removed &= index.is_empty()
        && sidebar["catalog"]
            .as_array()
            .context("invalid sidebar catalog snapshot")?
            .is_empty()
        && sidebar["global_state"]
            .as_object()
            .context("invalid sidebar global_state snapshot")?
            .is_empty();
    Ok(match (original, removed) {
        (true, false) => Presence::Original,
        (false, true) => Presence::Removed,
        _ => Presence::Mixed,
    })
}

/// Resolve interrupted operations without replaying a delete or touching the backups.
pub fn reconcile_pending_retention_records(
    codex_home: &Path,
    store: &RetentionStateStore,
) -> anyhow::Result<RetentionState> {
    let codex_home = fs::canonicalize(codex_home)?;
    store.check_home(&codex_home)?;
    if !store
        .load()?
        .records
        .iter()
        .any(|record| record.status == RetentionRecordStatus::Pending)
    {
        return store.load();
    }
    let protocol = native_writer_lock_protocol_status(&codex_home);
    let _lifecycle = if protocol == NativeWriterLockProtocolStatus::Verified {
        Some(retention_lifecycle(&codex_home)?)
    } else {
        None
    };
    let backups = BackupStore::new(store.backup_root());
    let _backup_lock = backups.lock_writes()?;
    let discovery = (|| {
        ensure!(_lifecycle.is_some(), "native writer protocol unverified");
        Ok((
            checked_session_db_paths_from_home(&codex_home)?,
            retention_sidebar_paths(&codex_home)?,
        ))
    })();
    match discovery {
        Ok((databases, sidebar)) => {
            reconcile_locked(&codex_home, store, &backups, &databases, &sidebar)?
        }
        Err(_) => store.update(|state| {
            for record in &mut state.records {
                if record.status == RetentionRecordStatus::Pending {
                    record.status = RetentionRecordStatus::Partial;
                }
            }
            Ok(())
        })?,
    }
    store.load()
}

fn reconcile_locked(
    home: &Path,
    store: &RetentionStateStore,
    backups: &BackupStore,
    databases: &[PathBuf],
    sidebar: &[PathBuf],
) -> anyhow::Result<()> {
    for record in store
        .load()?
        .records
        .into_iter()
        .filter(|record| record.status == RetentionRecordStatus::Pending)
    {
        let presence = (|| -> anyhow::Result<Presence> {
            let _native = acquire_retention_maintenance_lock(home, &record.thread_id)?;
            let manifests = record
                .tokens
                .iter()
                .map(|token| {
                    let (part, manifest) = backups.inspect_manifest(token, databases);
                    manifest.with_context(|| part.reason.unwrap_or_default())
                })
                .collect::<anyhow::Result<Vec<_>>>()?;
            record_presence(home, databases, sidebar, &record, backups, &manifests)
        })();
        let status = match presence {
            Ok(Presence::Original) => None,
            Ok(Presence::Removed) => Some(RetentionRecordStatus::Deleted),
            Ok(Presence::Mixed) | Err(_) => Some(RetentionRecordStatus::Partial),
        };
        update_record(store, &record.operation_id, status)?;
    }
    Ok(())
}

fn find_record(store: &RetentionStateStore, id: &str) -> anyhow::Result<RetentionRecord> {
    store
        .load()?
        .records
        .into_iter()
        .find(|record| record.operation_id == id)
        .context("retention operation not found")
}

/// Read-only inspection. Opening a SQLite DB read-only does not run the restore SAVEPOINT.
pub fn inspect_retention_undo(
    codex_home: &Path,
    store: &RetentionStateStore,
    operation_id: &str,
) -> anyhow::Result<UndoInspection> {
    let codex_home = fs::canonicalize(codex_home)?;
    store.check_home(&codex_home)?;
    let record = find_record(store, operation_id)?;
    // A bad DB must not prevent displaying every token (including intact manifests).
    let discovery = checked_session_db_paths_from_home(&codex_home);
    Ok(inspect_record(&codex_home, store, &record, discovery.as_deref()).inspection)
}

struct InspectedRecord {
    inspection: UndoInspection,
    manifests: Vec<Value>,
    missing: Option<Vec<Map<String, Value>>>,
}

fn inspect_record(
    home: &Path,
    store: &RetentionStateStore,
    record: &RetentionRecord,
    discovery: Result<&[PathBuf], &anyhow::Error>,
) -> InspectedRecord {
    let mut manifests = Vec::new();
    let mut missing = (record.status == RetentionRecordStatus::Partial).then(Vec::new);
    let backups = BackupStore::new(store.backup_root());
    let mut parts = Vec::new();
    for token in &record.tokens {
        let (mut part, backup) = backups.inspect_manifest(token, discovery.unwrap_or(&[]));
        if let Some(backup) = backup {
            let delta = missing.as_mut().and_then(|plans| {
                plans.push(Map::new());
                plans.last_mut()
            });
            match inspect_manifest_conflicts(home, record, &backup, &backups, delta) {
                Ok(true) => {
                    part.status = UndoStatus::Conflict;
                    part.reason = Some("restore target already exists".into());
                }
                Ok(false) => {}
                Err(error) => {
                    part.status = UndoStatus::Unverified;
                    part.reason = Some(error.to_string());
                }
            }
            manifests.push(backup);
        } else if let Err(error) = discovery
            && part.status != UndoStatus::Missing
        {
            part.status = UndoStatus::Unverified;
            part.reason = Some(error.to_string());
        }
        parts.push(UndoPartInspection {
            token: part.token,
            db_path: part.db_path,
            status: part.status,
            reason: part.reason,
        });
    }
    if parts
        .iter()
        .all(|part| part.status == UndoStatus::Available)
    {
        let verification = (|| -> anyhow::Result<bool> {
            let targets = validate_record_manifests(home, record, &manifests)?;
            validate_thread_sidebar_snapshot(home, targets.sidebar)?;
            preflight_restore_session_index_entries(home, &targets.index)?;
            let sidebar = snapshot_local_retention_sidebar(
                home,
                &retention_sidebar_paths(home)?,
                &record.thread_id,
            )?;
            let index = strict_index_lines(home, &record.thread_id)?;
            if let Some(plans) = &mut missing {
                for path in discovery.map_err(|error| anyhow::anyhow!("{error}"))? {
                    if !manifests
                        .iter()
                        .any(|m| m["source_db"].as_str() == path.to_str())
                    {
                        for rows in retention_db_rows(&open_read(path)?, &record.thread_id, None)?
                            .values()
                        {
                            if !rows
                                .as_array()
                                .context("invalid retention db rows")?
                                .is_empty()
                            {
                                return Ok(true);
                            }
                        }
                    }
                }
                let owner = plans
                    .iter_mut()
                    .find(|p| p.contains_key("__sidebar"))
                    .context("missing sidebar plan owner")?;
                if !index.is_empty() {
                    if index != targets.index {
                        return Ok(true);
                    }
                    owner.remove("__session_index");
                }
                let owner_sidebar = owner
                    .get_mut("__sidebar")
                    .context("missing sidebar snapshot in plan")?;
                return Ok(!subtract_sidebar(owner_sidebar, &sidebar));
            }
            Ok(!index.is_empty()
                || !sidebar["catalog"]
                    .as_array()
                    .context("invalid sidebar catalog snapshot")?
                    .is_empty()
                || !sidebar["global_state"]
                    .as_object()
                    .context("invalid sidebar global_state snapshot")?
                    .is_empty())
        })();
        match verification {
            Ok(false) => {}
            Ok(true) => {
                parts[0].status = UndoStatus::Conflict;
                parts[0].reason = Some("conflicting session, index or sidebar references".into());
            }
            Err(error) => {
                parts[0].status = UndoStatus::Unverified;
                parts[0].reason = Some(error.to_string());
            }
        }
    }
    let can_undo = matches!(
        record.status,
        RetentionRecordStatus::Deleted | RetentionRecordStatus::Partial
    ) && parts
        .iter()
        .all(|part| part.status == UndoStatus::Available);
    let status = if record.status == RetentionRecordStatus::Restored {
        UndoStatus::AlreadyRestored
    } else if record.status == RetentionRecordStatus::Pending {
        UndoStatus::Unverified
    } else if parts.iter().all(|part| part.status == parts[0].status)
        && parts[0].status != UndoStatus::Available
    {
        parts[0].status.clone()
    } else if !can_undo || record.status == RetentionRecordStatus::Partial {
        UndoStatus::Partial
    } else {
        UndoStatus::Available
    };
    InspectedRecord {
        inspection: UndoInspection {
            operation_id: record.operation_id.clone(),
            thread_id: record.thread_id.clone(),
            status,
            parts,
            can_undo,
        },
        manifests,
        missing,
    }
}

// 全局状态按文件原子更新，侧栏数据库按库提交。保留快照外壳以便恢复后清除墓碑。
fn subtract_sidebar(expected: &mut Value, present: &Value) -> bool {
    let Some(present_global) = present["global_state"].as_object() else {
        return false;
    };
    if !present_global.is_empty() {
        if expected["global_state"] != present["global_state"] {
            return false;
        }
        expected["global_state"] = json!({});
    }
    let Some(entries) = expected["catalog"].as_array_mut() else {
        return false;
    };
    let Some(present_catalog) = present["catalog"].as_array() else {
        return false;
    };
    for current in present_catalog {
        let Some(entry) = entries.iter_mut().find(|entry| {
            entry["db_path"] == current["db_path"] && entry["table"] == current["table"]
        }) else {
            return false;
        };
        let (Some(expected_rows), Some(current_rows)) = (
            entry["rows"].as_array(),
            current["rows"].as_array(),
        ) else {
            return false;
        };
        let Some(rows) = missing_rows(expected_rows, current_rows) else {
            return false;
        };
        entry["rows"] = Value::Array(rows);
    }
    if entries.iter().any(|entry| entry["rows"].as_array().is_none()) {
        return false;
    }
    entries.retain(|entry| {
        entry["rows"]
            .as_array()
            .is_some_and(|rows| !rows.is_empty())
    });
    true
}

fn inspect_manifest_conflicts(
    home: &Path,
    record: &RetentionRecord,
    manifest: &Value,
    backups: &BackupStore,
    missing: Option<&mut Map<String, Value>>,
) -> anyhow::Result<bool> {
    ensure!(
        manifest["session_id"].as_str() == Some(&record.thread_id),
        "manifest session ID mismatch"
    );
    let db = open_read(Path::new(
        manifest["source_db"]
            .as_str()
            .context("source DB missing")?,
    ))?;
    for (table, rows) in manifest["tables"]
        .as_object()
        .context("missing manifest tables object")?
    {
        if table.starts_with("__") {
            continue;
        }
        let columns = table_columns(&db, table)?;
        ensure!(
            !columns.is_empty(),
            "restore table no longer exists: {table}"
        );
        for row in rows
            .as_array()
            .with_context(|| format!("invalid manifest rows for table {table}"))?
        {
            let row = row
                .as_object()
                .with_context(|| format!("invalid manifest row object for table {table}"))?;
            ensure!(
                row.keys().all(|key| columns.contains(key)),
                "restore columns changed: {table}"
            );
            ensure!(
                !restore_conflict_key_columns(table, row).is_empty(),
                "unverified restore key: {table}"
            );
            if missing.is_none() && restore_row_conflicts(&db, table, row)? {
                return Ok(true);
            }
        }
    }
    let mut files = Vec::new();
    for file in manifest["tables"]["__files"]
        .as_array()
        .into_iter()
        .flatten()
    {
        let path = checked_rollout_path(
            home,
            file["path"]
                .as_str()
                .context("missing manifest file path")?,
        )?;
        if checked_entry(&path, false)?.is_none() {
            files.push(file.clone());
        } else if missing.is_none() || !original_rollout(backups, &path, file)? {
            return Ok(true);
        }
    }
    if let Some(missing) = missing {
        let Some(rows) = missing_db_rows(&db, manifest)? else {
            return Ok(true);
        };
        *missing = rows;
        if !files.is_empty() {
            missing.insert("__files".into(), Value::Array(files));
        }
        for key in ["__session_index", "__sidebar"] {
            if let Some(value) = manifest["tables"].get(key) {
                missing.insert(key.into(), value.clone());
            }
        }
    }
    Ok(false)
}

/// Restore the operation as one logical batch, with protection persisted before SQLite preflight.
pub fn undo_retention_record(
    codex_home: &Path,
    store: &RetentionStateStore,
    operation_id: &str,
) -> anyhow::Result<UndoInspection> {
    let codex_home = fs::canonicalize(codex_home)?;
    store.check_home(&codex_home)?;
    ensure!(
        native_writer_lock_protocol_status(&codex_home) == NativeWriterLockProtocolStatus::Verified,
        "native writer protocol unverified"
    );
    let _lifecycle = retention_lifecycle(&codex_home)?;
    let record = find_record(store, operation_id)?;
    let _native = acquire_retention_maintenance_lock(&codex_home, &record.thread_id)?;
    let databases = checked_session_db_paths_from_home(&codex_home)?;
    let sidebar = retention_sidebar_paths(&codex_home)?;
    let backups = BackupStore::new(store.backup_root());
    let _backup_lock = backups.lock_writes()?;
    let InspectedRecord {
        inspection,
        manifests,
        missing,
    } = inspect_record(&codex_home, store, &record, Ok(&databases));
    if !inspection.can_undo {
        return Ok(inspection);
    }
    let ids = begin_undo_protection(store, &manifests)?;
    let restoration = (|| -> anyhow::Result<()> {
        restore_backups(
            &manifests,
            &databases[0],
            &databases,
            Some(&codex_home),
            &backups,
            missing.as_deref(),
        )?;
        ensure!(
            record_presence(
                &codex_home, &databases, &sidebar, &record, &backups, &manifests
            )? == Presence::Original,
            "retention undo postconditions could not be verified"
        );
        Ok(())
    })();
    if let Err(error) = restoration {
        // begin_undo_protection already persisted Partial and the indefinite protection.
        return Err(error.context("retention restore did not complete"));
    }
    finish_undo_protection(store, &manifests, &ids)?;
    inspect_retention_undo(&codex_home, store, operation_id)
}

pub(super) fn begin_undo_protection(
    store: &RetentionStateStore,
    backups: &[Value],
) -> anyhow::Result<BTreeSet<String>> {
    let ids = backups
        .iter()
        .map(|backup| {
            let id = normalize_codex_thread_id(
                backup["session_id"]
                    .as_str()
                    .context("missing backup session ID")?,
            );
            ensure!(valid_normalized_id(&id), "invalid backup session ID");
            Ok(id)
        })
        .collect::<anyhow::Result<BTreeSet<_>>>()?;
    store.update(|state| {
        state.pending_restore_ids.extend(ids.iter().cloned());
        for record in &mut state.records {
            if record.status != RetentionRecordStatus::Restored && matching_tokens(record, backups)
            {
                record.status = RetentionRecordStatus::Partial;
            }
        }
        Ok(())
    })?;
    Ok(ids)
}

pub(super) fn finish_undo_protection(
    store: &RetentionStateStore,
    backups: &[Value],
    ids: &BTreeSet<String>,
) -> anyhow::Result<()> {
    let now = now_ms();
    store.update(|state| {
        state.protected_until_ms.retain(|_, until| *until > now);
        for id in ids {
            state.pending_restore_ids.remove(id);
            state
                .protected_until_ms
                .insert(id.clone(), now.saturating_add(DEFAULT_UNDO_PROTECTION_MS));
        }
        for record in &mut state.records {
            if matching_tokens(record, backups) {
                record.status = RetentionRecordStatus::Restored;
            }
        }
        Ok(())
    })
}

fn matching_tokens(record: &RetentionRecord, backups: &[Value]) -> bool {
    record.tokens.iter().all(|token| {
        backups
            .iter()
            .any(|backup| backup["token"].as_str() == Some(token))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use codex_plus_core::session_sources::auto_group_key;
    use std::cell::Cell;
    use std::time::SystemTime;

    const ID: &str = "01924aa3-c9e8-7222-8333-0123456789ab";
    const SCHEMA: &str = "CREATE TABLE threads (
        id TEXT PRIMARY KEY, rollout_path TEXT, source TEXT, originator TEXT, archived INTEGER,
        updated_at_ms INTEGER, title TEXT)";

    fn policy(days: Option<u32>, count: Option<u32>, archived: bool) -> SessionRetentionPolicy {
        SessionRetentionPolicy {
            group_key: auto_group_key(Some("cli"), None),
            enabled: true,
            older_than_days: days,
            keep_latest_count: count,
            include_archived: archived,
            approved_rules_digest: Some(session_source_rules_match_digest(&[])),
        }
    }

    fn insert(
        db: &Connection,
        id: &str,
        source: &str,
        archived: i64,
        time: Option<i64>,
        path: &str,
    ) {
        db.execute(
            "INSERT INTO threads VALUES (?1,?2,?3,NULL,?4,?5,'title')",
            rusqlite::params![id, path, source, archived, time],
        )
        .unwrap();
    }

    struct Fixture {
        _temp: tempfile::TempDir,
        home: PathBuf,
        db: PathBuf,
        rollout: PathBuf,
        store: RetentionStateStore,
        settings: SettingsStore,
    }

    impl Fixture {
        fn new() -> Self {
            let temp = tempfile::tempdir().unwrap();
            let home = fs::canonicalize(temp.path()).unwrap().join("codex");
            fs::create_dir_all(home.join("sessions")).unwrap();
            fs::create_dir_all(home.join("thread-writer-locks")).unwrap();
            File::create(home.join("thread-writer-locks/.coordination.lock")).unwrap();
            let rollout = home.join(format!("sessions/rollout-{ID}.jsonl"));
            fs::write(
                &rollout,
                format!(
                    "{}\n{}\n{}\n",
                    json!({"type":"session_meta","payload":{"id":ID}}),
                    json!({"type":"event_msg","payload":{"type":"task_started","turn_id":"turn"}}),
                    json!({"type":"event_msg","payload":{"type":"task_complete","turn_id":"turn"}}),
                ),
            )
            .unwrap();
            File::options()
                .write(true)
                .open(&rollout)
                .unwrap()
                .set_modified(SystemTime::now() - Duration::from_secs(4 * 86_400))
                .unwrap();
            let db = home.join("state_5.sqlite");
            let connection = Connection::open(&db).unwrap();
            connection.execute_batch(SCHEMA).unwrap();
            insert(
                &connection,
                ID,
                "cli",
                0,
                Some(now_ms() - 4 * DAY_MS),
                rollout.to_str().unwrap(),
            );
            fs::write(
                home.join("session_index.jsonl"),
                format!(
                    "{}\n",
                    json!({"id":ID,"thread_name":"test","updated_at":"2020-01-01T00:00:00Z"})
                ),
            )
            .unwrap();
            fs::write(
                home.join(".codex-global-state.json"),
                json!({"projectless-thread-ids":[ID]}).to_string(),
            )
            .unwrap();
            let store =
                RetentionStateStore::new(home.join("backups/session-retention.json"), &home)
                    .unwrap();
            let settings = SettingsStore::new(home.join("app-settings.json"));
            settings
                .save_session_retention_policy(policy(Some(2), None, false), Some("missing"))
                .unwrap();
            Self {
                _temp: temp,
                home,
                db,
                rollout,
                store,
                settings,
            }
        }

        fn sweep(&self) -> SweepSummary {
            run_sweep(
                &self.home,
                &self.settings,
                &self.store,
                RetentionSweepLimits::default(),
                || Ok(()),
                || Ok(()),
            )
            .unwrap()
        }

        fn rows(&self) -> i64 {
            open_read(&self.db)
                .unwrap()
                .query_row("SELECT count(*) FROM threads", [], |row| row.get(0))
                .unwrap()
        }
    }

    #[test]
    fn ranking_freezes_ties_archive_scope_cutoff_and_and_conditions_before_vetoes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state_5.sqlite");
        let db = Connection::open(&path).unwrap();
        db.execute_batch(SCHEMA).unwrap();
        let now = 20 * DAY_MS;
        for (id, age, archive) in [("a", 4, 0), ("b", 4, 0), ("c", 2, 0), ("z", 1, 1)] {
            insert(&db, id, "cli", archive, Some(now - age * DAY_MS), "");
        }
        let select = |days, count, archive| {
            plan(
                dir.path(),
                std::slice::from_ref(&path),
                &[policy(days, count, archive)],
                &[],
                now,
            )
            .unwrap()
        };
        let ids = |plan: &Plan| {
            plan.candidates
                .iter()
                .map(|candidate| candidate.id.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(&select(Some(2), None, false)), ["a", "b"]); // exact cutoff excludes c
        assert_eq!(ids(&select(None, Some(1), false)), ["a", "b"]);
        assert_eq!(ids(&select(Some(2), Some(2), false)), ["a"]); // b wins ID tie
        assert_eq!(ids(&select(Some(2), Some(2), true)), ["a", "b"]); // z consumes a rank
        assert_eq!(ids(&select(Some(1), Some(2), false)), ["a"]);
        assert_eq!(ids(&select(Some(4), Some(1), false)), Vec::<String>::new());
        // c (inside recent N) is quiet; a (outside) has an indefinite undo veto.
        db.execute(
            "UPDATE threads SET updated_at_ms = ?1 WHERE id='c'",
            [now - 1],
        )
        .unwrap();
        let ranked = select(None, Some(2), false);
        let state = RetentionStateStore::new(dir.path().join("state.json"), dir.path()).unwrap();
        state
            .update(|state| {
                state
                    .pending_restore_ids
                    .extend(["c".to_owned(), "a".to_owned()]);
                Ok(())
            })
            .unwrap();
        assert_eq!(ids(&ranked), ["a"]);
        assert_eq!(
            safety_veto(&state.load().unwrap(), &ranked.candidates[0], now),
            Some("undo_protected")
        );
        db.execute("UPDATE threads SET updated_at_ms = NULL WHERE id='b'", [])
            .unwrap();
        assert!(select(None, Some(1), false).candidates.is_empty());
        db.execute(
            "UPDATE threads SET updated_at_ms = ?1 WHERE id='b'",
            [now + 1],
        )
        .unwrap();
        assert!(select(None, Some(1), false).candidates.is_empty());
        assert_eq!(ids(&select(Some(2), None, false)), ["a"]);
    }

    #[test]
    fn ambiguous_copy_defers_every_affected_count_group() {
        let fx = Fixture::new();
        fs::create_dir_all(fx.home.join("sqlite")).unwrap();
        let copy_path = fx.home.join("sqlite/state_5.sqlite");
        let copy = Connection::open(&copy_path).unwrap();
        copy.execute_batch(SCHEMA).unwrap();
        insert(
            &copy,
            ID,
            "exec",
            0,
            Some(now_ms() - 4 * DAY_MS),
            fx.rollout.to_str().unwrap(),
        );
        insert(&copy, "older", "cli", 0, Some(now_ms() - 5 * DAY_MS), "");
        insert(&copy, "old", "cli", 0, Some(now_ms() - 4 * DAY_MS), "");
        let policies = [policy(None, Some(1), false)];
        let ranked = plan(&fx.home, &[fx.db.clone(), copy_path], &policies, &[], now_ms()).unwrap();
        assert!(ranked.candidates.is_empty());
        assert_eq!(ranked.skipped["ambiguous_copies"], 1);
        assert_eq!(ranked.skipped["ranking_unverified"], 2);
    }

    #[test]
    fn retention_never_writes_user_copies_or_their_rollouts() {
        for location in ["state_backup.sqlite", "sqlite/archive.db"] {
            let fx = Fixture::new();
            let backup = fx.home.join(location);
            fs::create_dir_all(backup.parent().unwrap()).unwrap();
            fs::copy(&fx.db, &backup).unwrap();
            let before = fs::read(&backup).unwrap();
            assert_eq!(fx.sweep().deleted, 0);
            assert_eq!(fx.rows(), 1);
            Connection::open(&fx.db).unwrap().execute("DELETE FROM threads", []).unwrap();
            assert_eq!(fx.sweep().deleted, 0);
            assert_eq!(fs::read(&backup).unwrap(), before);
            assert!(fx.rollout.exists());
        }
    }

    #[test]
    fn oversized_rollout_or_manifest_does_not_block_smaller_sessions() {
        for large_manifest in [false, true] {
            let fx = Fixture::new();
            let older = "01924aa3-c9e8-7222-8333-0123456789ac";
            let path = fx.home.join(format!("sessions/rollout-{older}.jsonl"));
            let mut contents = fs::read_to_string(&fx.rollout).unwrap().replace(ID, older);
            if !large_manifest {
                contents.push_str(&" ".repeat(32_768));
            }
            fs::write(&path, contents).unwrap();
            File::options().write(true).open(&path).unwrap()
                .set_modified(SystemTime::now() - Duration::from_secs(5 * 86_400)).unwrap();
            let db = Connection::open(&fx.db).unwrap();
            insert(&db, older, "cli", 0, Some(now_ms() - 5 * DAY_MS), path.to_str().unwrap());
            if large_manifest {
                db.execute("UPDATE threads SET title=? WHERE id=?", ["x".repeat(32_768), older.into()]).unwrap();
            }
            let summary = run_sweep(
                &fx.home, &fx.settings, &fx.store,
                RetentionSweepLimits { max_backup_bytes: 16_384, ..Default::default() },
                || Ok(()), || Ok(()),
            ).unwrap();
            assert_eq!(summary.skipped.get("retention_backup_byte_limit"), Some(&1), "{summary:?}");
            assert_eq!(summary.deleted, 1, "{summary:?}");
            assert!(path.exists() && !fx.rollout.exists());
        }
    }

    #[test]
    fn standalone_history_and_spawn_references_veto_auto_delete() {
        for (table, column, value) in [
            ("thread_turns", "thread_id", "inProgress"),
            ("thread_turns", "thread_id", "completed"),
            ("thread_items", "thread_id", "follow-up"),
            ("thread_spawn_edges", "parent_thread_id", "child"),
            ("thread_spawn_edges", "child_thread_id", "parent"),
        ] {
            let fx = Fixture::new();
            let path = if table == "thread_spawn_edges" {
                fs::create_dir(fx.home.join("sqlite")).unwrap();
                fx.home.join("sqlite/extra.db")
            } else {
                fx.home.join("thread_history_1.sqlite")
            };
            let db = Connection::open(&path).unwrap();
            let other_column = match column {
                "parent_thread_id" => "child_thread_id",
                "child_thread_id" => "parent_thread_id",
                _ => "status",
            };
            db.execute_batch(&format!(
                "CREATE TABLE {table}({column} TEXT, {other_column} TEXT)"
            ))
            .unwrap();
            db.execute(&format!("INSERT INTO {table} VALUES (?1,?2)"), [ID, value])
                .unwrap();
            let original = fs::read(&path).unwrap();
            let sweep = fx.sweep();
            assert_eq!(sweep.skipped["candidate_unverified"], 1, "{table} {value}");
            assert_eq!(sweep.deleted, 0);
            assert_eq!(fx.rows(), 1);
            assert!(fx.rollout.is_file());
            assert!(fx.store.load().unwrap().records.is_empty());
            assert_eq!(fs::read(&path).unwrap(), original);

            db.execute(&format!("UPDATE {table} SET {column} = 'other'"), []).unwrap();
            assert_eq!(fx.sweep().deleted, 1, "{table} {value}");
        }
    }

    #[test]
    fn interrupted_sync_protects_rollouts_from_sweep_delete_and_relocation() {
        let fx = Fixture::new();
        let original = fs::read(&fx.rollout).unwrap();
        fs::write(fx.home.join("config.toml"), "model_provider = \"openai\"\n").unwrap();
        let interrupted = std::panic::catch_unwind(|| {
            crate::run_provider_sync_with_target_and_progress(Some(&fx.home), None, |progress| {
                if progress.phase == crate::ProviderSyncProgressPhase::UpdatingIndexes
                    && progress.applied_rewrite_files == 1
                {
                    panic!("simulated interruption");
                }
            })
        });
        assert!(interrupted.is_err());
        let pending = crate::pending_recovery_journal(&fx.home).unwrap();
        let written = fs::read(&fx.rollout).unwrap();
        assert_ne!(written, original);
        let sweep = fx.sweep();
        assert_eq!(sweep.status, SweepStatus::Deferred);
        assert_eq!(
            sweep.deferred_reason.as_deref(),
            Some("provider_sync_recovery_pending")
        );
        let session = SessionRef {
            session_id: ID.into(),
            title: "test".into(),
            host_id: Some("local".into()),
        };
        let adapter =
            crate::SQLiteStorageAdapter::new(&fx.db, BackupStore::new(fx.home.join("backups")));
        let guard = crate::try_acquire_provider_sync_lifecycle_guard(Some(&fx.home)).unwrap();
        let busy = adapter.delete_local(&session);
        assert_eq!(busy.status, DeleteStatus::Failed);
        assert!(busy.message.contains("mutation busy"));
        drop(guard);
        let direct = adapter.delete_local(&session);
        assert_eq!(direct.status, DeleteStatus::Failed);
        assert!(direct.message.contains("recovery is pending"));
        let deleted = crate::delete_local_from_paths(
            [fx.db.clone()],
            BackupStore::new(fx.home.join("backups")),
            &session,
            Some(&fx.home),
        );
        assert_eq!(deleted.status, DeleteStatus::Failed);
        assert!(deleted.message.contains("recovery is pending"));
        let moved = crate::apply_session_relocation(
            &fx.home,
            &crate::SessionRelocationRequest::Move {
                thread_ids: vec![ID.into()],
                to: fx.home.to_string_lossy().into_owned(),
            },
            &fx.home.join("backups"),
        );
        assert!(
            moved
                .unwrap_err()
                .to_string()
                .contains("recovery is pending")
        );
        assert_eq!(fx.rows(), 1);
        assert_eq!(fs::read(&fx.rollout).unwrap(), written);
        let report =
            crate::recover_provider_sync_from_backup(&fx.home, pending.parent().unwrap()).unwrap();
        assert!(report.completed, "{report:?}");
        assert_eq!(fs::read(&fx.rollout).unwrap(), original);
        assert_eq!(fx.sweep().deleted, 1);
    }

    #[test]
    fn thread_writer_lock_alone_blocks_auto_delete() {
        let fx = Fixture::new();
        let file = File::create(fx.home.join(format!("thread-writer-locks/{ID}.lock"))).unwrap();
        file.try_lock().unwrap();
        let sweep = fx.sweep();
        assert_eq!(sweep.skipped["native_writer_lock_unavailable"], 1);
        assert_eq!(fx.rows(), 1);
        assert!(fx.rollout.is_file());
        assert!(fx.store.load().unwrap().records.is_empty());
    }

    #[test]
    fn crash_after_commit_reconciles_and_undo_restores_shared_rollout_once() {
        let fx = Fixture::new();
        fs::create_dir_all(fx.home.join("sqlite")).unwrap();
        let copy_path = fx.home.join("sqlite/state_5.sqlite");
        let copy = Connection::open(&copy_path).unwrap();
        copy.execute_batch(SCHEMA).unwrap();
        insert(
            &copy,
            ID,
            "cli",
            0,
            Some(now_ms() - 4 * DAY_MS),
            fx.rollout.to_str().unwrap(),
        );
        let catalog = create_catalog(&fx);
        catalog
            .execute(
                "INSERT INTO local_thread_catalog VALUES ('local', ?1)",
                [ID],
            )
            .unwrap();
        catalog
            .execute(
                "INSERT INTO local_thread_catalog VALUES ('remote', 'another-thread')",
                [],
            )
            .unwrap();
        let original = fs::read(&fx.rollout).unwrap();
        let error = run_sweep(
            &fx.home,
            &fx.settings,
            &fx.store,
            RetentionSweepLimits::default(),
            || Ok(()),
            || anyhow::bail!("simulated crash before final record write"),
        )
        .unwrap_err();
        assert!(error.to_string().contains("simulated crash"));
        assert_eq!(fx.rows(), 0);
        assert!(!fx.rollout.exists());
        assert_eq!(
            catalog
                .query_row("SELECT host_id FROM local_thread_catalog", [], |row| row
                    .get::<_, String>(
                    0
                ))
                .unwrap(),
            "remote"
        );
        let pending = &fx.store.load().unwrap().records[0];
        assert_eq!(pending.status, RetentionRecordStatus::Pending);
        assert_eq!(pending.tokens.len(), 2);
        let backups = BackupStore::new(fx.store.backup_root());
        assert_eq!(
            pending
                .tokens
                .iter()
                .filter(|token| !backups.read_backup(token).unwrap()["tables"]["__files"].is_null())
                .count(),
            1
        );
        let restarted = RetentionStateStore::new(fx.store.path(), &fx.home).unwrap();
        assert_eq!(
            reconcile_pending_retention_records(&fx.home, &restarted)
                .unwrap()
                .records[0]
                .status,
            RetentionRecordStatus::Deleted
        );
        let before_inspection = fs::read(restarted.path()).unwrap();
        let inspection =
            inspect_retention_undo(&fx.home, &restarted, &pending.operation_id).unwrap();
        assert!(inspection.can_undo, "{inspection:?}");
        assert_eq!(fs::read(restarted.path()).unwrap(), before_inspection);
        assert_eq!(
            undo_retention_record(&fx.home, &restarted, &pending.operation_id)
                .unwrap()
                .status,
            UndoStatus::AlreadyRestored
        );
        assert_eq!(fx.rows(), 1);
        assert_eq!(
            copy.query_row("SELECT count(*) FROM threads", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            1
        );
        assert_eq!(
            catalog
                .query_row("SELECT count(*) FROM local_thread_catalog", [], |row| row
                    .get::<_, i64>(
                    0
                ))
                .unwrap(),
            2
        );
        assert_eq!(fs::read(&fx.rollout).unwrap(), original);
        assert!(restarted.load().unwrap().protected_until_ms[ID] > now_ms());
    }

    fn prepare_pending(fx: &Fixture) -> RetentionRecord {
        let databases = checked_session_db_paths_from_home(&fx.home).unwrap();
        let sidebar = retention_sidebar_paths(&fx.home).unwrap();
        let now = now_ms();
        let candidates = plan(&fx.home, &databases, &[policy(Some(2), None, false)], &[], now)
            .unwrap()
            .candidates;
        let prepared = prepare(&fx.home, &databases, &sidebar, &candidates[0], now, u64::MAX)
            .unwrap();
        let backups = BackupStore::new(fx.store.backup_root());
        let mut tokens = Vec::new();
        for (db, tables, files) in prepared.parts {
            let token = backups.reserve_token();
            backups
                .write_backup_with_reserved_token(&token, ID, &db, tables, &files)
                .unwrap();
            tokens.push(token);
        }
        let record = RetentionRecord {
            operation_id: "no-final-status".into(),
            thread_id: ID.into(),
            group_key: candidates[0].group.clone(),
            created_at_ms: now,
            tokens,
            status: RetentionRecordStatus::Pending,
        };
        fx.store
            .update(|state| {
                state.records.push(record.clone());
                Ok(())
            })
            .unwrap();
        record
    }

    #[test]
    fn reconciliation_drops_a_noop_and_keeps_a_mixed_operation_partial() {
        for mixed in [false, true] {
            let fx = Fixture::new();
            let pending = prepare_pending(&fx);
            if mixed {
                Connection::open(&fx.db)
                    .unwrap()
                    .execute("DELETE FROM threads WHERE id = ?1", [ID])
                    .unwrap();
            }
            let state = reconcile_pending_retention_records(&fx.home, &fx.store).unwrap();
            if mixed {
                assert_eq!(state.records[0].status, RetentionRecordStatus::Partial);
                assert_eq!(state.records[0].tokens, pending.tokens);
                assert_eq!(fx.rows(), 0);
                assert_partial_undo(&fx, &pending.operation_id);
                assert_eq!(fx.rows(), 1);
            } else {
                assert!(state.records.is_empty());
                assert_eq!(fx.rows(), 1);
            }
            assert!(fx.rollout.exists());
            assert!(!strict_index_lines(&fx.home, ID).unwrap().is_empty());
        }
    }

    fn assert_partial_undo(fx: &Fixture, operation: &str) {
        let before = fs::read(fx.store.path()).unwrap();
        let inspection = inspect_retention_undo(&fx.home, &fx.store, operation).unwrap();
        assert_eq!(inspection.status, UndoStatus::Partial, "{inspection:?}");
        assert!(inspection.can_undo, "{inspection:?}");
        assert_eq!(fs::read(fx.store.path()).unwrap(), before);
        let restored = undo_retention_record(&fx.home, &fx.store, operation).unwrap();
        assert_eq!(restored.status, UndoStatus::AlreadyRestored);
        let state = fx.store.load().unwrap();
        assert!(state.pending_restore_ids.is_empty());
        assert!(state.protected_until_ms[ID] > now_ms());
    }

    #[test]
    fn partial_undo_preserves_intact_database_rollout_index_and_sidebar() {
        let fx = Fixture::new();
        fs::create_dir_all(fx.home.join("sqlite")).unwrap();
        let copy = Connection::open(fx.home.join("sqlite/state_5.sqlite")).unwrap();
        copy.execute_batch(SCHEMA).unwrap();
        insert(
            &copy,
            ID,
            "cli",
            0,
            Some(now_ms() - 4 * DAY_MS),
            fx.rollout.to_str().unwrap(),
        );
        let catalog = create_catalog(&fx);
        catalog
            .execute(
                "INSERT INTO local_thread_catalog VALUES ('local', ?1)",
                [ID],
            )
            .unwrap();
        let index = fx.home.join("session_index.jsonl");
        let global = fx.home.join(".codex-global-state.json");
        let unchanged = || {
            [&fx.rollout, &index, &global].map(|path| {
                (
                    fs::read(path).unwrap(),
                    fs::metadata(path).unwrap().modified().unwrap(),
                )
            })
        };
        let before = unchanged();
        let record = prepare_pending(&fx);
        assert_eq!(record.tokens.len(), 2);
        Connection::open(&fx.db)
            .unwrap()
            .execute("DELETE FROM threads WHERE id=?1", [ID])
            .unwrap();
        reconcile_pending_retention_records(&fx.home, &fx.store).unwrap();
        assert_partial_undo(&fx, &record.operation_id);
        assert_eq!(fx.rows(), 1);
        assert_eq!(unchanged(), before);
        for (db, table) in [(&copy, "threads"), (&catalog, "local_thread_catalog")] {
            let sql = format!("SELECT count(*) FROM {table}");
            let count: i64 = db.query_row(&sql, [], |row| row.get(0)).unwrap();
            assert_eq!(count, 1);
        }
    }

    #[test]
    fn partial_undo_restores_missing_rollout_and_only_missing_related_rows() {
        let fx = Fixture::new();
        let db = Connection::open(&fx.db).unwrap();
        db.execute_batch(
            "CREATE TABLE thread_dynamic_tools(thread_id TEXT, position INTEGER, name TEXT)",
        )
        .unwrap();
        db.execute(
            "INSERT INTO thread_dynamic_tools VALUES (?1, 1, 'first'), (?1, 2, 'second')",
            [ID],
        )
        .unwrap();
        let original = fs::read(&fx.rollout).unwrap();
        let record = prepare_pending(&fx);
        db.execute("DELETE FROM thread_dynamic_tools WHERE position = 1", [])
            .unwrap();
        db.execute_batch(
            "ALTER TABLE threads ADD COLUMN recency_at INTEGER;
             ALTER TABLE thread_dynamic_tools ADD COLUMN enabled INTEGER NOT NULL DEFAULT 1;
             UPDATE thread_dynamic_tools SET enabled = 0 WHERE position = 2;",
        )
        .unwrap();
        fs::rename(&fx.rollout, fx.home.join("saved-rollout")).unwrap();
        reconcile_pending_retention_records(&fx.home, &fx.store).unwrap();
        assert_partial_undo(&fx, &record.operation_id);
        assert_eq!(fx.rows(), 1);
        assert_eq!(fs::read(&fx.rollout).unwrap(), original);
        let rows = select_retention_dicts(
            &db,
            "SELECT * FROM thread_dynamic_tools ORDER BY position",
            &[],
        )
        .unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["name"], "first");
        assert_eq!(rows[0]["enabled"], 1);
        assert_eq!(rows[1]["name"], "second");
        assert_eq!(rows[1]["enabled"], 0);
    }

    #[test]
    fn partial_undo_rejects_changed_rows_files_references_links_and_corrupt_blobs() {
        for case in [
            "row",
            "extra",
            "file",
            "index",
            "sidebar",
            "hardlink",
            "blob",
            #[cfg(unix)]
            "symlink",
        ] {
            let fx = Fixture::new();
            let db = Connection::open(&fx.db).unwrap();
            db.execute_batch(
                "CREATE TABLE thread_goals(thread_id TEXT, goal TEXT, progress INTEGER)",
            )
            .unwrap();
            db.execute("INSERT INTO thread_goals VALUES (?1, 'goal', 0)", [ID])
                .unwrap();
            let record = prepare_pending(&fx);
            db.execute("DELETE FROM threads WHERE id=?1", [ID]).unwrap();
            reconcile_pending_retention_records(&fx.home, &fx.store).unwrap();
            match case {
                "row" => {
                    db.execute("UPDATE thread_goals SET progress=1", []).unwrap();
                }
                "extra" => {
                    db.execute("INSERT INTO thread_goals SELECT * FROM thread_goals", [])
                        .unwrap();
                }
                "file" => {
                    let mut bytes = fs::read(&fx.rollout).unwrap();
                    bytes[0] ^= 1;
                    fs::write(&fx.rollout, bytes).unwrap();
                }
                "index" => {
                    let path = fx.home.join("session_index.jsonl");
                    let line = fs::read_to_string(&path).unwrap();
                    fs::write(path, line.replace("test", "changed")).unwrap();
                }
                "sidebar" => fs::write(
                    fx.home.join(".codex-global-state.json"),
                    json!({"projectless-thread-ids":[format!("local:{ID}")]}).to_string(),
                )
                .unwrap(),
                "hardlink" => fs::hard_link(&fx.rollout, fx.home.join("alias")).unwrap(),
                #[cfg(unix)]
                "symlink" => {
                    let other = fx.home.join("other");
                    fs::rename(&fx.rollout, &other).unwrap();
                    std::os::unix::fs::symlink(other, &fx.rollout).unwrap();
                }
                "blob" => {
                    let root = fx.store.backup_root();
                    let manifest = BackupStore::new(root)
                        .read_backup(&record.tokens[0])
                        .unwrap();
                    let blob = manifest["tables"]["__files"][0]["blob_ref"].as_str().unwrap();
                    fs::write(root.join(blob), b"changed").unwrap();
                }
                _ => unreachable!(),
            }
            let before = fs::read(fx.store.path()).unwrap();
            let inspection =
                inspect_retention_undo(&fx.home, &fx.store, &record.operation_id).unwrap();
            assert!(!inspection.can_undo, "{case}: {inspection:?}");
            let expected = match case {
                "hardlink" | "symlink" => UndoStatus::Unverified,
                "blob" => UndoStatus::Corrupt,
                _ => UndoStatus::Conflict,
            };
            assert_eq!(inspection.status, expected, "{case}: {inspection:?}");
            let result = undo_retention_record(&fx.home, &fx.store, &record.operation_id).unwrap();
            assert!(!result.can_undo, "{case}");
            assert_eq!(fx.rows(), 0, "{case}");
            assert_eq!(fs::read(fx.store.path()).unwrap(), before, "{case}");
        }
    }

    fn create_catalog(fx: &Fixture) -> Connection {
        fs::create_dir_all(fx.home.join("sqlite")).unwrap();
        let catalog = Connection::open(fx.home.join("sqlite/codex-dev.db")).unwrap();
        catalog.execute_batch("CREATE TABLE local_thread_catalog (host_id TEXT, thread_id TEXT, PRIMARY KEY(host_id,thread_id));
            CREATE TABLE local_thread_catalog_hosts (host_id TEXT PRIMARY KEY, host_kind TEXT);
            INSERT INTO local_thread_catalog_hosts VALUES ('local','local'), ('remote','remote');").unwrap();
        catalog
    }

    #[test]
    fn retention_preserves_remote_project_maps_and_restores_local_owner_hints() {
        let fx = Fixture::new();
        let path = fx.home.join(".codex-global-state.json");
        let owner_key = "electron-owner-value:thread-workspace-root-hints:account";
        let mut state = json!({
            (owner_key): {(ID): "/project", "other": "/other"},
            "thread-project-assignments": {(ID): {"projectKind": "local", "projectId": "p"}},
            "thread-project-membership-host-ids": {(ID): "remote"},
        });
        let read = || serde_json::from_slice::<Value>(&fs::read(&path).unwrap()).unwrap();
        fs::write(&path, state.to_string()).unwrap();
        assert_eq!(fx.sweep().skipped["sidebar_host_unverified"], 1);
        assert_eq!(fx.rows(), 1);
        assert_eq!(read(), state);

        state["thread-project-membership-host-ids"][ID] = json!("local");
        fs::write(&path, state.to_string()).unwrap();
        let summary = fx.sweep();
        assert_eq!(summary.deleted, 1, "{summary:?}");
        let after = read();
        assert_eq!(after[owner_key], json!({"other": "/other"}));
        assert_eq!(after["thread-project-assignments"], json!({}));
        assert_eq!(after["thread-project-membership-host-ids"], json!({}));
        undo_retention_record(&fx.home, &fx.store, &summary.operation_ids[0]).unwrap();
        assert_eq!(read(), state);
    }

    #[test]
    fn remote_and_unknown_catalog_copy_veto_the_whole_id() {
        for host in ["remote", "unknown"] {
            let fx = Fixture::new();
            let catalog = create_catalog(&fx);
            catalog
                .execute(
                    "INSERT INTO local_thread_catalog VALUES ('local', ?1), (?2, ?1)",
                    [ID, host],
                )
                .unwrap();
            assert_eq!(fx.sweep().skipped["sidebar_host_unverified"], 1);
            assert_eq!(fx.rows(), 1);
            assert!(fx.rollout.exists());
            assert_eq!(
                catalog
                    .query_row("SELECT count(*) FROM local_thread_catalog", [], |row| row
                        .get::<_, i64>(
                        0
                    ))
                    .unwrap(),
                2
            );
        }
    }

    #[test]
    fn vanished_or_conditional_delete_ignored_never_cleans_index_sidebar_or_rollout() {
        for vanish in [true, false] {
            let fx = Fixture::new();
            let catalog = create_catalog(&fx);
            catalog
                .execute(
                    "INSERT INTO local_thread_catalog VALUES ('local', ?1)",
                    [ID],
                )
                .unwrap();
            let db = Connection::open(&fx.db).unwrap();
            if !vanish {
                db.execute_batch("CREATE TRIGGER block_delete BEFORE DELETE ON threads BEGIN SELECT RAISE(IGNORE); END;").unwrap();
            }
            let calls = Cell::new(0);
            let index = fs::read(fx.home.join("session_index.jsonl")).unwrap();
            let result = run_sweep(
                &fx.home,
                &fx.settings,
                &fx.store,
                RetentionSweepLimits::default(),
                || {
                    calls.set(calls.get() + 1);
                    if vanish && calls.get() == 3 {
                        db.execute("DELETE FROM threads WHERE id = ?1", [ID])?;
                    }
                    Ok(())
                },
                || Ok(()),
            )
            .unwrap();
            assert_eq!(result.skipped["vanished"], 1, "{result:?}");
            assert!(fx.store.load().unwrap().records.is_empty());
            assert!(fx.rollout.exists());
            assert_eq!(
                fs::read(fx.home.join("session_index.jsonl")).unwrap(),
                index
            );
            assert_eq!(
                catalog
                    .query_row("SELECT count(*) FROM local_thread_catalog", [], |row| row
                        .get::<_, i64>(
                        0
                    ))
                    .unwrap(),
                1
            );
        }
    }

    #[test]
    fn corrupt_or_mismatched_state_refuses_sweep_without_reinitializing() {
        let fx = Fixture::new();
        fx.store.update(|_| Ok(())).unwrap();
        let valid = fs::read(fx.store.path()).unwrap();
        let mut mismatch: Value = serde_json::from_slice(&valid).unwrap();
        mismatch["homeFingerprint"] = json!("someone else");
        for bad in [b"{".to_vec(), serde_json::to_vec(&mismatch).unwrap()] {
            fs::write(fx.store.path(), &bad).unwrap();
            assert!(
                run_sweep(
                    &fx.home,
                    &fx.settings,
                    &fx.store,
                    RetentionSweepLimits::default(),
                    || Ok(()),
                    || Ok(())
                )
                .is_err()
            );
            assert_eq!(fs::read(fx.store.path()).unwrap(), bad);
            assert_eq!(fx.rows(), 1);
        }
    }

    #[test]
    fn non_roundtrippable_rows_and_unreadable_fork_metadata_veto_deletion() {
        for mode in ["blob", "invalid UTF-8", "fork scan"] {
            let fx = Fixture::new();
            let db = Connection::open(&fx.db).unwrap();
            match mode {
                "blob" => db
                    .execute_batch("UPDATE threads SET title = X'FF'")
                    .unwrap(),
                "invalid UTF-8" => db
                    .execute_batch("UPDATE threads SET title = CAST(X'FF' AS TEXT)")
                    .unwrap(),
                _ => fs::write(fx.home.join("sessions/another.jsonl"), b"not metadata\n").unwrap(),
            }
            let summary = fx.sweep();
            assert_eq!(
                summary.skipped.get("candidate_unverified"),
                Some(&1),
                "{mode}: {summary:?}"
            );
            assert_eq!(fx.rows(), 1);
            assert!(fx.rollout.exists());
            assert!(fx.store.load().unwrap().records.is_empty());
        }
    }

    #[test]
    fn settings_revision_change_before_final_lock_never_deletes() {
        let fx = Fixture::new();
        let calls = Cell::new(0);
        let result = run_sweep(
            &fx.home,
            &fx.settings,
            &fx.store,
            RetentionSweepLimits::default(),
            || {
                calls.set(calls.get() + 1);
                if calls.get() == 2 {
                    let mut changed = policy(Some(2), None, false);
                    changed.enabled = false;
                    fx.settings.save_session_retention_policy(changed, None)?;
                }
                Ok(())
            },
            || Ok(()),
        )
        .unwrap();
        assert_eq!(
            result.deferred_reason.as_deref(),
            Some("settings_revision_changed")
        );
        assert!(fx.store.load().unwrap().records.is_empty());
        assert_eq!(fx.rows(), 1);
        assert!(fx.rollout.exists());
    }

    #[test]
    fn capacity_keeps_live_records_and_reclaims_only_expired_deleted_backups() {
        let fx = Fixture::new();
        let backups = BackupStore::new(fx.store.backup_root());
        let current = now_ms() as u64 / 1000;
        fx.store
            .update(|state| {
                for index in 0..MAX_RETENTION_RECORDS {
                    let token = format!("{current}-{index:032x}");
                    fs::write(backups.path_for(&token), b"{}")?;
                    state.records.push(RetentionRecord {
                        operation_id: format!("operation-{index}"),
                        thread_id: format!("old-{index}"),
                        group_key: "group".into(),
                        created_at_ms: now_ms(),
                        tokens: vec![token],
                        status: if index == 0 {
                            RetentionRecordStatus::Partial
                        } else {
                            RetentionRecordStatus::Deleted
                        },
                    });
                }
                Ok(())
            })
            .unwrap();
        // Fill the cap with real recoverable Deleted records, not only with corrupt manifests.
        let installed = fx.store.load().unwrap();
        for record in &installed.records {
            fs::write(
                backups.path_for(&record.tokens[0]),
                json!({
                    "version":2, "token":record.tokens[0], "session_id":record.thread_id,
                    "source_db":fx.db,"tables":{"threads":[{"id":record.thread_id}]}
                })
                .to_string(),
            )
            .unwrap();
        }
        assert_eq!(
            fx.sweep().deferred_reason.as_deref(),
            Some("retention_record_capacity_full")
        );
        assert_eq!(fx.rows(), 1);
        assert_eq!(fx.store.load().unwrap().records, installed.records);
        let old = current - 8 * 86_400;
        fx.store
            .update(|state| {
                for (index, record) in state.records.iter_mut().enumerate() {
                    let old_token =
                        std::mem::replace(&mut record.tokens[0], format!("{old}-{index:032x}"));
                    let mut manifest = backups.read_backup(&old_token)?;
                    manifest["token"] = json!(record.tokens[0]);
                    fs::write(backups.path_for(&record.tokens[0]), manifest.to_string())?;
                }
                Ok(())
            })
            .unwrap();
        assert_eq!(fx.sweep().deleted, 1);
        let state = fx.store.load().unwrap();
        assert!(
            state
                .records
                .iter()
                .any(|record| record.operation_id == "operation-0"
                    && record.status == RetentionRecordStatus::Partial)
        );
        assert!(backups.path_for(&format!("{old}-{:032x}", 0)).exists());
        assert!(state.records.len() < MAX_RETENTION_RECORDS);
    }
}
