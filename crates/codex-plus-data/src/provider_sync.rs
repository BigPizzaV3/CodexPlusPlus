use crate::rollout;
use crate::storage::{has_table, json_to_sql_value, select_dicts};
pub use crate::sync_journal::ProviderSyncDatabaseOutcome;
use crate::sync_journal::{JournalRollout, Snapshot as SqliteSnapshot, SyncJournal};
use codex_plus_core::session_retention_guard::SessionWriterLocks;
use fs2::FileExt;
use rusqlite::{Connection, OptionalExtension, ToSql, params_from_iter, types::Value as SqlValue};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const DEFAULT_PROVIDER: &str = "openai";
/// Codex++ 受管会话连接使用的内部别名供应商（渲染层 managed session connection
/// 只在单个会话的连接覆盖里临时声明它）。历史会话的 session_meta 会记下这个名字，
/// 但它不是用户的供应商，不能作为把历史会话迁移过去的「同步目标」（#2791）。
const MANAGED_SESSION_PROVIDER_ALIAS: &str = "codex_plus_managed";
const SESSION_DIRS: [&str; 2] = ["sessions", "archived_sessions"];
const BACKUP_KEEP_COUNT: usize = 5;
const BACKUP_CREATE_PRUNE_KEEP_COUNT: usize = 10;
const THREAD_PROVIDER_BACKUP_KEEP_COUNT: usize = 100;
const REMOTE_CONTROL_CREATION_WINDOW_SECS: i64 = 15 * 60;
const PROVIDER_SYNC_PROGRESS_INTERVAL: usize = 32;
/// 全局状态的旁路备份名；解析失败时指向它作为恢复来源（issue #2160）。
const GLOBAL_STATE_BACKUP_FILE_NAME: &str = ".codex-global-state.json.bak";
/// 删除墓碑（issue #2199）。放在 `tmp/` 下，和同步锁同级：
/// 既不属于会话数据，也不在 `rollout_files` 的扫描范围（只扫 sessions/archived_sessions）里，
/// 因此不会被同步逻辑当成会话读取。
const THREAD_TOMBSTONE_RELATIVE_PATH: &str = "tmp/provider-sync-tombstones.json";
/// 墓碑只增不删，长期使用会攒条目；超过这个数量就丢掉最旧的一批。
/// 丢墓碑最坏的结果是「被删的会话可能被重建回来」，与不记墓碑时一致，
/// 不会损坏任何数据，所以这里的上限不必设得很大。
const MAX_THREAD_TOMBSTONES: usize = 4096;

/// `create_lock` 先建目录再写 `owner.json`，两步之间被强杀会留下没有 owner 的锁目录。
/// 该窗口只有几毫秒，因此超过这个时长仍缺 owner 的锁一定是中断残留，可以安全回收；
/// 反过来说，宽限期内的无主锁必须保留，否则会把正在建锁的同伴进程挤掉。
const LOCK_INTERRUPTED_GRACE_SECS: u64 = 60;
/// Legacy owner files do not record the OS process creation time. A live PID whose process began
/// well after the lock was created is a reused PID, not the original lock owner.
const LEGACY_PID_REUSE_TOLERANCE_SECS: u64 = 5 * 60;
const LEGACY_PID_REUSE_MIN_LOCK_AGE_SECS: u64 = 24 * 60 * 60;
const PROCESS_START_MATCH_TOLERANCE_SECS: u64 = 5;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProviderSyncLockOwner {
    pid: u32,
    started_at: u64,
    #[serde(default)]
    process_started_at: Option<u64>,
    #[serde(default)]
    process_birth_id: Option<String>,
    #[serde(default)]
    lock_id: Option<String>,
}

/// provider sync 锁的可观测状态。管理器在强杀 launcher 前用它判断
/// 「现在是不是有人正在同步」，避免把同步中的进程打断（issue #1901）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "state")]
pub enum ProviderSyncLockState {
    /// 没有锁，可以安全重启。
    Free,
    /// 锁被一个仍在运行的进程持有，同步很可能正在进行中。
    Held { pid: u32, started_at: u64 },
    /// 锁存在但持有者已经退出（或 owner 信息缺失且已过宽限期），
    /// 下一次 `acquire_lock` 会自动回收它。
    Stale { pid: Option<u32> },
    /// 锁存在、owner 信息不可读，但仍在宽限期内——无法判断是否有人正在建锁。
    Indeterminate,
}

#[derive(Debug)]
pub struct ProviderSyncLifecycleGuard {
    lock_dir: PathBuf,
    lock_file: File,
    lock_id: String,
    directory_released: bool,
    file_unlocked: bool,
}

impl ProviderSyncLifecycleGuard {
    /// Releases both compatibility and OS ownership before a caller starts a successor process.
    /// A mismatched owner is an ABA conflict and must block the successor instead of deleting it.
    pub fn release(mut self) -> std::io::Result<()> {
        if !release_owned_lock(&self.lock_dir, &self.lock_id)? {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Other,
                "provider-sync lock ownership changed before release",
            ));
        }
        self.directory_released = true;
        FileExt::unlock(&self.lock_file)?;
        self.file_unlocked = true;
        Ok(())
    }
}

impl Drop for ProviderSyncLifecycleGuard {
    fn drop(&mut self) {
        if !self.directory_released {
            let _ = release_owned_lock(&self.lock_dir, &self.lock_id);
        }
        if !self.file_unlocked {
            let _ = FileExt::unlock(&self.lock_file);
        }
    }
}

/// Atomically reserves provider-sync lifecycle ownership for a restart or a real sync.
/// The OS file lock is released automatically if the process exits; the legacy directory remains
/// present while held so older launchers also stay out of the critical section.
pub fn try_acquire_provider_sync_lifecycle_guard(
    codex_home: Option<&Path>,
) -> std::io::Result<ProviderSyncLifecycleGuard> {
    let home = codex_home
        .map(Path::to_path_buf)
        .unwrap_or_else(default_codex_home_dir);
    let lock_path = home.join("tmp/provider-sync.lock");
    // Windows 上 `拒绝访问 (os error 5)` 既可能是锁被占用，也可能是
    // `%CODEX_HOME%\tmp` 的 ACL 不允许创建文件（#2612）。原始错误不带路径，
    // 用户与管理器都无从判断，这里补上实际锁路径与父目录。
    acquire_lock_inner(&lock_path, false).map_err(|error| {
        std::io::Error::new(
            error.kind(),
            format!(
                "{error} (provider sync lock: {}; parent: {})",
                lock_path.display(),
                lock_path.parent().map(|path| path.display().to_string()).unwrap_or_default()
            ),
        )
    })
}

/// 读取 provider sync 锁的当前状态，不获取也不修改它。
pub fn inspect_provider_sync_lock(codex_home: Option<&Path>) -> ProviderSyncLockState {
    let home = codex_home
        .map(Path::to_path_buf)
        .unwrap_or_else(default_codex_home_dir);
    inspect_lock(&home.join("tmp/provider-sync.lock"))
}

fn inspect_lock(path: &Path) -> ProviderSyncLockState {
    if !path.exists() {
        return ProviderSyncLockState::Free;
    }
    classify_lock(
        read_lock_owner(path).as_ref(),
        lock_dir_age_secs(path),
        codex_plus_core::watcher::inspect_process_instance,
    )
}

/// 根据 owner 信息和锁目录年龄判定锁的状态。与文件系统解耦，便于穷举测试。
fn classify_lock(
    owner: Option<&ProviderSyncLockOwner>,
    age_secs: Option<u64>,
    inspect_process: impl Fn(u32) -> codex_plus_core::watcher::ProcessInstanceState,
) -> ProviderSyncLockState {
    let Some(owner) = owner else {
        // owner.json 缺失或损坏。持有者只在建锁的几毫秒内处于这个状态，
        // 所以超过宽限期就说明它是被强杀留下的残骸。
        return if age_secs.is_some_and(|age| age >= LOCK_INTERRUPTED_GRACE_SECS) {
            ProviderSyncLockState::Stale { pid: None }
        } else {
            ProviderSyncLockState::Indeterminate
        };
    };
    use codex_plus_core::watcher::ProcessInstanceState;
    match inspect_process(owner.pid) {
        ProcessInstanceState::NotRunning => ProviderSyncLockState::Stale {
            pid: Some(owner.pid),
        },
        ProcessInstanceState::Running {
            started_at_secs,
            birth_id: current_birth_id,
        } => {
            let birth_mismatch = owner
                .process_birth_id
                .as_deref()
                .zip(current_birth_id.as_deref())
                .is_some_and(|(expected, current)| expected != current);
            let recorded_start_mismatch = owner.process_birth_id.is_none()
                && owner.process_started_at.zip(started_at_secs).is_some_and(
                    |(expected, current)| {
                        expected.abs_diff(current) > PROCESS_START_MATCH_TOLERANCE_SECS
                    },
                );
            let legacy_pid_reuse = owner.process_birth_id.is_none()
                && owner.process_started_at.is_none()
                && age_secs.is_some_and(|age| age >= LEGACY_PID_REUSE_MIN_LOCK_AGE_SECS)
                && started_at_secs.is_some_and(|current| {
                    current
                        > owner
                            .started_at
                            .saturating_add(LEGACY_PID_REUSE_TOLERANCE_SECS)
                });
            if birth_mismatch || recorded_start_mismatch || legacy_pid_reuse {
                ProviderSyncLockState::Stale {
                    pid: Some(owner.pid),
                }
            } else {
                ProviderSyncLockState::Held {
                    pid: owner.pid,
                    started_at: owner.started_at,
                }
            }
        }
        // Unknown process identity cannot prove that the owner is gone. Preserve the lock.
        ProcessInstanceState::Unknown => ProviderSyncLockState::Held {
            pid: owner.pid,
            started_at: owner.started_at,
        },
    }
}

fn current_process_identity() -> (Option<u64>, Option<String>) {
    match codex_plus_core::watcher::inspect_process_instance(std::process::id()) {
        codex_plus_core::watcher::ProcessInstanceState::Running {
            started_at_secs,
            birth_id,
        } => (started_at_secs, birth_id),
        _ => (None, None),
    }
}

fn read_lock_owner(path: &Path) -> Option<ProviderSyncLockOwner> {
    serde_json::from_slice::<ProviderSyncLockOwner>(&fs::read(path.join("owner.json")).ok()?).ok()
}

fn lock_dir_age_secs(path: &Path) -> Option<u64> {
    let created = fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .ok()?;
    SystemTime::now()
        .duration_since(created)
        .ok()
        .map(|elapsed| elapsed.as_secs())
}

fn default_codex_home_dir() -> PathBuf {
    codex_plus_core::codex_home::default_codex_home_dir()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderSyncStatus {
    Disabled,
    Skipped,
    Synced,
    Failed,
    PartialFailure,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderSyncResult {
    pub status: ProviderSyncStatus,
    pub message: String,
    pub target_provider: String,
    pub backup_dir: Option<PathBuf>,
    pub changed_session_files: usize,
    pub skipped_locked_rollout_files: Vec<PathBuf>,
    pub sqlite_rows_updated: usize,
    pub sqlite_provider_rows_updated: usize,
    pub sqlite_user_event_rows_updated: usize,
    pub sqlite_cwd_rows_updated: usize,
    pub sqlite_catalog_rows_inserted: usize,
    #[serde(default)]
    pub sqlite_catalog_rows_removed: usize,
    pub updated_workspace_roots: usize,
    pub encrypted_content_warning: Option<String>,
    #[serde(default)]
    pub repair_audit: ProviderSyncAudit,
    #[serde(default)]
    pub recovery_journal_path: Option<PathBuf>,
    #[serde(default)]
    pub recovery_errors: Vec<String>,
    #[serde(default)]
    pub database_outcomes: Vec<ProviderSyncDatabaseOutcome>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderSyncRecoveryReport {
    pub completed: bool,
    pub recovery_journal_path: PathBuf,
    pub remaining_rollout_files: usize,
    pub recovery_errors: Vec<String>,
    pub database_outcomes: Vec<ProviderSyncDatabaseOutcome>,
}

/// 仅显式恢复未完成作业。逐行条件补偿，不从备份整库覆盖原库，也不自动恢复成功作业。
pub fn recover_provider_sync_from_backup(
    home: &Path,
    backup_dir: &Path,
) -> anyhow::Result<ProviderSyncRecoveryReport> {
    let _guard = try_acquire_provider_sync_lifecycle_guard(Some(home))?;
    let root = fs::canonicalize(home.join("backups_state/provider-sync"))?;
    let backup = fs::canonicalize(backup_dir)?;
    if backup.parent() != Some(root.as_path()) {
        anyhow::bail!("recovery backup is outside managed backup root");
    }
    let metadata: Value = serde_json::from_slice(&fs::read(backup.join("metadata.json"))?)?;
    if metadata["managedBy"] != "Codex++ provider sync" || metadata["namespace"] != "provider-sync"
    {
        anyhow::bail!("unmanaged provider sync backup");
    }
    let path = backup.join("recovery-journal.json");
    let mut journal = SyncJournal::load_for_recovery(&path, home, &provider_sync_db_paths(home))?;
    let errors = match journal.lock_recovery_threads(home) {
        Ok(_writers) => journal.rollback(),
        Err(error) => vec![format!("会话正被写入或锁不可用，已延期恢复：{error:#}")],
    };
    Ok(ProviderSyncRecoveryReport {
        completed: errors.is_empty(),
        recovery_journal_path: path,
        remaining_rollout_files: journal.remaining_rollouts(),
        recovery_errors: errors,
        database_outcomes: journal.outcomes(),
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderSyncProgressPhase {
    Scanning,
    Planning,
    BackingUp,
    Rewriting,
    UpdatingIndexes,
    RollingBack,
    Complete,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderSyncProgress {
    pub phase: ProviderSyncProgressPhase,
    pub total_rollout_files: usize,
    pub scanned_rollout_files: usize,
    pub planned_rewrite_files: usize,
    pub applied_rewrite_files: usize,
    pub skipped_locked_rollout_files: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderSyncAudit {
    pub catalog_only_sessions: usize,
    pub catalog_only_with_current_rollout: usize,
    pub catalog_only_with_backup_database: usize,
    pub catalog_only_without_recovery_source: usize,
    // issue #982：以下为「可诊断性」字段。用户报「同步一次：0 个会话文件，0 行索引」时，
    // 光看两个 0 分不清是「目录里本来就没有会话文件」还是「筛选条件把它们全漏掉了」。
    // 把实际扫描到的范围一并带出来，下一次报障就能自助定位，不必再索要目录结构。
    /// 本次实际扫描到的 rollout 会话文件数。
    #[serde(default)]
    pub scanned_rollout_files: usize,
    /// 其中 session_meta 的 model_provider 已等于目标、本来就不需要改写的文件数。
    #[serde(default)]
    pub rollout_files_already_on_target: usize,
    /// canonical `threads` 表行数（跨所有候选库去重）。
    #[serde(default)]
    pub canonical_thread_rows: usize,
    /// catalog（用户可见侧边栏索引）行数（跨所有候选库去重）。
    #[serde(default)]
    pub catalog_thread_rows: usize,
    /// 实际存在并被扫描的会话目录名（sessions / archived_sessions）。
    #[serde(default)]
    pub scanned_session_dirs: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionIndexCleanupCandidate {
    pub id: String,
    pub thread_name: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionIndexCleanupPreview {
    pub snapshot_sha256: String,
    pub candidates: Vec<SessionIndexCleanupCandidate>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionIndexCleanupResult {
    pub pruned_entries: usize,
    pub backup_dir: Option<PathBuf>,
}

#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct SessionIndexCleanupApplyError {
    pub message: String,
    pub backup_dir: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderSyncTargetSource {
    Config,
    Rollout,
    Sqlite,
    Manual,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderSyncTargetOption {
    pub id: String,
    pub sources: Vec<ProviderSyncTargetSource>,
    pub is_current_provider: bool,
    pub is_manual: bool,
    pub is_saved: bool,
    #[serde(default)]
    pub is_resolvable: bool,
    #[serde(default)]
    pub unavailable_reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderSyncTargetList {
    pub current_provider: String,
    pub targets: Vec<ProviderSyncTargetOption>,
}

#[derive(Debug, Default)]
struct ProviderSyncThreadKinds {
    subagent_thread_ids: HashSet<String>,
    explicit_user_thread_ids: HashSet<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct BulkSessionRewritePlan {
    path: PathBuf,
    original_sha256: String,
    original_mtime: Option<SystemTime>,
    original_session_meta_lines: Vec<String>,
    history_offset: Option<u64>,
}

#[derive(Debug, Default, PartialEq, Eq)]
struct BulkSessionScan {
    source_threads: HashMap<PathBuf, String>,
    source_stamps: HashMap<PathBuf, (u64, Option<SystemTime>)>,
    rewrite_plans: Vec<BulkSessionRewritePlan>,
    history_parents: HashMap<PathBuf, Vec<uuid::Uuid>>,
    history_candidates: HashMap<PathBuf, BulkSessionRewritePlan>,
    skipped_threads: HashSet<String>,
    skipped_locked_rollout_files: Vec<PathBuf>,
    encrypted_content_counts: HashMap<String, usize>,
    subagent_thread_ids: HashSet<String>,
    thread_ids_with_user_events: HashSet<String>,
    cwd_by_path: HashMap<PathBuf, String>,
    total_rollout_files: usize,
    /// issue #982：扫描中顺手统计的「已带 session_meta 且 model_provider 已是目标、
    /// 本来就不需要改写」的文件数。用来把「没有会话文件」和「会话文件都已在目标供应商上」
    /// 这两种同样表现为 0 改动的情形区分开。
    rollout_files_already_on_target: usize,
}

#[derive(Debug, Default)]
struct AppliedBulkSessionRewrites {
    changes: HashMap<PathBuf, String>,
    skipped_locked_rollout_files: Vec<PathBuf>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SessionMetaBackupEntry<'a> {
    path: String,
    original_session_meta_lines: &'a [String],
}

#[derive(Debug, Clone)]
struct SessionIndexCleanupPlan {
    path: PathBuf,
    snapshot_sha256: String,
    candidates: Vec<SessionIndexCleanupCandidate>,
}

#[derive(Debug, Default)]
struct SqliteUpdateCounts {
    provider_rows: usize,
    user_event_rows: usize,
    cwd_rows: usize,
    catalog_insert_rows: usize,
    catalog_remove_rows: usize,
    /// issue #240：补建的 canonical `threads` 行数（只增不删）。
    thread_rows_rebuilt: usize,
}

#[derive(Debug, Clone)]
struct CatalogRepairThread {
    id: String,
    display_title: String,
    source_created_at: f64,
    source_updated_at: f64,
    cwd: String,
    source_kind: String,
    source_detail: String,
    archived: bool,
    model_provider: String,
    git_branch: Option<String>,
    thread_source: Option<String>,
}

#[derive(Debug)]
struct CatalogRepairObservedThread {
    thread: CatalogRepairThread,
    eligible: bool,
    excluded_by_metadata: bool,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct CatalogRepairCounts {
    inserted_rows: usize,
    removed_rows: usize,
}

impl CatalogRepairCounts {
    fn total(&self) -> usize {
        self.inserted_rows + self.removed_rows
    }

    fn add(&mut self, other: Self) {
        self.inserted_rows += other.inserted_rows;
        self.removed_rows += other.removed_rows;
    }
}

#[derive(Debug, Default)]
struct CatalogRepairPlan {
    threads: HashMap<String, CatalogRepairThread>,
    non_root_thread_ids: HashSet<String>,
    ineligible_thread_ids: HashSet<String>,
    catalog_non_root_thread_ids: HashMap<PathBuf, HashSet<String>>,
}

impl CatalogRepairPlan {
    fn has_cleanup_candidates(&self) -> bool {
        !self.non_root_thread_ids.is_empty()
            || !self.ineligible_thread_ids.is_empty()
            || self
                .catalog_non_root_thread_ids
                .values()
                .any(|thread_ids| !thread_ids.is_empty())
    }

    fn cleanup_thread_ids_for_path(&self, path: &Path) -> HashSet<String> {
        let mut thread_ids = self.non_root_thread_ids.clone();
        thread_ids.extend(self.ineligible_thread_ids.iter().cloned());
        if let Some(catalog_thread_ids) = self.catalog_non_root_thread_ids.get(path) {
            thread_ids.extend(catalog_thread_ids.iter().cloned());
        }
        thread_ids
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RemoteRegistration {
    provider: String,
    archived: bool,
    rollout_path: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct RemoteControlScope {
    paths: Vec<PathBuf>,
    active: HashMap<PathBuf, RemoteRegistration>,
    ignored: HashMap<PathBuf, RemoteRegistration>,
}

impl SqliteUpdateCounts {
    fn total(&self) -> usize {
        self.provider_rows
            + self.user_event_rows
            + self.cwd_rows
            + self.catalog_insert_rows
            + self.catalog_remove_rows
            + self.thread_rows_rebuilt
    }

    fn add(&mut self, other: Self) {
        self.provider_rows += other.provider_rows;
        self.user_event_rows += other.user_event_rows;
        self.cwd_rows += other.cwd_rows;
        self.catalog_insert_rows += other.catalog_insert_rows;
        self.catalog_remove_rows += other.catalog_remove_rows;
    }
}

pub fn run_provider_sync(codex_home: Option<&Path>) -> ProviderSyncResult {
    run_provider_sync_with_target(codex_home, None)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SyncScope {
    Startup,
    Full,
}

/// Keep compressed history out of the launch path. Explicit repair still covers all files.
pub fn run_startup_provider_sync() -> ProviderSyncResult {
    run_provider_sync_with_target_in_home(
        default_codex_home_dir(), None, true, SyncScope::Startup, || {}, |_| {},
    )
}

/// 为原生会话续接对齐索引；调用方须先确认会话空闲，并在恢复前卸载仍使用旧供应商的运行对象。
/// 不读取 rollout，也不覆盖原生保存的模型、推理强度或会话内容。
pub fn prepare_thread_provider(
    home: &Path,
    preparation_enabled: bool,
    request: &Value,
) -> anyhow::Result<Value> {
    anyhow::ensure!(
        request.get("host_id").and_then(Value::as_str) == Some("local")
            && request.get("hostId").is_none_or(|host| host.as_str() == Some("local")),
        "Thread provider preparation is local-only"
    );
    let thread_id = request.get("thread_id").and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("Thread ID is required"))?;
    anyhow::ensure!(
        !thread_id.is_empty() && thread_id.trim() == thread_id
            && !thread_id.chars().any(char::is_control),
        "Invalid thread ID"
    );
    let source_provider = request.get("source_provider").and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("Source provider is required"))?;
    let target_provider = request.get("target_provider").and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("Target provider is required"))?;
    for provider in [source_provider, target_provider] {
        anyhow::ensure!(
            is_valid_explicit_provider_id(provider),
            "Invalid thread provider identity"
        );
    }
    if !preparation_enabled {
        return Ok(json!({"status": "disabled", "changed": false}));
    }

    let _guard = try_acquire_provider_sync_lifecycle_guard(Some(home))?;
    let _writers = resolve_or_block_recovery_journals_for_thread_prepare(home, thread_id)?;
    let config_path = home.join("config.toml");
    let snapshot = resolve_provider_target_snapshot(&config_path, Some(target_provider))
        .map_err(anyhow::Error::msg)?;
    if is_provider_sync_internal_alias(source_provider) && source_provider != target_provider {
        anyhow::ensure!(
            snapshot.current_provider.as_deref() == Some(target_provider),
            "Managed session must resume with the current provider"
        );
    }

    let mut canonical_path = None;
    let mut catalog_path = None;
    for path in provider_sync_db_paths(home) {
        if !path.exists() {
            continue;
        }
        let db = open_sqlite_read_only(&path)?;
        if has_table(&db, "threads")? {
            let count: i64 = db.query_row(
                "SELECT COUNT(*) FROM threads WHERE id = ?1",
                [thread_id], |row| row.get(0),
            )?;
            if count != 0 {
                anyhow::ensure!(count == 1 && canonical_path.is_none(), "Ambiguous canonical thread");
                canonical_path = Some(path.clone());
            }
        }
        if has_table(&db, "local_thread_catalog")?
            && let Some(host) = local_catalog_host_id(&db)?
        {
            let count: i64 = db.query_row(
                "SELECT COUNT(*) FROM local_thread_catalog WHERE host_id COLLATE BINARY = ?1 AND thread_id = ?2",
                (&host, thread_id), |row| row.get(0),
            )?;
            if count != 0 {
                anyhow::ensure!(count == 1 && catalog_path.is_none(), "Ambiguous local catalog thread");
                catalog_path = Some(path.clone());
            }
        }
    }
    let database = canonical_path.ok_or_else(|| anyhow::anyhow!("Local canonical thread was not found"))?;
    // catalog 作为 main，沿用已有 local-host 归属查询；分库只 ATTACH canonical。
    let mut db = open_sqlite_read_write(catalog_path.as_ref().unwrap_or(&database))?;
    let canonical_table = if catalog_path.as_ref().is_some_and(|path| path != &database) {
        db.execute("ATTACH DATABASE ?1 AS provider_canonical", [database.to_string_lossy().as_ref()])?;
        "provider_canonical.threads"
    } else {
        "main.threads"
    };
    // 一个连接负责两侧错误回滚；WAL 跨库提交不保证掉电时的整体原子性。
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let indexed_provider: String = tx.query_row(
        &format!("SELECT model_provider FROM {canonical_table} WHERE id = ?1"),
        [thread_id], |row| row.get(0),
    )?;
    anyhow::ensure!(indexed_provider == source_provider, "Canonical thread source provider changed");
    let mut catalog_host = None;
    let mut catalog_needs_update = false;
    if has_table(&tx, "local_thread_catalog")?
        && let Some(host) = local_catalog_host_id(&tx)?
    {
        let provider: Option<String> = tx.query_row(
            "SELECT model_provider FROM local_thread_catalog WHERE host_id COLLATE BINARY = ?1 AND thread_id = ?2",
            (&host, thread_id), |row| row.get(0),
        ).optional()?;
        if let Some(provider) = provider {
            anyhow::ensure!(
                provider == source_provider || provider == target_provider,
                "Local catalog provider conflicts with source and target"
            );
            catalog_needs_update = provider != target_provider;
            catalog_host = Some(host);
        }
    }
    anyhow::ensure!(
        catalog_path.is_none() || catalog_host.is_some(),
        "Local catalog thread changed during preparation"
    );
    revalidate_provider_sync_target_snapshot(&config_path, Some(target_provider), &snapshot)
        .map_err(anyhow::Error::msg)?;
    if source_provider == target_provider {
        return Ok(json!({
            "status": "ok", "host_id": "local", "thread_id": thread_id,
            "source_provider": source_provider, "target_provider": target_provider,
            "changed": false, "sqlite_rows_updated": 0, "backup_path": null,
        }));
    }

    let mut changes = vec![json!({
        "database": fs::canonicalize(&database)?,
        "table": "threads", "keys": {"id": thread_id},
        "before": {"model_provider": source_provider},
        "after": {"model_provider": target_provider},
    })];
    if catalog_needs_update && let Some(host) = &catalog_host {
        changes.push(json!({
            "database": fs::canonicalize(catalog_path.as_ref().unwrap_or(&database))?,
            "table": "local_thread_catalog", "keys": {"host_id": host, "thread_id": thread_id},
            "before": {"model_provider": source_provider},
            "after": {"model_provider": target_provider},
        }));
    }
    let backup_root = home.join("backups_state/thread-provider-prepare");
    crate::backup::private_directory(&backup_root, false)?;
    let backup_path = backup_root.join(format!("{}.json", uuid::Uuid::new_v4()));
    let backup = json!({
        "version": 1, "operation": "thread-provider-prepare",
        "changes": changes,
    });
    let mut file = crate::backup::new_private_file(&backup_path)?;
    file.write_all(&serde_json::to_vec_pretty(&backup)?)?;
    file.sync_all()?;
    drop(file);
    crate::backup::sync_directory(&backup_root)?;

    let update = (|| -> anyhow::Result<usize> {
        let mut rows = tx.execute(
            &format!("UPDATE {canonical_table} SET model_provider = ?1 WHERE id = ?2 AND model_provider = ?3"),
            (target_provider, thread_id, source_provider),
        )?;
        anyhow::ensure!(rows == 1, "Canonical thread provider CAS conflict");
        if catalog_needs_update && let Some(host) = &catalog_host {
            let changed = tx.execute(
                "UPDATE local_thread_catalog SET model_provider = ?1 WHERE host_id COLLATE BINARY = ?2 AND thread_id = ?3 AND model_provider = ?4",
                (target_provider, host, thread_id, source_provider),
            )?;
            anyhow::ensure!(changed == 1, "Local catalog provider CAS conflict");
            rows += changed;
        }
        revalidate_provider_sync_target_snapshot(&config_path, Some(target_provider), &snapshot)
            .map_err(anyhow::Error::msg)?;
        Ok(rows)
    })();
    let rows = match update {
        Ok(rows) => rows,
        Err(error) => {
            tx.rollback()?;
            anyhow::bail!("{error}; preparation rolled back; backup: {}", backup_path.display());
        }
    };
    tx.commit().map_err(|error| anyhow::anyhow!(
        "Thread provider preparation commit failed: {error}; backup: {}", backup_path.display()
    ))?;
    // 清理不属于事务；不能将已经提交的供应商变更误报为失败。
    let mut backup_retention_warnings = Vec::new();
    let prune = (|| -> anyhow::Result<()> {
        let mut previous_backups = Vec::new();
        for entry in fs::read_dir(&backup_root)? {
            let entry = entry?;
            let path = entry.path();
            if path == backup_path || !entry.file_type()?.is_file()
                || path.extension().and_then(|ext| ext.to_str()) != Some("json")
                || !path.file_stem().and_then(|stem| stem.to_str())
                    .is_some_and(|stem| uuid::Uuid::parse_str(stem).is_ok())
            {
                continue;
            }
            let value: Value = match serde_json::from_slice(&fs::read(&path)?) {
                Ok(value) => value,
                Err(error) => {
                    backup_retention_warnings.push(format!("Invalid backup {}: {error}", path.display()));
                    continue;
                }
            };
            if value.get("version").and_then(Value::as_u64) == Some(1)
                && value.get("operation").and_then(Value::as_str) == Some("thread-provider-prepare")
            {
                previous_backups.push((entry.metadata()?.modified()?, path));
            }
        }
        previous_backups.sort_unstable_by(|a, b| b.cmp(a));
        for (_, path) in previous_backups.into_iter().skip(THREAD_PROVIDER_BACKUP_KEEP_COUNT - 1) {
            fs::remove_file(&path)
                .map_err(|error| anyhow::anyhow!("Cannot remove backup {}: {error}", path.display()))?;
        }
        Ok(())
    })();
    if let Err(error) = prune {
        backup_retention_warnings.push(format!("Backup retention failed: {error:#}"));
    }
    Ok(json!({
        "status": "ok", "host_id": "local", "thread_id": thread_id,
        "source_provider": source_provider, "target_provider": target_provider,
        "changed": true, "sqlite_rows_updated": rows, "backup_path": backup_path,
        "backup_retention_warnings": backup_retention_warnings,
    }))
}

/// issue #240：只审计、不写盘的预览。
///
/// 用户报「修复历史会话后会话从列表消失」时，需要先看到「这次会动到多少条记录、
/// 备份在哪」，再决定要不要真的执行。这里刻意不做任何写入：不开锁、不改
/// rollout、不碰 sqlite，只复用审计函数统计受影响范围。
///
/// 返回值里的 `backup_root` 是执行同步时备份会落到的目录，供 UI 提示用户保留。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderSyncDryRunPreview {
    pub target_provider: String,
    pub audit: ProviderSyncAudit,
    pub backup_root: PathBuf,
}

pub fn preview_provider_sync(
    codex_home: Option<&Path>,
) -> anyhow::Result<ProviderSyncDryRunPreview> {
    let home = codex_home
        .map(Path::to_path_buf)
        .unwrap_or_else(default_codex_home_dir);
    let config_path = home.join("config.toml");
    let target_provider = match resolve_provider_sync_target_snapshot(&config_path, None) {
        Ok(snapshot) => snapshot.target_provider,
        // 预览不该因为目标解析失败就报错——那会让用户在真正执行前拿不到审计信息。
        // 退回默认 provider，只影响展示。
        Err(_) => DEFAULT_PROVIDER.to_string(),
    };
    let sqlite_paths = provider_sync_db_paths(&home);
    let audit = match audit_provider_sync_state(&home, &sqlite_paths) {
        Ok(audit) => audit,
        Err(error) => {
            let _ = codex_plus_core::diagnostic_log::append_diagnostic_log(
                "provider_sync.preview_audit_failed",
                json!({ "error": error.to_string() }),
            );
            ProviderSyncAudit::default()
        }
    };
    Ok(ProviderSyncDryRunPreview {
        target_provider,
        audit,
        backup_root: home.join("backups_state/provider-sync"),
    })
}

pub fn remote_control_session_recovery_candidate_exists(
    codex_home: Option<&Path>,
    thread_id: &str,
) -> anyhow::Result<bool> {
    let thread_id = thread_id.trim();
    if thread_id.is_empty() || thread_id.len() > 128 {
        return Ok(false);
    }
    let home = codex_home
        .map(Path::to_path_buf)
        .unwrap_or_else(default_codex_home_dir);
    let minimum_created_at = now_secs() as i64 - REMOTE_CONTROL_CREATION_WINDOW_SECS;
    for path in provider_sync_db_paths(&home) {
        if !path.exists() {
            continue;
        }
        let db = open_sqlite_read_only(&path)?;
        let columns = table_columns(&db, "threads")?;
        if !columns.contains("id") || !columns.contains("model_provider") {
            continue;
        }
        let archived_expr = if columns.contains("archived") {
            "COALESCE(archived, 0)"
        } else {
            "0"
        };
        let created_expr = if columns.contains("created_at_ms") {
            "CAST(COALESCE(created_at_ms, 0) / 1000 AS INTEGER)"
        } else if columns.contains("created_at") {
            "CAST(COALESCE(created_at, 0) AS INTEGER)"
        } else {
            continue;
        };
        let sql = format!(
            "SELECT 1 FROM threads WHERE id = ?1 AND model_provider = ?2 AND {archived_expr} = 0 AND {created_expr} >= ?3 LIMIT 1"
        );
        if db
            .query_row(
                &sql,
                (thread_id, DEFAULT_PROVIDER, minimum_created_at),
                |_| Ok(()),
            )
            .optional()?
            .is_some()
        {
            return Ok(true);
        }
    }
    Ok(false)
}

pub fn run_remote_control_session_catalog_recovery_for_thread_with_target(
    codex_home: Option<&Path>,
    thread_id: &str,
    target_provider: &str,
) -> ProviderSyncResult {
    let thread_id = thread_id.trim();
    if thread_id.is_empty() || thread_id.len() > 128 {
        return result(
            ProviderSyncStatus::Skipped,
            "Remote Control session recovery requires a valid thread id",
            DEFAULT_PROVIDER,
            None,
            0,
            0,
        );
    }
    let target_provider = target_provider.trim();
    if target_provider.is_empty() || target_provider == DEFAULT_PROVIDER {
        return result(
            ProviderSyncStatus::Skipped,
            "Remote Control session recovery requires a non-openai target provider",
            target_provider,
            None,
            0,
            0,
        );
    }
    let home = codex_home
        .map(Path::to_path_buf)
        .unwrap_or_else(default_codex_home_dir);
    let lock_dir = home.join("tmp/provider-sync.lock");
    let _lock_guard = match acquire_lock(&lock_dir) {
        Ok(guard) => guard,
        Err(_) => {
            return result(
                ProviderSyncStatus::Skipped,
                format!("Provider sync lock exists: {}", lock_dir.to_string_lossy()),
                target_provider,
                None,
                0,
                0,
            );
        }
    };
    if let Some(blocked) = pending_recovery_result(&home, target_provider) {
        return blocked;
    }
    let recovery = run_remote_control_catalog_recovery(&home, thread_id, target_provider);
    recovery.unwrap_or_else(|error| {
        result(
            ProviderSyncStatus::Skipped,
            format!("Remote Control session catalog recovery skipped: {error}"),
            target_provider,
            None,
            0,
            0,
        )
    })
}

pub fn run_remote_control_session_finalization_for_thread_with_target(
    codex_home: Option<&Path>,
    thread_id: &str,
    target_provider: &str,
) -> ProviderSyncResult {
    let thread_id = thread_id.trim();
    let target_provider = target_provider.trim();
    if thread_id.is_empty()
        || thread_id.len() > 128
        || target_provider.is_empty()
        || target_provider == DEFAULT_PROVIDER
    {
        return result(
            ProviderSyncStatus::Skipped,
            "Remote Control session finalization requires a thread id and target provider",
            target_provider,
            None,
            0,
            0,
        );
    }
    let home = codex_home
        .map(Path::to_path_buf)
        .unwrap_or_else(default_codex_home_dir);
    let lock_dir = home.join("tmp/provider-sync.lock");
    let _lock_guard = match acquire_lock(&lock_dir) {
        Ok(guard) => guard,
        Err(_) => {
            return result(
                ProviderSyncStatus::Skipped,
                format!("Provider sync lock exists: {}", lock_dir.to_string_lossy()),
                target_provider,
                None,
                0,
                0,
            );
        }
    };
    if let Some(blocked) = pending_recovery_result(&home, target_provider) {
        return blocked;
    }
    let recovery = (|| -> anyhow::Result<ProviderSyncResult> {
        let mut writers = SessionWriterLocks::acquire(&home)?;
        writers.lock_thread(thread_id)?;
        let scope = RemoteControlScope::load(&home, thread_id, target_provider)?;
        if scope.active.is_empty() {
            anyhow::ensure!(
                !scope.ignored.is_empty(),
                "waiting for the registered thread"
            );
            let reason = if scope.ignored.values().all(|row| row.archived) {
                "Remote Control session finalization ignored an archived thread"
            } else {
                "Remote Control session finalization ignored a thread owned by another provider"
            };
            return Ok(result(
                ProviderSyncStatus::Synced,
                reason,
                target_provider,
                None,
                0,
                0,
            ));
        }
        finalize_remote_rollout(&home, thread_id, target_provider, scope)
    })();
    recovery.unwrap_or_else(|error| {
        result(
            ProviderSyncStatus::Skipped,
            format!("Remote Control session finalization skipped: {error}"),
            target_provider,
            None,
            0,
            0,
        )
    })
}

fn finalize_remote_rollout(
    home: &Path,
    thread_id: &str,
    target: &str,
    scope: RemoteControlScope,
) -> anyhow::Result<ProviderSyncResult> {
    let path = scope.active_rollout(home)?;
    let (plan, rewrite) = scan_remote_rollout(home, &path, thread_id, target)?;
    let mut expected = scope.clone();
    for row in expected.active.values_mut() {
        row.provider = target.to_owned();
    }
    let thread_ids = HashSet::from([thread_id.to_owned()]);
    let aligned = || -> anyhow::Result<bool> {
        let current = RemoteControlScope::load(home, thread_id, target)?;
        Ok(current == expected
            && current.active_rollout(home)? == path
            && remote_catalog_aligned(home, &current.paths, target, thread_id)?)
    };
    if !rewrite && aligned()? && rollout_hash(&path)? == plan.original_sha256 {
        return Ok(result(
            ProviderSyncStatus::Synced,
            "Remote Control session finalization already complete",
            target,
            None,
            0,
            0,
        ));
    }
    let intent = plan_rollout_journal(&plan, target)?.ok_or_else(|| {
        anyhow::anyhow!("rollout changed while preparing remote control recovery")
    })?;
    let expected_hash = intent.after_sha256.clone();
    let mut snapshots = Vec::new();
    for db_path in &scope.paths {
        snapshots.push((
            db_path.clone(),
            SqliteSnapshot::capture(&open_sqlite_read_only(db_path)?)?,
        ));
    }
    let plans = if rewrite {
        std::slice::from_ref(&plan)
    } else {
        &[]
    };
    let backup = create_bulk_backup(home, target, plans, &scope.paths)?;
    let mut journal = SyncJournal::new(&backup)?;
    for (db_path, snapshot) in snapshots {
        journal.expect_database(db_path, snapshot);
    }
    let mut file_changed = false;
    let applied = (|| -> anyhow::Result<SqliteUpdateCounts> {
        anyhow::ensure!(
            RemoteControlScope::load(home, thread_id, target)? == scope
                && scope.active_rollout(home)? == path,
            "remote control registration changed during backup"
        );
        if rewrite {
            let plans = journal.prepare_rollouts(vec![intent])?;
            if !rewrite_bulk_session_plan(&plans[0], target)? {
                file_changed = true;
                journal.mark_rollouts_applied(&[])?;
                anyhow::bail!("remote control rollout changed during backup");
            }
            restore_file_mtime(&path, plan.original_mtime);
            journal.mark_rollouts_applied(std::slice::from_ref(&path))?;
        }
        if rollout_hash(&path)? != expected_hash {
            file_changed = true;
            anyhow::bail!("remote control rollout changed before updating indexes");
        }
        let repairs = repair_missing_local_thread_catalog_rows_filtered(
            home,
            &scope.paths,
            target,
            Some(&thread_ids),
            &HashSet::new(),
            false,
            Some(&mut journal),
        )?;
        let mut counts =
            apply_remote_control_recovery_sqlite_updates(&scope, target, thread_id, &mut journal)?;
        counts.catalog_insert_rows = repairs.inserted_rows;
        counts.catalog_remove_rows = repairs.removed_rows;
        anyhow::ensure!(
            aligned()?,
            "remote control databases did not reach the planned state"
        );
        if rollout_hash(&path)? != expected_hash {
            file_changed = true;
            anyhow::bail!("remote control rollout changed before commit");
        }
        journal.complete()?;
        Ok(counts)
    })();
    let mut outcome = match applied {
        Ok(counts) => {
            let mut synced = result(
                ProviderSyncStatus::Synced,
                "Remote Control session finalization complete",
                target,
                Some(backup),
                usize::from(rewrite),
                counts.total(),
            );
            synced.sqlite_provider_rows_updated = counts.provider_rows;
            synced.sqlite_catalog_rows_inserted = counts.catalog_insert_rows;
            synced.sqlite_catalog_rows_removed = counts.catalog_remove_rows;
            if let Err(error) = prune_backups(home) {
                synced
                    .recovery_errors
                    .push(format!("backup retention warning: {error:#}"));
            }
            synced
        }
        Err(error) => {
            let errors = journal.rollback();
            let status = if errors.is_empty() {
                ProviderSyncStatus::Skipped
            } else {
                ProviderSyncStatus::PartialFailure
            };
            let mut deferred = result(
                status,
                format!("Remote Control session finalization deferred: {error:#}"),
                target,
                Some(backup),
                journal.remaining_rollouts(),
                journal
                    .outcomes()
                    .iter()
                    .map(|outcome| outcome.remaining_rows)
                    .sum(),
            );
            if file_changed || is_locked_anyhow_error(&error) {
                deferred.skipped_locked_rollout_files.push(path);
            }
            deferred.recovery_errors = errors;
            deferred
        }
    };
    outcome.recovery_journal_path = Some(journal.path().to_owned());
    outcome.database_outcomes = journal.outcomes();
    Ok(outcome)
}

fn run_remote_control_catalog_recovery(
    home: &Path,
    thread_id: &str,
    target_provider: &str,
) -> anyhow::Result<ProviderSyncResult> {
    let scope = RemoteControlScope::load(home, thread_id, target_provider)?;
    if scope.active.is_empty()
        || remote_catalog_aligned(home, &scope.paths, target_provider, thread_id)?
    {
        return Ok(result(
            ProviderSyncStatus::Synced,
            "Remote Control session catalog already up to date",
            target_provider,
            None,
            0,
            0,
        ));
    }

    if scope.active.len() > 1 || !scope.ignored.is_empty() {
        scope.active_rollout(home)?;
    }
    let catalog_repairs = repair_missing_local_thread_catalog_rows_for_threads(
        home,
        &scope.paths,
        target_provider,
        &HashSet::from([thread_id.to_owned()]),
    )?;
    let mut provider_rows = 0;
    for path in &scope.paths {
        let mut db = open_sqlite_read_write(path)?;
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        anyhow::ensure!(
            remote_registration(&tx, thread_id)?.as_ref() == scope.active.get(path),
            "remote control registration changed before catalog update"
        );
        provider_rows += update_remote_catalog(&tx, target_provider, thread_id)?;
        tx.commit()?;
    }
    anyhow::ensure!(
        remote_catalog_aligned(home, &scope.paths, target_provider, thread_id)?,
        "remote control catalog did not reach the planned state"
    );
    let mut synced = result(
        ProviderSyncStatus::Synced,
        "Remote Control session catalog recovery complete",
        target_provider,
        None,
        0,
        provider_rows + catalog_repairs.total(),
    );
    synced.sqlite_provider_rows_updated = provider_rows;
    synced.sqlite_catalog_rows_inserted = catalog_repairs.inserted_rows;
    synced.sqlite_catalog_rows_removed = catalog_repairs.removed_rows;
    Ok(synced)
}

pub fn run_provider_sync_with_target(
    codex_home: Option<&Path>,
    explicit_target_provider: Option<&str>,
) -> ProviderSyncResult {
    run_provider_sync_with_target_and_progress(codex_home, explicit_target_provider, |_| {})
}

pub fn run_provider_sync_with_target_and_progress(
    codex_home: Option<&Path>,
    explicit_target_provider: Option<&str>,
    report_progress: impl FnMut(ProviderSyncProgress),
) -> ProviderSyncResult {
    let require_stopped_app = codex_home.is_none();
    let home = codex_home
        .map(Path::to_path_buf)
        .unwrap_or_else(default_codex_home_dir);
    run_provider_sync_with_target_in_home(
        home,
        explicit_target_provider,
        require_stopped_app,
        SyncScope::Full,
        || {},
        report_progress,
    )
}

fn run_provider_sync_with_target_in_home<BeforeFirstWrite, ReportProgress>(
    home: PathBuf,
    explicit_target_provider: Option<&str>,
    require_stopped_app: bool,
    scope: SyncScope,
    before_first_write: BeforeFirstWrite,
    mut report_progress: ReportProgress,
) -> ProviderSyncResult
where
    BeforeFirstWrite: FnOnce(),
    ReportProgress: FnMut(ProviderSyncProgress),
{
    if !home.exists() {
        return result(
            ProviderSyncStatus::Skipped,
            format!("Codex home not found: {}", home.to_string_lossy()),
            DEFAULT_PROVIDER,
            None,
            0,
            0,
        );
    }
    let config_path = home.join("config.toml");
    let target_snapshot =
        match resolve_provider_sync_target_snapshot(&config_path, explicit_target_provider) {
            Ok(snapshot) => snapshot,
            Err(message) => {
                return result(
                    ProviderSyncStatus::Skipped,
                    message,
                    &safe_explicit_target_provider(explicit_target_provider),
                    None,
                    0,
                    0,
                );
            }
        };
    let target_provider = target_snapshot.target_provider.clone();
    if require_stopped_app {
        let running_processes =
            codex_plus_core::watcher::find_session_index_cleanup_blocking_processes();
        if !running_processes.is_empty() {
            return result(
                ProviderSyncStatus::Skipped,
                format!(
                    "Codex App / ChatGPT 仍在运行（进程：{}）；请完全退出 App 后再修复历史会话",
                    running_processes
                        .iter()
                        .map(u32::to_string)
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
                &target_provider,
                None,
                0,
                0,
            );
        }
    }
    let lock_dir = home.join("tmp/provider-sync.lock");
    let _lock_guard = match acquire_lock(&lock_dir) {
        Ok(guard) => guard,
        Err(_) => {
            return result(
                ProviderSyncStatus::Skipped,
                format!("Provider sync lock exists: {}", lock_dir.to_string_lossy()),
                &target_provider,
                None,
                0,
                0,
            );
        }
    };
    if let Some(blocked) = pending_recovery_result(&home, &target_provider) {
        return blocked;
    }
    let mut failure_result: Option<ProviderSyncResult> = None;
    let sync_result = (|| -> anyhow::Result<ProviderSyncResult> {
        let sqlite_paths = provider_sync_db_paths(&home);
        let mut databases = HashMap::new();
        for path in &sqlite_paths {
            if path.try_exists()? {
                databases.insert(path.clone(), SqliteSnapshot::capture(&open_sqlite_read_only(path)?)?);
            }
        }
        let thread_kinds = sqlite_provider_sync_thread_kinds(&sqlite_paths)?;
        let repair_audit = match audit_provider_sync_state(&home, &sqlite_paths) {
            Ok(audit) => audit,
            Err(error) => {
                let _ = codex_plus_core::diagnostic_log::append_diagnostic_log(
                    "provider_sync.repair_audit_failed",
                    json!({
                        "error": error.to_string(),
                        "backup_root": home
                            .join("backups_state/provider-sync")
                            .to_string_lossy(),
                    }),
                );
                ProviderSyncAudit::default()
            }
        };
        let mut scan = scan_bulk_session_rewrites(
            &home,
            &target_provider,
            &thread_kinds.subagent_thread_ids,
            &thread_kinds.explicit_user_thread_ids,
            &mut report_progress,
            scope,
        )?;
        let mut writer_locks = SessionWriterLocks::acquire(&home)?;
        let mut cwd_by_thread_id = plan_bulk_sessions(
            &home,
            &target_provider,
            &mut scan,
            &databases,
            &mut writer_locks,
        );
        let BulkSessionScan {
            source_threads,
            source_stamps,
            rewrite_plans,
            skipped_locked_rollout_files: mut scanned_skipped_rollout_files,
            encrypted_content_counts,
            subagent_thread_ids: scanned_subagent_thread_ids,
            thread_ids_with_user_events,
            mut skipped_threads,
            total_rollout_files,
            rollout_files_already_on_target: scanned_already_on_target,
            ..
        } = scan;
        // issue #982：扫描已经逐个读过这些文件，这里直接复用其结果，不再二次读盘。
        let mut repair_audit = repair_audit;
        repair_audit.scanned_rollout_files = total_rollout_files;
        repair_audit.rollout_files_already_on_target = scanned_already_on_target;
        let mut subagent_thread_ids = thread_kinds.subagent_thread_ids;
        subagent_thread_ids.extend(scanned_subagent_thread_ids);
        // Don't schedule a backup solely for rows that startup deliberately deferred.
        if scope == SyncScope::Startup {
            subagent_thread_ids.extend(skipped_threads.iter().cloned());
        }
        let encrypted_content_warning =
            build_encrypted_content_warning(&encrypted_content_counts, &target_provider);
        report_provider_sync_progress(
            &mut report_progress,
            ProviderSyncProgressPhase::Planning,
            total_rollout_files,
            total_rollout_files,
            rewrite_plans.len(),
            0,
            scanned_skipped_rollout_files.len(),
        );
        let projectless_thread_ids =
            load_projectless_thread_ids(&home.join(".codex-global-state.json"))?;
        cwd_by_thread_id.retain(|thread_id, _| !projectless_thread_ids.contains(thread_id));
        let sqlite_update_count = count_sqlite_updates_for_paths(
            &sqlite_paths,
            &target_provider,
            &thread_ids_with_user_events,
            &cwd_by_thread_id,
            &subagent_thread_ids,
        )?;
        let catalog_repair_count =
            count_local_thread_catalog_repairs(&home, &sqlite_paths, &target_provider)?;
        let global_state_update_count =
            count_global_state_updates(&home.join(".codex-global-state.json"))?;
        // issue #240：待补建的 canonical 行也算「有活要干」，否则会被下面这条
        // 「already up to date」短路掉，明明缺行却不修。
        let canonical_rebuild_count =
            collect_rebuildable_canonical_threads(&home, &sqlite_paths, &target_provider)?.len();
        if rewrite_plans.is_empty()
            && sqlite_update_count == 0
            && catalog_repair_count == 0
            && global_state_update_count == 0
            && canonical_rebuild_count == 0
        {
            revalidate_provider_sync_target_snapshot(
                &config_path,
                explicit_target_provider,
                &target_snapshot,
            )
            .map_err(anyhow::Error::msg)?;
            let mut synced = result(
                ProviderSyncStatus::Synced,
                "Provider sync already up to date",
                &target_provider,
                None,
                0,
                0,
            );
            synced.skipped_locked_rollout_files = scanned_skipped_rollout_files;
            synced.encrypted_content_warning = encrypted_content_warning;
            synced.repair_audit = repair_audit;
            synced.message =
                provider_sync_message_with_audit(&synced.message, &synced.repair_audit);
            report_provider_sync_progress(
                &mut report_progress,
                ProviderSyncProgressPhase::Complete,
                total_rollout_files,
                total_rollout_files,
                0,
                0,
                synced.skipped_locked_rollout_files.len(),
            );
            return Ok(synced);
        }
        before_first_write();
        revalidate_provider_sync_target_snapshot(
            &config_path,
            explicit_target_provider,
            &target_snapshot,
        )
        .map_err(anyhow::Error::msg)?;
        report_provider_sync_progress(
            &mut report_progress,
            ProviderSyncProgressPhase::BackingUp,
            total_rollout_files,
            total_rollout_files,
            rewrite_plans.len(),
            0,
            scanned_skipped_rollout_files.len(),
        );
        let backup_dir = create_bulk_backup(&home, &target_provider, &rewrite_plans, &sqlite_paths)?;
        failure_result = Some(result(
            ProviderSyncStatus::Failed,
            "Provider sync failed after backup",
            &target_provider,
            Some(backup_dir.clone()),
            0,
            0,
        ));
        // 变动线程整轮排除，包括同一逻辑会话的其他分片、侧栏修复和主表补建。
        let locked = scanned_skipped_rollout_files.iter().collect::<HashSet<_>>();
        let original_paths = databases.keys().cloned().collect::<HashSet<_>>();
        let mut snapshots = Vec::with_capacity(databases.len());
        for (path, original) in databases {
            let current = SqliteSnapshot::capture(&open_sqlite_read_only(&path)?)?;
            skipped_threads.extend(original.changed_threads(&current));
            if !locked.is_empty() {
                // 被占用的续接文件无法读头。物理 UUID 不一定是需要跳过的逻辑 ID。
                for (id, raw) in current.registered_rollouts() {
                    if rollout_path_candidates(&home, raw).iter().any(|path| {
                        locked.contains(path)
                            || rollout::alternate_compression_path(path)
                                .is_some_and(|alternate| locked.contains(&alternate))
                    }) {
                        skipped_threads.insert(id.to_owned());
                    }
                }
            }
            snapshots.push((path, current));
        }
        let source_changed = |path: &Path| {
            source_stamps.get(path) != fs::metadata(path).ok()
                .map(|meta| (meta.len(), meta.modified().ok())).as_ref()
        };
        for (path, id) in &source_threads {
            if source_changed(path) {
                skipped_threads.insert(id.clone());
            }
        }
        for path in &scanned_skipped_rollout_files {
            if let Some(id) = source_threads.get(path) {
                skipped_threads.insert(id.clone());
            }
        }
        for (path, id) in &source_threads {
            if skipped_threads.contains(id) {
                scanned_skipped_rollout_files.push(path.clone());
            }
        }
        let mut rollout_journal = Vec::new();
        for plan in &rewrite_plans {
            if source_threads.get(&plan.path).is_some_and(|id| skipped_threads.contains(id)) {
                continue;
            }
            // 规划之后才被独占打开的 rollout 与重写阶段一样按逻辑会话延期。
            match plan_rollout_journal(plan, &target_provider) {
                Ok(Some(entry)) => {
                    rollout_journal.push(entry);
                }
                Ok(None) => scanned_skipped_rollout_files.push(plan.path.clone()),
                Err(error) if is_locked_io_error(&error) => {
                    scanned_skipped_rollout_files.push(plan.path.clone());
                }
                Err(error) => return Err(error.into()),
            }
        }
        for path in &scanned_skipped_rollout_files {
            if let Some(id) = source_threads.get(path) {
                skipped_threads.insert(id.clone());
            }
        }
        rollout_journal.retain(|entry| {
            !source_threads.get(&entry.path).is_some_and(|id| skipped_threads.contains(id))
        });
        scanned_skipped_rollout_files.sort();
        scanned_skipped_rollout_files.dedup();
        // 只读复核失败尚未产生会话变更，不应留下阻塞后续维护的空恢复作业。
        let mut journal = SyncJournal::new(&backup_dir)?;
        failure_result.as_mut().unwrap().recovery_journal_path = Some(journal.path().to_path_buf());
        for (path, snapshot) in snapshots {
            journal.expect_database(path, snapshot);
        }
        let eligible_rewrite_plans = journal.prepare_rollouts(rollout_journal)?;
        let (mut applied, rewrite_result) = apply_bulk_session_rewrite_plans(
            eligible_rewrite_plans,
            &source_threads,
            &target_provider,
            total_rollout_files,
            scanned_skipped_rollout_files.len(),
            &mut report_progress,
        );
        let apply_result = (|| -> anyhow::Result<(SqliteUpdateCounts, usize)> {
            // 失败时同样只补偿确实替换过的分片，避免将未写入的外部变更误判为恢复冲突。
            let recorded = journal.mark_rollouts_applied(applied.changes.keys());
            rewrite_result?;
            recorded?;
            report_provider_sync_progress(
                &mut report_progress,
                ProviderSyncProgressPhase::UpdatingIndexes,
                total_rollout_files,
                total_rollout_files,
                rewrite_plans.len(),
                applied.changes.len(),
                scanned_skipped_rollout_files.len() + applied.skipped_locked_rollout_files.len(),
            );
            for path in &applied.skipped_locked_rollout_files {
                if let Some(id) = source_threads.get(path) {
                    skipped_threads.insert(id.clone());
                }
            }
            let current_paths = provider_sync_db_paths(&home).into_iter()
                .filter(|path| path.is_file()).collect::<HashSet<_>>();
            anyhow::ensure!(current_paths == original_paths, "SQLite databases changed during sync");
            defer_new_rollouts(
                &home,
                &source_stamps,
                &source_threads,
                &mut skipped_threads,
                &mut scanned_skipped_rollout_files,
            )?;
            for (path, id) in &source_threads {
                if !applied.changes.contains_key(path) && source_changed(path) {
                    skipped_threads.insert(id.clone());
                }
            }
            // 同一逻辑会话可能已有部分分片完成替换。先按日志恢复，再让其他会话提交。
            let skipped_paths = source_threads.iter()
                .filter(|(_, id)| skipped_threads.contains(*id))
                .map(|(path, _)| path.clone())
                .collect::<HashSet<_>>();
            if applied.changes.keys().any(|path| skipped_paths.contains(path)) {
                journal.restore_skipped_rollouts(&skipped_paths)?;
                applied.changes.retain(|path, _| !skipped_paths.contains(path));
            }
            scanned_skipped_rollout_files.extend(skipped_paths);
            scanned_skipped_rollout_files.sort();
            scanned_skipped_rollout_files.dedup();
            for (path, expected) in &applied.changes {
                anyhow::ensure!(
                    rollout_hash(path)? == *expected,
                    "rollout changed before updating indexes"
                );
            }
            subagent_thread_ids.extend(skipped_threads.iter().cloned());
            let sqlite_updates = apply_sqlite_update_for_paths(
                &sqlite_paths,
                &target_provider,
                &thread_ids_with_user_events,
                &cwd_by_thread_id,
                &subagent_thread_ids,
                Some(&mut journal),
            )?;
            let mut sqlite_updates = sqlite_updates;
            let catalog_repairs = repair_missing_local_thread_catalog_rows(
                &home,
                &sqlite_paths,
                &target_provider,
                &skipped_threads,
                Some(&mut journal),
            )?;
            sqlite_updates.catalog_insert_rows = catalog_repairs.inserted_rows;
            sqlite_updates.catalog_remove_rows = catalog_repairs.removed_rows;
            // issue #240：canonical `threads` 行缺失时补建。
            //
            // 只 INSERT，不 UPDATE、不 DELETE。用户报「修复后会话从列表消失」，
            // 而列表读的是 canonical `threads`；这里补上「rollout 还在、但
            // threads 行没了」的会话，属纯增量加固。
            sqlite_updates.thread_rows_rebuilt = rebuild_missing_canonical_thread_rows(
                &home,
                &sqlite_paths,
                &target_provider,
                &skipped_threads,
                Some(&mut journal),
            )?;
            let updated_workspace_roots =
                apply_global_state_update(&home.join(".codex-global-state.json"), &mut journal)?;
            journal.complete()?;
            Ok((sqlite_updates, updated_workspace_roots))
        })();
        let (sqlite_updates, updated_workspace_roots) = match apply_result {
            Ok(counts) => counts,
            Err(err) => {
                report_provider_sync_progress(
                    &mut report_progress,
                    ProviderSyncProgressPhase::RollingBack,
                    total_rollout_files,
                    total_rollout_files,
                    rewrite_plans.len(),
                    applied.changes.len(),
                    scanned_skipped_rollout_files.len()
                        + applied.skipped_locked_rollout_files.len(),
                );
                let recovery_errors = journal.rollback();
                let remaining_rollouts = journal.remaining_rollouts();
                let outcomes = journal.outcomes();
                let remaining_rows = outcomes.iter().map(|out| out.remaining_rows).sum();
                let mut failed = result(
                    if recovery_errors.is_empty() {
                        ProviderSyncStatus::Failed
                    } else {
                        ProviderSyncStatus::PartialFailure
                    },
                    format!("Provider sync failed: {err}"),
                    &target_provider,
                    Some(backup_dir.clone()),
                    remaining_rollouts,
                    remaining_rows,
                );
                failed.recovery_journal_path = Some(journal.path().to_path_buf());
                failed.recovery_errors = recovery_errors;
                failed.database_outcomes = outcomes;
                failed.skipped_locked_rollout_files = scanned_skipped_rollout_files.clone();
                failed
                    .skipped_locked_rollout_files
                    .extend(applied.skipped_locked_rollout_files.clone());
                failure_result = Some(failed);
                return Err(err);
            }
        };
        let mut synced = result(
            ProviderSyncStatus::Synced,
            "Provider sync complete",
            &target_provider,
            Some(backup_dir.clone()),
            applied.changes.len(),
            sqlite_updates.total(),
        );
        synced.skipped_locked_rollout_files = scanned_skipped_rollout_files;
        synced
            .skipped_locked_rollout_files
            .extend(applied.skipped_locked_rollout_files);
        synced.skipped_locked_rollout_files.sort();
        synced.skipped_locked_rollout_files.dedup();
        synced.sqlite_provider_rows_updated = sqlite_updates.provider_rows;
        synced.sqlite_user_event_rows_updated = sqlite_updates.user_event_rows;
        synced.sqlite_cwd_rows_updated = sqlite_updates.cwd_rows;
        synced.sqlite_catalog_rows_inserted = sqlite_updates.catalog_insert_rows;
        synced.sqlite_catalog_rows_removed = sqlite_updates.catalog_remove_rows;
        synced.updated_workspace_roots = updated_workspace_roots;
        synced.encrypted_content_warning = encrypted_content_warning;
        synced.repair_audit = repair_audit;
        synced.recovery_journal_path = Some(journal.path().to_path_buf());
        synced.database_outcomes = journal.outcomes();
        // 清理旧备份不是同步事务；失败不能触发已完成数据的回滚。
        if let Err(error) = prune_backups(&home) {
            synced
                .recovery_errors
                .push(format!("backup retention warning: {error:#}"));
        }
        synced.message = provider_sync_message_with_audit(&synced.message, &synced.repair_audit);
        report_provider_sync_progress(
            &mut report_progress,
            ProviderSyncProgressPhase::Complete,
            total_rollout_files,
            total_rollout_files,
            rewrite_plans.len(),
            applied.changes.len(),
            synced.skipped_locked_rollout_files.len(),
        );
        Ok(synced)
    })();
    sync_result.unwrap_or_else(|err| {
        if let Some(mut failed) = failure_result {
            if failed.message == "Provider sync failed after backup" {
                failed.message = format!("Provider sync failed: {err}");
            }
            return failed;
        }
        result(
            ProviderSyncStatus::Skipped,
            format!("Provider sync skipped: {err}"),
            &target_provider,
            None,
            0,
            0,
        )
    })
}

fn report_provider_sync_progress(
    report_progress: &mut dyn FnMut(ProviderSyncProgress),
    phase: ProviderSyncProgressPhase,
    total_rollout_files: usize,
    scanned_rollout_files: usize,
    planned_rewrite_files: usize,
    applied_rewrite_files: usize,
    skipped_locked_rollout_files: usize,
) {
    report_progress(ProviderSyncProgress {
        phase,
        total_rollout_files,
        scanned_rollout_files,
        planned_rewrite_files,
        applied_rewrite_files,
        skipped_locked_rollout_files,
    });
}

/// issue #240：补建缺失的 canonical `threads` 行（只 INSERT）。
///
/// 背景：列表读的是 `threads` 表，而同步此前只会删 `local_thread_catalog` 的投影行，
/// 从不重建 `threads`。一旦某会话只剩投影行，同步后它就彻底从列表消失。
///
/// 这里只处理「rollout 文件仍在」的记录——文件不在的会话即使补行也打不开，
/// 反而制造点开就报错的假条目；那部分留给审计报告，由用户决定怎么处理。
///
/// 安全性：按目标库实际存在的列构造 INSERT，且用 `INSERT OR IGNORE`，
/// 已存在的行不会被覆盖；任何一条失败都不影响其余会话。
fn rebuild_missing_canonical_thread_rows(
    home: &Path,
    sqlite_paths: &[PathBuf],
    target_provider: &str,
    skipped: &HashSet<String>,
    mut journal: Option<&mut SyncJournal>,
) -> anyhow::Result<usize> {
    let mut rebuilt = 0usize;
    for thread in collect_rebuildable_canonical_threads(home, sqlite_paths, target_provider)? {
        if skipped.contains(&thread.id) {
            continue;
        }
        for path in sqlite_paths {
            if !path.exists() {
                continue;
            }
            let Ok(mut db) = open_sqlite_read_write(path) else {
                continue;
            };
            let Ok(columns) = table_columns(&db, "threads") else {
                continue;
            };
            // 只往「本来就该有这些列」的库补行；列不全说明不是目标 schema，跳过。
            if !columns.contains("id") {
                continue;
            }
            let insert_columns = canonical_thread_insert_columns(&columns);
            if !insert_columns.contains(&"id") {
                continue;
            }
            let placeholders = std::iter::repeat_n("?", insert_columns.len())
                .collect::<Vec<_>>()
                .join(", ");
            let sql = format!(
                "INSERT OR IGNORE INTO threads ({}) VALUES ({})",
                insert_columns.join(", "),
                placeholders
            );
            let values = canonical_thread_insert_values(&insert_columns, &thread);
            let Ok(tx) = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate) else {
                continue;
            };
            let before = if journal.is_some() {
                Some(SqliteSnapshot::capture(&tx)?)
            } else {
                None
            };
            match tx.execute(&sql, params_from_iter(values)) {
                Ok(affected) => {
                    if let Some(journal) = journal.as_deref_mut() {
                        journal.commit(tx, before.unwrap(), path)?;
                        rebuilt += affected;
                    } else if tx.commit().is_ok() {
                        rebuilt += affected;
                    }
                }
                // 单条失败不影响其余会话；缺列/约束不符是预期内情况。
                Err(_) => continue,
            }
        }
    }
    Ok(rebuilt)
}

/// 找出「catalog 里有、canonical `threads` 里没有、但 rollout 还在」的用户会话。
///
/// 字段直接取自 `local_thread_catalog` 那一行：catalog-only 的会话在 `threads` 里
/// 本来就没有行，不能指望从 `threads` 扫描结果里拿到 title/cwd。
fn collect_rebuildable_canonical_threads(
    home: &Path,
    sqlite_paths: &[PathBuf],
    target_provider: &str,
) -> anyhow::Result<Vec<CatalogRepairThread>> {
    let mut canonical_thread_ids = HashSet::new();
    for path in sqlite_paths {
        canonical_thread_ids.extend(sqlite_table_ids(path, "threads", "id")?);
    }
    let tombstones = load_thread_tombstones(home);
    let mut candidates = HashMap::new();
    for path in sqlite_paths {
        for thread in catalog_only_threads_for_path(path, &canonical_thread_ids)? {
            if !tombstones.contains(&thread.id) {
                candidates.entry(thread.id.clone()).or_insert(thread);
            }
        }
    }
    if candidates.is_empty() {
        return Ok(Vec::new());
    }
    let owners = rollout::recorded_owners_in(
        home,
        codex_plus_core::codex_sqlite::codex_session_db_paths_from_home(home),
    )?;
    // 文件名是物理分片 ID，目录的 source_detail 可能为空、过期，甚至误指其他会话。
    let mut segments = HashMap::<String, Vec<(PathBuf, Option<String>)>>::new();
    for path in rollout_files(home)? {
        let Ok(Some(meta)) = rollout::header(&path) else {
            continue;
        };
        if candidates.contains_key(&meta.id) {
            segments
                .entry(meta.id)
                .or_default()
                .push((path, meta.history_base));
        }
    }
    let mut rebuildable = Vec::new();
    for (id, mut thread) in candidates {
        let Some(files) = segments.get(&id) else {
            continue;
        };
        let parents = files
            .iter()
            .filter_map(|(_, parent)| parent.as_deref())
            .collect::<HashSet<_>>();
        let mut leaves = files.iter().filter(|(path, _)| {
            rollout::physical_id(path)
                .is_none_or(|uuid| !parents.contains(uuid.to_string().as_str()))
        });
        let Some((path, _)) = leaves.next() else {
            continue;
        };
        if leaves.next().is_some() || owners.contains_key(&fs::canonicalize(path)?) {
            continue;
        }
        let Some(raw) = path.to_str() else { continue };
        thread.source_detail = raw.to_owned();
        thread.archived = path.starts_with(home.join("archived_sessions"));
        thread.model_provider = target_provider.to_owned();
        rebuildable.push(thread);
    }
    rebuildable.sort_by(|left, right| left.id.cmp(&right.id));
    Ok(rebuildable)
}

/// 读出某个库里「canonical `threads` 表没有对应行」的用户会话。
fn catalog_only_threads_for_path(
    path: &Path,
    canonical_thread_ids: &HashSet<String>,
) -> anyhow::Result<Vec<CatalogRepairThread>> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let db = open_sqlite_read_only(path)?;
    let columns = table_columns(&db, "local_thread_catalog")?;
    if !columns.contains("thread_id") {
        return Ok(Vec::new());
    }
    let source_kind = text_expr(&columns, "source_kind", "'cli'");
    let source_detail = text_expr(&columns, "source_detail", "''");
    let thread_source = text_expr(&columns, "thread_source", "NULL");
    let display_title = text_expr(&columns, "display_title", "''");
    let cwd = text_expr(&columns, "cwd", "''");
    let git_branch = text_expr(&columns, "git_branch", "NULL");
    let created_at = text_expr(&columns, "source_created_at", "0");
    let updated_at = text_expr(&columns, "source_updated_at", "0");
    let scope = local_catalog_scope(&db, &columns)?;
    let sql = format!(
        "SELECT thread_id, {display_title}, {created_at}, {updated_at}, {cwd}, \
         {source_kind}, {source_detail}, {git_branch}, {thread_source} \
         FROM local_thread_catalog WHERE COALESCE(thread_id, '') <> ''{scope}"
    );
    let mut stmt = db.prepare(&sql)?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1).unwrap_or_default(),
            row.get::<_, f64>(2).unwrap_or_default(),
            row.get::<_, f64>(3).unwrap_or_default(),
            row.get::<_, String>(4).unwrap_or_default(),
            row.get::<_, String>(5).unwrap_or_default(),
            row.get::<_, String>(6).unwrap_or_default(),
            row.get::<_, Option<String>>(7).unwrap_or(None),
            row.get::<_, Option<String>>(8).unwrap_or(None),
        ))
    })?;
    let mut threads = Vec::new();
    for row in rows {
        let (
            thread_id,
            display_title,
            source_created_at,
            source_updated_at,
            cwd,
            source_kind,
            source_detail,
            git_branch,
            thread_source,
        ) = row?;
        if canonical_thread_ids.contains(&thread_id) {
            continue;
        }
        // 子代理/非根线程不补：它们本来就不该出现在用户会话列表里。
        if thread_source_marks_non_root(thread_source.as_deref())
            || source_marks_non_root_agent(&source_kind)
        {
            continue;
        }
        threads.push(CatalogRepairThread {
            id: thread_id,
            display_title,
            source_created_at,
            source_updated_at,
            cwd,
            source_kind,
            source_detail,
            archived: false,
            model_provider: String::new(),
            git_branch,
            thread_source,
        });
    }
    Ok(threads)
}

/// 只挑选 `threads` 表真实拥有的列，缺列不补默认值（交给库自身约束）。
fn canonical_thread_insert_columns(columns: &HashSet<String>) -> Vec<&'static str> {
    [
        "id",
        "model_provider",
        "archived",
        "has_user_event",
        "cwd",
        "title",
        "rollout_path",
        "source",
        "created_at_ms",
        "updated_at_ms",
        "git_branch",
        "thread_source",
    ]
    .into_iter()
    .filter(|column| columns.contains(*column))
    .collect()
}

fn canonical_thread_insert_values(columns: &[&str], thread: &CatalogRepairThread) -> Vec<SqlValue> {
    columns
        .iter()
        .map(|column| match *column {
            "id" => SqlValue::Text(thread.id.clone()),
            "model_provider" => SqlValue::Text(thread.model_provider.clone()),
            "archived" => SqlValue::Integer(i64::from(thread.archived)),
            "has_user_event" => SqlValue::Integer(1),
            "cwd" => SqlValue::Text(thread.cwd.clone()),
            "title" => SqlValue::Text(thread.display_title.clone()),
            "rollout_path" => SqlValue::Text(thread.source_detail.clone()),
            "source" => SqlValue::Text(thread.source_kind.clone()),
            "created_at_ms" => SqlValue::Real(thread.source_created_at * 1000.0),
            "updated_at_ms" => SqlValue::Real(thread.source_updated_at * 1000.0),
            "git_branch" => thread
                .git_branch
                .clone()
                .map(SqlValue::Text)
                .unwrap_or(SqlValue::Null),
            "thread_source" => thread
                .thread_source
                .clone()
                .map(SqlValue::Text)
                .unwrap_or(SqlValue::Null),
            _ => SqlValue::Null,
        })
        .collect()
}

fn result(
    status: ProviderSyncStatus,
    message: impl Into<String>,
    target_provider: &str,
    backup_dir: Option<PathBuf>,
    changed_session_files: usize,
    sqlite_rows_updated: usize,
) -> ProviderSyncResult {
    ProviderSyncResult {
        status,
        message: message.into(),
        target_provider: target_provider.to_string(),
        backup_dir,
        changed_session_files,
        skipped_locked_rollout_files: Vec::new(),
        sqlite_rows_updated,
        sqlite_provider_rows_updated: 0,
        sqlite_user_event_rows_updated: 0,
        sqlite_cwd_rows_updated: 0,
        sqlite_catalog_rows_inserted: 0,
        sqlite_catalog_rows_removed: 0,
        updated_workspace_roots: 0,
        encrypted_content_warning: None,
        repair_audit: ProviderSyncAudit::default(),
        recovery_journal_path: None,
        recovery_errors: Vec::new(),
        database_outcomes: Vec::new(),
    }
}

fn provider_sync_message_with_audit(message: &str, audit: &ProviderSyncAudit) -> String {
    // issue #982：把本次实际扫描范围附在结果后面。用户看到「0 个会话文件，0 行索引」
    // 时，这条诊断能直接说明是「目录里没有会话文件」还是「有文件但都已就绪」，
    // 以及 canonical/catalog 两侧各有多少行可对齐。
    let scanned_dirs = if audit.scanned_session_dirs.is_empty() {
        "无（sessions 与 archived_sessions 均不存在）".to_string()
    } else {
        audit.scanned_session_dirs.join(", ")
    };
    let diagnostics = format!(
        "本次扫描：会话目录 [{}]，rollout 文件 {} 个（其中 {} 个已指向目标供应商无需改写），canonical 行 {} 条，catalog 行 {} 条。",
        scanned_dirs,
        audit.scanned_rollout_files,
        audit.rollout_files_already_on_target,
        audit.canonical_thread_rows,
        audit.catalog_thread_rows,
    );
    if audit.catalog_only_sessions == 0 {
        return format!("{message}；{diagnostics}");
    }
    format!(
        "{message}；审计发现 {} 条仅存在于本地会话目录的记录，其中 {} 条仍有当前 rollout、{} 条只能在历史数据库备份中找到，{} 条没有可用恢复来源；未自动重建缺失的 canonical 会话（rollout 文件仍在、可安全补建的那些本次已补建）。{diagnostics}",
        audit.catalog_only_sessions,
        audit.catalog_only_with_current_rollout,
        audit.catalog_only_with_backup_database,
        audit.catalog_only_without_recovery_source,
    )
}

fn provider_sync_db_paths(home: &Path) -> Vec<PathBuf> {
    let mut paths = codex_plus_core::codex_sqlite::writable_session_db_paths_from_home(home);
    for path in codex_plus_core::codex_sqlite::writable_thread_reference_db_paths_from_home(home) {
        if !paths.iter().any(|candidate| candidate == &path) {
            paths.push(path);
        }
    }
    paths
}

fn audit_provider_sync_state(
    home: &Path,
    sqlite_paths: &[PathBuf],
) -> anyhow::Result<ProviderSyncAudit> {
    let mut canonical_thread_ids = HashSet::new();
    let mut catalog_thread_ids = HashSet::new();
    for path in sqlite_paths {
        canonical_thread_ids.extend(sqlite_table_ids(path, "threads", "id")?);
        catalog_thread_ids.extend(sqlite_user_thread_ids(path)?);
    }

    // issue #982：可诊断字段无论有没有 catalog-only 记录都要填。
    // 原来的实现一进 catalog_only.is_empty() 就返回 default()，于是
    // 「0 个会话文件，0 行索引」背后到底是「目录里真没文件」还是「库是空的」
    // 全都看不出来，正是报障时卡住的那一步。
    let scanned_session_dirs = SESSION_DIRS
        .iter()
        .filter(|dirname| home.join(dirname).exists())
        .map(|dirname| (*dirname).to_string())
        .collect::<Vec<_>>();
    let rollout_paths = rollout_files(home)?;
    let scanned_rollout_files = rollout_paths.len();
    let mut audit = ProviderSyncAudit {
        scanned_rollout_files,
        rollout_files_already_on_target: 0,
        canonical_thread_rows: canonical_thread_ids.len(),
        catalog_thread_rows: catalog_thread_ids.len(),
        scanned_session_dirs,
        ..ProviderSyncAudit::default()
    };

    let catalog_only = catalog_thread_ids
        .difference(&canonical_thread_ids)
        .cloned()
        .collect::<HashSet<_>>();
    if catalog_only.is_empty() {
        return Ok(audit);
    }

    let current_rollout_ids = rollout_paths.iter()
        .filter_map(|path| rollout::header(path).ok().flatten().map(|meta| meta.id))
        .collect::<HashSet<_>>();
    let backup_database_ids = backup_database_thread_ids(home)?;
    let with_current_rollout = catalog_only
        .iter()
        .filter(|thread_id| current_rollout_ids.contains(*thread_id))
        .count();
    let with_backup_database = catalog_only
        .iter()
        .filter(|thread_id| {
            !current_rollout_ids.contains(*thread_id) && backup_database_ids.contains(*thread_id)
        })
        .count();

    audit.catalog_only_sessions = catalog_only.len();
    audit.catalog_only_with_current_rollout = with_current_rollout;
    audit.catalog_only_with_backup_database = with_backup_database;
    audit.catalog_only_without_recovery_source = catalog_only
        .iter()
        .filter(|thread_id| {
            !current_rollout_ids.contains(*thread_id) && !backup_database_ids.contains(*thread_id)
        })
        .count();
    Ok(audit)
}

fn backup_database_thread_ids(home: &Path) -> anyhow::Result<HashSet<String>> {
    let root = home.join("backups_state/provider-sync");
    let mut ids = HashSet::new();
    if !root.exists() {
        return Ok(ids);
    }
    let mut files = Vec::new();
    collect_files_recursive(&root, &mut files)?;
    for path in files {
        if !matches!(
            path.extension().and_then(|value| value.to_str()),
            Some("sqlite" | "db")
        ) {
            continue;
        }
        if let Ok(thread_ids) = sqlite_table_ids(&path, "threads", "id") {
            ids.extend(thread_ids);
        }
    }
    Ok(ids)
}

fn collect_files_recursive(root: &Path, files: &mut Vec<PathBuf>) -> anyhow::Result<()> {
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        if file_type.is_symlink() {
            continue;
        }
        let path = entry.path();
        if file_type.is_dir() {
            collect_files_recursive(&path, files)?;
        } else if file_type.is_file() {
            files.push(path);
        }
    }
    Ok(())
}

#[derive(Debug, Clone)]
struct LiveProviderConfig {
    current_provider: Option<String>,
    configured_provider_ids: HashSet<String>,
    provider_table_ids: HashSet<String>,
}

impl LiveProviderConfig {
    fn is_provider_resolvable(&self, provider: &str) -> bool {
        is_valid_explicit_provider_id(provider)
            && (provider == DEFAULT_PROVIDER || self.provider_table_ids.contains(provider))
    }

    fn validate_current_provider(&self) -> Result<(), String> {
        let Some(current_provider) = self.current_provider.as_deref() else {
            return Err(
                "Current provider identity is missing or invalid in live config.toml".to_string(),
            );
        };
        if !self.is_provider_resolvable(current_provider) {
            return Err(
                "Current provider is not resolvable from an exact live model provider table"
                    .to_string(),
            );
        }
        Ok(())
    }
}

/// Secret-free provider identity inputs used to detect a config switch while history is scanned.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ProviderSyncTargetSnapshot {
    target_provider: String,
    current_provider: Option<String>,
}

/// Resolves a repair target from live config without modifying configuration or history.
pub fn validate_provider_sync_target(
    codex_home: Option<&Path>,
    explicit_target_provider: Option<&str>,
) -> Result<String, String> {
    let home = codex_home
        .map(Path::to_path_buf)
        .unwrap_or_else(default_codex_home_dir);
    if !home.exists() {
        return Err(format!("Codex home not found: {}", home.to_string_lossy()));
    }
    resolve_provider_sync_target_snapshot(&home.join("config.toml"), explicit_target_provider)
        .map(|snapshot| snapshot.target_provider)
}

pub fn load_provider_sync_targets(codex_home: Option<&Path>) -> ProviderSyncTargetList {
    let home = codex_home
        .map(Path::to_path_buf)
        .unwrap_or_else(default_codex_home_dir);
    let config_path = home.join("config.toml");
    let live_config = load_live_provider_config(&config_path);
    let current_provider = match &live_config {
        Ok(config) => config.current_provider.clone().unwrap_or_default(),
        Err(_) => read_current_provider(&config_path),
    };
    let mut sources: HashMap<String, HashSet<ProviderSyncTargetSource>> = HashMap::new();

    fn add_sources(
        sources: &mut HashMap<String, HashSet<ProviderSyncTargetSource>>,
        ids: impl IntoIterator<Item = String>,
        source: ProviderSyncTargetSource,
    ) {
        for id in ids {
            // 内部别名只会出现在历史里（或兼容表里），列出来也选不了，只会一直挂在列表中（#2791）。
            if !is_valid_provider_id_for_discovery(&id) || is_provider_sync_internal_alias(&id) {
                continue;
            }
            sources.entry(id).or_default().insert(source);
        }
    }

    add_sources(
        &mut sources,
        live_config
            .as_ref()
            .map(|config| sorted_provider_ids(config.configured_provider_ids.clone()))
            .unwrap_or_else(|_| list_configured_provider_ids(&config_path)),
        ProviderSyncTargetSource::Config,
    );
    add_sources(
        &mut sources,
        [current_provider.clone()],
        ProviderSyncTargetSource::Config,
    );
    if let Ok(ids) = rollout_provider_ids(&home) {
        add_sources(&mut sources, ids, ProviderSyncTargetSource::Rollout);
    }
    for db_path in provider_sync_db_paths(&home) {
        if let Ok(ids) = sqlite_provider_ids(&db_path) {
            add_sources(&mut sources, ids, ProviderSyncTargetSource::Sqlite);
        }
    }

    let mut targets = sources
        .into_iter()
        .map(|(id, source_set)| {
            let mut source_list = source_set.into_iter().collect::<Vec<_>>();
            source_list.sort();
            let (is_resolvable, unavailable_reason) =
                provider_resolution_for_discovery(&live_config, &id);
            ProviderSyncTargetOption {
                is_current_provider: id == current_provider,
                is_manual: source_list.contains(&ProviderSyncTargetSource::Manual),
                is_saved: false,
                is_resolvable,
                unavailable_reason,
                id,
                sources: source_list,
            }
        })
        .collect::<Vec<_>>();
    targets.sort_by(|left, right| {
        right
            .is_current_provider
            .cmp(&left.is_current_provider)
            .then_with(|| left.id.cmp(&right.id))
    });

    ProviderSyncTargetList {
        current_provider,
        targets,
    }
}

fn read_current_provider(path: &Path) -> String {
    let Ok(text) = fs::read_to_string(path) else {
        return String::new();
    };
    let provider = root_toml_string_value(&text, "model_provider").unwrap_or_default();
    let provider = provider.trim();
    is_valid_explicit_provider_id(provider)
        .then(|| provider.to_string())
        .unwrap_or_default()
}

fn resolve_provider_sync_target_snapshot(
    config_path: &Path,
    explicit_target_provider: Option<&str>,
) -> Result<ProviderSyncTargetSnapshot, String> {
    let snapshot = resolve_provider_target_snapshot(config_path, explicit_target_provider)?;
    if is_provider_sync_internal_alias(&snapshot.target_provider) {
        return Err(format!(
            "Provider sync target {:?} is an internal Codex++ session alias", snapshot.target_provider
        ));
    }
    Ok(snapshot)
}

fn resolve_provider_target_snapshot(
    config_path: &Path,
    explicit_target_provider: Option<&str>,
) -> Result<ProviderSyncTargetSnapshot, String> {
    let explicit_target_provider = explicit_target_provider
        .map(str::trim)
        .filter(|provider| !provider.is_empty());
    if let Some(trimmed) = explicit_target_provider {
        if !is_valid_explicit_provider_id(trimmed) {
            return Err("Invalid provider sync target identity".to_string());
        }
    }

    let live_config = load_live_provider_config(config_path)?;
    let target_provider = match explicit_target_provider {
        Some(provider) => provider,
        None => {
            live_config.validate_current_provider()?;
            live_config.current_provider.as_deref().ok_or_else(|| {
                "Current provider identity is missing or invalid in live config.toml".to_string()
            })?
        }
    };
    if !live_config.is_provider_resolvable(target_provider) {
        return Err(format!(
            "Provider sync target {target_provider:?} is not resolvable from an exact live model provider table"
        ));
    }

    Ok(ProviderSyncTargetSnapshot {
        target_provider: target_provider.to_string(),
        current_provider: live_config.current_provider,
    })
}

fn safe_explicit_target_provider(explicit_target_provider: Option<&str>) -> String {
    explicit_target_provider
        .map(str::trim)
        .filter(|provider| is_valid_explicit_provider_id(provider))
        .unwrap_or_default()
        .to_string()
}

fn revalidate_provider_sync_target_snapshot(
    config_path: &Path,
    explicit_target_provider: Option<&str>,
    expected: &ProviderSyncTargetSnapshot,
) -> Result<(), String> {
    let current = resolve_provider_target_snapshot(config_path, explicit_target_provider)
        .map_err(|_| {
            "Live provider configuration changed or became unavailable during provider sync; retry"
                .to_string()
        })?;
    if &current != expected {
        return Err(
            "Live provider configuration changed or became unavailable during provider sync; retry"
                .to_string(),
        );
    }
    Ok(())
}

/// 是否为 Codex++ 内部会话别名供应商；这类 id 不进入同步目标列表，也不能被显式选为目标。
pub fn is_provider_sync_internal_alias(value: &str) -> bool {
    value.trim() == MANAGED_SESSION_PROVIDER_ALIAS
}

fn is_valid_explicit_provider_id(value: &str) -> bool {
    !value.is_empty() && value.trim() == value && !value.chars().any(char::is_control)
}

fn load_live_provider_config(path: &Path) -> Result<LiveProviderConfig, String> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err("Live config.toml was not found".to_string());
        }
        Err(_) => return Err("Live config.toml could not be read safely".to_string()),
    };
    let root = toml::from_str::<toml::Table>(&text)
        .map_err(|_| "Live config.toml could not be parsed safely".to_string())?;
    let current_provider = match root.get("model_provider") {
        None => Some(DEFAULT_PROVIDER.to_string()),
        Some(value) => value
            .as_str()
            .filter(|provider| is_valid_explicit_provider_id(provider))
            .map(ToString::to_string),
    };

    let mut configured_provider_ids = HashSet::from([DEFAULT_PROVIDER.to_string()]);
    let mut provider_table_ids = HashSet::new();
    if let Some(value) = root.get("model_providers") {
        let providers = value
            .as_table()
            .ok_or_else(|| "Live model provider mappings are invalid".to_string())?;
        for (provider, mapping) in providers {
            configured_provider_ids.insert(provider.clone());
            if mapping.is_table() {
                provider_table_ids.insert(provider.clone());
            }
        }
    }

    Ok(LiveProviderConfig {
        current_provider,
        configured_provider_ids,
        provider_table_ids,
    })
}

fn provider_resolution_for_discovery(
    live_config: &Result<LiveProviderConfig, String>,
    provider: &str,
) -> (bool, Option<String>) {
    let config = match live_config {
        Ok(config) => config,
        Err(message) => return (false, Some(message.clone())),
    };
    if config.is_provider_resolvable(provider) {
        (true, None)
    } else {
        (
            false,
            Some(
                "Provider is visible in history but has no exact live model provider table"
                    .to_string(),
            ),
        )
    }
}

fn list_configured_provider_ids(path: &Path) -> Vec<String> {
    let mut ids = HashSet::new();
    ids.insert(DEFAULT_PROVIDER.to_string());
    let Ok(text) = fs::read_to_string(path) else {
        return sorted_provider_ids(ids);
    };
    for line in text.lines() {
        let stripped = line.trim();
        let Some(section) = stripped
            .strip_prefix("[model_providers.")
            .and_then(|rest| rest.strip_suffix(']'))
        else {
            continue;
        };
        let id = section.trim();
        if is_valid_provider_id_for_discovery(id) {
            ids.insert(id.to_string());
        }
    }
    sorted_provider_ids(ids)
}

fn sorted_provider_ids(ids: HashSet<String>) -> Vec<String> {
    let mut ids = ids
        .into_iter()
        .filter(|id| !id.trim().is_empty())
        .collect::<Vec<_>>();
    ids.sort();
    ids
}

fn is_valid_provider_id_for_discovery(value: &str) -> bool {
    !value.trim().is_empty() && !value.chars().any(char::is_control)
}

fn root_toml_string_value(text: &str, key: &str) -> Option<String> {
    for line in text.lines() {
        let stripped = line.trim();
        if stripped.starts_with('[') {
            break;
        }
        let Some(raw) = toml_key_raw_value(stripped, key) else {
            continue;
        };
        return toml_string_value(raw);
    }
    None
}

fn toml_key_raw_value<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let rest = line.strip_prefix(key)?.trim_start();
    rest.strip_prefix('=').map(str::trim_start)
}

fn toml_string_value(raw: &str) -> Option<String> {
    let quote = raw.chars().next()?;
    if quote != '"' && quote != '\'' {
        return None;
    }
    let mut value = String::new();
    let mut escaping = false;
    for ch in raw[quote.len_utf8()..].chars() {
        if quote == '"' && escaping {
            value.push(ch);
            escaping = false;
        } else if quote == '"' && ch == '\\' {
            escaping = true;
        } else if ch == quote {
            return Some(value);
        } else {
            value.push(ch);
        }
    }
    None
}

fn acquire_lock(path: &Path) -> std::io::Result<ProviderSyncLifecycleGuard> {
    acquire_lock_inner(path, true)
}

fn acquire_lock_inner(path: &Path, log_busy: bool) -> std::io::Result<ProviderSyncLifecycleGuard> {
    fs::create_dir_all(path.parent().unwrap_or_else(|| Path::new(".")))?;
    let lifecycle_path = path.with_file_name("provider-sync.lifecycle.lock");
    let lock_file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .open(lifecycle_path)?;
    if let Err(error) = lock_file.try_lock_exclusive() {
        let error = normalize_lock_contention_error(error);
        if log_busy {
            log_lock_busy(path);
        }
        return Err(error);
    }
    let lock_id = uuid::Uuid::new_v4().to_string();
    match create_lock(path, &lock_id) {
        Ok(()) => Ok(ProviderSyncLifecycleGuard {
            lock_dir: path.to_path_buf(),
            lock_file,
            lock_id,
            directory_released: false,
            file_unlocked: false,
        }),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            let Some((owner, isolated_path)) = isolate_stale_lock(path) else {
                if log_busy {
                    log_lock_busy(path);
                }
                return Err(error);
            };
            match create_lock(path, &lock_id) {
                Ok(()) => {
                    let quarantine_cleanup_failed = fs::remove_dir_all(&isolated_path).is_err();
                    let _ = codex_plus_core::diagnostic_log::append_diagnostic_log(
                        "provider_sync.stale_lock_recovered",
                        json!({
                            "owner_pid": owner.as_ref().map(|owner| owner.pid),
                            "owner_started_at": owner.as_ref().map(|owner| owner.started_at),
                            "owner_process_started_at": owner
                                .as_ref()
                                .and_then(|owner| owner.process_started_at),
                            // owner 缺失说明持有者是在建锁中途被强杀的（issue #1901）
                            "interrupted": owner.is_none(),
                            "quarantine_cleanup_failed": quarantine_cleanup_failed,
                        }),
                    );
                    Ok(ProviderSyncLifecycleGuard {
                        lock_dir: path.to_path_buf(),
                        lock_file,
                        lock_id,
                        directory_released: false,
                        file_unlocked: false,
                    })
                }
                Err(retry_error) => {
                    let _ = fs::remove_dir_all(isolated_path);
                    Err(retry_error)
                }
            }
        }
        Err(error) => Err(error),
    }
}

fn normalize_lock_contention_error(error: std::io::Error) -> std::io::Error {
    #[cfg(windows)]
    if error.raw_os_error() == Some(33) {
        return std::io::Error::new(std::io::ErrorKind::WouldBlock, error);
    }
    error
}

/// 锁没能拿到时留下现场，用于区分「另一个同步真的在跑」和「残留锁把同步永久卡死」。
fn log_lock_busy(path: &Path) {
    let state = inspect_lock(path);
    let _ = codex_plus_core::diagnostic_log::append_diagnostic_log(
        "provider_sync.lock_busy",
        json!({
            "lock_dir": path.to_string_lossy(),
            "state": state,
            "age_secs": lock_dir_age_secs(path),
        }),
    );
}

fn create_lock(path: &Path, lock_id: &str) -> std::io::Result<()> {
    fs::create_dir(path)?;
    let (process_started_at, process_birth_id) = current_process_identity();
    let write_result = fs::write(
        path.join("owner.json"),
        json!({
            "pid": std::process::id(),
            "startedAt": now_secs(),
            "processStartedAt": process_started_at,
            "processBirthId": process_birth_id,
            "lockId": lock_id,
        })
        .to_string(),
    );
    if let Err(error) = write_result {
        let _ = fs::remove_dir_all(path);
        return Err(error);
    }
    Ok(())
}

/// 在已经持有 OS 生命周期锁时，把可回收的兼容目录挪到隔离路径，让调用方重新建锁。
///
/// 三种可回收的形态：
/// - owner.json 带 `lockId`，证明目录来自新版协议；OS 锁既然已取得，该目录必为孤儿；
/// - owner.json 可读且持有进程已退出（正常的崩溃残留）；
/// - owner.json 缺失/损坏，且锁目录存在时间已超过 [`LOCK_INTERRUPTED_GRACE_SECS`]
///   ——持有者在 `create_lock` 中途被强杀，不会再有人来补写 owner（issue #1901）。
///
/// 其余情况一律保留锁：宁可跳过一次同步，也不能抢走仍在写入的进程的锁。
fn isolate_stale_lock(path: &Path) -> Option<(Option<ProviderSyncLockOwner>, PathBuf)> {
    let parsed_owner = read_lock_owner(path);
    let owner = if parsed_owner
        .as_ref()
        .and_then(|owner| owner.lock_id.as_ref())
        .is_some()
    {
        parsed_owner
    } else {
        match inspect_lock(path) {
            ProviderSyncLockState::Stale { .. } => parsed_owner,
            _ => return None,
        }
    };
    let file_name = path.file_name()?.to_string_lossy();
    let owner_tag = owner
        .as_ref()
        .map_or_else(|| "interrupted".to_string(), |owner| owner.pid.to_string());
    let isolated_path = path.with_file_name(format!(
        "{file_name}.stale-{owner_tag}-{}",
        uuid::Uuid::new_v4()
    ));
    fs::rename(path, &isolated_path).ok()?;
    Some((owner, isolated_path))
}

fn release_owned_lock(path: &Path, lock_id: &str) -> std::io::Result<bool> {
    if !path.exists() {
        return Ok(true);
    }
    if read_lock_owner(path)
        .and_then(|owner| owner.lock_id)
        .is_some_and(|owner_lock_id| owner_lock_id == lock_id)
    {
        fs::remove_dir_all(path)?;
        return Ok(true);
    }
    Ok(false)
}

fn scan_bulk_session_rewrites(
    home: &Path,
    target_provider: &str,
    excluded_thread_ids: &HashSet<String>,
    explicit_user_thread_ids: &HashSet<String>,
    report_progress: &mut dyn FnMut(ProviderSyncProgress),
    scope: SyncScope,
) -> anyhow::Result<BulkSessionScan> {
    scan_bulk_session_rewrites_with_parser(
        home,
        target_provider,
        excluded_thread_ids,
        explicit_user_thread_ids,
        report_progress,
        parse_session_meta_record,
        false,
        scope,
    )
}

#[derive(Deserialize)]
struct BulkRolloutEnvelope<'a> {
    #[serde(rename = "type", borrow)]
    kind: Option<&'a serde_json::value::RawValue>,
    #[serde(rename = "payload", borrow)]
    _payload: Option<&'a serde_json::value::RawValue>,
}

fn parse_session_meta_record(line: &str) -> Option<Value> {
    // A JSON string spelling session_meta must contain the literal or a Unicode escape.
    // Avoid parsing large tool and media records on every scan and rewrite pass.
    if !line.contains("session_meta") && !line.contains("\\u") {
        return None;
    }
    // Validate JSON without materializing large response/tool payloads. Escaped keys,
    // arbitrary field order and duplicate-key last-value semantics remain supported.
    let envelope = match serde_json::from_str::<BulkRolloutEnvelope<'_>>(line) {
        Ok(envelope) => envelope,
        // Derived structs reject duplicate fields, whereas Value keeps the last.
        Err(_) => {
            return serde_json::from_str::<Value>(line)
                .ok()
                .filter(|record| record["type"].as_str() == Some("session_meta"));
        }
    };
    let kind = envelope.kind?.get().trim();
    let metadata = kind == "\"session_meta\""
        || (kind.contains('\\')
            && serde_json::from_str::<String>(kind).ok().as_deref() == Some("session_meta"));
    if !metadata {
        return None;
    }
    serde_json::from_str(line).ok()
}

#[derive(Debug, Default, PartialEq, Eq)]
struct BulkRolloutFacts {
    session_meta_count: usize,
    thread_id: Option<String>,
    conflicting_ids: HashSet<String>,
    history_parents: Vec<uuid::Uuid>,
    unsafe_metadata: bool,
    cwd: Option<String>,
    providers: Vec<String>,
    original_session_meta_lines: Vec<String>,
    rewrite_needed: bool,
    rollout_marks_non_root_agent: bool,
    has_user_event: bool,
    has_encrypted_content: bool,
}

fn scan_bulk_rollout(
    reader: &mut impl BufRead,
    target_provider: &str,
    parse_record: &impl Fn(&str) -> Option<Value>,
    hash_source: bool,
) -> anyhow::Result<(BulkRolloutFacts, Option<String>)> {
    let mut facts = BulkRolloutFacts::default();
    let mut line = String::new();
    let mut hasher = hash_source.then(Sha256::new);
    let mut seen_record = false;
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            break;
        }
        if let Some(hasher) = &mut hasher {
            hasher.update(line.as_bytes());
        }
        facts.has_user_event = facts.has_user_event
            || line.contains("\"user_message\"")
            || line.contains("\"user_input\"");
        facts.has_encrypted_content =
            facts.has_encrypted_content || line.contains("encrypted_content");
        let (record_line, _) = split_line_ending(&line);
        if record_line.trim().is_empty() {
            continue;
        }
        let is_header = !seen_record;
        seen_record = true;
        let Some(record) = parse_record(record_line) else {
            continue;
        };
        if record.get("type").and_then(Value::as_str) != Some("session_meta") {
            continue;
        }
        let Some(payload) = record.get("payload").and_then(Value::as_object) else {
            continue;
        };
        facts.session_meta_count += 1;
        facts
            .original_session_meta_lines
            .push(record_line.to_string());
        if let Some(id) = rollout::session_meta_id(&record) {
            if facts.thread_id.as_ref().is_some_and(|first| id != first) {
                facts.conflicting_ids.insert(id.to_owned());
            } else {
                facts.thread_id.get_or_insert_with(|| id.to_owned());
            }
        } else {
            // 缺少身份的元数据既不能匹配原生写锁，也无法通过恢复日志的身份核验。
            facts.unsafe_metadata = true;
        }
        if let Some(base) = payload.get("history_base").filter(|base| !base.is_null()) {
            let parent = base["thread_id"]
                .as_str()
                .and_then(|id| uuid::Uuid::parse_str(id).ok());
            facts.unsafe_metadata |= !is_header
                || facts.thread_id.is_none()
                || parent.is_none()
                || (base["end_byte_offset"].is_null() && base["end_ordinal_exclusive"].is_null())
                || (!base["end_byte_offset"].is_null() && !base["end_byte_offset"].is_u64())
                || (!base["end_ordinal_exclusive"].is_null()
                    && !base["end_ordinal_exclusive"].is_u64());
            facts.history_parents.extend(parent);
        }
        if facts.cwd.is_none() {
            facts.cwd = payload
                .get("cwd")
                .and_then(Value::as_str)
                .and_then(to_desktop_workspace_path);
        }
        facts.providers.push(
            payload
                .get("model_provider")
                .and_then(Value::as_str)
                .unwrap_or("(missing)")
                .to_string(),
        );
        facts.rewrite_needed |=
            payload.get("model_provider").and_then(Value::as_str) != Some(target_provider);
        facts.rollout_marks_non_root_agent |= payload
            .get("source")
            .is_some_and(source_value_marks_non_root_agent);
    }
    Ok((
        facts,
        hasher.map(|hasher| format!("{:x}", hasher.finalize())),
    ))
}

fn hash_bulk_rollout_plan(
    reader: &mut (impl BufRead + Seek),
    target_provider: &str,
    parse_record: &impl Fn(&str) -> Option<Value>,
    expected: &BulkRolloutFacts,
) -> anyhow::Result<String> {
    // A write plan still needs an exact preimage. Rewind the same handle and
    // revalidate all scan facts while hashing, including metadata late in a file.
    reader.seek(SeekFrom::Start(0))?;
    let (actual, digest) = scan_bulk_rollout(reader, target_provider, parse_record, true)?;
    anyhow::ensure!(
        actual == *expected,
        "Rollout changed while planning provider sync"
    );
    digest.ok_or_else(|| anyhow::anyhow!("Missing rollout source hash"))
}

fn scan_bulk_session_rewrites_with_parser(
    home: &Path,
    target_provider: &str,
    excluded_thread_ids: &HashSet<String>,
    explicit_user_thread_ids: &HashSet<String>,
    report_progress: &mut dyn FnMut(ProviderSyncProgress),
    parse_record: impl Fn(&str) -> Option<Value>,
    hash_all_sources: bool,
    scope: SyncScope,
) -> anyhow::Result<BulkSessionScan> {
    let paths = rollout_files(home)?;
    let mut scan = BulkSessionScan {
        total_rollout_files: paths.len(),
        ..Default::default()
    };
    report_provider_sync_progress(
        report_progress,
        ProviderSyncProgressPhase::Scanning,
        scan.total_rollout_files,
        0,
        0,
        0,
        0,
    );
    for (index, path) in paths.iter().enumerate() {
        let scanned_rollout_files = index + 1;
        let file = match File::open(path) {
            Ok(file) => file,
            Err(error) if is_locked_io_error(&error) => {
                if let Some(id) = rollout::physical_id(path) {
                    scan.source_threads.insert(path.clone(), id.to_string());
                }
                scan.skipped_locked_rollout_files.push(path.clone());
                report_scan_progress(
                    report_progress,
                    scan.total_rollout_files,
                    scanned_rollout_files,
                    scan.skipped_locked_rollout_files.len(),
                );
                continue;
            }
            Err(error) => return Err(error.into()),
        };

        let metadata = file.metadata()?;
        scan.source_stamps
            .insert(path.clone(), (metadata.len(), metadata.modified().ok()));
        if scope == SyncScope::Startup && rollout::compressed(path) {
            // Physical UUIDs can differ from the logical thread. Keep the whole thread
            // and any referenced parent out of both rollout and index updates.
            // 读不出身份的文件本来就不会改写，只跳过它，不能让整次启动同步失败。
            if let Some(header) = rollout::header_from(rollout::reader_from(path, file)?)? {
                if let Some(parent) = header.history_base.and_then(|id| uuid::Uuid::parse_str(&id).ok()) {
                    scan.history_parents.insert(path.clone(), vec![parent]);
                }
                scan.skipped_threads.insert(header.id.clone());
                scan.source_threads.insert(path.clone(), header.id);
            } else {
                if let Some(id) = rollout::physical_id(path) {
                    scan.skipped_threads.insert(id.to_string());
                }
                scan.skipped_locked_rollout_files.push(path.clone());
            }
            report_scan_progress(
                report_progress, scan.total_rollout_files, scanned_rollout_files,
                scan.skipped_locked_rollout_files.len(),
            );
            continue;
        }
        let (facts, original_sha256) = if rollout::compressed(path) {
            let mut reader = BufReader::new(zstd::stream::read::Decoder::new(file)?);
            scan_bulk_rollout(&mut reader, target_provider, &parse_record, true)?
        } else {
            let mut reader = BufReader::with_capacity(64 * 1024, file);
            let (facts, mut original_sha256) = scan_bulk_rollout(
                &mut reader,
                target_provider,
                &parse_record,
                hash_all_sources,
            )?;
            if (facts.rewrite_needed || !facts.history_parents.is_empty())
                && original_sha256.is_none()
                && !facts.rollout_marks_non_root_agent
                && facts.thread_id.as_ref().is_none_or(|id| {
                    explicit_user_thread_ids.contains(id) || !excluded_thread_ids.contains(id)
                })
            {
                original_sha256 = Some(hash_bulk_rollout_plan(
                    &mut reader,
                    target_provider,
                    &parse_record,
                    &facts,
                )?);
            }
            (facts, original_sha256)
        };
        if let Some(id) = &facts.thread_id {
            scan.source_threads.insert(path.clone(), id.clone());
            if facts.unsafe_metadata || !facts.conflicting_ids.is_empty() {
                scan.skipped_threads.insert(id.clone());
            }
        }
        if facts.unsafe_metadata && facts.thread_id.is_none() {
            if let Some(id) = rollout::physical_id(path) {
                scan.skipped_threads.insert(id.to_string());
            }
            scan.skipped_locked_rollout_files.push(path.clone());
        }
        if !facts.history_parents.is_empty() {
            scan.history_parents
                .insert(path.clone(), facts.history_parents.clone());
        }
        scan.skipped_threads.extend(facts.conflicting_ids);
        let is_explicit_user = facts
            .thread_id
            .as_ref()
            .is_some_and(|id| explicit_user_thread_ids.contains(id));
        let BulkRolloutFacts {
            session_meta_count,
            thread_id,
            cwd,
            providers,
            original_session_meta_lines,
            rewrite_needed,
            rollout_marks_non_root_agent,
            has_user_event,
            has_encrypted_content,
            ..
        } = facts;

        if session_meta_count > 0 {
            // issue #982：带 session_meta 且无需改写的文件计入「已就绪」，仅用于诊断。
            // 放在子任务/显式用户筛选之前，表示「这个文件本身已经是目标供应商」，
            // 与它是否参与本次改写无关。
            if !rewrite_needed {
                scan.rollout_files_already_on_target += 1;
            }
            if rollout_marks_non_root_agent {
                if let Some(thread_id) = thread_id {
                    scan.subagent_thread_ids.insert(thread_id);
                }
            } else if !is_explicit_user
                && thread_id
                    .as_ref()
                    .is_some_and(|id| excluded_thread_ids.contains(id))
            {
                // Keep the existing SQLite subagent exclusion behavior.
            } else {
                if has_user_event {
                    if let Some(thread_id) = &thread_id {
                        scan.thread_ids_with_user_events.insert(thread_id.clone());
                    }
                }
                if let Some(cwd) = cwd {
                    scan.cwd_by_path.insert(path.clone(), cwd);
                }
                if has_encrypted_content {
                    for provider in providers {
                        *scan.encrypted_content_counts.entry(provider).or_insert(0) += 1;
                    }
                }
                if !facts.unsafe_metadata
                    && (rewrite_needed || scan.history_parents.contains_key(path))
                {
                    let plan = BulkSessionRewritePlan {
                        path: path.clone(),
                        original_sha256: original_sha256
                            .ok_or_else(|| anyhow::anyhow!("Missing rollout source hash"))?,
                        original_mtime: fs::metadata(path)
                            .and_then(|metadata| metadata.modified())
                            .ok(),
                        original_session_meta_lines,
                        history_offset: None,
                    };
                    if rewrite_needed {
                        scan.rewrite_plans.push(plan);
                    } else {
                        scan.history_candidates.insert(path.clone(), plan);
                    }
                }
            }
        }
        report_scan_progress(
            report_progress,
            scan.total_rollout_files,
            scanned_rollout_files,
            scan.skipped_locked_rollout_files.len(),
        );
    }
    Ok(scan)
}

fn plan_bulk_sessions(
    home: &Path,
    target: &str,
    scan: &mut BulkSessionScan,
    databases: &HashMap<PathBuf, SqliteSnapshot>,
    locks: &mut SessionWriterLocks,
) -> HashMap<String, String> {
    let mut registered = HashMap::<&str, Vec<PathBuf>>::new();
    for snapshot in databases.values() {
        for id in snapshot.thread_ids() {
            if locks.lock_thread(id).is_err() {
                scan.skipped_threads.insert(id.to_owned());
            }
        }
        for (id, raw) in snapshot.registered_rollouts() {
            registered
                .entry(id)
                .or_default()
                .extend(rollout_path_candidates(home, raw));
        }
    }
    let mut groups = HashMap::<&str, Vec<PathBuf>>::new();
    for (path, id) in &scan.source_threads {
        groups.entry(id).or_default().push(path.clone());
    }
    let mut parents = HashMap::<uuid::Uuid, Vec<&PathBuf>>::new();
    for (child, bases) in &scan.history_parents {
        for base in bases {
            parents.entry(*base).or_default().push(child);
        }
    }
    // 跨会话引用（分叉）不能只改父片；外部子片可能未纳入本次同步。
    for (path, id) in &scan.source_threads {
        if let Some(children) = rollout::physical_id(path).and_then(|key| parents.get(&key)) {
            for child in children {
                let owner = scan.source_threads.get(*child);
                if owner != Some(id) {
                    scan.skipped_threads.insert(id.clone());
                    scan.skipped_threads.extend(owner.cloned());
                }
            }
        }
    }
    let mut cwd = HashMap::new();
    let mut offsets = HashMap::new();
    let changing = scan
        .rewrite_plans
        .iter()
        .map(|plan| plan.path.as_path())
        .collect::<HashSet<_>>();
    for (id, paths) in groups {
        if scan.skipped_threads.contains(id) || locks.lock_thread(id).is_err() {
            scan.skipped_threads.insert(id.to_owned());
            continue;
        }
        let has_history = paths
            .iter()
            .any(|path| scan.history_parents.contains_key(path));
        if has_history && paths.iter().any(|path| changing.contains(path.as_path())) {
            let planned = crate::rollout_rewrite::plan_history_offsets(&paths, id, |path, line| {
                if changing.contains(path) {
                    rewrite_provider_line(line, target)
                } else {
                    None
                }
            });
            match planned {
                Ok(changes)
                    if changes.keys().all(|path| {
                        changing.contains(path.as_path())
                            || scan.history_candidates.contains_key(path)
                    }) =>
                {
                    offsets.extend(changes)
                }
                _ => {
                    scan.skipped_threads.insert(id.to_owned());
                    continue;
                }
            }
        }
        // 登记的叶片优先。多个登记副本互相矛盾时保留数据库 cwd，禁止依赖遍历顺序。
        let leaves = paths.iter().filter(|path| {
            !rollout::physical_id(path).is_some_and(|physical| parents.contains_key(&physical))
        });
        let mut candidates = leaves.filter(|path| {
            registered.get(id).is_none_or(|raw| {
                raw.iter().any(|recorded| {
                    recorded == *path
                        || rollout::alternate_compression_path(recorded).as_ref() == Some(*path)
                        || rollout::physical_id(recorded)
                            .is_some_and(|key| rollout::physical_id(path) == Some(key))
                })
            })
        });
        if let Some(leaf) = candidates.next()
            && candidates.next().is_none()
            && let Some(value) = scan.cwd_by_path.get(leaf)
        {
            cwd.insert(id.to_owned(), value.clone());
        }
    }
    let skipped = |path: &Path| {
        scan.source_threads
            .get(path)
            .is_some_and(|id| scan.skipped_threads.contains(id))
    };
    for path in scan.source_threads.keys().filter(|path| skipped(path)) {
        scan.skipped_locked_rollout_files.push(path.clone());
    }
    scan.rewrite_plans.retain_mut(|plan| {
        if skipped(&plan.path) {
            return false;
        }
        plan.history_offset = offsets.remove(&plan.path);
        true
    });
    for (path, offset) in offsets {
        if let Some(mut plan) = scan.history_candidates.remove(&path) {
            plan.history_offset = Some(offset);
            scan.rewrite_plans.push(plan);
        }
    }
    scan.rewrite_plans.sort_by(|a, b| a.path.cmp(&b.path));
    scan.skipped_locked_rollout_files.sort();
    scan.skipped_locked_rollout_files.dedup();
    cwd
}

/// 扫描和取得协调锁之间可能已产生新分页。只读新增文件的头，连同被引用的父片一起延期。
fn defer_new_rollouts(
    home: &Path,
    stamps: &HashMap<PathBuf, (u64, Option<SystemTime>)>,
    threads: &HashMap<PathBuf, String>,
    skipped: &mut HashSet<String>,
    skipped_files: &mut Vec<PathBuf>,
) -> anyhow::Result<()> {
    let mut parents = HashSet::new();
    let mut added = Vec::new();
    for path in rollout_files(home)? {
        if stamps.contains_key(&path) || skipped_files.binary_search(&path).is_ok() {
            continue;
        }
        if let Some(meta) = rollout::header(&path)? {
            skipped.insert(meta.id);
            if let Some(parent) = meta.history_base {
                parents.insert(uuid::Uuid::parse_str(&parent)?);
            }
        } else if let Some(physical) = rollout::physical_id(&path) {
            skipped.insert(physical.to_string());
        }
        added.push(path);
    }
    if !parents.is_empty() {
        for (path, id) in threads {
            if rollout::physical_id(path).is_some_and(|key| parents.contains(&key)) {
                skipped.insert(id.clone());
            }
        }
    }
    skipped_files.extend(added);
    Ok(())
}

fn report_scan_progress(
    report_progress: &mut dyn FnMut(ProviderSyncProgress),
    total_rollout_files: usize,
    scanned_rollout_files: usize,
    skipped_locked_rollout_files: usize,
) {
    if scanned_rollout_files == 1
        || scanned_rollout_files == total_rollout_files
        || scanned_rollout_files % PROVIDER_SYNC_PROGRESS_INTERVAL == 0
    {
        report_provider_sync_progress(
            report_progress,
            ProviderSyncProgressPhase::Scanning,
            total_rollout_files,
            scanned_rollout_files,
            0,
            0,
            skipped_locked_rollout_files,
        );
    }
}

fn remote_registration(
    db: &Connection,
    thread_id: &str,
) -> anyhow::Result<Option<RemoteRegistration>> {
    let columns = table_columns(db, "threads")?;
    if !columns.contains("id") {
        return Ok(None);
    }
    let provider = if columns.contains("model_provider") {
        "COALESCE(model_provider, '')"
    } else {
        "''"
    };
    let archived = if columns.contains("archived") {
        "COALESCE(archived, 0)"
    } else {
        "0"
    };
    let rollout = if columns.contains("rollout_path") {
        "COALESCE(rollout_path, '')"
    } else {
        "''"
    };
    let mut stmt = db.prepare(&format!(
        "SELECT {provider}, {archived}, {rollout} FROM threads WHERE id = ?1"
    ))?;
    let mut rows = stmt.query([thread_id])?;
    let Some(row) = rows.next()? else {
        return Ok(None);
    };
    let registration = RemoteRegistration {
        provider: row.get(0)?,
        archived: row.get(1)?,
        rollout_path: row.get(2)?,
    };
    anyhow::ensure!(
        rows.next()?.is_none(),
        "multiple rows for remote control thread"
    );
    Ok(Some(registration))
}

impl RemoteControlScope {
    fn load(home: &Path, thread_id: &str, target: &str) -> anyhow::Result<Self> {
        let mut scope = Self::default();
        for path in codex_plus_core::codex_sqlite::checked_provider_sync_db_paths(home)? {
            let db = open_sqlite_read_only(&path)?;
            if let Some(row) = remote_registration(&db, thread_id)? {
                if row.archived || (row.provider != DEFAULT_PROVIDER && row.provider != target) {
                    scope.ignored.insert(path, row);
                    continue;
                }
                scope.active.insert(path.clone(), row);
            } else if !table_columns(&db, "local_thread_catalog")?.contains("thread_id") {
                continue;
            }
            // 独立的本机目录仍可投影当前会话。含归档或其他供应商副本的库整库排除。
            scope.paths.push(path);
        }
        Ok(scope)
    }

    fn active_rollout(&self, home: &Path) -> anyhow::Result<PathBuf> {
        let mut active = HashSet::new();
        for row in self.active.values() {
            let path = resolve_active_rollout_path(home, &row.rollout_path)?
                .ok_or_else(|| anyhow::anyhow!("waiting for the recorded rollout"))?;
            active.insert(path);
        }
        anyhow::ensure!(
            active.len() == 1,
            "ambiguous active remote control rollouts"
        );
        let path = active.into_iter().next().unwrap();
        for row in self.ignored.values() {
            anyhow::ensure!(
                resolve_active_rollout_path(home, &row.rollout_path)?.as_ref() != Some(&path),
                "active rollout is shared by a different registration"
            );
        }
        Ok(path)
    }
}

fn resolve_active_rollout_path(home: &Path, raw: &str) -> anyhow::Result<Option<PathBuf>> {
    if raw.trim().is_empty() {
        return Ok(None);
    }
    let root = fs::canonicalize(home)?.join("sessions");
    anyhow::ensure!(
        fs::symlink_metadata(&root)?.is_dir(),
        "invalid sessions directory"
    );
    let mut found = None;
    for recorded in rollout_path_candidates(home, raw) {
        let alternate = rollout::alternate_compression_path(&recorded);
        for candidate in std::iter::once(recorded).chain(alternate) {
            if !rollout::is_rollout(&candidate)
                || !candidate
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("rollout-"))
            {
                continue;
            }
            match fs::symlink_metadata(&candidate) {
                Ok(meta) => anyhow::ensure!(meta.is_file(), "invalid remote control rollout"),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error.into()),
            }
            let canonical = fs::canonicalize(&candidate)?;
            if canonical.starts_with(&root) {
                anyhow::ensure!(
                    found.as_ref().is_none_or(|previous| previous == &canonical),
                    "ambiguous remote control rollout path"
                );
                found = Some(canonical);
            }
        }
    }
    Ok(found)
}

/// 按「原样」再「另一种视角」的顺序给出 rollout 路径候选（issue #1424）。
fn rollout_path_candidates(home: &Path, raw: &str) -> Vec<PathBuf> {
    let raw = raw.trim();
    let mut candidates = Vec::new();
    for view in [
        Some(raw.to_string()),
        crate::storage::wsl_path_alternative(raw),
    ]
    .into_iter()
    .flatten()
    {
        let path = PathBuf::from(&view);
        let path = if rollout_view_is_absolute(&view) {
            path
        } else {
            home.join(path)
        };
        if !candidates.contains(&path) {
            candidates.push(path);
        }
    }
    candidates
}

/// 判断某一路径视角是否本身就是绝对路径（issue #1424）。
///
/// 不能直接用 `Path::is_absolute()`：它按**当前宿主**的规则判断，而这里两种视角
/// 天生来自不同宿主——`C:/...` 在 Unix 上不算绝对、`/mnt/c/...` 在 Windows 上不算绝对，
/// 用宿主规则会把另一种视角的绝对路径错误地拼到 home 后面。这两种形式各自在自己的
/// 环境里都是绝对路径，这里显式认出来。
fn rollout_view_is_absolute(view: &str) -> bool {
    let normalized = view.replace('\\', "/");
    let bytes = normalized.as_bytes();
    let drive_prefixed =
        bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'/';
    drive_prefixed || normalized.starts_with("/") || Path::new(view).is_absolute()
}

/// 目标供应商的首行不能证明正文完整。旧版曾在写入中途截断文件，因此重试也校验每一行。
fn scan_remote_rollout(
    home: &Path,
    path: &Path,
    thread_id: &str,
    target: &str,
) -> anyhow::Result<(BulkSessionRewritePlan, bool)> {
    let mut input = rollout::reader(path)?;
    let mut digest = Sha256::new();
    let mut line = String::new();
    let mut original_session_meta_lines = Vec::new();
    let mut rewrite = false;
    let mut has_body = false;
    loop {
        line.clear();
        if input.read_line(&mut line)? == 0 {
            break;
        }
        digest.update(line.as_bytes());
        let (record, _) = split_line_ending(&line);
        if record.trim().is_empty() {
            continue;
        }
        let row: Value = serde_json::from_str(record)
            .map_err(|_| anyhow::anyhow!("incomplete remote control rollout record"))?;
        anyhow::ensure!(row.is_object(), "invalid remote control rollout record");
        if row["type"] != "session_meta" {
            anyhow::ensure!(
                !original_session_meta_lines.is_empty(),
                "missing rollout header"
            );
            has_body = true;
            continue;
        }
        anyhow::ensure!(
            rollout::session_meta_id(&row) == Some(thread_id),
            "rollout identity mismatch"
        );
        let provider = row["payload"]["model_provider"].as_str();
        anyhow::ensure!(
            provider == Some(DEFAULT_PROVIDER) || provider == Some(target),
            "remote control rollout has a conflicting provider"
        );
        rewrite |= provider != Some(target);
        original_session_meta_lines.push(record.to_owned());
    }
    anyhow::ensure!(has_body, "waiting for the remote control rollout body");
    // 单会话收尾只获授权修改登记文件，不能使另一个续接分片的字节边界失效。
    if rewrite && let Some(physical) = rollout::physical_id(path) {
        for other in rollout::files(home)? {
            if let Some(meta) = rollout::header(&other)?
                && meta.end_byte.is_some()
                && meta
                    .history_base
                    .as_deref()
                    .and_then(|id| uuid::Uuid::parse_str(id).ok())
                    == Some(physical)
            {
                anyhow::bail!("remote control rollout is referenced by a history segment");
            }
        }
    }
    Ok((
        BulkSessionRewritePlan {
            path: path.to_owned(),
            original_sha256: format!("{:x}", digest.finalize()),
            original_mtime: fs::metadata(path)?.modified().ok(),
            original_session_meta_lines,
            history_offset: None,
        },
        rewrite,
    ))
}

fn rollout_files(home: &Path) -> anyhow::Result<Vec<PathBuf>> {
    let mut files = rollout::files(home)?;
    files.retain(|path| path.file_name().and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with("rollout-")));
    Ok(files)
}

fn collect_live_thread_ids(home: &Path) -> anyhow::Result<HashSet<String>> {
    let mut ids = HashSet::new();
    for path in rollout::files(home)? {
        if let Some(id) = path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(rollout_thread_id_from_filename)
        {
            ids.insert(id);
        }
        let mut reader = rollout::reader(&path)?;
        let mut line = String::new();
        loop {
            line.clear();
            if reader.read_line(&mut line)? == 0 {
                break;
            }
            let (line, _) = split_line_ending(&line);
            let Ok(record) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            if let Some(id) = rollout::session_meta_id(&record) {
                ids.insert(id.to_string());
            }
        }
    }
    for path in codex_plus_core::codex_sqlite::thread_reference_db_candidates(home)? {
        ids.extend(sqlite_thread_ids(&path)?);
    }
    let history = codex_plus_core::codex_sqlite::codex_thread_history_db_path_from_home(home);
    ids.extend(sqlite_thread_ids(&history)?);
    Ok(ids)
}

fn rollout_thread_id_from_filename(name: &str) -> Option<String> {
    let name = name.strip_suffix(".zst").unwrap_or(name);
    let stem = name.strip_prefix("rollout-")?.strip_suffix(".jsonl")?;
    let candidate = stem.get(stem.len().checked_sub(36)?..)?;
    let valid = candidate
        .chars()
        .enumerate()
        .all(|(index, ch)| match index {
            8 | 13 | 18 | 23 => ch == '-',
            _ => ch.is_ascii_hexdigit(),
        });
    valid.then(|| candidate.to_string())
}

fn sqlite_thread_ids(path: &Path) -> anyhow::Result<HashSet<String>> {
    if !path.try_exists()? {
        return Ok(HashSet::new());
    }
    let db = open_sqlite_read_only(path)?;
    let mut ids = HashSet::new();
    for (table, column) in [
        ("threads", "id"),
        ("thread_turns", "thread_id"),
        ("thread_items", "thread_id"),
        ("local_thread_catalog", "thread_id"),
        ("automation_runs", "thread_id"),
        ("inbox_items", "thread_id"),
        ("sessions", "id"),
        ("messages", "session_id"),
        ("thread_dynamic_tools", "thread_id"),
        ("thread_goals", "thread_id"),
        ("thread_spawn_edges", "parent_thread_id"),
        ("thread_spawn_edges", "child_thread_id"),
        ("stage1_outputs", "thread_id"),
        ("agent_job_items", "assigned_thread_id"),
    ] {
        if !table_columns(&db, table)?.contains(column) {
            continue;
        }
        let mut stmt = db.prepare(&format!(
            "SELECT DISTINCT {column} FROM {table} WHERE COALESCE({column}, '') <> ''"
        ))?;
        ids.extend(
            stmt.query_map([], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<HashSet<_>>>()?,
        );
    }
    Ok(ids)
}

fn sqlite_table_ids(path: &Path, table: &str, column: &str) -> anyhow::Result<HashSet<String>> {
    if !path.exists() {
        return Ok(HashSet::new());
    }
    let db = open_sqlite_read_only(path)?;
    if !table_columns(&db, table)?.contains(column) {
        return Ok(HashSet::new());
    }
    let sql = format!("SELECT DISTINCT {column} FROM {table} WHERE COALESCE({column}, '') <> ''");
    Ok(db
        .prepare(&sql)?
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<HashSet<_>>>()?)
}

fn sqlite_user_thread_ids(path: &Path) -> anyhow::Result<HashSet<String>> {
    if !path.exists() {
        return Ok(HashSet::new());
    }
    let db = open_sqlite_read_only(path)?;
    let columns = table_columns(&db, "local_thread_catalog")?;
    if !columns.contains("thread_id") {
        return Ok(HashSet::new());
    }
    let source_kind = text_expr(&columns, "source_kind", "''");
    let thread_source = text_expr(&columns, "thread_source", "NULL");
    let scope = local_catalog_scope(&db, &columns)?;
    let sql = format!(
        "SELECT thread_id, {source_kind}, {thread_source} FROM local_thread_catalog WHERE COALESCE(thread_id, '') <> ''{scope}"
    );
    let mut ids = HashSet::new();
    for row in db.prepare(&sql)?.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1).unwrap_or_default(),
            row.get::<_, Option<String>>(2).unwrap_or(None),
        ))
    })? {
        let (thread_id, source_kind, thread_source) = row?;
        if !thread_source_marks_non_root(thread_source.as_deref())
            && !source_marks_non_root_agent(&source_kind)
        {
            ids.insert(thread_id);
        }
    }
    Ok(ids)
}

fn plan_session_index_cleanup(
    path: &Path,
    live_thread_ids: &HashSet<String>,
) -> anyhow::Result<Option<SessionIndexCleanupPlan>> {
    if !path.exists() {
        return Ok(None);
    }
    let file = File::open(path)?;
    let mut reader = BufReader::new(file);
    let mut line = String::new();
    let mut hasher = Sha256::new();
    let mut candidates = Vec::new();
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            break;
        }
        hasher.update(line.as_bytes());
        let (line, _) = split_line_ending(&line);
        if let Some(candidate) = known_session_index_candidate(line)
            && !live_thread_ids.contains(&candidate.id)
        {
            candidates.push(candidate);
        }
    }
    Ok(Some(SessionIndexCleanupPlan {
        path: path.to_path_buf(),
        snapshot_sha256: format!("{:x}", hasher.finalize()),
        candidates,
    }))
}

pub(crate) fn known_session_index_candidate(line: &str) -> Option<SessionIndexCleanupCandidate> {
    let record = serde_json::from_str::<Value>(line).ok()?;
    let object = record.as_object()?;
    if object.len() != 3
        || !["id", "thread_name", "updated_at"]
            .iter()
            .all(|key| object.contains_key(*key))
    {
        return None;
    }
    let id = object.get("id")?.as_str()?.trim();
    let thread_name = object.get("thread_name")?.as_str()?;
    let updated_at = object.get("updated_at")?.as_str()?;
    if id.is_empty() || updated_at.trim().is_empty() {
        return None;
    }
    Some(SessionIndexCleanupCandidate {
        id: id.to_string(),
        thread_name: thread_name.to_string(),
        updated_at: updated_at.to_string(),
    })
}

fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

pub fn preview_session_index_cleanup(
    codex_home: Option<&Path>,
) -> anyhow::Result<SessionIndexCleanupPreview> {
    let home = codex_home
        .map(Path::to_path_buf)
        .unwrap_or_else(default_codex_home_dir);
    let live_thread_ids = collect_live_thread_ids(&home)?;
    let plan = plan_session_index_cleanup(&home.join("session_index.jsonl"), &live_thread_ids)?;
    Ok(match plan {
        Some(plan) => SessionIndexCleanupPreview {
            snapshot_sha256: plan.snapshot_sha256,
            candidates: plan.candidates,
        },
        None => SessionIndexCleanupPreview {
            snapshot_sha256: sha256_hex(&[]),
            candidates: Vec::new(),
        },
    })
}

pub fn apply_session_index_cleanup(
    codex_home: Option<&Path>,
    expected_snapshot_sha256: &str,
    confirmed_thread_ids: &[String],
) -> Result<SessionIndexCleanupResult, SessionIndexCleanupApplyError> {
    let require_stopped_app = codex_home.is_none();
    if require_stopped_app {
        ensure_codex_app_stopped(None)?;
    }
    let home = codex_home
        .map(Path::to_path_buf)
        .unwrap_or_else(default_codex_home_dir);
    let lock_dir = home.join("tmp/provider-sync.lock");
    let _lock_guard = acquire_lock(&lock_dir).map_err(|error| cleanup_apply_error(error, None))?;
    let result = (|| {
        let live_thread_ids = collect_live_thread_ids(&home)
            .map_err(|error| cleanup_apply_error(error, None))?;
        let plan = plan_session_index_cleanup(&home.join("session_index.jsonl"), &live_thread_ids)
            .map_err(|error| cleanup_apply_error(error, None))?
            .ok_or_else(|| cleanup_apply_error("session_index.jsonl 不存在，无法清理", None))?;
        if plan.snapshot_sha256 != expected_snapshot_sha256 {
            return Err(cleanup_apply_error(
                "session_index.jsonl 已在预览后发生变化；为避免覆盖 Codex 新内容，本次清理已中止，请重新预览",
                None,
            ));
        }
        let candidate_ids = plan
            .candidates
            .iter()
            .map(|candidate| candidate.id.as_str())
            .collect::<HashSet<_>>();
        let selected_ids = confirmed_thread_ids
            .iter()
            .map(|id| id.trim())
            .filter(|id| !id.is_empty())
            .map(ToString::to_string)
            .collect::<HashSet<_>>();
        if selected_ids
            .iter()
            .any(|id| !candidate_ids.contains(id.as_str()))
        {
            return Err(cleanup_apply_error(
                "确认列表已过期或包含非候选任务；本次清理未执行，请重新预览",
                None,
            ));
        }
        let removed_entries = plan
            .candidates
            .iter()
            .filter(|candidate| selected_ids.contains(&candidate.id))
            .count();
        if removed_entries == 0 {
            return Ok(SessionIndexCleanupResult {
                pruned_entries: 0,
                backup_dir: None,
            });
        }
        let backup_dir = create_session_index_cleanup_backup(&home, &plan, removed_entries)?;
        if require_stopped_app {
            ensure_codex_app_stopped(Some(backup_dir.clone()))?;
        }
        let mut streamed_removed_entries = None;
        let write_result = codex_plus_core::settings::atomic_write_with(&plan.path, |file| {
            let mut writer = BufWriter::new(file);
            let removed = stream_filtered_session_index(
                &plan.path,
                &plan.snapshot_sha256,
                &selected_ids,
                &mut writer,
            )?;
            writer.flush()?;
            streamed_removed_entries = Some(removed);
            Ok(())
        });
        if let Err(error) = write_result {
            if error_chain_contains(&error, SESSION_INDEX_SNAPSHOT_CHANGED_ERROR) {
                return Err(cleanup_apply_error(
                    "session_index.jsonl 在写入前再次发生变化；未覆盖 Codex 新内容，请重新预览",
                    Some(backup_dir),
                ));
            }
            return Err(cleanup_apply_error(
                format!(
                    "原子写入 session_index.jsonl 失败；原文件未被主动覆盖，可从备份目录手动恢复：{error}"
                ),
                Some(backup_dir),
            ));
        }
        let _ = prune_backups(&home);
        Ok(SessionIndexCleanupResult {
            pruned_entries: streamed_removed_entries.unwrap_or(0),
            backup_dir: Some(backup_dir),
        })
    })();
    result
}

// 单线程删除与撤销均按名称索引的实际读取格式匹配，保留旧版行、扩展字段和追加顺序。
// 无主索引清理和无人值守的自动清理仍只接受已知的严格格式。
fn local_index_entry_matches(line: &str, thread_id: &str) -> bool {
    serde_json::from_str::<Value>(line).is_ok_and(|row| {
        row["id"].as_str().is_some_and(|id| thread_key_matches(id.trim(), thread_id))
            && row["thread_name"].is_string()
            && ["host_id", "hostId"].iter().all(|key| {
                row.get(*key).is_none_or(|host| host.is_null() || host == "local")
            })
    })
}

/// Return the `session_index.jsonl` lines (without trailing newline) that
/// reference `thread_id`. Used by the delete flow to keep a backup of the
/// entries it is about to remove.
pub fn session_index_lines_for_thread(
    codex_home: &Path,
    thread_id: &str,
) -> anyhow::Result<Vec<String>> {
    let path = codex_home.join("session_index.jsonl");
    if !path.exists() {
        return Ok(Vec::new());
    }
    let text = fs::read_to_string(&path)?;
    let mut lines = Vec::new();
    for segment in text.split_inclusive('\n') {
        let (line, _) = split_line_ending(segment);
        if local_index_entry_matches(line, thread_id) {
            lines.push(line.to_string());
        }
    }
    Ok(lines)
}

/// Remove every `session_index.jsonl` entry for `thread_id` and write the
/// result back atomically. Returns the number of removed entries.
///
/// Best-effort: returns `Ok(0)` without writing when the file is missing or
/// changed since it was read, so a delete flow never clobbers fresh entries.
pub fn remove_session_index_entry(codex_home: &Path, thread_id: &str) -> anyhow::Result<usize> {
    remove_session_index_entries(codex_home, thread_id, None)
}

pub(crate) fn remove_backed_up_index_entries(
    home: &Path,
    thread_id: &str,
    expected: Option<&Value>,
) -> anyhow::Result<()> {
    let lines = expected.and_then(Value::as_array).map_or(&[][..], Vec::as_slice);
    let removed = remove_session_index_entries(home, thread_id, Some(lines))?;
    anyhow::ensure!(removed == lines.len(), "session_index.jsonl changed before cleanup");
    Ok(())
}

fn remove_session_index_entries(
    codex_home: &Path,
    thread_id: &str,
    expected: Option<&[Value]>,
) -> anyhow::Result<usize> {
    let path = codex_home.join("session_index.jsonl");
    if !path.exists() {
        return Ok(0);
    }
    let original = fs::read_to_string(&path)?;
    let mut next_text = String::with_capacity(original.len());
    let mut removed_entries = 0;
    for segment in original.split_inclusive('\n') {
        let (line, _) = split_line_ending(segment);
        if !local_index_entry_matches(line, thread_id) {
            next_text.push_str(segment);
            continue;
        }
        if let Some(lines) = expected {
            anyhow::ensure!(
                lines.get(removed_entries).and_then(Value::as_str) == Some(line),
                "session_index.jsonl changed before cleanup"
            );
        }
        removed_entries += 1;
    }
    anyhow::ensure!(
        expected.is_none_or(|lines| lines.len() == removed_entries),
        "session_index.jsonl changed before cleanup"
    );
    if removed_entries == 0 {
        return Ok(0);
    }
    if fs::read(&path)? != original.as_bytes() {
        return Ok(0);
    }
    codex_plus_core::settings::atomic_write(&path, next_text.as_bytes())?;
    Ok(removed_entries)
}

/// 删除 Codex 侧边栏对线程的本地引用。
///
/// 线程正文由 `state_5.sqlite`/rollout 文件保存，而侧边栏还会从全局状态和
/// `sqlite/codex-dev.db` 的目录缓存读取条目。删除正文时必须同步清理这些缓存，
/// 否则重启后仍会显示一个无法恢复的“幽灵会话”。该操作按 thread id 精确匹配，
/// 可重复执行；缓存不存在或目标不存在均视为成功。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ThreadSidebarCleanupResult {
    pub global_state_entries_removed: usize,
    pub catalog_rows_removed: usize,
}

/// Capture the thread-specific sidebar data that is about to be removed.
/// The snapshot is embedded in the normal delete backup so undo can restore only
/// this thread's entries without replacing unrelated global state.
pub fn snapshot_thread_sidebar_references(
    codex_home: &Path,
    thread_id: &str,
) -> anyhow::Result<Value> {
    let thread_id = thread_id.strip_prefix("local:").unwrap_or(thread_id);
    let global_state = snapshot_thread_from_global_state(codex_home, thread_id)?;
    let catalog = snapshot_thread_from_catalog_dbs(codex_home, thread_id)?;
    Ok(json!({
        "thread_id": thread_id,
        "project_maps_included": true,
        "global_state": global_state,
        "catalog": catalog,
    }))
}

// The checked core discovery probes all SQLite files, but returns only session DBs.
// Catalog-only DBs in the same roots must also participate in the host veto.
pub(crate) fn retention_sidebar_paths(home: &Path) -> anyhow::Result<Vec<PathBuf>> {
    let home = fs::canonicalize(home)?;
    use crate::retention_state::checked_entry;
    let mut roots = vec![home.to_path_buf()];
    if let Some(value) = std::env::var_os("CODEX_SQLITE_HOME") {
        let value = value.to_str().ok_or_else(|| anyhow::anyhow!("invalid CODEX_SQLITE_HOME"))?.trim();
        if !value.is_empty() {
            roots.push(PathBuf::from(value));
        }
    }
    let config = home.join("config.toml");
    if checked_entry(&config, false)?.is_some() {
        let text = fs::read_to_string(config)?;
        let config: toml::Value = text.trim_start_matches('\u{feff}').parse()?;
        if let Some(value) = config.get("sqlite_home") {
            roots.push(PathBuf::from(value.as_str().ok_or_else(|| anyhow::anyhow!("invalid sqlite_home"))?));
        }
    }
    let mut paths = std::collections::BTreeSet::new();
    for root in roots {
        for dir in [root.clone(), root.join("sqlite")] {
            if checked_entry(&dir, true)?.is_none() {
                anyhow::ensure!(dir != root, "SQLite root disappeared");
                continue;
            }
            for entry in fs::read_dir(dir)? {
                let path = entry?.path();
                if path.extension().and_then(|ext| ext.to_str()).is_some_and(|ext| {
                    ["db", "sqlite", "sqlite3"].iter().any(|known| ext.eq_ignore_ascii_case(known))
                }) {
                    anyhow::ensure!(checked_entry(&path, false)?.is_some(), "SQLite database disappeared");
                    for sidecar in codex_plus_core::codex_sqlite::codex_sqlite_sidecar_paths(&path) {
                        checked_entry(&sidecar, false)?;
                    }
                    paths.insert(fs::canonicalize(path)?);
                }
            }
        }
    }
    Ok(paths.into_iter().collect())
}

/// 新目录按已登记的本机 host 限定写入范围。无 host 表的旧版只认字面量 local。
pub(crate) fn local_catalog_scope(
    db: &Connection,
    columns: &HashSet<String>,
) -> anyhow::Result<&'static str> {
    if !columns.contains("host_id") {
        return Ok("");
    }
    let hosts = table_columns(db, "local_thread_catalog_hosts")?;
    Ok(local_catalog_host_filter(&hosts))
}

pub(crate) fn local_catalog_host_filter(hosts: &HashSet<String>) -> &'static str {
    if hosts.is_empty() {
        return " AND host_id COLLATE BINARY = 'local'";
    }
    if !hosts.contains("host_id") {
        return " AND 0";
    }
    if hosts.contains("host_kind") {
        " AND host_id COLLATE BINARY IN (SELECT host_id FROM local_thread_catalog_hosts
            WHERE trim(host_id) <> '' GROUP BY host_id COLLATE BINARY
            HAVING count(*) = 1 AND lower(host_kind) = 'local')"
    } else {
        " AND host_id COLLATE BINARY = 'local' AND
            (SELECT count(*) FROM local_thread_catalog_hosts WHERE host_id COLLATE BINARY = 'local') = 1"
    }
}

fn manual_catalog_rows(
    db: &Connection,
    table: &str,
    thread_id: &str,
) -> anyhow::Result<Vec<Value>> {
    let columns = table_columns(db, table)?;
    if !columns.contains("thread_id") {
        return Ok(Vec::new());
    }
    let scope = local_catalog_scope(db, &columns)?;
    select_dicts(
        db,
        &format!("SELECT * FROM {table} WHERE thread_id = ?1{scope}"),
        &[&thread_id],
    )
}

fn verified_sidebar_host(db: &Connection, host_id: &str) -> anyhow::Result<bool> {
    let columns = table_columns(db, "local_thread_catalog_hosts")?;
    if host_id.trim().is_empty() || !columns.contains("host_id") {
        return Ok(false);
    }
    let scope = if columns.contains("host_kind") {
        " AND lower(host_kind) = 'local'"
    } else if host_id == "local" {
        ""
    } else {
        return Ok(false);
    };
    let count: bool = db.query_row(
        &format!("SELECT count(*) = 1 AND sum(CASE WHEN 1 = 1{scope} THEN 1 ELSE 0 END) = 1
                  FROM local_thread_catalog_hosts WHERE host_id COLLATE BINARY = ?1"),
        [host_id],
        |row| row.get(0),
    )?;
    Ok(count)
}

fn retention_catalog_rows(
    db: &Connection,
    table: &str,
    thread_id: &str,
) -> anyhow::Result<Vec<Value>> {
    let columns = table_columns(db, table)?;
    if columns.is_empty() {
        return Ok(Vec::new());
    }
    anyhow::ensure!(columns.contains("thread_id"), "unverified sidebar schema");
    let rows = crate::storage::select_retention_dicts(
        db,
        &format!("SELECT * FROM {table} WHERE thread_id IN (?1, ?2)"),
        &[&thread_id, &format!("local:{thread_id}")],
    )?;
    for row in &rows {
        let Some(host_id) = row["host_id"].as_str() else {
            anyhow::bail!("sidebar_host_unverified");
        };
        anyhow::ensure!(
            row["thread_id"].as_str() == Some(thread_id) && verified_sidebar_host(db, host_id)?,
            "sidebar_host_unverified"
        );
    }
    Ok(rows)
}

pub(crate) fn snapshot_local_retention_sidebar(
    home: &Path,
    paths: &[PathBuf],
    thread_id: &str,
) -> anyhow::Result<Value> {
    let path = home.join(".codex-global-state.json");
    if crate::retention_state::checked_entry(&path, false)?.is_some() {
        let state: Value = serde_json::from_slice(&fs::read(path)?)?;
        let root = state.as_object().ok_or_else(|| anyhow::anyhow!("invalid global sidebar state"))?;
        let check_key = |key: &str| {
            let decoded = key.replace("%3A", ":").replace("%3a", ":");
            anyhow::ensure!(
                !decoded.strip_suffix(thread_id).is_some_and(|prefix| prefix.ends_with(':'))
                    || thread_key_matches(key, thread_id) || sidebar_atom_key_matches(key, thread_id),
                "sidebar_host_unverified"
            );
            Ok(())
        };
        if let Some(ids) = root.get("projectless-thread-ids") {
            for id in ids.as_array().ok_or_else(|| anyhow::anyhow!("invalid projectless thread list"))? {
                check_key(id.as_str().ok_or_else(|| anyhow::anyhow!("invalid projectless thread ID"))?)?;
            }
        }
        for (name, value) in root {
            if name != "electron-persisted-atom-state" && !sidebar_thread_map(name, true) {
                continue;
            }
            for key in value.as_object().ok_or_else(|| anyhow::anyhow!("invalid global sidebar map"))?.keys() {
                check_key(key)?;
            }
        }
        anyhow::ensure!(
            local_sidebar_owner(root, thread_id)
                && local_sidebar_owner(root, &format!("local:{thread_id}")),
            "sidebar_host_unverified"
        );
    }
    let mut catalog = Vec::new();
    for path in paths {
        let db = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW)?;
        db.busy_timeout(std::time::Duration::ZERO)?;
        for table in SIDEBAR_CATALOG_TABLES {
            let rows = retention_catalog_rows(&db, table, thread_id)?;
            if !rows.is_empty() {
                catalog.push(json!({"db_path": path, "table": table, "rows": rows}));
            }
        }
    }
    let global = snapshot_thread_from_global_state(home, thread_id)?;
    if let Some(ids) = global["projectless-thread-ids"].as_array() {
        anyhow::ensure!(
            ids.iter().map(|id| id.as_str().unwrap()).collect::<HashSet<_>>().len() == ids.len(),
            "duplicate sidebar references cannot be restored exactly"
        );
    }
    Ok(json!({"thread_id": thread_id, "local_only": true,
        "global_state": global, "catalog": catalog}))
}

pub(crate) fn remove_local_retention_sidebar(
    home: &Path,
    paths: &[PathBuf],
    thread_id: &str,
    expected: &Value,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        &snapshot_local_retention_sidebar(home, paths, thread_id)? == expected,
        "sidebar changed before retention cleanup"
    );
    for path in paths {
        let entries = expected["catalog"].as_array().unwrap().iter().filter(|entry| {
            entry["db_path"].as_str().is_some_and(|p| Path::new(p) == path)
        }).collect::<Vec<_>>();
        if entries.is_empty() {
            continue;
        }
        let mut db = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW)?;
        db.busy_timeout(std::time::Duration::ZERO)?;
        db.pragma_update(None, "foreign_keys", "ON")?;
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let before: usize = tx.query_row("SELECT total_changes()", [], |row| row.get(0))?;
        let mut removed = 0;
        for entry in entries {
            let table = entry["table"].as_str().unwrap();
            let rows = retention_catalog_rows(&tx, table, thread_id)?;
            anyhow::ensure!(entry["rows"] == json!(rows), "sidebar catalog changed before cleanup");
            let mut hosts = std::collections::BTreeMap::new();
            for row in &rows {
                *hosts.entry(row["host_id"].as_str().unwrap()).or_insert(0) += 1;
            }
            for (host, count) in hosts {
                let affected = tx.execute(
                    &format!("DELETE FROM {table} WHERE thread_id = ?1 AND host_id COLLATE BINARY = ?2"),
                    [thread_id, host],
                )?;
                anyhow::ensure!(affected == count, "sidebar catalog delete conflict");
                removed += affected;
            }
        }
        let after: usize = tx.query_row("SELECT total_changes()", [], |row| row.get(0))?;
        anyhow::ensure!(after - before == removed, "unexpected sidebar catalog delete side effects");
        let metadata_columns = table_columns(&tx, "local_thread_catalog_metadata")?;
        update_local_catalog_metadata(&tx, &metadata_columns, removed)?;
        tx.commit()?;
    }
    remove_thread_from_global_state(home, thread_id, &expected["global_state"])?;
    crate::retention_state::checked_entry(&thread_tombstone_path(home), false)?;
    record_thread_tombstone(home, thread_id)?;
    Ok(())
}

fn snapshot_catalog_paths(home: &Path, snapshot: &Value) -> anyhow::Result<HashSet<PathBuf>> {
    if snapshot["local_only"] == true {
        codex_plus_core::codex_sqlite::checked_session_db_paths_from_home(home)?;
        Ok(retention_sidebar_paths(home)?.into_iter().collect())
    } else {
        sidebar_catalog_db_paths(home)
    }
}

/// Restore a previously captured sidebar snapshot. Reject conflicting values
/// before replacing any thread-specific data.
pub fn restore_thread_sidebar_references(
    codex_home: &Path,
    snapshot: &Value,
) -> anyhow::Result<usize> {
    validate_thread_sidebar_snapshot(codex_home, snapshot)?;
    let thread_id = snapshot
        .get("thread_id")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let mut restored = restore_thread_to_global_state(codex_home, thread_id, snapshot, false)?;
    restored += restore_thread_to_catalog_dbs(codex_home, thread_id, snapshot)?;
    // issue #2199：撤销删除要连墓碑一起撤，否则恢复的会话在下次修复时又被跳过。
    // 放在恢复之后：恢复本身可能失败，但用户的「恢复」意图已经明确表达。
    if !thread_id.is_empty() {
        clear_thread_tombstones(
            codex_home,
            &HashSet::from([thread_id
                .strip_prefix("local:")
                .unwrap_or(thread_id)
                .to_string()]),
        );
    }
    Ok(restored)
}

pub fn validate_thread_sidebar_snapshot(codex_home: &Path, snapshot: &Value) -> anyhow::Result<()> {
    let thread_id = snapshot
        .get("thread_id")
        .and_then(Value::as_str)
        .filter(|id| !id.trim().is_empty())
        .ok_or_else(|| anyhow::anyhow!("sidebar snapshot is missing thread_id"))?;
    if snapshot["local_only"] != true {
        restore_thread_to_global_state(codex_home, thread_id, snapshot, true)?;
    }
    if let Some(catalog) = snapshot.get("catalog") {
        let entries = catalog
            .as_array()
            .ok_or_else(|| anyhow::anyhow!("sidebar snapshot catalog must be an array"))?;
        let allowed_paths = snapshot_catalog_paths(codex_home, snapshot)?;
        for entry in entries {
            let table = entry
                .get("table")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow::anyhow!("sidebar catalog entry is missing table"))?;
            if !SIDEBAR_CATALOG_TABLES.contains(&table) {
                anyhow::bail!("unsupported sidebar catalog table: {table}");
            }
            let path = entry
                .get("db_path")
                .and_then(Value::as_str)
                .map(PathBuf::from)
                .ok_or_else(|| anyhow::anyhow!("sidebar catalog entry is missing db_path"))?;
            let canonical = fs::canonicalize(&path)?;
            if !allowed_paths.contains(&canonical) {
                anyhow::bail!("sidebar catalog database is not an allowed Codex database");
            }
            let rows = entry
                .get("rows")
                .and_then(Value::as_array)
                .ok_or_else(|| anyhow::anyhow!("sidebar catalog entry rows must be an array"))?;
            let db = open_sqlite_read_only(&canonical)?;
            let columns = table_columns(&db, table)?;
            anyhow::ensure!(
                columns.contains("thread_id"),
                "sidebar table missing thread_id"
            );
            for row in rows {
                let row_id = row
                    .get("thread_id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| anyhow::anyhow!("sidebar catalog row is missing thread_id"))?;
                if row_id != thread_id {
                    anyhow::bail!("sidebar catalog row thread_id does not match snapshot");
                }
                verify_sidebar_row(&db, &columns, row, snapshot["local_only"] == true)?;
            }
            if snapshot["local_only"] != true {
                let present = manual_catalog_rows(&db, table, thread_id)?;
                anyhow::ensure!(
                    crate::storage::session_retention::missing_rows(rows, &present).is_some(),
                    "sidebar restore conflict"
                );
            }
        }
    }
    Ok(())
}

fn verify_sidebar_row(
    db: &Connection,
    columns: &HashSet<String>,
    row: &Value,
    strict: bool,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        row.as_object()
            .is_some_and(|values| values.keys().all(|key| columns.contains(key))),
        "sidebar restore schema changed"
    );
    if strict || columns.contains("host_id") {
        let host = row["host_id"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("sidebar_host_unverified"))?;
        let legacy = !strict && !has_table(db, "local_thread_catalog_hosts")? && host == "local";
        anyhow::ensure!(
            columns.contains("host_id") && (legacy || verified_sidebar_host(db, host)?),
            "sidebar restore scope is no longer verified"
        );
    }
    Ok(())
}

const SIDEBAR_CATALOG_TABLES: [&str; 3] = [
    "local_thread_catalog",
    "thread_timeline_ledger",
    "local_thread_catalog_scan_entries",
];

fn snapshot_thread_from_global_state(codex_home: &Path, thread_id: &str) -> anyhow::Result<Value> {
    let path = codex_home.join(".codex-global-state.json");
    if !path.exists() {
        return Ok(json!({}));
    }
    let value: Value = serde_json::from_slice(&fs::read(path)?)?;
    Ok(thread_global_entries(&value, thread_id, true))
}

fn sidebar_thread_map(key: &str, include_project_maps: bool) -> bool {
    use crate::session_relocate::{THREAD_PATH_MAPS, is_thread_path_map};
    if key == "thread-writable-roots" || THREAD_PATH_MAPS.contains(&key) {
        return true;
    }
    include_project_maps
        && (matches!(key, "thread-project-assignments" | "thread-project-membership-host-ids")
            || is_thread_path_map(key, &THREAD_PATH_MAPS))
}

fn local_sidebar_owner(root: &Map<String, Value>, id: &str) -> bool {
    root.get("thread-project-membership-host-ids")
        .and_then(|hosts| hosts.get(id))
        .is_none_or(|host| host == "local")
        && root.get("thread-project-assignments")
            .and_then(|projects| projects.get(id))
            .and_then(|project| project.get("projectKind"))
            .is_none_or(|kind| kind == "local")
}

fn thread_global_entries(value: &Value, thread_id: &str, include_project_maps: bool) -> Value {
    let Some(root) = value.as_object() else {
        return json!({});
    };
    // 有显式远端归属时，裸 ID 表示远端投影，本机只认带 local: 前缀的条目。
    let bare_local = local_sidebar_owner(root, thread_id);
    let local_id = format!("local:{thread_id}");
    let prefixed_local = local_sidebar_owner(root, &local_id);
    let matches = |key: &str| {
        (bare_local && key == thread_id) || (prefixed_local && key == local_id)
    };
    let mut snapshot = Map::new();
    if let Some(ids) = root.get("projectless-thread-ids").and_then(Value::as_array) {
        let values = ids
            .iter()
            .filter(|value| value.as_str().is_some_and(matches))
            .cloned()
            .collect::<Vec<_>>();
        if !values.is_empty() {
            snapshot.insert("projectless-thread-ids".to_string(), Value::Array(values));
        }
    }
    let mut maps = Map::new();
    for (key, values) in root {
        if sidebar_thread_map(key, include_project_maps) && let Some(map) = values.as_object() {
            let entries = map
                .iter()
                .filter(|(key, _)| matches(key))
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect::<Map<_, _>>();
            if !entries.is_empty() {
                maps.insert(key.to_string(), Value::Object(entries));
            }
        }
    }
    if !maps.is_empty() {
        snapshot.insert("thread_maps".to_string(), Value::Object(maps));
    }
    if let Some(atom) = root
        .get("electron-persisted-atom-state")
        .and_then(Value::as_object)
    {
        let entries = atom
            .iter()
            .filter(|(key, _)| {
                sidebar_atom_key_matches(key, thread_id)
                    && if key.ends_with(&format!(":{thread_id}")) { bare_local } else { prefixed_local }
            })
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect::<Map<_, _>>();
        if !entries.is_empty() {
            snapshot.insert("atom_entries".to_string(), Value::Object(entries));
        }
    }
    Value::Object(snapshot)
}

fn snapshot_thread_from_catalog_dbs(codex_home: &Path, thread_id: &str) -> anyhow::Result<Value> {
    let mut entries = Vec::new();
    for path in codex_plus_core::codex_sqlite::writable_thread_reference_db_paths_from_home(codex_home)
    {
        if !path.exists() {
            continue;
        }
        let db = open_sqlite_read_only(&path)?;
        for table in SIDEBAR_CATALOG_TABLES {
            let rows = manual_catalog_rows(&db, table, thread_id)?;
            if !rows.is_empty() {
                entries.push(json!({
                    "db_path": path.to_string_lossy(),
                    "table": table,
                    "rows": rows,
                }));
            }
        }
    }
    Ok(Value::Array(entries))
}

fn restore_thread_to_global_state(
    codex_home: &Path,
    thread_id: &str,
    snapshot: &Value,
    preflight: bool,
) -> anyhow::Result<usize> {
    let global = snapshot.get("global_state").unwrap_or(&Value::Null);
    if global.as_object().is_none_or(Map::is_empty) {
        return Ok(0);
    }
    let path = codex_home.join(".codex-global-state.json");
    let original = read_sidebar_snapshot_bytes(&path)?;
    let mut state = original
        .as_deref()
        .map(serde_json::from_slice::<Value>)
        .transpose()?
        .unwrap_or_else(|| json!({}));
    // 旧备份从未清理项目映射，撤销时保留当时留在文件中的条目。
    let include_project_maps = snapshot["project_maps_included"] == true || snapshot["local_only"] == true;
    let before = thread_global_entries(&state, thread_id, include_project_maps);
    let root = state
        .as_object_mut()
        .ok_or_else(|| anyhow::anyhow!("invalid global sidebar state"))?;
    let mut restored = 0usize;
    if let Some(values) = global
        .get("projectless-thread-ids")
        .and_then(Value::as_array)
    {
        let ids = root
            .entry("projectless-thread-ids")
            .or_insert_with(|| Value::Array(Vec::new()));
        let ids = ids
            .as_array_mut()
            .ok_or_else(|| anyhow::anyhow!("invalid projectless thread list"))?;
        let present = before["projectless-thread-ids"]
            .as_array()
            .map_or(&[][..], Vec::as_slice);
        let missing = crate::storage::session_retention::missing_rows(values, present)
            .ok_or_else(|| anyhow::anyhow!("sidebar restore conflict"))?;
        restored += missing.len();
        ids.extend(missing);
    }
    if let Some(maps) = global.get("thread_maps").and_then(Value::as_object) {
        for (key, entries) in maps {
            let entries = entries
                .as_object()
                .ok_or_else(|| anyhow::anyhow!("invalid sidebar entries"))?;
            restored += restore_missing_map_entries(root, key, entries)?;
        }
    }
    if let Some(entries) = global.get("atom_entries").and_then(Value::as_object) {
        restored += restore_missing_map_entries(root, "electron-persisted-atom-state", entries)?;
    }
    if snapshot["local_only"] != true {
        anyhow::ensure!(
            &thread_global_entries(&state, thread_id, include_project_maps) == global,
            "sidebar restore conflict"
        );
    }
    if restored == 0 || preflight {
        return Ok(0);
    }
    if read_sidebar_snapshot_bytes(&path)? != original {
        anyhow::bail!(".codex-global-state.json changed while restoring sidebar state");
    }
    codex_plus_core::settings::atomic_write(
        &path,
        serde_json::to_string_pretty(&state)?.as_bytes(),
    )?;
    Ok(restored)
}

fn restore_missing_map_entries(
    root: &mut Map<String, Value>,
    key: &str,
    entries: &Map<String, Value>,
) -> anyhow::Result<usize> {
    let mut restored = 0usize;
    let target = root
        .entry(key)
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or_else(|| anyhow::anyhow!("invalid sidebar map"))?;
    for (entry_key, value) in entries {
        if let Some(current) = target.get(entry_key) {
            anyhow::ensure!(current == value, "sidebar restore conflict");
        } else {
            target.insert(entry_key.clone(), value.clone());
            restored += 1;
        }
    }
    Ok(restored)
}

fn restore_thread_to_catalog_dbs(
    codex_home: &Path,
    thread_id: &str,
    snapshot: &Value,
) -> anyhow::Result<usize> {
    let Some(entries) = snapshot.get("catalog").and_then(Value::as_array) else {
        return Ok(0);
    };
    let allowed_paths = snapshot_catalog_paths(codex_home, snapshot)?;
    let mut restored_total = 0usize;
    for entry in entries {
        let path = PathBuf::from(entry["db_path"].as_str().unwrap_or_default());
        let canonical = fs::canonicalize(&path)?;
        if !allowed_paths.contains(&canonical) {
            anyhow::bail!("sidebar catalog database is not an allowed Codex database");
        }
        let table = entry["table"].as_str().unwrap_or_default();
        let rows = entry["rows"].as_array().cloned().unwrap_or_default();
        let mut db = open_sqlite_read_write(&path)?;
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let columns = table_columns(&tx, table)?;
        let strict = snapshot["local_only"] == true;
        let present = if strict {
            Vec::new()
        } else {
            manual_catalog_rows(&tx, table, thread_id)?
        };
        let missing = crate::storage::session_retention::missing_rows(&rows, &present)
            .ok_or_else(|| anyhow::anyhow!("sidebar restore conflict"))?;
        let mut restored = 0usize;
        for row in &missing {
            verify_sidebar_row(&tx, &columns, row, strict)?;
            let inserted = insert_row_ignore(&tx, table, row.as_object().unwrap())?;
            anyhow::ensure!(inserted == 1, "sidebar restore conflict");
            restored += inserted;
        }
        if !strict {
            let actual = manual_catalog_rows(&tx, table, thread_id)?;
            anyhow::ensure!(
                actual.len() == rows.len()
                    && crate::storage::session_retention::missing_rows(&rows, &actual).is_some(),
                "sidebar restore failed verification"
            );
        }
        if restored > 0 {
            let metadata_columns = table_columns(&tx, "local_thread_catalog_metadata")?;
            update_local_catalog_metadata(&tx, &metadata_columns, restored)?;
        }
        tx.commit()?;
        restored_total += restored;
    }
    Ok(restored_total)
}

fn insert_row_ignore(
    db: &Connection,
    table: &str,
    row: &Map<String, Value>,
) -> anyhow::Result<usize> {
    let columns: Vec<&String> = row.keys().collect();
    if columns.is_empty() {
        return Ok(0);
    }
    let quoted = columns
        .iter()
        .map(|column| format!("\"{}\"", column.replace('\"', "\"\"")))
        .collect::<Vec<_>>()
        .join(", ");
    let marks = (0..columns.len())
        .map(|index| format!("?{}", index + 1))
        .collect::<Vec<_>>()
        .join(", ");
    let values = columns
        .iter()
        .map(|column| json_to_sql_value(&row[*column]))
        .collect::<Vec<_>>();
    let refs = values
        .iter()
        .map(|value| value as &dyn ToSql)
        .collect::<Vec<_>>();
    Ok(db.execute(
        &format!("INSERT OR IGNORE INTO \"{table}\" ({quoted}) VALUES ({marks})"),
        refs.as_slice(),
    )?)
}

fn sidebar_catalog_db_paths(codex_home: &Path) -> anyhow::Result<HashSet<PathBuf>> {
    Ok(
        codex_plus_core::codex_sqlite::writable_thread_reference_db_paths_from_home(codex_home)
            .into_iter()
            .filter_map(|path| fs::canonicalize(path).ok())
            .collect(),
    )
}

fn thread_key_matches(key: &str, thread_id: &str) -> bool {
    key == thread_id || key == format!("local:{thread_id}")
}

fn sidebar_atom_key_matches(key: &str, thread_id: &str) -> bool {
    let encoded_local = format!("local%3A{thread_id}");
    [
        format!("thread-client-id-v1:{thread_id}"),
        format!("thread-client-id-v1:{encoded_local}"),
        format!("thread-reference-capability:{thread_id}"),
        format!("thread-reference-capability:{encoded_local}"),
    ]
    .iter()
    .any(|candidate| key == candidate)
}

fn thread_tombstone_path(codex_home: &Path) -> PathBuf {
    codex_home.join(THREAD_TOMBSTONE_RELATIVE_PATH)
}

/// 读取删除墓碑（已删除、不得被索引重建复活的 thread id）。
///
/// 墓碑只是「修复时跳过」的抑制信息，不是用户数据：文件缺失、读不动、内容坏了都
/// 一律按「没有墓碑」处理——最坏结果是退回旧行为（可能复活），绝不因为墓碑本身
/// 让同步或删除失败。见 issue #2199。
pub(crate) fn load_thread_tombstones(codex_home: &Path) -> HashSet<String> {
    let path = thread_tombstone_path(codex_home);
    let Ok(bytes) = fs::read(&path) else {
        return HashSet::new();
    };
    serde_json::from_slice::<Vec<String>>(&bytes)
        .map(|ids| ids.into_iter().collect())
        .unwrap_or_default()
}

/// 记一条删除墓碑。顺序按写入先后保留，超出上限时丢掉最旧的一批。
///
/// 只写不删（除了上限淘汰），因此不存在「墓碑误删会话数据」的路径；
/// 调用方在删除流程中尽力而为，失败只影响「将来会不会复活」。
fn record_thread_tombstone(codex_home: &Path, thread_id: &str) -> anyhow::Result<()> {
    let path = thread_tombstone_path(codex_home);
    let mut ids = fs::read(&path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Vec<String>>(&bytes).ok())
        .unwrap_or_default();
    ids.retain(|existing| existing != thread_id);
    ids.push(thread_id.to_string());
    if ids.len() > MAX_THREAD_TOMBSTONES {
        ids.drain(..ids.len() - MAX_THREAD_TOMBSTONES);
    }
    codex_plus_core::settings::atomic_write(&path, serde_json::to_vec(&ids)?.as_slice())
}

/// 撤销删除时清除墓碑，否则刚恢复的会话会被重建流程一直挡在列表外。
fn clear_thread_tombstones(codex_home: &Path, thread_ids: &HashSet<String>) {
    if thread_ids.is_empty() {
        return;
    }
    let path = thread_tombstone_path(codex_home);
    let Ok(bytes) = fs::read(&path) else {
        return;
    };
    let Ok(mut ids) = serde_json::from_slice::<Vec<String>>(&bytes) else {
        return;
    };
    let before = ids.len();
    ids.retain(|id| !thread_ids.contains(id));
    if ids.len() == before {
        return;
    }
    // 清墓碑是尽力而为：写失败只意味着恢复出来的会话仍被跳过，不影响已恢复的数据。
    if let Ok(bytes) = serde_json::to_vec(&ids) {
        let _ = codex_plus_core::settings::atomic_write(&path, &bytes);
    }
}

pub fn remove_thread_sidebar_references(
    codex_home: &Path,
    thread_id: &str,
) -> anyhow::Result<ThreadSidebarCleanupResult> {
    let thread_id = thread_id.strip_prefix("local:").unwrap_or(thread_id);
    let snapshot = snapshot_thread_sidebar_references(codex_home, thread_id)?;
    remove_backed_up_sidebar_references(codex_home, thread_id, &snapshot)
}

pub(crate) fn remove_backed_up_sidebar_references(
    codex_home: &Path,
    thread_id: &str,
    snapshot: &Value,
) -> anyhow::Result<ThreadSidebarCleanupResult> {
    anyhow::ensure!(&snapshot_thread_sidebar_references(codex_home, thread_id)? == snapshot,
        "sidebar changed before cleanup");
    // issue #2199：删除侧只有「清理」，重建侧却只看资格判定（rollout 还在就补回来），
    // 于是删掉的会话切个页面又出现，而归档（archived=1）反而真的消失。
    // 这里在清理之前先记墓碑：后面两个清理步骤可能失败，但「用户删过这条」这件事
    // 必须先落盘，否则重建还会把它写回来。墓碑只抑制修复、不删数据。
    if let Err(error) = record_thread_tombstone(codex_home, thread_id) {
        let _ = codex_plus_core::diagnostic_log::append_diagnostic_log(
            "provider_sync.thread_tombstone_write_failed",
            json!({ "thread_id": thread_id, "error": error.to_string() }),
        );
    }
    let (global_state_entries_removed, global_error) =
        match remove_thread_from_global_state(codex_home, thread_id, &snapshot["global_state"]) {
            Ok(count) => (count, None),
            Err(error) => (0, Some(error)),
        };
    let (catalog_rows_removed, catalog_error) =
        match remove_thread_from_catalog_dbs(codex_home, thread_id, snapshot) {
            Ok(count) => (count, None),
            Err(error) => (0, Some(error)),
        };
    if let Some(error) = global_error {
        return Err(error);
    }
    if let Some(error) = catalog_error {
        return Err(error);
    }
    Ok(ThreadSidebarCleanupResult {
        global_state_entries_removed,
        catalog_rows_removed,
    })
}

fn remove_thread_from_global_state(
    codex_home: &Path,
    thread_id: &str,
    expected: &Value,
) -> anyhow::Result<usize> {
    let path = codex_home.join(".codex-global-state.json");
    let Some(original_bytes) = read_sidebar_snapshot_bytes(&path)? else {
        anyhow::ensure!(expected == &json!({}), "sidebar changed before cleanup");
        return Ok(0);
    };
    let mut state: Value = serde_json::from_slice(&original_bytes)?;
    anyhow::ensure!(
        &thread_global_entries(&state, thread_id, true) == expected,
        "sidebar changed before cleanup"
    );
    let Some(root) = state.as_object_mut() else {
        return Ok(0);
    };
    let mut removed = 0usize;
    // 删除与备份使用同一份、已核实主机归属的键集合。
    if let Some(entries) = expected["projectless-thread-ids"].as_array()
        && let Some(ids) = root
            .get_mut("projectless-thread-ids")
            .and_then(Value::as_array_mut)
    {
        let before = ids.len();
        ids.retain(|value| !entries.contains(value));
        removed += before - ids.len();
    }
    let maps = expected["thread_maps"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(name, entries)| (name.as_str(), entries))
        .chain(std::iter::once((
            "electron-persisted-atom-state",
            &expected["atom_entries"],
        )));
    for (name, entries) in maps {
        if let Some(keys) = entries.as_object()
            && let Some(target) = root.get_mut(name).and_then(Value::as_object_mut)
        {
            for key in keys.keys() {
                removed += usize::from(target.remove(key).is_some());
            }
        }
    }
    if removed == 0 {
        return Ok(0);
    }
    if fs::read(&path)? != original_bytes {
        anyhow::bail!(".codex-global-state.json changed while deleting thread {thread_id}");
    }
    codex_plus_core::settings::atomic_write(
        &path,
        serde_json::to_string_pretty(&state)?.as_bytes(),
    )?;
    Ok(removed)
}

fn remove_thread_from_catalog_dbs(
    codex_home: &Path,
    thread_id: &str,
    snapshot: &Value,
) -> anyhow::Result<usize> {
    let mut removed_total = 0usize;
    for path in
        codex_plus_core::codex_sqlite::writable_thread_reference_db_paths_from_home(codex_home)
    {
        let entries = snapshot["catalog"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|entry| {
                entry["db_path"]
                    .as_str()
                    .is_some_and(|p| Path::new(p) == path)
            })
            .collect::<Vec<_>>();
        if entries.is_empty() {
            continue;
        }
        let mut db = open_sqlite_read_write(&path)?;
        db.pragma_update(None, "foreign_keys", "ON")?;
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let before: usize = tx.query_row("SELECT total_changes()", [], |row| row.get(0))?;
        let mut removed = 0usize;
        for entry in entries {
            let table = entry["table"].as_str().unwrap();
            let rows = manual_catalog_rows(&tx, table, thread_id)?;
            anyhow::ensure!(
                entry["rows"] == json!(rows),
                "sidebar catalog changed before cleanup"
            );
            let scope = local_catalog_scope(&tx, &table_columns(&tx, table)?)?;
            let affected = tx.execute(
                &format!("DELETE FROM {table} WHERE thread_id = ?1{scope}"),
                [thread_id],
            )?;
            anyhow::ensure!(affected == rows.len(), "sidebar catalog delete conflict");
            removed += affected;
        }
        let after: usize = tx.query_row("SELECT total_changes()", [], |row| row.get(0))?;
        anyhow::ensure!(
            after - before == removed,
            "unexpected sidebar catalog delete side effects"
        );
        if removed > 0 {
            let metadata_columns = table_columns(&tx, "local_thread_catalog_metadata")?;
            update_local_catalog_metadata(&tx, &metadata_columns, removed)?;
        }
        tx.commit()?;
        removed_total += removed;
    }
    Ok(removed_total)
}

/// Append previously removed `session_index.jsonl` lines back (undo flow).
/// Lines whose `id` already exists are skipped. Returns the number of
/// appended lines. A changed file is reported as a conflict.
pub fn restore_session_index_entries(codex_home: &Path, lines: &[String]) -> anyhow::Result<usize> {
    restore_saved_session_index(codex_home, lines, None, false)
}

/// 手动撤销只能抵扣与备份完全一致的索引。预检和实际发布都以各自读到的文件快照为准。
pub(crate) fn restore_saved_session_index(
    codex_home: &Path,
    lines: &[String],
    thread_id: Option<&str>,
    preflight: bool,
) -> anyhow::Result<usize> {
    let Some(plan) = plan_session_index_restore(codex_home, lines, thread_id)? else {
        return Ok(0);
    };
    let staged = stage_session_index_restore(&plan)?;
    if preflight {
        fs::remove_file(staged)?;
        return Ok(0);
    }
    let result = publish_session_index_restore(&plan, &staged);
    let _ = fs::remove_file(&staged);
    result?;
    clear_thread_tombstones(codex_home, &plan.restored_ids);
    Ok(plan.appended)
}

/// 在恢复数据库前检查索引是否可读、可解析，以及同目录是否能持久化恢复内容。
pub(crate) fn preflight_restore_session_index_entries(
    codex_home: &Path,
    lines: &[String],
) -> anyhow::Result<()> {
    restore_saved_session_index(codex_home, lines, None, true)?;
    Ok(())
}

struct SessionIndexRestorePlan {
    path: PathBuf,
    original: Option<Vec<u8>>,
    next: Vec<u8>,
    appended: usize,
    restored_ids: HashSet<String>,
}

fn read_sidebar_snapshot_bytes(path: &Path) -> anyhow::Result<Option<Vec<u8>>> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
        Ok(metadata) if !metadata.is_file() => {
            anyhow::bail!("{} is not a regular file", path.display())
        }
        Ok(_) => Ok(Some(fs::read(path)?)),
    }
}

fn plan_session_index_restore(
    codex_home: &Path,
    lines: &[String],
    thread_id: Option<&str>,
) -> anyhow::Result<Option<SessionIndexRestorePlan>> {
    if lines.is_empty() {
        return Ok(None);
    }
    let path = codex_home.join("session_index.jsonl");
    let original = read_sidebar_snapshot_bytes(&path)?;
    let original_text = String::from_utf8(original.clone().unwrap_or_default())?;
    let mut existing_ids = HashSet::new();
    let mut previous = Vec::new();
    for segment in original_text.split_inclusive('\n') {
        let (line, _) = split_line_ending(segment);
        if let Some(id) = thread_id {
            if local_index_entry_matches(line, id) {
                previous.push(line);
            }
        } else if let Some(candidate) = known_session_index_candidate(line) {
            existing_ids.insert(candidate.id);
        }
    }
    if let Some(id) = thread_id {
        anyhow::ensure!(
            lines.iter().all(|line| local_index_entry_matches(line, id)),
            "invalid session index backup"
        );
        if !previous.is_empty() {
            anyhow::ensure!(
                previous
                    .iter()
                    .copied()
                    .eq(lines.iter().map(String::as_str)),
                "restore conflict: session index entries changed"
            );
            return Ok(None);
        }
    }
    let mut next_text = original_text;
    if !next_text.is_empty() && !next_text.ends_with('\n') {
        next_text.push('\n');
    }
    let mut appended = 0usize;
    // issue #2199：撤销删除等于用户明确要求「把这条会话还给我」，所以这里要撤掉墓碑，
    // 否则恢复出来的会话会被重建路径一直挡在列表外——撤销看起来没生效。
    let mut restored_ids = HashSet::new();
    for line in lines {
        if let Some(id) = thread_id {
            restored_ids.insert(id.to_owned());
        } else if let Some(candidate) = known_session_index_candidate(line) {
            if existing_ids.contains(&candidate.id) {
                continue;
            }
            // 只跳过恢复开始时已有的 ID。备份里的同名追加行必须按原顺序恢复。
            restored_ids.insert(candidate.id);
        }
        next_text.push_str(line);
        next_text.push('\n');
        appended += 1;
    }
    if appended == 0 {
        return Ok(None);
    }
    Ok(Some(SessionIndexRestorePlan {
        path,
        original,
        next: next_text.into_bytes(),
        appended,
        restored_ids,
    }))
}

fn stage_session_index_restore(plan: &SessionIndexRestorePlan) -> anyhow::Result<PathBuf> {
    let parent = plan
        .path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("session index has no parent"))?;
    let staged = parent.join(format!(
        ".session-index-restore-{}",
        uuid::Uuid::new_v4().simple()
    ));
    let result = (|| -> anyhow::Result<()> {
        let mut output = crate::backup::new_private_file(&staged)?;
        output.write_all(&plan.next)?;
        output.sync_all()?;
        Ok(())
    })();
    if let Err(error) = result {
        let _ = fs::remove_file(&staged);
        return Err(error);
    }
    Ok(staged)
}

fn publish_session_index_restore(
    plan: &SessionIndexRestorePlan,
    staged: &Path,
) -> anyhow::Result<()> {
    if read_sidebar_snapshot_bytes(&plan.path)? != plan.original {
        anyhow::bail!("session_index.jsonl changed while restoring deleted entries");
    }
    if plan.original.is_none() {
        // 不存在时只能条件创建；不能覆盖预检后并发新建的索引。
        fs::hard_link(staged, &plan.path)?;
    } else {
        fs::rename(staged, &plan.path)?;
    }
    crate::backup::sync_directory(plan.path.parent().unwrap())?;
    Ok(())
}

#[cfg(test)]
mod session_index_restore_safety_tests {
    use super::*;

    #[test]
    fn concurrent_index_creation_is_preserved_and_reported_as_a_conflict() {
        let temp = tempfile::tempdir().unwrap();
        let lines = vec![r#"{"id":"restored","thread_name":"fixture"}"#.to_string()];
        let plan = plan_session_index_restore(temp.path(), &lines, None)
            .unwrap()
            .unwrap();
        let staged = stage_session_index_restore(&plan).unwrap();
        fs::write(&plan.path, b"concurrent index\n").unwrap();
        assert!(publish_session_index_restore(&plan, &staged).is_err());
        assert_eq!(fs::read(&plan.path).unwrap(), b"concurrent index\n");
    }

    #[test]
    fn concurrent_existing_index_update_is_preserved_and_reported_as_a_conflict() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("session_index.jsonl");
        fs::write(&path, b"original index\n").unwrap();
        let lines = vec![r#"{"id":"restored","thread_name":"fixture"}"#.to_string()];
        let plan = plan_session_index_restore(temp.path(), &lines, None)
            .unwrap()
            .unwrap();
        let staged = stage_session_index_restore(&plan).unwrap();
        fs::write(&path, b"new index\n").unwrap();
        assert!(publish_session_index_restore(&plan, &staged).is_err());
        assert_eq!(fs::read(path).unwrap(), b"new index\n");
    }
}

fn ensure_codex_app_stopped(
    backup_dir: Option<PathBuf>,
) -> Result<(), SessionIndexCleanupApplyError> {
    let running_processes =
        codex_plus_core::watcher::find_session_index_cleanup_blocking_processes();
    if running_processes.is_empty() {
        return Ok(());
    }
    Err(cleanup_apply_error(
        format!(
            "Codex App / ChatGPT 仍在运行（进程：{}）；请完全退出 App 后重新预览并确认清理",
            running_processes
                .iter()
                .map(u32::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        ),
        backup_dir,
    ))
}

fn cleanup_apply_error(
    message: impl std::fmt::Display,
    backup_dir: Option<PathBuf>,
) -> SessionIndexCleanupApplyError {
    SessionIndexCleanupApplyError {
        message: message.to_string(),
        backup_dir,
    }
}

fn rollout_provider_ids(home: &Path) -> anyhow::Result<Vec<String>> {
    let mut ids = HashSet::new();
    for path in rollout_files(home)? {
        let mut reader = match rollout::reader(&path) {
            Ok(file) => file,
            Err(error) if is_locked_io_error(&error) => continue,
            Err(error) => return Err(error.into()),
        };
        let mut line = String::new();
        loop {
            line.clear();
            if reader.read_line(&mut line)? == 0 {
                break;
            }
            let (line, _) = split_line_ending(&line);
            let Ok(record) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            if record.get("type").and_then(Value::as_str) != Some("session_meta") {
                continue;
            }
            let Some(provider) = record
                .get("payload")
                .and_then(Value::as_object)
                .and_then(|payload| payload.get("model_provider"))
                .and_then(Value::as_str)
            else {
                continue;
            };
            if is_valid_provider_id_for_discovery(provider) {
                ids.insert(provider.to_string());
            }
        }
    }
    Ok(sorted_provider_ids(ids))
}

fn split_line_ending(segment: &str) -> (&str, &str) {
    if let Some(line) = segment.strip_suffix("\r\n") {
        (line, "\r\n")
    } else if let Some(line) = segment.strip_suffix('\n') {
        (line, "\n")
    } else {
        (segment, "")
    }
}

fn to_desktop_workspace_path(value: &str) -> Option<String> {
    let stripped = value.trim();
    if stripped.is_empty() {
        return None;
    }
    let lower = stripped.to_ascii_lowercase();
    if lower.starts_with(r"\\?\unc\") {
        return Some(format!(r"\\{}", stripped[8..].replace('/', r"\")));
    }
    if stripped.starts_with(r"\\?\") {
        return Some(stripped[4..].replace('\\', "/"));
    }
    Some(stripped.to_string())
}

fn is_locked_io_error(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::WouldBlock
    ) || matches!(error.raw_os_error(), Some(32 | 33))
}

fn build_encrypted_content_warning(
    encrypted_content_counts: &HashMap<String, usize>,
    target_provider: &str,
) -> Option<String> {
    let risky_providers = encrypted_content_counts
        .iter()
        .filter(|(provider, count)| provider.as_str() != target_provider && **count > 0)
        .map(|(provider, _)| provider.as_str())
        .collect::<Vec<_>>();
    if risky_providers.is_empty() {
        return None;
    }
    let total = encrypted_content_counts.values().sum::<usize>();
    Some(format!(
        "检测到 {total} 个会话文件包含来自 {} 的 encrypted_content。可见会话元数据已同步到 {target_provider}，但继续或压缩这些历史可能出现 invalid_encrypted_content；需要可靠续聊时请切回原供应商/账号或开启新会话。",
        risky_providers.join(", ")
    ))
}

fn create_bulk_backup(
    home: &Path,
    target_provider: &str,
    rewrite_plans: &[BulkSessionRewritePlan],
    sqlite_paths: &[PathBuf],
) -> anyhow::Result<PathBuf> {
    create_backup_with_session_meta_lines(
        home,
        target_provider,
        sqlite_paths,
        rewrite_plans.len(),
        rewrite_plans.iter().map(|plan| {
            (
                plan.path.as_path(),
                plan.original_session_meta_lines.as_slice(),
            )
        }),
    )
}

fn create_backup_with_session_meta_lines<'a>(
    home: &Path,
    target_provider: &str,
    sqlite_paths: &[PathBuf],
    changed_session_files: usize,
    entries: impl IntoIterator<Item = (&'a Path, &'a [String])>,
) -> anyhow::Result<PathBuf> {
    let backup_root = home.join("backups_state/provider-sync");
    let mut backup_dir = backup_root.join(timestamp_name());
    let mut suffix = 0;
    while backup_dir.exists() {
        suffix += 1;
        backup_dir = backup_root.join(format!("{}-{suffix}", timestamp_name()));
    }
    // 最后一层必须独占创建；不能复用被并发创建或符号链接替换的备份目录。
    crate::backup::private_directory(&backup_root, false)?;
    crate::backup::private_directory(&backup_dir, true)?;
    for name in [
        "config.toml",
        ".codex-global-state.json",
        ".codex-global-state.json.bak",
    ] {
        let source = home.join(name);
        if source.exists() {
            let mut output = crate::backup::new_private_file(&backup_dir.join(name))?;
            std::io::copy(&mut File::open(&source)?, &mut output)?;
            output.sync_all()?;
        }
    }
    let db_dir = backup_dir.join("db");
    let mut db_files = Vec::new();
    let mut db_sources = Vec::new();
    for db_path in sqlite_paths {
        if !db_path.try_exists()? {
            continue;
        }
        let relative = sqlite_backup_relative_path(home, db_path)?;
        let target = db_dir.join(&relative);
        backup_sqlite_database(db_path, &db_dir, &relative)?;
        db_files.push(relative.to_string_lossy().replace('\\', "/"));
        db_sources.push(json!({
            "sourcePath": db_path,
            "backupPath": relative,
            "method": "sqlite_online_backup",
            "bytes": fs::metadata(&target)?.len(),
            "sha256": sha256_file(&target)?,
        }));
    }
    write_session_meta_backup(&backup_dir.join("session-meta-backup.json"), entries)?;
    crate::backup::private_atomic_write(
        &backup_dir.join("metadata.json"),
        serde_json::to_string_pretty(&json!({
            "version": 2,
            "namespace": "provider-sync",
            "codexHome": home.to_string_lossy(),
            "targetProvider": target_provider,
            "createdAt": chrono::Utc::now().to_rfc3339(),
            "dbFiles": db_files,
            "dbSources": db_sources,
            "changedSessionFiles": changed_session_files,
            "managedBy": "Codex++ provider sync"
        }))?
        .as_bytes(),
    )?;
    // 创建备份时同步做保守清理（保留最近 10 个，绝不删除刚创建的备份或含未完成 recovery-journal.json 的目录）。
    let _ = prune_backups_keeping(home, BACKUP_CREATE_PRUNE_KEEP_COUNT, Some(&backup_dir));
    Ok(backup_dir)
}

/// 外置库永远映射到备份根内，绝对源路径只进入 manifest，不作为 join 的参数。
fn sqlite_backup_relative_path(home: &Path, source: &Path) -> anyhow::Result<PathBuf> {
    let source = fs::canonicalize(source)?;
    let home = fs::canonicalize(home)?;
    if let Ok(relative) = source.strip_prefix(&home) {
        if relative
            .components()
            .all(|part| matches!(part, std::path::Component::Normal(_)))
        {
            return Ok(relative.to_path_buf());
        }
    }
    let name = source
        .file_name()
        .ok_or_else(|| anyhow::anyhow!("SQLite source has no file name"))?;
    let identity = format!("{:x}", Sha256::digest(source.to_string_lossy().as_bytes()));
    Ok(PathBuf::from("external").join(identity).join(name))
}

fn backup_sqlite_database(source: &Path, root: &Path, relative: &Path) -> anyhow::Result<()> {
    if relative.as_os_str().is_empty()
        || !relative
            .components()
            .all(|part| matches!(part, std::path::Component::Normal(_)))
    {
        anyhow::bail!("unsafe SQLite backup path: {}", relative.display());
    }
    crate::backup::private_directory(root, false)?;
    let root = fs::canonicalize(root)?;
    let target = root.join(relative);
    let parent = target
        .parent()
        .ok_or_else(|| anyhow::anyhow!("backup target has no parent"))?;
    // 逐层检查再创建，不能先 create_dir_all 后才发现中间符号链接已把 mkdir 带出根目录。
    let mut checked = root.clone();
    for component in relative
        .parent()
        .unwrap_or_else(|| Path::new(""))
        .components()
    {
        checked.push(component.as_os_str());
        match fs::symlink_metadata(&checked) {
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
                anyhow::bail!("unsafe SQLite backup parent")
            }
            Ok(_) => crate::backup::private_directory(&checked, false)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                crate::backup::private_directory(&checked, true)?
            }
            Err(error) => return Err(error.into()),
        }
    }
    if !fs::canonicalize(parent)?.starts_with(&root) {
        anyhow::bail!("SQLite backup target escapes backup directory");
    }
    let source_path = fs::canonicalize(source)?;
    if target == source_path {
        anyhow::bail!("SQLite backup source and target are the same file");
    }
    // 已有目标（包括硬链接/符号链接）一律拒绝，绝不截断。新文件仅由本次备份拥有。
    let target_file = crate::backup::new_private_file(&target)?;
    drop(target_file);
    let source_db = open_sqlite_read_only(&source_path)?;
    let mut target_db = open_sqlite_read_write(&target)?;
    {
        let backup = rusqlite::backup::Backup::new(&source_db, &mut target_db)?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            match backup.step(128)? {
                rusqlite::backup::StepResult::Done => break,
                _ if std::time::Instant::now() >= deadline => {
                    anyhow::bail!("SQLite backup timed out")
                }
                _ => std::thread::sleep(std::time::Duration::from_millis(5)),
            }
        }
    }
    let integrity: String = target_db.query_row("PRAGMA quick_check", [], |row| row.get(0))?;
    if integrity != "ok" {
        anyhow::bail!("SQLite backup integrity check failed: {integrity}");
    }
    drop(target_db);
    crate::backup::sync_file(&target)?;
    crate::backup::sync_directory(parent)?;
    Ok(())
}

fn write_session_meta_backup<'a>(
    path: &Path,
    entries: impl IntoIterator<Item = (&'a Path, &'a [String])>,
) -> anyhow::Result<()> {
    let mut writer = BufWriter::new(crate::backup::new_private_file(path)?);
    writer.write_all(b"[\n")?;
    let mut first = true;
    for (entry_path, original_session_meta_lines) in entries {
        if !first {
            writer.write_all(b",\n")?;
        }
        first = false;
        let entry = SessionMetaBackupEntry {
            path: entry_path.to_string_lossy().to_string(),
            original_session_meta_lines,
        };
        let encoded = serde_json::to_string_pretty(&entry)?;
        for line in encoded.lines() {
            writer.write_all(b"  ")?;
            writer.write_all(line.as_bytes())?;
            writer.write_all(b"\n")?;
        }
    }
    writer.write_all(b"]\n")?;
    writer.flush()?;
    writer.get_ref().sync_all()?;
    Ok(())
}

const BULK_SESSION_SOURCE_CHANGED_ERROR: &str =
    "rollout changed while provider metadata was being written";

struct HashingWriter<W> {
    inner: W,
    hasher: Sha256,
    bytes_written: u64,
}

impl<W> HashingWriter<W> {
    fn new(inner: W) -> Self {
        Self {
            inner,
            hasher: Sha256::new(),
            bytes_written: 0,
        }
    }

    fn sha256_hex(&self) -> String {
        format!("{:x}", self.hasher.clone().finalize())
    }

    fn bytes_written(&self) -> u64 {
        self.bytes_written
    }
}

impl<W: Write> Write for HashingWriter<W> {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        let written = self.inner.write(buffer)?;
        self.hasher.update(&buffer[..written]);
        self.bytes_written += written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

fn apply_bulk_session_rewrite_plans(
    rewrite_plans: &[JournalRollout],
    source_threads: &HashMap<PathBuf, String>,
    target_provider: &str,
    total_rollout_files: usize,
    scanned_skipped_rollout_files: usize,
    report_progress: &mut dyn FnMut(ProviderSyncProgress),
) -> (AppliedBulkSessionRewrites, anyhow::Result<()>) {
    let mut applied = AppliedBulkSessionRewrites::default();
    report_provider_sync_progress(
        report_progress,
        ProviderSyncProgressPhase::Rewriting,
        total_rollout_files,
        total_rollout_files,
        rewrite_plans.len(),
        0,
        scanned_skipped_rollout_files,
    );

    let mut skipped_threads = HashSet::<&String>::new();
    for (index, plan) in rewrite_plans.iter().enumerate() {
        let id = source_threads.get(&plan.path);
        let rewrite = if id.is_some_and(|id| skipped_threads.contains(id)) {
            Ok(false)
        } else {
            rewrite_bulk_session_plan(plan, target_provider)
        };
        match rewrite {
            Ok(true) => {
                restore_file_mtime(&plan.path, plan.original_mtime);
                applied
                    .changes
                    .insert(plan.path.clone(), plan.after_sha256.clone());
            }
            Ok(false) => {
                skipped_threads.extend(id);
                applied.skipped_locked_rollout_files.push(plan.path.clone());
            }
            Err(error) if is_locked_anyhow_error(&error) => {
                skipped_threads.extend(id);
                applied.skipped_locked_rollout_files.push(plan.path.clone());
            }
            Err(error) => return (applied, Err(error)),
        }
        report_bulk_rewrite_progress(
            report_progress,
            total_rollout_files,
            rewrite_plans.len(),
            index + 1,
            applied.changes.len(),
            scanned_skipped_rollout_files + applied.skipped_locked_rollout_files.len(),
        );
    }
    (applied, Ok(()))
}

fn report_bulk_rewrite_progress(
    report_progress: &mut dyn FnMut(ProviderSyncProgress),
    total_rollout_files: usize,
    planned_rewrite_files: usize,
    completed_rewrite_files: usize,
    applied_rewrite_files: usize,
    skipped_locked_rollout_files: usize,
) {
    if completed_rewrite_files == 1
        || completed_rewrite_files == planned_rewrite_files
        || completed_rewrite_files % PROVIDER_SYNC_PROGRESS_INTERVAL == 0
    {
        report_provider_sync_progress(
            report_progress,
            ProviderSyncProgressPhase::Rewriting,
            total_rollout_files,
            total_rollout_files,
            planned_rewrite_files,
            applied_rewrite_files,
            skipped_locked_rollout_files,
        );
    }
}

/// 日志的长度和哈希对应解压后的原文，压缩级别变化不会误判为会话内容冲突。
fn rollout_hash(path: &Path) -> std::io::Result<String> {
    sha256_reader(rollout::reader(path)?)
}

pub(crate) fn write_rollout_stream<T>(
    path: &Path,
    file: &mut File,
    write: impl FnOnce(&mut dyn Write) -> std::io::Result<T>,
) -> std::io::Result<T> {
    if rollout::compressed(path) {
        let mut encoder = zstd::stream::write::Encoder::new(file, 0)?;
        let value = write(&mut encoder)?;
        encoder.finish()?;
        Ok(value)
    } else {
        write(file)
    }
}

fn rewrite_bulk_session_plan(plan: &JournalRollout, target_provider: &str) -> anyhow::Result<bool> {
    if !fs::symlink_metadata(&plan.path)?.is_file()
        || rollout_hash(&plan.path)? != plan.before_sha256
    {
        return Ok(false);
    }

    let write_result = codex_plus_core::settings::atomic_write_with(&plan.path, |file| {
        let source_sha256 = write_rollout_stream(&plan.path, file, |output| {
            let mut writer = HashingWriter::new(BufWriter::with_capacity(64 * 1024, output));
            let (source, bytes) = stream_rewrite_rollout_session_meta_providers(
                &plan.path,
                target_provider,
                plan.history_offset,
                &mut writer,
            )?;
            writer.flush()?;
            if source != plan.before_sha256 || Some(bytes) != plan.before_bytes {
                return Err(std::io::Error::other(BULK_SESSION_SOURCE_CHANGED_ERROR));
            }
            if writer.sha256_hex() != plan.after_sha256
                || Some(writer.bytes_written()) != plan.after_bytes
            {
                return Err(std::io::Error::other(
                    "rollout rewrite differs from the journal",
                ));
            }
            Ok(source)
        })?;
        if !fs::symlink_metadata(&plan.path)?.is_file()
            || rollout_hash(&plan.path)? != source_sha256
        {
            return Err(std::io::Error::other(BULK_SESSION_SOURCE_CHANGED_ERROR));
        }
        Ok(())
    });
    match write_result {
        Ok(()) => Ok(true),
        Err(error) if error_chain_contains(&error, BULK_SESSION_SOURCE_CHANGED_ERROR) => Ok(false),
        Err(error) => Err(error),
    }
}

fn rewrite_provider_line(line: &str, target: &str) -> Option<String> {
    let mut record = parse_session_meta_record(line)?;
    let payload = record.get_mut("payload")?.as_object_mut()?;
    if payload.get("model_provider").and_then(Value::as_str) == Some(target) {
        return None;
    }
    payload.insert("model_provider".to_owned(), json!(target));
    Some(record.to_string())
}

fn plan_rollout_journal(
    plan: &BulkSessionRewritePlan,
    target_provider: &str,
) -> std::io::Result<Option<JournalRollout>> {
    let mut writer = HashingWriter::new(std::io::sink());
    let (before, before_bytes) = stream_rewrite_rollout_session_meta_providers(
        &plan.path,
        target_provider,
        plan.history_offset,
        &mut writer,
    )?;
    if before != plan.original_sha256 {
        return Ok(None);
    }
    Ok(Some(JournalRollout {
        path: plan.path.clone(),
        recovery_path: None,
        before_sha256: before,
        after_sha256: writer.sha256_hex(),
        before_bytes: Some(before_bytes),
        after_bytes: Some(writer.bytes_written()),
        history_offset: plan.history_offset,
        original_meta_lines: plan.original_session_meta_lines.clone(),
        original_mtime: plan.original_mtime,
        applied: None,
        restored: false,
    }))
}

fn stream_rewrite_rollout_session_meta_providers<W: Write>(
    path: &Path,
    target_provider: &str,
    history_offset: Option<u64>,
    writer: &mut W,
) -> std::io::Result<(String, u64)> {
    let mut reader = BufReader::with_capacity(64 * 1024, rollout::reader(path)?.into_inner());
    let mut line = String::new();
    let mut hasher = Sha256::new();
    let mut total_bytes = 0u64;
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            break;
        }
        hasher.update(line.as_bytes());
        total_bytes += line.len() as u64;
        let (record_line, line_ending) = split_line_ending(&line);
        if let Some(rewritten) = crate::rollout_rewrite::rewrite_line(
            record_line,
            rewrite_provider_line(record_line, target_provider),
            history_offset,
        ) {
            writer.write_all(rewritten.as_bytes())?;
            writer.write_all(line_ending.as_bytes())?;
        } else {
            writer.write_all(line.as_bytes())?;
        }
    }
    Ok((format!("{:x}", hasher.finalize()), total_bytes))
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum RolloutRecoveryAction {
    /// 整文件精确等于同步前 P，无需改写。
    ExactBefore { current_sha256: String },
    /// 历史前缀精确等于同步前 P，后缀 E 为可证明的纯追加；保留原文件不改写。
    BeforeWithAppend {
        current_sha256: String,
        prefix_bytes: u64,
    },
    /// 整文件精确等于同步后 Q，需恢复为 P 并还原原 mtime。
    ExactAfter {
        current_sha256: String,
        prefix_bytes: u64,
    },
    /// 历史前缀精确等于同步后 Q，后缀 E 为可证明的纯追加；仅还原历史前缀元数据，逐字节保留 E。
    AfterWithAppend {
        current_sha256: String,
        prefix_bytes: u64,
    },
}

fn decode_sha256_hex(hex: &str) -> Option<[u8; 32]> {
    let bytes = hex.as_bytes();
    if bytes.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (idx, chunk) in bytes.chunks_exact(2).enumerate() {
        let hi = (chunk[0] as char).to_digit(16)? as u8;
        let lo = (chunk[1] as char).to_digit(16)? as u8;
        out[idx] = (hi << 4) | lo;
    }
    Some(out)
}

fn is_valid_session_meta_line(record_line: &str) -> bool {
    !record_line.trim().is_empty()
        && serde_json::from_str::<Value>(record_line)
            .ok()
            .is_some_and(|record| {
                record.get("type").and_then(Value::as_str) == Some("session_meta")
                    && record.get("payload").and_then(Value::as_object).is_some()
            })
}

fn parse_valid_session_meta_with_id(line: &str) -> anyhow::Result<(Value, String)> {
    let value: Value =
        serde_json::from_str(line).map_err(|_| anyhow::anyhow!("原始会话元数据不是有效 JSON"))?;
    let id = rollout::session_meta_id(&value)
        .map(str::to_owned)
        .ok_or_else(|| anyhow::anyhow!("原始会话元数据缺少有效的 session_meta 或会话身份 id"))?;
    Ok((value, id))
}

fn validate_original_meta_lines(original_meta_lines: &[String]) -> anyhow::Result<String> {
    anyhow::ensure!(
        !original_meta_lines.is_empty(),
        "同步记录缺少原始会话元数据，无法验证安全恢复"
    );
    let mut thread_id: Option<String> = None;
    for line in original_meta_lines {
        let (_, id) = parse_valid_session_meta_with_id(line)?;
        match &thread_id {
            Some(existing) if existing != &id => {
                anyhow::bail!("同步记录中的原始会话元数据包含多个冲突会话身份")
            }
            None => thread_id = Some(id),
            Some(_) => {}
        }
    }
    Ok(thread_id.unwrap())
}

fn verify_session_meta_rewrite(
    original_line: &str,
    current_line: &str,
    history_offset: Option<u64>,
) -> anyhow::Result<()> {
    let (mut original, original_id) = parse_valid_session_meta_with_id(original_line)?;
    let (mut current, current_id) = parse_valid_session_meta_with_id(current_line)?;
    anyhow::ensure!(
        original_id == current_id,
        "会话身份不符：当前为 {current_id}，同步记录为 {original_id}"
    );
    if let Some(payload) = original.get_mut("payload").and_then(Value::as_object_mut) {
        payload.remove("model_provider");
    }
    if let Some(payload) = current.get_mut("payload").and_then(Value::as_object_mut) {
        payload.remove("model_provider");
    }
    if let Some(offset) = history_offset
        && original["payload"]["history_base"]["end_byte_offset"].is_u64()
    {
        original["payload"]["history_base"]["end_byte_offset"] = offset.into();
    }
    anyhow::ensure!(
        original == current,
        "会话元数据与计划中的供应商和历史截止点变更不符，已保留原文件"
    );
    Ok(())
}

fn validate_appended_rollout_line(raw_line: &[u8]) -> anyhow::Result<()> {
    let text = std::str::from_utf8(raw_line)
        .map_err(|_| anyhow::anyhow!("会话文件在同步前缀之后包含无效 UTF-8 字节，已保留原文件"))?;
    let (record_line, _) = split_line_ending(text);
    anyhow::ensure!(
        !record_line.trim().is_empty(),
        "会话文件在同步前缀之后存在空白或异常行，已保留原文件"
    );
    let record: Value = serde_json::from_str(record_line).map_err(|_| {
        anyhow::anyhow!("会话文件在同步前缀之后存在不完整或非法的 JSONL 内容，已保留原文件")
    })?;
    let Some(object) = record.as_object() else {
        anyhow::bail!("会话文件在同步前缀之后存在非对象 JSONL 记录，已保留原文件");
    };
    if object.get("type").and_then(Value::as_str) == Some("session_meta") {
        anyhow::bail!("会话文件在同步后追加了新的 session_meta 元数据，存在冲突，已保留原文件");
    }
    Ok(())
}

fn analyze_recovery_rollout_stream<R: BufRead>(
    mut reader: R,
    change: &crate::sync_journal::JournalRollout,
) -> anyhow::Result<RolloutRecoveryAction> {
    let before_digest = decode_sha256_hex(&change.before_sha256);
    let after_digest = decode_sha256_hex(&change.after_sha256);
    let expected_meta_count = change.original_meta_lines.len();
    let original_meta_validation = validate_original_meta_lines(&change.original_meta_lines);

    let mut raw_hasher = Sha256::new();
    let mut raw_bytes = 0u64;
    let mut restored_hasher = Sha256::new();
    let mut restored_bytes = 0u64;
    let mut restored_valid = expected_meta_count > 0;
    let mut seen_meta_count = 0usize;
    let mut before_meta_exact = true;
    let mut after_meta_error: Option<String> = None;

    enum PrefixMatch {
        Before {
            prefix_bytes: u64,
            ends_with_newline: bool,
        },
        After {
            prefix_bytes: u64,
            ends_with_newline: bool,
        },
    }

    let mut matched_prefix: Option<PrefixMatch> = None;
    let mut has_append_bytes = false;
    let mut append_valid_objects = 0usize;
    let mut line_buf = Vec::new();

    loop {
        line_buf.clear();
        let read = reader.read_until(b'\n', &mut line_buf)?;
        if read == 0 {
            break;
        }
        raw_hasher.update(&line_buf);
        raw_bytes = raw_bytes
            .checked_add(read as u64)
            .ok_or_else(|| anyhow::anyhow!("rollout size overflow"))?;

        if let Some(prefix) = &matched_prefix {
            let ends_with_newline = match prefix {
                PrefixMatch::Before {
                    ends_with_newline, ..
                }
                | PrefixMatch::After {
                    ends_with_newline, ..
                } => *ends_with_newline,
            };
            anyhow::ensure!(
                ends_with_newline,
                "会话文件历史前缀未在完整行边界结束，已保留原文件"
            );
            has_append_bytes = true;
            validate_appended_rollout_line(&line_buf)?;
            append_valid_objects += 1;
            continue;
        }

        let ends_with_newline = line_buf.ends_with(b"\n");
        let mut is_meta = false;
        if let Ok(text) = std::str::from_utf8(&line_buf) {
            let (record_line, line_ending) = split_line_ending(text);
            if is_valid_session_meta_line(record_line) {
                is_meta = true;
                if seen_meta_count < expected_meta_count {
                    let original_line = &change.original_meta_lines[seen_meta_count];
                    if record_line != original_line {
                        before_meta_exact = false;
                    }
                    if after_meta_error.is_none()
                        && let Err(error) = verify_session_meta_rewrite(
                            original_line,
                            record_line,
                            change.history_offset,
                        )
                    {
                        after_meta_error = Some(error.to_string());
                    }
                    restored_hasher.update(original_line.as_bytes());
                    restored_hasher.update(line_ending.as_bytes());
                    restored_bytes = restored_bytes
                        .checked_add((original_line.len() + line_ending.len()) as u64)
                        .ok_or_else(|| anyhow::anyhow!("rollout size overflow"))?;
                } else {
                    restored_valid = false;
                    before_meta_exact = false;
                }
                seen_meta_count += 1;
            }
        }
        if !is_meta && restored_valid {
            restored_hasher.update(&line_buf);
            restored_bytes = restored_bytes
                .checked_add(read as u64)
                .ok_or_else(|| anyhow::anyhow!("rollout size overflow"))?;
        }

        let can_match_before = before_digest.is_some()
            && change
                .before_bytes
                .is_none_or(|expected| expected == raw_bytes);
        let can_match_after = after_digest.is_some()
            && change
                .after_bytes
                .is_none_or(|expected| expected == raw_bytes);

        if can_match_before || can_match_after {
            let current_digest: [u8; 32] = raw_hasher.clone().finalize().into();
            if can_match_before && before_digest == Some(current_digest) {
                matched_prefix = Some(PrefixMatch::Before {
                    prefix_bytes: raw_bytes,
                    ends_with_newline,
                });
                continue;
            }
            if can_match_after && after_digest == Some(current_digest) {
                if !restored_valid || seen_meta_count != expected_meta_count {
                    anyhow::bail!("会话元数据行数与同步记录不符，已保留原文件");
                }
                if let Some(error) = &after_meta_error {
                    anyhow::bail!("{error}");
                }
                if let Err(error) = &original_meta_validation {
                    anyhow::bail!("{error}");
                }
                let restored_digest: [u8; 32] = restored_hasher.clone().finalize().into();
                if before_digest != Some(restored_digest)
                    || change
                        .before_bytes
                        .is_some_and(|expected| expected != restored_bytes)
                {
                    anyhow::bail!("rollout rollback hash mismatch");
                }
                matched_prefix = Some(PrefixMatch::After {
                    prefix_bytes: raw_bytes,
                    ends_with_newline,
                });
            }
        }
    }

    let current_sha256 = format!("{:x}", raw_hasher.finalize());
    match matched_prefix {
        Some(PrefixMatch::Before { prefix_bytes, .. }) => {
            if !has_append_bytes {
                Ok(RolloutRecoveryAction::ExactBefore { current_sha256 })
            } else {
                original_meta_validation?;
                anyhow::ensure!(
                    seen_meta_count == expected_meta_count && before_meta_exact,
                    "会话历史元数据与同步记录不符，已保留原文件"
                );
                anyhow::ensure!(
                    append_valid_objects > 0,
                    "会话文件追加区缺少有效事件记录，已保留原文件"
                );
                Ok(RolloutRecoveryAction::BeforeWithAppend {
                    current_sha256,
                    prefix_bytes,
                })
            }
        }
        Some(PrefixMatch::After { prefix_bytes, .. }) => {
            if !has_append_bytes {
                Ok(RolloutRecoveryAction::ExactAfter {
                    current_sha256,
                    prefix_bytes,
                })
            } else {
                anyhow::ensure!(
                    append_valid_objects > 0,
                    "会话文件追加区缺少有效事件记录，已保留原文件"
                );
                Ok(RolloutRecoveryAction::AfterWithAppend {
                    current_sha256,
                    prefix_bytes,
                })
            }
        }
        None => {
            if let Some(error) = after_meta_error {
                anyhow::bail!("会话历史内容与同步记录不符（{error}），已保留原文件");
            }
            anyhow::bail!("会话历史内容与同步记录不符（可能已被修改或截断），已保留原文件")
        }
    }
}

fn inspect_recovery_rollout_inner(
    change: &crate::sync_journal::JournalRollout,
) -> anyhow::Result<(PathBuf, RolloutRecoveryAction, Option<SystemTime>)> {
    let path = change.recovery_path.as_deref().unwrap_or(&change.path);
    let metadata = fs::symlink_metadata(path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            anyhow::anyhow!(
                "会话文件缺失，请找回 {} 或对应的 .jsonl.zst 后重试",
                change.path.display()
            )
        } else {
            error.into()
        }
    })?;
    anyhow::ensure!(metadata.is_file(), "journal rollout is not a regular file");
    let current_mtime = metadata.modified().ok();
    if path.parent() != change.path.parent() && !change.path.try_exists()? {
        let id = validate_original_meta_lines(&change.original_meta_lines)?;
        anyhow::ensure!(
            rollout::header(path)?.is_some_and(|meta| meta.id == id),
            "归档分片与恢复记录中的会话身份不符"
        );
    }
    let action = analyze_recovery_rollout_stream(rollout::reader(path)?, change)?;
    Ok((path.to_path_buf(), action, current_mtime))
}

pub(crate) fn inspect_recovery_rollout(
    change: &crate::sync_journal::JournalRollout,
) -> anyhow::Result<()> {
    inspect_recovery_rollout_inner(change).map(|_| ())
}

pub(crate) fn restore_recovery_rollout(
    change: &crate::sync_journal::JournalRollout,
) -> anyhow::Result<()> {
    restore_recovery_rollout_with_hook(change, || Ok(()))
}

fn restore_recovery_rollout_with_hook<F>(
    change: &crate::sync_journal::JournalRollout,
    mut before_commit_check: F,
) -> anyhow::Result<()>
where
    F: FnMut() -> std::io::Result<()>,
{
    let (path, action, current_mtime) = inspect_recovery_rollout_inner(change)?;
    let (expected_current_sha256, prefix_bytes, restore_original_mtime) = match action {
        RolloutRecoveryAction::ExactBefore { .. }
        | RolloutRecoveryAction::BeforeWithAppend { .. } => return Ok(()),
        RolloutRecoveryAction::ExactAfter {
            current_sha256,
            prefix_bytes,
        } => (current_sha256, prefix_bytes, true),
        RolloutRecoveryAction::AfterWithAppend {
            current_sha256,
            prefix_bytes,
        } => (current_sha256, prefix_bytes, false),
    };

    codex_plus_core::settings::atomic_write_with(&path, |file| {
        let source = write_rollout_stream(&path, file, |output| {
            let mut writer = BufWriter::new(output);
            let source = stream_restore_rollout_prefix_and_copy_suffix(
                rollout::reader(&path)?,
                prefix_bytes,
                &change.original_meta_lines,
                &change.before_sha256,
                change.before_bytes,
                &mut writer,
            )?;
            writer.flush()?;
            Ok(source)
        })?;
        before_commit_check()?;
        if source != expected_current_sha256
            || rollout_hash(&path)? != expected_current_sha256
            || !fs::symlink_metadata(&path)?.is_file()
            || (change.path != path
                && change.path.try_exists()?
                && fs::canonicalize(&change.path)? != fs::canonicalize(&path)?)
        {
            return Err(std::io::Error::other(BULK_SESSION_SOURCE_CHANGED_ERROR));
        }
        Ok(())
    })?;

    if restore_original_mtime {
        restore_file_mtime(&path, change.original_mtime);
    } else {
        restore_file_mtime(&path, current_mtime);
    }
    Ok(())
}

fn stream_restore_rollout_prefix_and_copy_suffix<W: Write>(
    mut reader: impl BufRead,
    prefix_bytes: u64,
    original_session_meta_lines: &[String],
    expected_before_sha256: &str,
    expected_before_bytes: Option<u64>,
    writer: &mut W,
) -> std::io::Result<String> {
    let mut source_hasher = Sha256::new();
    let mut restored_prefix_hasher = Sha256::new();
    let mut restored_prefix_bytes = 0u64;
    let mut originals = original_session_meta_lines.iter();
    let mut restored_session_meta_lines = 0usize;
    let mut prefix_read = 0u64;
    let mut line_buf = Vec::new();

    {
        let mut limited = reader.by_ref().take(prefix_bytes);
        loop {
            line_buf.clear();
            let read = limited.read_until(b'\n', &mut line_buf)?;
            if read == 0 {
                break;
            }
            source_hasher.update(&line_buf);
            prefix_read += read as u64;
            let mut replaced = false;
            if let Ok(text) = std::str::from_utf8(&line_buf) {
                let (record_line, line_ending) = split_line_ending(text);
                if is_valid_session_meta_line(record_line) {
                    let Some(original_line) = originals.next() else {
                        return Err(std::io::Error::other(
                            "rollout session metadata count changed before rollback",
                        ));
                    };
                    writer.write_all(original_line.as_bytes())?;
                    writer.write_all(line_ending.as_bytes())?;
                    restored_prefix_hasher.update(original_line.as_bytes());
                    restored_prefix_hasher.update(line_ending.as_bytes());
                    restored_prefix_bytes += (original_line.len() + line_ending.len()) as u64;
                    restored_session_meta_lines += 1;
                    replaced = true;
                }
            }
            if !replaced {
                writer.write_all(&line_buf)?;
                restored_prefix_hasher.update(&line_buf);
                restored_prefix_bytes += read as u64;
            }
        }
    }

    if prefix_read != prefix_bytes {
        return Err(std::io::Error::other(BULK_SESSION_SOURCE_CHANGED_ERROR));
    }
    if originals.next().is_some()
        || restored_session_meta_lines != original_session_meta_lines.len()
    {
        return Err(std::io::Error::other(
            "rollout session metadata count changed before rollback",
        ));
    }
    if format!("{:x}", restored_prefix_hasher.finalize()) != expected_before_sha256
        || expected_before_bytes.is_some_and(|expected| expected != restored_prefix_bytes)
    {
        return Err(std::io::Error::other("rollout rollback hash mismatch"));
    }

    // 逐字节原样拷贝前缀之后的追加区 E，不做解析或重序列化。
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        source_hasher.update(&buffer[..read]);
        writer.write_all(&buffer[..read])?;
    }

    Ok(format!("{:x}", source_hasher.finalize()))
}

fn sha256_file(path: &Path) -> std::io::Result<String> {
    sha256_reader(BufReader::new(File::open(path)?))
}

fn sha256_reader(mut reader: impl Read) -> std::io::Result<String> {
    let mut buffer = [0_u8; 64 * 1024];
    let mut hasher = Sha256::new();
    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

fn is_locked_anyhow_error(error: &anyhow::Error) -> bool {
    error
        .chain()
        .filter_map(|cause| cause.downcast_ref::<std::io::Error>())
        .any(is_locked_io_error)
        || is_windows_sharing_anyhow_error(error)
}

#[cfg(windows)]
fn is_windows_sharing_anyhow_error(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        let message = cause.to_string().to_ascii_lowercase();
        message.contains("os error 32")
            || message.contains("os error 33")
            || message.contains("0x80070020")
            || message.contains("0x80070021")
    })
}

#[cfg(not(windows))]
fn is_windows_sharing_anyhow_error(_: &anyhow::Error) -> bool {
    false
}

fn error_chain_contains(error: &anyhow::Error, needle: &str) -> bool {
    error
        .chain()
        .any(|cause| cause.to_string().contains(needle))
}

fn create_session_index_cleanup_backup(
    home: &Path,
    plan: &SessionIndexCleanupPlan,
    removed_entries: usize,
) -> Result<PathBuf, SessionIndexCleanupApplyError> {
    let backup_root = home.join("backups_state/provider-sync");
    let mut backup_dir = backup_root.join(timestamp_name());
    let mut suffix = 0;
    while backup_dir.exists() {
        suffix += 1;
        backup_dir = backup_root.join(format!("{}-{suffix}", timestamp_name()));
    }
    fs::create_dir_all(&backup_dir).map_err(|error| cleanup_apply_error(error, None))?;
    let backup_index_path = backup_dir.join("session_index.jsonl");
    let copied_sha256 = copy_file_with_sha256(&plan.path, &backup_index_path)
        .map_err(|error| cleanup_apply_error(error, Some(backup_dir.clone())))?;
    if copied_sha256 != plan.snapshot_sha256 {
        return Err(cleanup_apply_error(
            "session_index.jsonl 在写入前再次发生变化；未覆盖 Codex 新内容，请重新预览",
            Some(backup_dir),
        ));
    }
    let metadata = serde_json::to_string_pretty(&json!({
        "version": 1,
        "namespace": "provider-sync-session-index-cleanup",
        "codexHome": home.to_string_lossy(),
        "createdAt": chrono::Utc::now().to_rfc3339(),
        "snapshotSha256": plan.snapshot_sha256,
        "prunedSessionIndexEntries": removed_entries,
        "managedBy": "Codex++ provider sync"
    }))
    .map_err(|error| cleanup_apply_error(error, Some(backup_dir.clone())))?;
    fs::write(backup_dir.join("metadata.json"), metadata)
        .map_err(|error| cleanup_apply_error(error, Some(backup_dir.clone())))?;
    Ok(backup_dir)
}

const SESSION_INDEX_SNAPSHOT_CHANGED_ERROR: &str =
    "session index changed while cleanup was being written";

fn stream_filtered_session_index<W: Write>(
    path: &Path,
    expected_snapshot_sha256: &str,
    selected_ids: &HashSet<String>,
    writer: &mut W,
) -> std::io::Result<usize> {
    let file = File::open(path)?;
    let mut reader = BufReader::new(file);
    let mut line = String::new();
    let mut hasher = Sha256::new();
    let mut removed_entries = 0usize;
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            break;
        }
        hasher.update(line.as_bytes());
        let (record_line, _) = split_line_ending(&line);
        let remove = known_session_index_candidate(record_line)
            .is_some_and(|candidate| selected_ids.contains(&candidate.id));
        if remove {
            removed_entries += 1;
        } else {
            writer.write_all(line.as_bytes())?;
        }
    }
    if format!("{:x}", hasher.finalize()) != expected_snapshot_sha256
        || sha256_file(path)? != expected_snapshot_sha256
    {
        return Err(std::io::Error::other(SESSION_INDEX_SNAPSHOT_CHANGED_ERROR));
    }
    Ok(removed_entries)
}

fn copy_file_with_sha256(source: &Path, destination: &Path) -> std::io::Result<String> {
    let mut reader = BufReader::new(File::open(source)?);
    let mut writer = BufWriter::new(File::create(destination)?);
    let mut buffer = [0_u8; 64 * 1024];
    let mut hasher = Sha256::new();
    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        writer.write_all(&buffer[..read])?;
    }
    writer.flush()?;
    Ok(format!("{:x}", hasher.finalize()))
}

fn restore_file_mtime(path: &Path, mtime: Option<SystemTime>) {
    let Some(mtime) = mtime else { return };
    let Ok(file) = fs::File::options().write(true).open(path) else {
        return;
    };
    let times = std::fs::FileTimes::new().set_modified(mtime);
    let _ = file.set_times(times);
}

fn open_sqlite_read_only(path: &Path) -> anyhow::Result<Connection> {
    let db = Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    db.busy_timeout(std::time::Duration::from_millis(500))?;
    Ok(db)
}

fn open_sqlite_read_write(path: &Path) -> anyhow::Result<Connection> {
    let db = Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    db.busy_timeout(std::time::Duration::from_secs(2))?;
    Ok(db)
}

fn table_columns(db: &Connection, table: &str) -> anyhow::Result<HashSet<String>> {
    let mut stmt = db.prepare(&format!(
        "PRAGMA table_info(\"{}\")",
        table.replace('"', "\"\"")
    ))?;
    Ok(stmt
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<rusqlite::Result<HashSet<_>>>()?)
}

fn sqlite_provider_ids(path: &Path) -> anyhow::Result<Vec<String>> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let db = open_sqlite_read_only(path)?;
    let mut ids = HashSet::new();
    for table in ["threads", "local_thread_catalog"] {
        let columns = table_columns(&db, table)?;
        if !columns.contains("model_provider") {
            continue;
        }
        let subagent_filter = if table == "threads" {
            subagent_filter(&db, "threads.id")?
        } else if columns.contains("thread_id") {
            subagent_filter(&db, "local_thread_catalog.thread_id")?
        } else {
            String::new()
        };
        let scope = if table == "local_thread_catalog" { local_catalog_scope(&db, &columns)? } else { "" };
        let mut stmt = db.prepare(&format!(
            "SELECT DISTINCT COALESCE(model_provider, '') FROM {table} WHERE COALESCE(model_provider, '') <> ''{subagent_filter}{scope}"
        ))?;
        for item in stmt.query_map([], |row| row.get::<_, String>(0))? {
            let id = item?;
            if is_valid_provider_id_for_discovery(&id) {
                ids.insert(id);
            }
        }
    }
    Ok(sorted_provider_ids(ids))
}

fn sqlite_provider_sync_thread_kinds(paths: &[PathBuf]) -> anyhow::Result<ProviderSyncThreadKinds> {
    let mut kinds = ProviderSyncThreadKinds::default();
    for path in paths {
        if !path.exists() {
            continue;
        }
        let db = open_sqlite_read_only(path)?;
        for (table, column) in [
            ("thread_spawn_edges", "child_thread_id"),
            ("agent_job_items", "assigned_thread_id"),
        ] {
            if !table_columns(&db, table)?.contains(column) {
                continue;
            }
            let sql =
                format!("SELECT DISTINCT {column} FROM {table} WHERE COALESCE({column}, '') <> ''");
            kinds.subagent_thread_ids.extend(
                db.prepare(&sql)?
                    .query_map([], |row| row.get::<_, String>(0))?
                    .collect::<rusqlite::Result<HashSet<_>>>()?,
            );
        }

        for (table, id_column, source_column) in [
            ("threads", "id", "source"),
            ("local_thread_catalog", "thread_id", "source_kind"),
        ] {
            let columns = table_columns(&db, table)?;
            if !columns.contains(id_column) {
                continue;
            }
            let source = text_expr(&columns, source_column, "''");
            let thread_source = text_expr(&columns, "thread_source", "NULL");
            let scope = if table == "local_thread_catalog" { local_catalog_scope(&db, &columns)? } else { "" };
            let sql = format!(
                "SELECT {id_column}, {source}, {thread_source} FROM {table} WHERE COALESCE({id_column}, '') <> ''{scope}"
            );
            let mut stmt = db.prepare(&sql)?;
            let rows = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1).unwrap_or_default(),
                    row.get::<_, Option<String>>(2).unwrap_or(None),
                ))
            })?;
            for row in rows {
                let (thread_id, source, thread_source) = row?;
                if source_structured_marks_non_root_agent(&source)
                    || thread_source_marks_non_root(thread_source.as_deref())
                {
                    kinds.subagent_thread_ids.insert(thread_id);
                } else if thread_source_is_user(thread_source.as_deref()) {
                    kinds.explicit_user_thread_ids.insert(thread_id);
                } else if source_marks_non_root_agent(&source) {
                    kinds.subagent_thread_ids.insert(thread_id);
                }
            }
        }
    }
    kinds
        .subagent_thread_ids
        .retain(|thread_id| !kinds.explicit_user_thread_ids.contains(thread_id));
    Ok(kinds)
}

fn subagent_filter(db: &Connection, id_expr: &str) -> anyhow::Result<String> {
    let mut filters = Vec::new();
    if table_columns(db, "thread_spawn_edges")?
        .iter()
        .any(|column| column == "child_thread_id")
    {
        filters.push(format!(
            "NOT EXISTS (SELECT 1 FROM thread_spawn_edges e WHERE e.child_thread_id = {id_expr})"
        ));
    }
    if table_columns(db, "agent_job_items")?
        .iter()
        .any(|column| column == "assigned_thread_id")
    {
        filters.push(format!(
            "NOT EXISTS (SELECT 1 FROM agent_job_items j WHERE j.assigned_thread_id = {id_expr})"
        ));
    }
    if filters.is_empty() {
        Ok(String::new())
    } else {
        Ok(format!(" AND {}", filters.join(" AND ")))
    }
}

fn provider_update_thread_ids(
    db: &Connection,
    table: &str,
    id_column: &str,
    target_provider: &str,
    excluded_thread_ids: &HashSet<String>,
) -> anyhow::Result<Vec<String>> {
    let scope = if table == "local_thread_catalog" {
        local_catalog_scope(db, &table_columns(db, table)?)?
    } else {
        ""
    };
    let sql = format!(
        "SELECT DISTINCT {id_column} FROM {table} WHERE COALESCE({id_column}, '') <> '' AND COALESCE(model_provider, '') <> ?1{scope}"
    );
    let mut stmt = db.prepare(&sql)?;
    let mut thread_ids = Vec::new();
    for item in stmt.query_map([target_provider], |row| row.get::<_, String>(0))? {
        let thread_id = item?;
        if !excluded_thread_ids.contains(&thread_id) {
            thread_ids.push(thread_id);
        }
    }
    Ok(thread_ids)
}

fn count_sqlite_updates(
    db: &Connection,
    target_provider: &str,
    user_event_thread_ids: &HashSet<String>,
    cwd_by_thread_id: &HashMap<String, String>,
    excluded_thread_ids: &HashSet<String>,
) -> anyhow::Result<usize> {
    let columns = table_columns(db, "threads")?;
    let catalog_columns = table_columns(db, "local_thread_catalog")?;
    let mut total = 0;
    if columns.contains("id") && columns.contains("model_provider") {
        total +=
            provider_update_thread_ids(db, "threads", "id", target_provider, excluded_thread_ids)?
                .len();
    }
    if catalog_columns.contains("thread_id") && catalog_columns.contains("model_provider") {
        total += provider_update_thread_ids(
            db,
            "local_thread_catalog",
            "thread_id",
            target_provider,
            excluded_thread_ids,
        )?
        .len();
    }
    if columns.contains("has_user_event") {
        for thread_id in user_event_thread_ids {
            if excluded_thread_ids.contains(thread_id) {
                continue;
            }
            total += db.query_row(
                "SELECT COUNT(*) FROM threads WHERE id = ?1 AND COALESCE(has_user_event, 0) <> 1",
                [thread_id],
                |row| row.get::<_, i64>(0),
            )? as usize;
        }
    }
    if columns.contains("cwd") {
        for (thread_id, cwd) in cwd_by_thread_id {
            if excluded_thread_ids.contains(thread_id) {
                continue;
            }
            total += db.query_row(
                "SELECT COUNT(*) FROM threads WHERE id = ?1 AND COALESCE(cwd, '') <> ?2",
                (thread_id, cwd),
                |row| row.get::<_, i64>(0),
            )? as usize;
        }
    }
    Ok(total)
}

fn count_sqlite_updates_for_paths(
    paths: &[PathBuf],
    target_provider: &str,
    user_event_thread_ids: &HashSet<String>,
    cwd_by_thread_id: &HashMap<String, String>,
    excluded_thread_ids: &HashSet<String>,
) -> anyhow::Result<usize> {
    let mut total = 0;
    for path in paths {
        if !path.try_exists()? {
            continue;
        }
        total += count_sqlite_updates(
            &open_sqlite_read_only(path)?,
            target_provider,
            user_event_thread_ids,
            cwd_by_thread_id,
            excluded_thread_ids,
        )?;
    }
    Ok(total)
}

/// 原生库可安装兼容触发器。RAISE(IGNORE) 和 AFTER 触发器改回旧值都不视为成功。
fn checked_thread_update(
    db: &Connection,
    table: &str,
    column: &str,
    value: &dyn ToSql,
    thread_id: &str,
    scope: &str,
) -> anyhow::Result<usize> {
    let id = if table == "threads" {
        "id"
    } else {
        "thread_id"
    };
    let filter = format!("{id} = ?2{scope}");
    let differs = format!("{column} COLLATE BINARY IS NOT ?1");
    let mut inspect = db.prepare_cached(&format!(
        "SELECT COUNT(*), COUNT(CASE WHEN {differs} THEN 1 END) FROM {table} WHERE {filter}"
    ))?;
    let mut counts = || {
        inspect.query_row((value, thread_id), |row| {
            Ok((row.get::<_, usize>(0)?, row.get::<_, usize>(1)?))
        })
    };
    let (total, expected) = counts()?;
    if expected == 0 {
        return Ok(0);
    }
    let affected = db
        .prepare_cached(&format!(
            "UPDATE {table} SET {column} = ?1 WHERE {filter} AND {differs}"
        ))?
        .execute((value, thread_id))?;
    anyhow::ensure!(
        affected == expected && counts()? == (total, 0),
        "SQLite did not apply the planned {table}.{column} update"
    );
    Ok(affected)
}

fn apply_sqlite_update(
    path: &Path,
    target_provider: &str,
    user_event_thread_ids: &HashSet<String>,
    cwd_by_thread_id: &HashMap<String, String>,
    excluded_thread_ids: &HashSet<String>,
    journal: Option<&mut SyncJournal>,
) -> anyhow::Result<SqliteUpdateCounts> {
    if !path.exists() {
        return Ok(SqliteUpdateCounts::default());
    }
    let mut db = open_sqlite_read_write(path)?;
    let columns = table_columns(&db, "threads")?;
    let catalog_columns = table_columns(&db, "local_thread_catalog")?;
    if !columns.contains("id") && !catalog_columns.contains("thread_id") {
        return Ok(SqliteUpdateCounts::default());
    }
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let before = if journal.is_some() {
        Some(SqliteSnapshot::capture(&tx)?)
    } else {
        None
    };
    let initial_changes = tx.total_changes();
    let mut counts = SqliteUpdateCounts::default();
    if columns.contains("id") && columns.contains("model_provider") {
        for thread_id in
            provider_update_thread_ids(&tx, "threads", "id", target_provider, excluded_thread_ids)?
        {
            counts.provider_rows += checked_thread_update(
                &tx,
                "threads",
                "model_provider",
                &target_provider,
                &thread_id,
                "",
            )?;
        }
    }
    if catalog_columns.contains("thread_id") && catalog_columns.contains("model_provider") {
        let scope = local_catalog_scope(&tx, &catalog_columns)?;
        for thread_id in provider_update_thread_ids(
            &tx,
            "local_thread_catalog",
            "thread_id",
            target_provider,
            excluded_thread_ids,
        )? {
            counts.provider_rows += checked_thread_update(
                &tx,
                "local_thread_catalog",
                "model_provider",
                &target_provider,
                &thread_id,
                scope,
            )?;
        }
    }
    if columns.contains("has_user_event") {
        for thread_id in user_event_thread_ids {
            if excluded_thread_ids.contains(thread_id) {
                continue;
            }
            counts.user_event_rows +=
                checked_thread_update(&tx, "threads", "has_user_event", &1, thread_id, "")?;
        }
    }
    if columns.contains("cwd") {
        for (thread_id, cwd) in cwd_by_thread_id {
            if excluded_thread_ids.contains(thread_id) {
                continue;
            }
            counts.cwd_rows += checked_thread_update(&tx, "threads", "cwd", cwd, thread_id, "")?;
        }
    }
    // 后续列的触发器也可能把早先确认过的供应商改回去。仅在发生额外写入时重查整批目标。
    if tx.total_changes() - initial_changes > counts.total() as u64 {
        anyhow::ensure!(
            count_sqlite_updates(
                &tx,
                target_provider,
                user_event_thread_ids,
                cwd_by_thread_id,
                excluded_thread_ids,
            )? == 0,
            "SQLite triggers reverted a planned thread update"
        );
    }
    if let Some(journal) = journal {
        journal.commit(tx, before.unwrap(), path)?;
    } else {
        tx.commit()?;
    }
    Ok(counts)
}

fn apply_sqlite_update_for_paths(
    paths: &[PathBuf],
    target_provider: &str,
    user_event_thread_ids: &HashSet<String>,
    cwd_by_thread_id: &HashMap<String, String>,
    excluded_thread_ids: &HashSet<String>,
    mut journal: Option<&mut SyncJournal>,
) -> anyhow::Result<SqliteUpdateCounts> {
    let mut total = SqliteUpdateCounts::default();
    for path in paths {
        total.add(apply_sqlite_update(
            path,
            target_provider,
            user_event_thread_ids,
            cwd_by_thread_id,
            excluded_thread_ids,
            journal.as_deref_mut(),
        )?);
    }
    Ok(total)
}

fn remote_catalog_aligned(
    home: &Path,
    paths: &[PathBuf],
    target: &str,
    thread_id: &str,
) -> anyhow::Result<bool> {
    let ids = HashSet::from([thread_id.to_owned()]);
    let plan = collect_catalog_repair_plan(home, paths, target, Some(&ids))?;
    for path in paths {
        let db = open_sqlite_read_only(path)?;
        let columns = table_columns(&db, "local_thread_catalog")?;
        if !columns.contains("thread_id") || !columns.contains("model_provider") {
            continue;
        }
        let scope = local_catalog_scope(&db, &columns)?;
        let missing = if columns.contains("missing_candidate") {
            " OR COALESCE(missing_candidate, 0) <> 0"
        } else {
            ""
        };
        let (total, mismatched): (usize, usize) = db.query_row(
            &format!("SELECT COUNT(*), COUNT(CASE WHEN model_provider COLLATE BINARY IS NOT ?1{missing} THEN 1 END)
                      FROM local_thread_catalog WHERE thread_id = ?2{scope}"),
            (target, thread_id),
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        if mismatched > 0
            || (total == 0
                && catalog_supports_repair(&columns)
                && plan.threads.contains_key(thread_id)
                && local_catalog_host_id(&db)?.is_some())
        {
            return Ok(false);
        }
    }
    Ok(true)
}

fn apply_remote_control_recovery_sqlite_updates(
    scope: &RemoteControlScope,
    target: &str,
    thread_id: &str,
    journal: &mut SyncJournal,
) -> anyhow::Result<SqliteUpdateCounts> {
    let mut counts = SqliteUpdateCounts::default();
    for path in &scope.paths {
        let mut db = open_sqlite_read_write(path)?;
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let before = SqliteSnapshot::capture(&tx)?;
        // 在同一写事务中核对归档状态、原供应商和登记路径。只处理已验证的正文及其本机目录。
        let registration = remote_registration(&tx, thread_id)?;
        anyhow::ensure!(
            registration.as_ref() == scope.active.get(path),
            "remote control thread registration changed"
        );
        if registration.is_some() {
            counts.provider_rows +=
                checked_thread_update(&tx, "threads", "model_provider", &target, thread_id, "")?;
        }
        counts.provider_rows += update_remote_catalog(&tx, target, thread_id)?;
        journal.commit(tx, before, path)?;
    }
    Ok(counts)
}

fn update_remote_catalog(db: &Connection, target: &str, thread_id: &str) -> anyhow::Result<usize> {
    let columns = table_columns(db, "local_thread_catalog")?;
    if !columns.contains("thread_id") || !columns.contains("model_provider") {
        return Ok(0);
    }
    let host = local_catalog_scope(db, &columns)?;
    // 切换配置期间目录可能已经被另一供应商投影。以本次入队目标和已核对的主表为准。
    let changed = checked_thread_update(
        db,
        "local_thread_catalog",
        "model_provider",
        &target,
        thread_id,
        host,
    )?;
    if columns.contains("missing_candidate") {
        checked_thread_update(
            db,
            "local_thread_catalog",
            "missing_candidate",
            &0,
            thread_id,
            host,
        )?;
    }
    Ok(changed)
}

fn count_local_thread_catalog_repairs(
    home: &Path,
    paths: &[PathBuf],
    target_provider: &str,
) -> anyhow::Result<usize> {
    let plan = collect_catalog_repair_plan(home, paths, target_provider, None)?;
    if plan.threads.is_empty() && !plan.has_cleanup_candidates() {
        return Ok(0);
    }
    let mut total = 0;
    for path in paths {
        if !path.exists() {
            continue;
        }
        let db = open_sqlite_read_only(path)?;
        let columns = table_columns(&db, "local_thread_catalog")?;
        if !catalog_supports_repair(&columns) {
            continue;
        }
        let Some(host_id) = local_catalog_host_id(&db)? else {
            continue;
        };
        for thread in plan.threads.values() {
            if !local_catalog_contains_thread(&db, &host_id, &thread.id)? {
                total += 1;
            }
        }
        for thread_id in plan.cleanup_thread_ids_for_path(path) {
            if local_catalog_contains_thread(&db, &host_id, &thread_id)? {
                total += 1;
            }
        }
    }
    Ok(total)
}

fn repair_missing_local_thread_catalog_rows(
    home: &Path,
    paths: &[PathBuf],
    target_provider: &str,
    skipped: &HashSet<String>,
    journal: Option<&mut SyncJournal>,
) -> anyhow::Result<CatalogRepairCounts> {
    repair_missing_local_thread_catalog_rows_filtered(
        home,
        paths,
        target_provider,
        None,
        skipped,
        true,
        journal,
    )
}

fn repair_missing_local_thread_catalog_rows_for_threads(
    home: &Path,
    paths: &[PathBuf],
    target_provider: &str,
    thread_ids: &HashSet<String>,
) -> anyhow::Result<CatalogRepairCounts> {
    repair_missing_local_thread_catalog_rows_filtered(
        home,
        paths,
        target_provider,
        Some(thread_ids),
        &HashSet::new(),
        false,
        None,
    )
}

fn repair_missing_local_thread_catalog_rows_filtered(
    home: &Path,
    paths: &[PathBuf],
    target_provider: &str,
    thread_ids: Option<&HashSet<String>>,
    skipped: &HashSet<String>,
    update_full_sync_state: bool,
    mut journal: Option<&mut SyncJournal>,
) -> anyhow::Result<CatalogRepairCounts> {
    let plan = collect_catalog_repair_plan(home, paths, target_provider, thread_ids)?;
    if plan.threads.is_empty() && (!update_full_sync_state || !plan.has_cleanup_candidates()) {
        return Ok(CatalogRepairCounts::default());
    }
    let mut total = CatalogRepairCounts::default();
    for path in paths {
        if !path.exists() {
            continue;
        }
        let mut db = open_sqlite_read_write(path)?;
        let columns = table_columns(&db, "local_thread_catalog")?;
        if !catalog_supports_repair(&columns) {
            continue;
        }
        let sync_columns = table_columns(&db, "local_thread_catalog_sync_state")?;
        let metadata_columns = table_columns(&db, "local_thread_catalog_metadata")?;
        let Some(host_id) = local_catalog_host_id(&db)? else {
            continue;
        };
        let mut observation_sequence = local_catalog_max_observation_sequence(&db, &host_id)?;
        let insert_columns = local_catalog_insert_columns(&columns);
        let placeholders = std::iter::repeat_n("?", insert_columns.len())
            .collect::<Vec<_>>()
            .join(", ");
        let insert_sql = format!(
            "INSERT OR IGNORE INTO local_thread_catalog ({}) VALUES ({})",
            insert_columns.join(", "),
            placeholders
        );
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let before = if journal.is_some() {
            Some(SqliteSnapshot::capture(&tx)?)
        } else {
            None
        };
        let mut removed = 0;
        if update_full_sync_state {
            let cleanup_thread_ids = plan.cleanup_thread_ids_for_path(path);
            let mut non_root_thread_ids = cleanup_thread_ids.iter().collect::<Vec<_>>();
            non_root_thread_ids.sort();
            let mut delete = tx.prepare(
                "DELETE FROM local_thread_catalog WHERE host_id COLLATE BINARY = ?1 AND thread_id = ?2",
            )?;
            for thread_id in non_root_thread_ids {
                if skipped.contains(thread_id) {
                    continue;
                }
                removed += delete.execute((&host_id, thread_id))?;
            }
            drop(delete);
        }
        let mut inserted = 0;
        let mut max_source_updated_at = 0.0_f64;
        let mut threads = plan.threads.values().collect::<Vec<_>>();
        threads.sort_by(|left, right| left.id.cmp(&right.id));
        for thread in threads {
            if skipped.contains(&thread.id) {
                continue;
            }
            let next_observation_sequence = observation_sequence + 1;
            let values = local_catalog_insert_values(
                &insert_columns,
                &host_id,
                thread,
                next_observation_sequence,
            );
            let affected = tx.execute(&insert_sql, params_from_iter(values))?;
            if affected > 0 {
                observation_sequence = next_observation_sequence;
                inserted += affected;
                max_source_updated_at = max_source_updated_at.max(thread.source_updated_at);
            }
        }
        let changed = inserted + removed;
        if changed > 0 {
            update_local_catalog_metadata(&tx, &metadata_columns, changed)?;
            if update_full_sync_state {
                update_local_catalog_sync_state(
                    &tx,
                    &sync_columns,
                    &host_id,
                    observation_sequence,
                    max_source_updated_at,
                )?;
            }
        }
        if let Some(journal) = journal.as_deref_mut() {
            journal.commit(tx, before.unwrap(), path)?;
        } else {
            tx.commit()?;
        }
        total.add(CatalogRepairCounts {
            inserted_rows: inserted,
            removed_rows: removed,
        });
    }
    Ok(total)
}

fn collect_catalog_repair_plan(
    home: &Path,
    paths: &[PathBuf],
    target_provider: &str,
    thread_ids: Option<&HashSet<String>>,
) -> anyhow::Result<CatalogRepairPlan> {
    let spawned_child_ids = collect_spawned_child_thread_ids(paths)?;
    // issue #2199：删除墓碑一票否决。这里的候选会被 INSERT 回 `local_thread_catalog`，
    // 是「删了又回来」的重建入口之一。
    let thread_tombstones = load_thread_tombstones(home);
    let mut catalog_non_root_thread_ids =
        collect_catalog_marked_non_root_thread_ids(paths, &spawned_child_ids)?;
    let mut observed_threads = HashMap::new();
    for path in paths {
        if !path.exists() {
            continue;
        }
        let db = open_sqlite_read_only(path)?;
        let columns = table_columns(&db, "threads")?;
        if !columns.contains("id") {
            continue;
        }
        let display_title = coalesce_text_expr(
            &columns,
            &["name", "title", "preview", "first_user_message"],
            "id",
        );
        let source_created_at = timestamp_expr(&columns, "created_at_ms", "created_at");
        let source_updated_at = timestamp_expr(&columns, "updated_at_ms", "updated_at");
        let cwd = text_expr(&columns, "cwd", "''");
        let source_kind = coalesce_text_expr(&columns, &["source"], "'cli'");
        let source_detail = text_expr(&columns, "rollout_path", "''");
        let git_branch = text_expr(&columns, "git_branch", "NULL");
        let thread_source = text_expr(&columns, "thread_source", "NULL");
        let archived = text_expr(&columns, "archived", "0");
        let history_mode = text_expr(&columns, "history_mode", "'legacy'");
        // Current app-server listing uses preview; paginated histories can retain a zero
        // legacy user-event flag even when they contain real user messages.
        let has_user_content = if columns.contains("preview") {
            "CASE WHEN COALESCE(preview, '') <> '' THEN 1 ELSE 0 END".to_string()
        } else {
            text_expr(&columns, "has_user_event", "1")
        };
        let agent_role = text_expr(&columns, "agent_role", "''");
        let subagent_filter = subagent_filter(&db, "threads.id")?;
        let sql = format!(
            "SELECT id, {display_title}, {source_created_at}, {source_updated_at}, {cwd}, {source_kind}, {source_detail}, {git_branch}, {thread_source}, {archived}, {has_user_content}, {agent_role}, {history_mode} FROM threads WHERE COALESCE(id, '') <> ''{subagent_filter}"
        );
        let mut stmt = db.prepare(&sql)?;
        let rows = stmt.query_map([], |row| {
            Ok((
                CatalogRepairThread {
                    id: row.get(0)?,
                    display_title: row.get::<_, String>(1).unwrap_or_default(),
                    source_created_at: row.get::<_, f64>(2).unwrap_or_default(),
                    source_updated_at: row.get::<_, f64>(3).unwrap_or_default(),
                    cwd: row.get::<_, String>(4).unwrap_or_default(),
                    source_kind: row
                        .get::<_, String>(5)
                        .unwrap_or_else(|_| "cli".to_string()),
                    source_detail: row.get::<_, String>(6).unwrap_or_default(),
                    archived: row.get::<_, i64>(9).unwrap_or_default() != 0,
                    model_provider: target_provider.to_string(),
                    git_branch: row.get::<_, Option<String>>(7).unwrap_or(None),
                    thread_source: row.get::<_, Option<String>>(8).unwrap_or(None),
                },
                row.get::<_, i64>(9).unwrap_or_default(),
                row.get::<_, i64>(10).unwrap_or(1),
                row.get::<_, String>(11).unwrap_or_default(),
                row.get::<_, String>(12).unwrap_or_default(),
            ))
        })?;
        for item in rows {
            let (thread, archived, has_user_content, agent_role, history_mode) = item?;
            // issue #2199：删除墓碑一票否决。资格判定里没有「删除态」，只要 rollout
            // 文件还在（删除失败或被别的进程锁住等），被删的会话就会被重新插回 catalog。
            // 在收集阶段直接跳过，它既不进候选，也不会在下面的择优平局里胜出。
            if thread_tombstones.contains(&thread.id) {
                continue;
            }
            let marked_non_user = columns.contains("thread_source")
                && thread.thread_source.as_deref().is_some_and(|value| {
                    let value = value.trim();
                    !value.is_empty() && !value.eq_ignore_ascii_case("user")
                });
            let non_root = is_catalog_non_root_agent(&thread, &spawned_child_ids);
            let source_is_exec = thread.source_kind.trim().eq_ignore_ascii_case("exec");
            // 原生分页迁移把历史存进 SQLite 后，可能删掉 JSONL。
            let history_available = history_mode == "paginated"
                || catalog_rollout_path_exists(home, &thread.source_detail);
            let excluded_by_metadata = archived != 0
                || has_user_content != 1
                || !agent_role.trim().is_empty()
                || marked_non_user
                || source_is_exec
                || non_root;
            let eligible = !excluded_by_metadata && history_available;
            let replace = observed_threads
                .get(&thread.id)
                .map(|current: &CatalogRepairObservedThread| {
                    // 时间戳相同时元数据排除优先；只缺旧版存储不能否决
                    // 同样新、且历史可用的副本。
                    thread.source_updated_at > current.thread.source_updated_at
                        || (thread.source_updated_at == current.thread.source_updated_at
                            && (excluded_by_metadata, eligible)
                                > (current.excluded_by_metadata, current.eligible))
                })
                .unwrap_or(true);
            if replace {
                observed_threads.insert(
                    thread.id.clone(),
                    CatalogRepairObservedThread {
                        thread,
                        eligible,
                        excluded_by_metadata,
                    },
                );
            }
        }
    }
    if let Some(thread_ids) = thread_ids {
        observed_threads.retain(|thread_id, _| thread_ids.contains(thread_id));
    }
    let explicit_user_thread_ids = observed_threads
        .values()
        .filter(|observed| thread_source_is_user(observed.thread.thread_source.as_deref()))
        .map(|observed| observed.thread.id.clone())
        .collect::<HashSet<_>>();
    let non_root_thread_ids = observed_threads
        .values()
        .filter(|observed| is_catalog_non_root_agent(&observed.thread, &spawned_child_ids))
        .map(|observed| observed.thread.id.clone())
        .collect::<HashSet<_>>();
    let ineligible_thread_ids = observed_threads
        .values()
        .filter(|observed| !observed.eligible)
        .map(|observed| observed.thread.id.clone())
        .collect::<HashSet<_>>();
    let threads = observed_threads
        .into_iter()
        .filter_map(|(thread_id, observed)| {
            observed.eligible.then_some((thread_id, observed.thread))
        })
        .collect::<HashMap<_, _>>();
    // Catalog-only evidence stays path-scoped so one stale database cannot remove another's row.
    for catalog_thread_ids in catalog_non_root_thread_ids.values_mut() {
        catalog_thread_ids.retain(|thread_id| {
            thread_ids
                .map(|requested| requested.contains(thread_id))
                .unwrap_or(true)
                && !explicit_user_thread_ids.contains(thread_id)
        });
    }
    catalog_non_root_thread_ids.retain(|_, thread_ids| !thread_ids.is_empty());
    Ok(CatalogRepairPlan {
        threads,
        non_root_thread_ids,
        ineligible_thread_ids,
        catalog_non_root_thread_ids,
    })
}

fn catalog_rollout_path_exists(home: &Path, rollout_path: &str) -> bool {
    let rollout_path = rollout_path.trim();
    if rollout_path.is_empty() {
        return true;
    }
    // issue #1424：WSL 视角路径（/mnt/c/...）在 Windows 侧读不到，放宽到两种视角
    // 都试一次。这个函数只影响「会话是否算可修复候选」，放宽只会多保留记录、不删数据。
    rollout_path_candidates(home, rollout_path)
        .iter()
        .any(|path| {
            path.is_file()
                || rollout::alternate_compression_path(path).is_some_and(|other| other.is_file())
        })
}

fn collect_spawned_child_thread_ids(paths: &[PathBuf]) -> anyhow::Result<HashSet<String>> {
    let mut thread_ids = HashSet::new();
    for path in paths {
        if !path.exists() {
            continue;
        }
        let db = open_sqlite_read_only(path)?;
        let columns = table_columns(&db, "thread_spawn_edges")?;
        if !columns.contains("child_thread_id") {
            continue;
        }
        let mut stmt = db.prepare(
            "SELECT child_thread_id FROM thread_spawn_edges WHERE COALESCE(child_thread_id, '') <> ''",
        )?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        for thread_id in rows {
            thread_ids.insert(thread_id?);
        }
    }
    Ok(thread_ids)
}

fn collect_catalog_marked_non_root_thread_ids(
    paths: &[PathBuf],
    spawned_child_ids: &HashSet<String>,
) -> anyhow::Result<HashMap<PathBuf, HashSet<String>>> {
    let mut thread_ids_by_path: HashMap<PathBuf, HashSet<String>> = HashMap::new();
    for path in paths {
        if !path.exists() {
            continue;
        }
        let db = open_sqlite_read_only(path)?;
        let columns = table_columns(&db, "local_thread_catalog")?;
        if !columns.contains("host_id") || !columns.contains("thread_id") {
            continue;
        }
        let Some(host_id) = local_catalog_host_id(&db)? else {
            continue;
        };
        let source_kind = text_expr(&columns, "source_kind", "''");
        let thread_source = text_expr(&columns, "thread_source", "NULL");
        let sql = format!(
            "SELECT thread_id, {source_kind}, {thread_source} FROM local_thread_catalog WHERE host_id COLLATE BINARY = ?1 AND COALESCE(thread_id, '') <> ''"
        );
        let mut stmt = db.prepare(&sql)?;
        let rows = stmt.query_map([host_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1).unwrap_or_default(),
                row.get::<_, Option<String>>(2).unwrap_or(None),
            ))
        })?;
        for row in rows {
            let (thread_id, source_kind, thread_source) = row?;
            if source_structured_marks_non_root_agent(&source_kind)
                || thread_source_marks_non_root(thread_source.as_deref())
            {
                thread_ids_by_path
                    .entry(path.clone())
                    .or_default()
                    .insert(thread_id);
                continue;
            }
            if thread_source_is_user(thread_source.as_deref()) {
                continue;
            }
            if source_marks_non_root_agent(&source_kind) || spawned_child_ids.contains(&thread_id) {
                thread_ids_by_path
                    .entry(path.clone())
                    .or_default()
                    .insert(thread_id);
            }
        }
    }
    Ok(thread_ids_by_path)
}

fn is_catalog_non_root_agent(
    thread: &CatalogRepairThread,
    spawned_child_ids: &HashSet<String>,
) -> bool {
    if source_structured_marks_non_root_agent(&thread.source_kind)
        || thread_source_marks_non_root(thread.thread_source.as_deref())
    {
        return true;
    }
    // The explicit user marker is authoritative over legacy text and spawn-edge fallbacks.
    if thread_source_is_user(thread.thread_source.as_deref()) {
        return false;
    }
    source_marks_non_root_agent(&thread.source_kind) || spawned_child_ids.contains(&thread.id)
}

fn thread_source_is_user(thread_source: Option<&str>) -> bool {
    thread_source
        .map(str::trim)
        .is_some_and(|value| value.eq_ignore_ascii_case("user"))
}

fn thread_source_marks_non_root(thread_source: Option<&str>) -> bool {
    thread_source.map(str::trim).is_some_and(|value| {
        value.eq_ignore_ascii_case("subagent") || value.eq_ignore_ascii_case("memory_consolidation")
    })
}

fn source_marks_non_root_agent(source: &str) -> bool {
    let source = source.trim();
    if source_text_marks_non_root_agent(source) {
        return true;
    }
    source_structured_marks_non_root_agent(source)
}

fn source_structured_marks_non_root_agent(source: &str) -> bool {
    serde_json::from_str::<Value>(source.trim())
        .is_ok_and(|source| source_value_marks_non_root_agent(&source))
}

fn source_value_marks_non_root_agent(source: &Value) -> bool {
    match source {
        // 只看 key 在不在会把 `{"internal": false}`、`{"sub_agent": null}` 这种
        // 明确表示「不是子代理」的记录判成子代理，而这个判定的下游是 DELETE，
        // 误判等于真实会话被删。所以要求 value 本身也表示「是」。
        Value::Object(object) => ["sub_agent", "subagent", "internal"]
            .iter()
            .any(|key| object.get(*key).is_some_and(value_asserts_non_root_agent)),
        Value::String(value) => source_text_marks_non_root_agent(value),
        _ => false,
    }
}

/// 判断标记字段的取值是否真的在声明「这是子代理线程」。
/// 空对象/空数组同样按「没声明」处理，避免占位字段引发误删。
fn value_asserts_non_root_agent(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Object(object) => !object.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::String(text) => !text.trim().is_empty(),
        Value::Number(_) => true,
    }
}

fn source_text_marks_non_root_agent(source: &str) -> bool {
    let source = source.trim().to_ascii_lowercase();
    source == "subagent"
        || source == "internal"
        || source.starts_with("subagent_")
        || source.starts_with("internal_")
}

fn catalog_supports_repair(columns: &HashSet<String>) -> bool {
    [
        "host_id",
        "thread_id",
        "display_title",
        "source_created_at",
        "source_updated_at",
        "cwd",
        "source_kind",
        "model_provider",
        "observation_sequence",
    ]
    .iter()
    .all(|column| columns.contains(*column))
}

fn local_catalog_host_id(db: &Connection) -> anyhow::Result<Option<String>> {
    let columns = table_columns(db, "local_thread_catalog_hosts")?;
    if columns.is_empty() {
        return Ok(Some("local".to_string()));
    }
    if !columns.contains("host_id") {
        return Ok(None);
    }
    let scope = local_catalog_scope(db, &columns)?;
    let query = format!(
        "SELECT CASE WHEN COUNT(*) = 1 THEN MIN(host_id) END
         FROM local_thread_catalog_hosts WHERE 1 = 1{scope}"
    );
    Ok(db.query_row(&query, [], |row| row.get(0))?)
}

fn local_catalog_max_observation_sequence(db: &Connection, host_id: &str) -> anyhow::Result<i64> {
    let columns = table_columns(db, "local_thread_catalog")?;
    if !columns.contains("observation_sequence") {
        return Ok(0);
    }
    if columns.contains("host_id") {
        Ok(db.query_row(
            "SELECT COALESCE(MAX(observation_sequence), 0) FROM local_thread_catalog WHERE host_id COLLATE BINARY = ?1",
            [host_id],
            |row| row.get::<_, i64>(0),
        )?)
    } else {
        Ok(db.query_row(
            "SELECT COALESCE(MAX(observation_sequence), 0) FROM local_thread_catalog",
            [],
            |row| row.get::<_, i64>(0),
        )?)
    }
}

fn local_catalog_contains_thread(
    db: &Connection,
    host_id: &str,
    thread_id: &str,
) -> anyhow::Result<bool> {
    Ok(db
        .query_row(
            "SELECT 1 FROM local_thread_catalog WHERE host_id COLLATE BINARY = ?1 AND thread_id = ?2 LIMIT 1",
            (host_id, thread_id),
            |_| Ok(()),
        )
        .is_ok())
}

fn local_catalog_insert_columns(columns: &HashSet<String>) -> Vec<&'static str> {
    let mut names = vec![
        "host_id",
        "thread_id",
        "display_title",
        "source_created_at",
        "source_updated_at",
        "cwd",
        "source_kind",
        "model_provider",
        "observation_sequence",
    ];
    for optional in [
        "source_detail",
        "missing_candidate",
        "git_branch",
        "thread_source",
    ] {
        if columns.contains(optional) {
            names.push(optional);
        }
    }
    names
}

fn local_catalog_insert_values(
    columns: &[&str],
    host_id: &str,
    thread: &CatalogRepairThread,
    observation_sequence: i64,
) -> Vec<SqlValue> {
    columns
        .iter()
        .map(|column| match *column {
            "host_id" => SqlValue::Text(host_id.to_string()),
            "thread_id" => SqlValue::Text(thread.id.clone()),
            "display_title" => SqlValue::Text(thread.display_title.clone()),
            "source_created_at" => SqlValue::Real(thread.source_created_at),
            "source_updated_at" => SqlValue::Real(thread.source_updated_at),
            "cwd" => SqlValue::Text(thread.cwd.clone()),
            "source_kind" => SqlValue::Text(thread.source_kind.clone()),
            "source_detail" => SqlValue::Text(thread.source_detail.clone()),
            "model_provider" => SqlValue::Text(thread.model_provider.clone()),
            "git_branch" => thread
                .git_branch
                .clone()
                .map(SqlValue::Text)
                .unwrap_or(SqlValue::Null),
            "thread_source" => thread
                .thread_source
                .clone()
                .map(SqlValue::Text)
                .unwrap_or(SqlValue::Null),
            "observation_sequence" => SqlValue::Integer(observation_sequence),
            "missing_candidate" => SqlValue::Integer(0),
            _ => SqlValue::Null,
        })
        .collect()
}

fn update_local_catalog_metadata(
    tx: &rusqlite::Transaction<'_>,
    columns: &HashSet<String>,
    inserted: usize,
) -> anyhow::Result<()> {
    if !columns.contains("catalog_revision") {
        return Ok(());
    }
    let affected = tx.execute(
        "UPDATE local_thread_catalog_metadata SET catalog_revision = catalog_revision + ?1",
        [inserted as i64],
    )?;
    if affected == 0 && columns.contains("id") {
        tx.execute(
            "INSERT INTO local_thread_catalog_metadata (id, catalog_revision) VALUES (1, ?1)",
            [inserted as i64],
        )?;
    }
    Ok(())
}

fn update_local_catalog_sync_state(
    tx: &rusqlite::Transaction<'_>,
    columns: &HashSet<String>,
    host_id: &str,
    observation_sequence: i64,
    max_source_updated_at: f64,
) -> anyhow::Result<()> {
    if !columns.contains("host_id") {
        return Ok(());
    }
    let now = now_secs() as i64;
    let mut assignments = Vec::new();
    let mut values = Vec::new();
    if columns.contains("initial_build_complete") {
        assignments.push("initial_build_complete = 1");
    }
    if columns.contains("observation_sequence") {
        assignments.push("observation_sequence = MAX(COALESCE(observation_sequence, 0), ?)");
        values.push(SqlValue::Integer(observation_sequence));
    }
    if columns.contains("watermark_updated_at") {
        assignments.push("watermark_updated_at = MAX(COALESCE(watermark_updated_at, 0), ?)");
        values.push(SqlValue::Real(max_source_updated_at));
    }
    if columns.contains("last_full_reconciled_at") {
        assignments.push("last_full_reconciled_at = MAX(COALESCE(last_full_reconciled_at, 0), ?)");
        values.push(SqlValue::Integer(now));
    }
    if assignments.is_empty() {
        return Ok(());
    }
    let update_sql = format!(
        "UPDATE local_thread_catalog_sync_state SET {} WHERE host_id COLLATE BINARY = ?",
        assignments.join(", ")
    );
    let mut update_values = values.clone();
    update_values.push(SqlValue::Text(host_id.to_string()));
    let affected = tx.execute(&update_sql, params_from_iter(update_values))?;
    if affected == 0 {
        let mut insert_columns = vec!["host_id"];
        let mut insert_values = vec![SqlValue::Text(host_id.to_string())];
        if columns.contains("watermark_updated_at") {
            insert_columns.push("watermark_updated_at");
            insert_values.push(SqlValue::Real(max_source_updated_at));
        }
        if columns.contains("initial_build_complete") {
            insert_columns.push("initial_build_complete");
            insert_values.push(SqlValue::Integer(1));
        }
        if columns.contains("observation_sequence") {
            insert_columns.push("observation_sequence");
            insert_values.push(SqlValue::Integer(observation_sequence));
        }
        if columns.contains("last_full_reconciled_at") {
            insert_columns.push("last_full_reconciled_at");
            insert_values.push(SqlValue::Integer(now));
        }
        let placeholders = std::iter::repeat_n("?", insert_columns.len())
            .collect::<Vec<_>>()
            .join(", ");
        let insert_sql = format!(
            "INSERT INTO local_thread_catalog_sync_state ({}) VALUES ({})",
            insert_columns.join(", "),
            placeholders
        );
        tx.execute(&insert_sql, params_from_iter(insert_values))?;
    }
    Ok(())
}

fn text_expr(columns: &HashSet<String>, column: &str, fallback: &str) -> String {
    if columns.contains(column) {
        format!("COALESCE({column}, {fallback})")
    } else {
        fallback.to_string()
    }
}

fn coalesce_text_expr(columns: &HashSet<String>, candidates: &[&str], fallback: &str) -> String {
    let mut parts = candidates
        .iter()
        .filter(|column| columns.contains(**column))
        .map(|column| format!("NULLIF({column}, '')"))
        .collect::<Vec<_>>();
    parts.push(fallback.to_string());
    if parts.len() == 1 {
        parts.remove(0)
    } else {
        format!("COALESCE({})", parts.join(", "))
    }
}

fn timestamp_expr(columns: &HashSet<String>, ms_column: &str, seconds_column: &str) -> String {
    if columns.contains(ms_column) {
        format!("COALESCE({ms_column} / 1000.0, 0)")
    } else if columns.contains(seconds_column) {
        format!(
            "CASE WHEN COALESCE({seconds_column}, 0) > 9999999999 THEN {seconds_column} / 1000.0 ELSE COALESCE({seconds_column}, 0) END"
        )
    } else {
        "0".to_string()
    }
}

pub(crate) fn global_state_snapshot(path: &Path) -> anyhow::Result<(Vec<u8>, Map<String, Value>)> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok((Vec::new(), Map::new()));
        }
        Err(error) => return Err(error.into()),
    };
    // issue #2160：这里是全局状态唯一的解析入口。以前的报错是 serde_json 原文
    // （空文件/被截断时报 `expected value at line 1 column 1`），既没说是哪个文件，
    // 也没说怎么办；这条消息会一路冒到启动器的提示里，用户完全无法自助。
    // 这里统一补上文件路径和可操作建议。
    let state = serde_json::from_slice::<Value>(&bytes).map_err(|error| {
        anyhow::anyhow!(
            "{error}。{} 不是合法 JSON（常见于文件为空或被写了一半）；\
             请把它改成合法 JSON——内容丢了可以从同目录的 {} 恢复",
            global_state_path_display(path),
            GLOBAL_STATE_BACKUP_FILE_NAME,
        )
    })?;
    let state = state.as_object().cloned().unwrap_or_default();
    Ok((bytes, state))
}

/// 报错里的路径按用户视角展示，Windows 上 `C:\Users\x\.codex\...` 太具体也容易看错。
fn global_state_path_display(path: &Path) -> String {
    format!("{}（全局状态文件）", path.display())
}

fn load_global_state(path: &Path) -> anyhow::Result<Map<String, Value>> {
    Ok(global_state_snapshot(path)?.1)
}

fn load_projectless_thread_ids(path: &Path) -> anyhow::Result<HashSet<String>> {
    let state = load_global_state(path)?;
    let mut ids = HashSet::new();
    if let Some(items) = state
        .get("projectless-thread-ids")
        .and_then(Value::as_array)
    {
        for item in items {
            if let Some(id) = item.as_str().filter(|id| !id.trim().is_empty()) {
                ids.insert(id.to_string());
            }
        }
    }
    Ok(ids)
}

fn normalized_global_state(state: &Map<String, Value>) -> Map<String, Value> {
    let mut next = Map::new();
    if let Some(value) = state.get("electron-saved-workspace-roots") {
        next.insert(
            "electron-saved-workspace-roots".to_string(),
            json!(dedupe_paths(path_array(value))),
        );
    }
    if let Some(value) = state.get("project-order") {
        next.insert(
            "project-order".to_string(),
            json!(dedupe_paths(path_array(value))),
        );
    }
    if let Some(value) = state.get("active-workspace-roots") {
        let normalized = dedupe_paths(path_array(value));
        let next_value = if value.is_array() {
            json!(normalized)
        } else if let Some(first) = normalized.first() {
            json!(first)
        } else {
            value.clone()
        };
        next.insert("active-workspace-roots".to_string(), next_value);
    }
    if let Some(value) = state
        .get("electron-workspace-root-labels")
        .and_then(Value::as_object)
    {
        let mut labels = Map::new();
        for (key, item) in value {
            labels.insert(
                to_desktop_workspace_path(key).unwrap_or_else(|| key.clone()),
                item.clone(),
            );
        }
        next.insert(
            "electron-workspace-root-labels".to_string(),
            Value::Object(labels),
        );
    }
    if let Some(open_targets) = state
        .get("open-in-target-preferences")
        .and_then(Value::as_object)
    {
        let mut next_open_targets = open_targets.clone();
        if let Some(per_path) =
            copy_resolved_object_keys(open_targets.get("perPath").and_then(Value::as_object))
        {
            next_open_targets.insert("perPath".to_string(), Value::Object(per_path));
        }
        next.insert(
            "open-in-target-preferences".to_string(),
            Value::Object(next_open_targets),
        );
    }
    next
}

fn copy_resolved_object_keys(value: Option<&Map<String, Value>>) -> Option<Map<String, Value>> {
    let value = value?;
    let mut next = Map::new();
    for (key, item) in value {
        next.insert(
            to_desktop_workspace_path(key).unwrap_or_else(|| key.clone()),
            item.clone(),
        );
    }
    Some(next)
}

fn count_global_state_updates(path: &Path) -> anyhow::Result<usize> {
    let state = load_global_state(path)?;
    let next = normalized_global_state(&state);
    Ok(next
        .iter()
        .filter(|(key, value)| state.get(*key) != Some(*value))
        .count())
}

fn apply_global_state_update(path: &Path, journal: &mut SyncJournal) -> anyhow::Result<usize> {
    let (original_bytes, mut state) = global_state_snapshot(path)?;
    let next = normalized_global_state(&state);
    let count = next
        .iter()
        .filter(|(key, value)| state.get(*key) != Some(*value))
        .count();
    if count > 0 {
        for (key, value) in next {
            state.insert(key, value);
        }
        let after = serde_json::to_string_pretty(&state)?;
        journal.prepare_file(path, Some(&original_bytes), after.as_bytes())?;
        if let Some(parent) = path.parent() {
            let backup_path = parent.join(".codex-global-state.json.bak");
            let backup_before = match fs::read(&backup_path) {
                Ok(bytes) => Some(bytes),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => return Err(error.into()),
            };
            journal.prepare_file(&backup_path, backup_before.as_deref(), after.as_bytes())?;
        }
        write_global_state_if_unchanged(path, &original_bytes, &state)?;
    }
    Ok(count)
}

const GLOBAL_STATE_SOURCE_CHANGED_ERROR: &str =
    "global state changed while provider sync was being written";

fn write_global_state_if_unchanged(
    path: &Path,
    original_bytes: &[u8],
    state: &Map<String, Value>,
) -> anyhow::Result<()> {
    // 会话删除/撤销也会更新此文件；不得用过期的 provider-sync 快照覆盖新侧边栏条目。
    if global_state_snapshot(path)?.0 != original_bytes {
        anyhow::bail!(GLOBAL_STATE_SOURCE_CHANGED_ERROR);
    }
    let text = serde_json::to_string_pretty(&Value::Object(state.clone()))?;
    codex_plus_core::settings::atomic_write(path, text.as_bytes())?;
    if let Some(parent) = path.parent() {
        codex_plus_core::settings::atomic_write(
            &parent.join(".codex-global-state.json.bak"),
            text.as_bytes(),
        )?;
    }
    Ok(())
}

fn path_array(value: &Value) -> Vec<String> {
    if let Some(items) = value.as_array() {
        items
            .iter()
            .filter_map(Value::as_str)
            .filter(|item| !item.trim().is_empty())
            .map(ToString::to_string)
            .collect()
    } else if let Some(value) = value.as_str().filter(|item| !item.trim().is_empty()) {
        vec![value.to_string()]
    } else {
        Vec::new()
    }
}

fn dedupe_paths(paths: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut result = Vec::new();
    for path in paths {
        let Some(desktop) = to_desktop_workspace_path(&path) else {
            continue;
        };
        let comparable = desktop
            .replace('/', r"\")
            .trim_end_matches('\\')
            .to_ascii_lowercase();
        if seen.insert(comparable) {
            result.push(desktop);
        }
    }
    result
}

fn pending_recovery_result(home: &Path, target_provider: &str) -> Option<ProviderSyncResult> {
    let path = pending_recovery_journal(home)?;
    let mut blocked = result(
        ProviderSyncStatus::PartialFailure,
        format!(
            "Provider sync blocked: recovery journal or namespace is unresolved or unreadable: {}",
            path.display()
        ),
        target_provider,
        path.parent().map(Path::to_path_buf),
        0,
        0,
    );
    blocked.recovery_journal_path = Some(path);
    blocked.recovery_errors.push(
        "Previous operation may contain committed changes; counts require journal inspection"
            .into(),
    );
    Some(blocked)
}

/// 取得生命周期锁后、改变正文或索引前检查。进程退出会释放锁，但未提交的日志仍依赖原件。
pub(crate) fn ensure_no_pending_recovery(home: &Path) -> anyhow::Result<()> {
    if let Some(path) = pending_recovery_journal(home) {
        return Err(pending_recovery_error(&path));
    }
    Ok(())
}

fn pending_recovery_error(path: &Path) -> anyhow::Error {
    anyhow::anyhow!(
        "Provider sync recovery is pending: {}。请在 Codex++ 管理器的会话维护中点击「恢复未完成修复」，完成后重试当前会话。",
        path.display()
    )
}

fn thread_rollout_recovery_blocked_error(path: &Path, reason: &anyhow::Error) -> anyhow::Error {
    anyhow::anyhow!(
        "Provider sync recovery is pending: {}（当前会话无法自动安全恢复：{reason:#}）。已保留原文件与备份，请先按上述原因核查会话文件与备份目录后再在 Codex++ 管理器的会话维护中处理「恢复未完成修复」，勿直接重复重试。",
        path.display()
    )
}

/// 在发送前准备阶段复用与「恢复未完成修复」相同的安全判定：
/// - 涉及数据库/全局状态或不可确认范围的 journal 仍按事务约束整体阻塞；
/// - 仅命中当前会话的可证明纯追加（`P || E` / `Q || E`）或未完成 rollout 改写，
///   在全部预检通过后按会话安全恢复并更新 journal，再放行索引对齐；
/// - 若当前会话存在真实内容冲突/缺失/并发写入，保留原文件并返回具体原因与下一步。
fn resolve_or_block_recovery_journals_for_thread_prepare(
    home: &Path,
    thread_id: &str,
) -> anyhow::Result<Option<SessionWriterLocks>> {
    let root = home.join("backups_state/provider-sync");
    let entries = match fs::read_dir(&root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(pending_recovery_error(&root)),
    };

    let mut candidates = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(_) => return Err(pending_recovery_error(&root)),
        };
        let path = entry.path();
        let kind = match entry.file_type() {
            Ok(kind) => kind,
            Err(_) => return Err(pending_recovery_error(&path)),
        };
        if !kind.is_dir() {
            continue;
        }
        let journal_path = path.join("recovery-journal.json");
        match fs::symlink_metadata(&journal_path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return Err(pending_recovery_error(&journal_path)),
            Ok(metadata) if !metadata.is_file() || metadata.file_type().is_symlink() => {
                return Err(pending_recovery_error(&journal_path));
            }
            Ok(_) => {}
        }
        let metadata = match fs::read(path.join("metadata.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        {
            Some(metadata) => metadata,
            None => return Err(pending_recovery_error(&journal_path)),
        };
        if metadata.get("managedBy").and_then(Value::as_str) != Some("Codex++ provider sync") {
            return Err(pending_recovery_error(&journal_path));
        }
        let value = match fs::read(&journal_path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        {
            Some(value) => value,
            None => return Err(pending_recovery_error(&journal_path)),
        };
        if value.get("version").and_then(Value::as_u64) != Some(1) {
            return Err(pending_recovery_error(&journal_path));
        }
        if matches!(
            value.get("state").and_then(Value::as_str),
            Some("complete" | "rolled_back")
        ) {
            continue;
        }
        if metadata.get("namespace").and_then(Value::as_str) != Some("provider-sync") {
            return Err(pending_recovery_error(&journal_path));
        }
        let Ok(parsed) = serde_json::from_value::<SyncJournal>(value) else {
            return Err(pending_recovery_error(&journal_path));
        };
        if parsed.permits_thread_prepare(thread_id) {
            continue;
        }
        if !parsed.can_resolve_thread_rollouts_for_prepare(thread_id) {
            return Err(pending_recovery_error(&journal_path));
        }
        let loaded = SyncJournal::load_for_thread_prepare_recovery(&journal_path, home, thread_id)
            .map_err(|error| thread_rollout_recovery_blocked_error(&journal_path, &error))?;
        candidates.push((journal_path, loaded));
    }

    let Some((first_path, _)) = candidates.first() else {
        return Ok(None);
    };
    let mut writers = SessionWriterLocks::acquire(home)
        .map_err(|error| thread_rollout_recovery_blocked_error(first_path, &error.into()))?;
    writers
        .lock_thread(thread_id)
        .map_err(|error| thread_rollout_recovery_blocked_error(first_path, &error.into()))?;
    // 先完成全部只读安全分析；任一候选存在冲突即中止，不提前改写其他文件。
    for (journal_path, journal) in &candidates {
        journal
            .inspect_thread_rollouts_for_prepare(thread_id)
            .map_err(|error| thread_rollout_recovery_blocked_error(journal_path, &error))?;
    }
    for (journal_path, mut journal) in candidates {
        journal
            .resolve_thread_rollouts_for_prepare(thread_id)
            .map_err(|error| thread_rollout_recovery_blocked_error(&journal_path, &error))?;
    }
    Ok(Some(writers))
}

/// 返回未完成/无法确认安全的恢复位置；namespace 本身不可读时返回该目录供诊断。
/// 只有 namespace 不存在，或全部受管 journal 明确完成，才返回 None。
pub fn pending_recovery_journal(home: &Path) -> Option<PathBuf> {
    blocking_recovery_journal(home, None)
}

fn blocking_recovery_journal(home: &Path, resume_thread_id: Option<&str>) -> Option<PathBuf> {
    let root = home.join("backups_state/provider-sync");
    let entries = match fs::read_dir(&root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(_) => return Some(root),
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(_) => return Some(root),
        };
        let path = entry.path();
        let kind = match entry.file_type() {
            Ok(kind) => kind,
            Err(_) => return Some(path),
        };
        // 不是本程序建立的普通目录，不跟随历史备份中的旁路符号链接。
        if !kind.is_dir() {
            continue;
        }
        let journal = path.join("recovery-journal.json");
        match fs::symlink_metadata(&journal) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return Some(journal),
            Ok(metadata) if !metadata.is_file() || metadata.file_type().is_symlink() => {
                return Some(journal);
            }
            Ok(_) => {}
        }
        // journal 已存在意味着可能已有业务写入，metadata 读错/损坏不能当作“无作业”。
        let metadata = match fs::read(path.join("metadata.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        {
            Some(metadata) => metadata,
            None => return Some(journal),
        };
        if metadata.get("managedBy").and_then(Value::as_str) != Some("Codex++ provider sync") {
            return Some(journal);
        }
        let can_continue = fs::read(&journal)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .is_some_and(|value| {
                value.get("version").and_then(Value::as_u64) == Some(1)
                    && (matches!(
                            value.get("state").and_then(Value::as_str),
                            Some("complete" | "rolled_back")
                        )
                        || (metadata.get("namespace").and_then(Value::as_str)
                            == Some("provider-sync")
                            && resume_thread_id.is_some_and(|id| {
                                serde_json::from_value::<SyncJournal>(value)
                                    .is_ok_and(|journal| journal.permits_thread_prepare(id))
                            })))
            });
        if !can_continue {
            return Some(journal);
        }
    }
    None
}

fn prune_backups(home: &Path) -> anyhow::Result<()> {
    prune_backups_keeping(home, BACKUP_KEEP_COUNT, None)
}

fn prune_backups_keeping(
    home: &Path,
    keep: usize,
    preserve: Option<&Path>,
) -> anyhow::Result<()> {
    let root = home.join("backups_state/provider-sync");
    if !root.exists() {
        return Ok(());
    }
    let mut managed = Vec::new();
    for entry in fs::read_dir(&root)? {
        let entry = entry?;
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_dir() || file_type.is_symlink() {
            continue;
        }
        let path = entry.path();
        let Ok(text) = fs::read_to_string(path.join("metadata.json")) else {
            continue;
        };
        let Ok(value) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        if value.get("managedBy").and_then(Value::as_str) == Some("Codex++ provider sync") {
            let journal = path.join("recovery-journal.json");
            match fs::symlink_metadata(&journal) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Ok(meta) if meta.is_file() && !meta.file_type().is_symlink() => {
                    let completed = fs::read(&journal)
                        .ok()
                        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
                        .is_some_and(|value| {
                            value.get("version").and_then(Value::as_u64) == Some(1)
                                && matches!(
                                    value.get("state").and_then(Value::as_str),
                                    Some("complete" | "rolled_back")
                                )
                        });
                    if !completed {
                        continue;
                    }
                }
                // 无法确认状态、非普通文件或符号链接时保守保留，绝不删除可能未完成的恢复日志。
                _ => continue,
            }
            managed.push(path);
        }
    }
    managed.sort_by(|a, b| b.file_name().cmp(&a.file_name()));
    for path in managed.into_iter().skip(keep) {
        if preserve.is_some_and(|keep_dir| path == keep_dir) {
            continue;
        }
        // `home` 来自调用方（可能是被解析坏的环境变量）。正常情况下 `path` 一定是
        // `home/backups_state/provider-sync` 的子目录，但删除不可逆，所以这里不靠
        // "正常情况"，逐个确认它确实是该 root 的直接子项再删（#2146）。
        let is_owned_child = path.parent().is_some_and(|parent| parent == root.as_path());
        if !is_owned_child {
            continue;
        }
        let _ = fs::remove_dir_all(path);
    }
    Ok(())
}

fn timestamp_name() -> String {
    chrono::Local::now().format("%Y%m%d%H%M%S").to_string()
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(test)]
mod safe_database_backup_tests {
    use super::*;
    #[test]
    fn unreadable_or_corrupt_recovery_metadata_does_not_hide_a_pending_job() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let backup = home.join("backups_state/provider-sync/job");
        fs::create_dir_all(&backup).unwrap();
        let journal = backup.join("recovery-journal.json");
        fs::write(&journal, br#"{"version":1,"state":"prepared"}"#).unwrap();
        assert_eq!(pending_recovery_journal(&home), Some(journal.clone()));
        fs::write(backup.join("metadata.json"), b"broken JSON").unwrap();
        assert_eq!(pending_recovery_journal(&home), Some(journal.clone()));
        fs::write(
            backup.join("metadata.json"),
            br#"{"managedBy":"Codex++ provider sync"}"#,
        )
        .unwrap();
        fs::write(&journal, b"broken journal").unwrap();
        assert_eq!(pending_recovery_journal(&home), Some(journal.clone()));
        fs::write(&journal, br#"{"version":1,"state":"complete"}"#).unwrap();
        assert!(pending_recovery_journal(&home).is_none());
        fs::write(&journal, br#"{"version":99,"state":"complete"}"#).unwrap();
        assert_eq!(pending_recovery_journal(&home), Some(journal));
    }
    #[cfg(unix)]
    #[test]
    fn recovery_namespace_read_errors_are_not_reported_as_healthy() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let root = home.join("backups_state/provider-sync");
        fs::create_dir_all(&root).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0)).unwrap();
        let denied = fs::read_dir(&root).is_err();
        let pending = pending_recovery_journal(&home);
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        if denied {
            assert_eq!(pending, Some(root));
        }
        // 非目录同样是实际 IO 故障，不能由 read_dir().ok() 变成 None。
        let other = temp.path().join("other");
        fs::create_dir_all(other.join("backups_state")).unwrap();
        fs::write(other.join("backups_state/provider-sync"), b"not directory").unwrap();
        assert_eq!(
            pending_recovery_journal(&other),
            Some(other.join("backups_state/provider-sync"))
        );
    }
    #[test]
    fn external_database_wal_snapshot_is_independent_and_source_survives() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        fs::create_dir(&home).unwrap();
        let external = temp.path().join("external");
        fs::create_dir(&external).unwrap();
        let source = external.join("state_5.sqlite");
        let db = Connection::open(&source).unwrap();
        db.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE threads(id TEXT PRIMARY KEY, model_provider TEXT); INSERT INTO threads VALUES('t','old');").unwrap();
        let relative = sqlite_backup_relative_path(&home, &source).unwrap();
        assert!(relative.starts_with("external"));
        assert!(!relative.is_absolute());
        let root = home.join("backups_state/provider-sync/fixture/db");
        backup_sqlite_database(&source, &root, &relative).unwrap();
        assert_ne!(
            fs::canonicalize(&source).unwrap(),
            fs::canonicalize(root.join(&relative)).unwrap()
        );
        assert!(fs::metadata(&source).unwrap().len() > 0);
        assert!(
            backup_database_thread_ids(&home).unwrap().contains("t"),
            "外置映射的物理备份必须被既有递归恢复检索发现"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&root).unwrap().permissions().mode() & 0o777,
                0o700
            );
            assert_eq!(
                fs::metadata(root.join(&relative))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
        for conn in [&db, &Connection::open(root.join(relative)).unwrap()] {
            assert_eq!(
                conn.query_row("SELECT model_provider FROM threads WHERE id='t'", [], |r| r
                    .get::<_, String>(0))
                    .unwrap(),
                "old"
            );
        }
    }
    #[test]
    fn existing_hard_link_target_and_parent_escape_are_rejected_without_truncation() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("state.db");
        let db = Connection::open(&source).unwrap();
        db.execute_batch("CREATE TABLE threads(id TEXT); INSERT INTO threads VALUES('keep');")
            .unwrap();
        let root = temp.path().join("backup");
        fs::create_dir(&root).unwrap();
        fs::hard_link(&source, root.join("copy.db")).unwrap();
        assert!(backup_sqlite_database(&source, &root, Path::new("copy.db")).is_err());
        assert!(backup_sqlite_database(&source, &root, Path::new("../state.db")).is_err());
        assert_eq!(
            db.query_row("SELECT id FROM threads", [], |r| r.get::<_, String>(0))
                .unwrap(),
            "keep"
        );
    }
    #[test]
    fn second_database_failure_rolls_back_first_database_conditionally() {
        let temp = tempfile::tempdir().unwrap();
        let a = temp.path().join("a.db");
        let b = temp.path().join("b.db");
        for path in [&a, &b] {
            Connection::open(path).unwrap().execute_batch("CREATE TABLE threads(id TEXT PRIMARY KEY, model_provider TEXT); INSERT INTO threads VALUES('t','old');").unwrap();
        }
        Connection::open(&b).unwrap().execute_batch("CREATE TRIGGER abort_update BEFORE UPDATE ON threads BEGIN SELECT RAISE(ABORT,'fixture failure'); END;").unwrap();
        let mut journal = SyncJournal::new(temp.path()).unwrap();
        assert!(
            apply_sqlite_update_for_paths(
                &[a.clone(), b.clone()],
                "new",
                &HashSet::new(),
                &HashMap::new(),
                &HashSet::new(),
                Some(&mut journal)
            )
            .is_err()
        );
        assert!(journal.rollback().is_empty());
        for path in [a, b] {
            assert_eq!(
                Connection::open(path)
                    .unwrap()
                    .query_row("SELECT model_provider FROM threads", [], |r| r
                        .get::<_, String>(0))
                    .unwrap(),
                "old"
            );
        }
        assert_eq!(journal.outcomes()[0].remaining_rows, 0);
    }
    #[cfg(unix)]
    #[test]
    fn sqlite_backup_rejects_symlink_parent_without_touching_external_directory() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source.db");
        Connection::open(&source)
            .unwrap()
            .execute_batch("CREATE TABLE threads(id TEXT)")
            .unwrap();
        let root = temp.path().join("backup");
        fs::create_dir(&root).unwrap();
        let outside = temp.path().join("outside");
        fs::create_dir(&outside).unwrap();
        fs::set_permissions(&outside, fs::Permissions::from_mode(0o755)).unwrap();
        symlink(&outside, root.join("escape")).unwrap();
        assert!(backup_sqlite_database(&source, &root, Path::new("escape/copy.db")).is_err());
        assert!(!outside.join("copy.db").exists());
        assert!(backup_sqlite_database(&source, &root, Path::new("escape/new/copy.db")).is_err());
        assert!(!outside.join("new").exists());
        assert_eq!(
            fs::metadata(&outside).unwrap().permissions().mode() & 0o777,
            0o755
        );
    }
}

#[cfg(test)]
mod startup_scan_tests {
    use super::*;

    #[test]
    fn metadata_parser_matches_value_semantics_without_substring_guessing() {
        for line in [
            r#"{"type":"session_meta","payload":{"id":"t","model_provider":"old"}}"#,
            r#"{"payload":{"id":"t"},"type" : "session_meta"}"#,
            r#"{"ty\u0070e":"session\u005fmeta","payload":{"id":"t"}}"#,
            r#"{"type":"\u0073ession_meta","payload":{"id":"t"}}"#,
            r#"{"type":"response_item","payload":{"text":"data:image/png;base64,AAAA"}}"#,
            r#"{"type":"response_item","type":"session_meta","payload":{"id":"t"}}"#,
            r#"{"type":"session_meta","type":"response_item","payload":{"id":"t"}}"#,
            r#"{"type":"session_meta","payload":{"id":"old"},"payload":{"id":"new"}}"#,
            r#"{"type":"response_item","payload":{"text":"\"type\":\"session_meta\""}}"#,
            r#"{"type":null,"payload":{}}"#,
            r#"{"type":42,"payload":{}}"#,
            r#"{"payload":{"type":"session_meta"}}"#,
            r#"["session_meta"]"#,
            r#"{"type":"session_meta","payload":{"id":"t"}"#,
            r#"{"type":"session_meta","payload":{"id":"t"}} trailing"#,
            r#"{"type":"response_item","payload":{"nested":[invalid]}}"#,
        ] {
            let expected = serde_json::from_str::<Value>(line)
                .ok()
                .filter(|record| record["type"].as_str() == Some("session_meta"));
            assert_eq!(parse_session_meta_record(line), expected, "{line}");
        }
    }

    #[test]
    fn bulk_scan_matches_legacy_plans_hashes_and_all_summary_facts() {
        let temp = tempfile::tempdir().unwrap();
        let sessions = temp.path().join("sessions");
        fs::create_dir(&sessions).unwrap();
        for (name, meta) in [
            (
                "user",
                r#"{"type":"session_meta","payload":{"id":"user","cwd":"C:/workspace","model_provider":"old"}}"#,
            ),
            (
                "child",
                r#"{"type":"session_meta","payload":{"id":"child","source":{"subagent":{"depth":1}},"model_provider":"old"}}"#,
            ),
            (
                "excluded",
                r#"{"type":"session_meta","payload":{"id":"excluded","model_provider":"old"}}"#,
            ),
            (
                "explicit",
                r#"{"type":"session_meta","payload":{"id":"explicit","model_provider":"old"}}"#,
            ),
            (
                "missing",
                r#"{"type":"session_meta","payload":{"id":"missing"}}"#,
            ),
            (
                "escaped",
                r#"{"payload":{"id":"escaped","model_provider":"old"},"ty\u0070e":"session\u005fmeta"}"#,
            ),
            (
                "same",
                r#"{"type":"session_meta","payload":{"id":"same","model_provider":"new"}}"#,
            ),
        ] {
            let body = format!(
                "{meta}\r\n{}\n{}\n{meta}\nmalformed\n",
                json!({"type":"event_msg","payload":{"type":"user_message"}}),
                json!({"type":"response_item","payload":{"encrypted_content":"opaque","large":["x".repeat(1024 * 1024)],"metadata_decoy":"session_meta"}}),
            );
            fs::write(sessions.join(format!("rollout-{name}.jsonl")), body).unwrap();
        }
        let excluded = HashSet::from(["excluded".into(), "explicit".into()]);
        let explicit = HashSet::from(["explicit".into()]);
        let mut legacy_progress = Vec::new();
        let legacy = scan_bulk_session_rewrites_with_parser(
            temp.path(),
            "new",
            &excluded,
            &explicit,
            &mut |p| legacy_progress.push(p),
            |line| serde_json::from_str::<Value>(line).ok(),
            true,
            SyncScope::Full,
        )
        .unwrap();
        let mut progress = Vec::new();
        let optimized =
            scan_bulk_session_rewrites(temp.path(), "new", &excluded, &explicit, &mut |p| {
                progress.push(p)
            }, SyncScope::Full)
            .unwrap();
        assert_eq!(optimized, legacy);
        assert_eq!(
            serde_json::to_value(progress).unwrap(),
            serde_json::to_value(legacy_progress).unwrap()
        );
        assert_eq!(optimized.rewrite_plans.len(), 4);
        assert!(optimized.thread_ids_with_user_events.contains("explicit"));
        assert!(!optimized.thread_ids_with_user_events.contains("excluded"));
        assert!(optimized.subagent_thread_ids.contains("child"));
    }

    #[test]
    fn unchanged_scan_has_no_digest_but_late_metadata_rewrite_hashes_exact_bytes() {
        let current = b"{\"type\":\"session_meta\",\"payload\":{\"id\":\"t\",\"model_provider\":\"new\"}}\r\n";
        let mut reader = std::io::Cursor::new(current.to_vec());
        let (facts, digest) =
            scan_bulk_rollout(&mut reader, "new", &parse_session_meta_record, false).unwrap();
        assert!(!facts.rewrite_needed);
        assert!(digest.is_none());
        let mut bytes = current.to_vec();
        bytes.extend_from_slice(b"{\"type\":\"response_item\",\"payload\":{\"text\":\"body\"}}\n");
        bytes.extend_from_slice(
            b"{\"type\":\"session_meta\",\"payload\":{\"id\":\"t\",\"model_provider\":\"old\"}}\n",
        );
        let mut reader = std::io::Cursor::new(bytes.clone());
        let (facts, digest) =
            scan_bulk_rollout(&mut reader, "new", &parse_session_meta_record, false).unwrap();
        assert!(facts.rewrite_needed);
        assert_eq!(facts.session_meta_count, 2);
        assert!(digest.is_none());
        let digest =
            hash_bulk_rollout_plan(&mut reader, "new", &parse_session_meta_record, &facts).unwrap();
        assert_eq!(digest, format!("{:x}", Sha256::digest(&bytes)));
    }

    #[test]
    fn write_plan_hash_pass_refuses_changed_metadata_or_summary_facts() {
        let original =
            b"{\"type\":\"session_meta\",\"payload\":{\"id\":\"t\",\"model_provider\":\"old\"}}\n";
        let mut reader = std::io::Cursor::new(original.to_vec());
        let (facts, _) =
            scan_bulk_rollout(&mut reader, "new", &parse_session_meta_record, false).unwrap();
        for changed in [
            "{\"type\":\"session_meta\",\"payload\":{\"id\":\"other\",\"model_provider\":\"old\"}}\n",
            "{\"type\":\"session_meta\",\"payload\":{\"id\":\"t\",\"model_provider\":\"new\"}}\n",
            "{\"type\":\"session_meta\",\"payload\":{\"id\":\"t\",\"model_provider\":\"old\"}}\n{\"type\":\"event_msg\",\"payload\":{\"type\":\"user_message\"}}\n",
        ] {
            let mut reader = std::io::Cursor::new(changed.as_bytes());
            let error =
                hash_bulk_rollout_plan(&mut reader, "new", &parse_session_meta_record, &facts)
                    .unwrap_err();
            assert!(error.to_string().contains("Rollout changed while planning"));
        }
    }

    #[test]
    #[ignore = "read-only startup scan; requires CPP_PROVIDER_SCAN_HOME"]
    fn measure_startup_scan_read_only() {
        let home = PathBuf::from(std::env::var_os("CPP_PROVIDER_SCAN_HOME").unwrap());
        let target = resolve_provider_sync_target_snapshot(&home.join("config.toml"), None)
            .unwrap().target_provider;
        let start = std::time::Instant::now();
        let scan = scan_bulk_session_rewrites(
            &home, &target, &HashSet::new(), &HashSet::new(), &mut |_| {}, SyncScope::Startup,
        ).unwrap();
        eprintln!("startup scan: {} ms, {} files, {} deferred threads, {} candidate rewrites",
            start.elapsed().as_millis(), scan.total_rollout_files, scan.skipped_threads.len(),
            scan.rewrite_plans.len());
        assert!(scan.rewrite_plans.iter().all(|plan| !rollout::compressed(&plan.path)));
    }

    #[test]
    #[ignore = "read-only timing; requires CPP_PROVIDER_SCAN_HOME; never runs sync/repair"]
    fn measure_provider_scan_read_only() {
        let home = PathBuf::from(std::env::var_os("CPP_PROVIDER_SCAN_HOME").unwrap());
        let kinds = sqlite_provider_sync_thread_kinds(&provider_sync_db_paths(&home)).unwrap();
        let target = resolve_provider_sync_target_snapshot(&home.join("config.toml"), None)
            .unwrap()
            .target_provider;
        let start = std::time::Instant::now();
        let legacy = scan_bulk_session_rewrites_with_parser(
            &home,
            &target,
            &kinds.subagent_thread_ids,
            &kinds.explicit_user_thread_ids,
            &mut |_| {},
            |line| serde_json::from_str::<Value>(line).ok(),
            true,
            SyncScope::Full,
        )
        .unwrap();
        let legacy_ms = start.elapsed().as_millis();
        let start = std::time::Instant::now();
        let optimized = scan_bulk_session_rewrites(
            &home,
            &target,
            &kinds.subagent_thread_ids,
            &kinds.explicit_user_thread_ids,
            &mut |_| {},
            SyncScope::Full,
        )
        .unwrap();
        eprintln!(
            "READ_ONLY_SCAN legacy_ms={legacy_ms} optimized_ms={} legacy_files={} optimized_files={} legacy_plans={} optimized_plans={}",
            start.elapsed().as_millis(),
            legacy.total_rollout_files,
            optimized.total_rollout_files,
            legacy.rewrite_plans.len(),
            optimized.rewrite_plans.len(),
        );
        let start = std::time::Instant::now();
        scan_bulk_session_rewrites_with_parser(
            &home,
            &target,
            &kinds.subagent_thread_ids,
            &kinds.explicit_user_thread_ids,
            &mut |_| {},
            |_| None,
            false,
            SyncScope::Full,
        )
        .unwrap();
        eprintln!(
            "READ_ONLY_SCAN parse_free_read_and_flags_ms={}",
            start.elapsed().as_millis()
        );
    }
}

#[cfg(test)]
mod provider_target_snapshot_tests {
    use super::*;

    fn write_config(home: &Path, current: &str, providers: &[&str]) {
        let mut text = format!("model_provider = {current:?}\n");
        for provider in providers {
            text.push_str(&format!(
                "\n[model_providers.{provider:?}]\nname = {provider:?}\n"
            ));
        }
        fs::write(home.join("config.toml"), text).unwrap();
    }

    #[test]
    fn startup_defers_compressed_threads_but_explicit_repair_still_syncs_them() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        write_config(home, "relay-alpha", &["relay-alpha"]);
        fs::create_dir_all(home.join("sessions")).unwrap();
        let record = |id: &str| format!("{}\n", json!({
            "type": "session_meta", "payload": {"id": id, "model_provider": "openai"}
        }));
        let archive = home.join("sessions/rollout-archived.jsonl.zst");
        let packed = zstd::stream::encode_all(record("compressed").as_bytes(), 0).unwrap();
        fs::write(&archive, &packed).unwrap();
        let sibling = home.join("sessions/rollout-sibling.jsonl");
        fs::write(&sibling, record("compressed")).unwrap();
        let db_path = home.join("state_5.sqlite");
        Connection::open(&db_path).unwrap().execute_batch(
            "CREATE TABLE threads (id TEXT PRIMARY KEY, model_provider TEXT, archived INTEGER,
                has_user_event INTEGER, cwd TEXT, title TEXT, rollout_path TEXT, source TEXT,
                created_at_ms INTEGER, updated_at_ms INTEGER, git_branch TEXT, thread_source TEXT);
             INSERT INTO threads (id,model_provider) VALUES ('compressed','openai'),('current','openai');"
        ).unwrap();
        let indexed_provider = |id: &str| Connection::open(&db_path).unwrap()
            .query_row("SELECT model_provider FROM threads WHERE id = ?1", [id], |row| row.get::<_, String>(0))
            .unwrap();
        let plain = home.join("sessions/rollout-current.jsonl");
        fs::write(&plain, record("current")).unwrap();
        // 首行读不出会话身份的压缩文件只跳过自己，不能让整次启动同步失败。
        let headerless = home.join("sessions/rollout-headerless.jsonl.zst");
        fs::write(&headerless, zstd::stream::encode_all(&b"{\"type\":\"event_msg\",\"payload\":{}}\n"[..], 0).unwrap()).unwrap();
        let result = run_provider_sync_with_target_in_home(
            home.to_owned(), None, false, SyncScope::Startup, || {}, |_| {},
        );
        assert_eq!(result.status, ProviderSyncStatus::Synced, "{}", result.message);
        assert_eq!(fs::read(&archive).unwrap(), packed);
        assert_eq!(fs::read_to_string(&sibling).unwrap(), record("compressed"));
        assert_eq!(indexed_provider("compressed"), "openai");
        assert_eq!(indexed_provider("current"), "relay-alpha");
        assert!(result.skipped_locked_rollout_files.contains(&archive));
        assert!(result.skipped_locked_rollout_files.contains(&headerless));
        assert!(fs::read_to_string(&plain).unwrap().contains("relay-alpha"));
        let full = run_provider_sync(Some(home));
        assert_eq!(full.status, ProviderSyncStatus::Synced, "{}", full.message);
        assert_eq!(indexed_provider("compressed"), "relay-alpha");
        assert!(fs::read_to_string(&sibling).unwrap().contains("relay-alpha"));
        let decoded = zstd::stream::decode_all(File::open(&archive).unwrap()).unwrap();
        assert!(String::from_utf8(decoded).unwrap().contains("relay-alpha"));
    }

    #[test]
    fn current_provider_change_at_first_write_boundary_leaves_history_untouched() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join(".codex");
        let rollout = home.join("sessions/rollout-race.jsonl");
        fs::create_dir_all(rollout.parent().unwrap()).unwrap();
        write_config(&home, "relay-alpha", &["relay-alpha"]);
        let original_rollout = format!(
            "{}\n{}\n",
            json!({
                "type": "session_meta",
                "payload": {
                    "id": "thread-1",
                    "model_provider": "openai",
                    "cwd": "C:/workspace"
                }
            }),
            json!({"type": "event_msg", "payload": {"type": "user_message"}}),
        );
        fs::write(&rollout, &original_rollout).unwrap();
        let config_path = home.join("config.toml");

        let result = run_provider_sync_with_target_in_home(
            home.clone(),
            None,
            false,
            SyncScope::Full,
            || {
                write_config(&home, "relay-beta", &["relay-beta"]);
            },
            |_| {},
        );

        assert_eq!(result.status, ProviderSyncStatus::Skipped);
        assert!(result.message.contains("configuration changed"));
        assert!(result.backup_dir.is_none());
        assert_eq!(fs::read_to_string(rollout).unwrap(), original_rollout);
        assert!(!home.join("backups_state/provider-sync").exists());
        assert!(!home.join("tmp/provider-sync.lock").exists());
        assert!(config_path.exists());
    }

    #[test]
    fn adding_an_unrelated_provider_table_does_not_change_target_identity() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join(".codex");
        fs::create_dir(&home).unwrap();
        write_config(&home, "relay-alpha", &["relay-alpha"]);
        let config_path = home.join("config.toml");
        let snapshot = resolve_provider_sync_target_snapshot(&config_path, None).unwrap();

        write_config(&home, "relay-alpha", &["relay-alpha", "relay-beta"]);

        revalidate_provider_sync_target_snapshot(&config_path, None, &snapshot).unwrap();
    }
}

#[cfg(test)]
mod provider_sync_preview_tests {
    use super::*;

    fn write_config(home: &Path, current: &str) {
        fs::write(
            home.join("config.toml"),
            format!("model_provider = {current:?}\n\n[model_providers.{current:?}]\nname = {current:?}\n"),
        )
        .unwrap();
    }

    /// issue #240：预览必须只读——不建锁、不建备份、不改任何文件。
    #[test]
    fn preview_is_read_only_and_reports_backup_root() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join(".codex");
        fs::create_dir_all(&home).unwrap();
        write_config(&home, "relay-alpha");
        let config_before = fs::read(home.join("config.toml")).unwrap();

        let preview = preview_provider_sync(Some(&home)).unwrap();

        assert_eq!(preview.target_provider, "relay-alpha");
        assert_eq!(
            preview.backup_root,
            home.join("backups_state/provider-sync")
        );
        assert!(
            !home.join("tmp/provider-sync.lock").exists(),
            "预览不该建锁"
        );
        assert!(!preview.backup_root.exists(), "预览不该建备份目录");
        assert_eq!(fs::read(home.join("config.toml")).unwrap(), config_before);
    }

    /// home 不存在时预览也不该报错中断，只是审计为空。
    #[test]
    fn preview_survives_missing_home() {
        let temp = tempfile::tempdir().unwrap();
        let missing = temp.path().join(".codex");

        let preview = preview_provider_sync(Some(&missing)).unwrap();

        assert_eq!(preview.audit, ProviderSyncAudit::default());
        assert!(!missing.join("tmp/provider-sync.lock").exists());
    }

    /// 没有 catalog-only 记录时，审计字段全为 0，不该虚报。
    #[test]
    fn preview_audit_is_zero_without_catalog_only_sessions() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join(".codex");
        fs::create_dir_all(&home).unwrap();
        write_config(&home, "relay-alpha");

        let preview = preview_provider_sync(Some(&home)).unwrap();

        assert_eq!(preview.audit.catalog_only_sessions, 0);
        assert_eq!(preview.audit.catalog_only_without_recovery_source, 0);
    }
}

#[cfg(test)]
mod non_root_agent_tests {
    use super::*;

    fn marks_non_root(source: &str) -> bool {
        source_structured_marks_non_root_agent(source)
    }

    #[test]
    fn structured_subagent_markers_still_identify_child_threads() {
        assert!(marks_non_root(
            r#"{"subagent":{"thread_spawn":{"depth":1}}}"#
        ));
        assert!(marks_non_root(r#"{"sub_agent":{"other":"review"}}"#));
        assert!(marks_non_root(r#"{"internal":true}"#));
    }

    /// 这些取值明确表示「不是子代理」。判定的下游是 DELETE，
    /// 按 key 存在就算数会把真实会话删掉（issue #1948）。
    #[test]
    fn markers_that_explicitly_deny_being_a_subagent_do_not_count() {
        assert!(!marks_non_root(r#"{"internal":false}"#));
        assert!(!marks_non_root(r#"{"sub_agent":null}"#));
        assert!(!marks_non_root(r#"{"subagent":false}"#));
    }

    /// 占位字段（空对象/空串）同样不构成声明。
    #[test]
    fn empty_placeholder_markers_do_not_count() {
        assert!(!marks_non_root(r#"{"subagent":{}}"#));
        assert!(!marks_non_root(r#"{"sub_agent":[]}"#));
        assert!(!marks_non_root(r#"{"internal":"  "}"#));
    }

    #[test]
    fn unrelated_or_malformed_sources_are_left_alone() {
        assert!(!marks_non_root(r#"{"origin":"subagent"}"#));
        assert!(!marks_non_root(r#"{"sub_agent":"#));
        assert!(!marks_non_root("cli"));
    }
}

#[cfg(test)]
mod rollback_tests {
    use super::*;

    #[test]
    fn rollback_hash_mismatch_keeps_rewritten_rollout_intact() {
        let temp = tempfile::tempdir().unwrap();
        let rollout = temp.path().join("rollout.jsonl");
        let original_meta =
            r#"{"type":"session_meta","payload":{"id":"thread-1","model_provider":"openai"}}"#;
        let rewritten_meta =
            r#"{"type":"session_meta","payload":{"id":"thread-1","model_provider":"apigather"}}"#;
        let incorrect_meta =
            r#"{"type":"session_meta","payload":{"id":"thread-1","model_provider":"incorrect"}}"#;
        let event = r#"{"type":"event_msg","payload":{"type":"user_message"}}"#;
        let original = format!("{original_meta}\n{event}\n");
        let rewritten = format!("{rewritten_meta}\n{event}\n");
        fs::write(&rollout, original).unwrap();
        let original_sha256 = sha256_file(&rollout).unwrap();
        fs::write(&rollout, &rewritten).unwrap();
        let rewritten_sha256 = sha256_file(&rollout).unwrap();
        let change = JournalRollout {
            path: rollout.clone(),
            recovery_path: None,
            before_sha256: original_sha256,
            after_sha256: rewritten_sha256,
            before_bytes: None,
            after_bytes: None,
            original_mtime: None,
            original_meta_lines: vec![incorrect_meta.to_string()],
            history_offset: None,
            applied: Some(true),
            restored: false,
        };

        let error = restore_recovery_rollout(&change).unwrap_err();

        assert!(
            error
                .chain()
                .any(|cause| cause.to_string().contains("rollout rollback hash mismatch"))
        );
        assert_eq!(fs::read(&rollout).unwrap(), rewritten.into_bytes());
    }

    #[test]
    fn restore_recovery_rollout_refuses_overwrite_on_concurrent_write_for_plain_and_compressed() {
        let meta_before = r#"{"type":"session_meta","payload":{"id":"thread-1","model_provider":"openai","cwd":"/fixture"}}"#;
        let history_event = r#"{"type":"event_msg","payload":{"type":"user_message","text":"hi"}}"#;
        let p_text = format!("{meta_before}\n{history_event}\n");
        let q_text = p_text.replace(r#""model_provider":"openai""#, r#""model_provider":"custom""#);
        let appended_e = "{\"type\":\"thread_settings_applied\",\"payload\":{}}\n";
        let q_append = format!("{q_text}{appended_e}");
        let concurrent_text = format!("{q_append}{{\"type\":\"event_msg\",\"payload\":{{\"type\":\"concurrent\"}}}}\n");
        let p_sha = format!("{:x}", Sha256::digest(p_text.as_bytes()));
        let q_sha = format!("{:x}", Sha256::digest(q_text.as_bytes()));

        for compressed in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let plain_path = temp.path().join("rollout-thread-1.jsonl");
            let storage_path = if compressed {
                plain_path.with_extension("jsonl.zst")
            } else {
                plain_path.clone()
            };
            let initial_bytes = if compressed {
                zstd::stream::encode_all(q_append.as_bytes(), 1).unwrap()
            } else {
                q_append.as_bytes().to_vec()
            };
            let concurrent_bytes = if compressed {
                zstd::stream::encode_all(concurrent_text.as_bytes(), 1).unwrap()
            } else {
                concurrent_text.as_bytes().to_vec()
            };
            fs::write(&storage_path, &initial_bytes).unwrap();

            let rollout = crate::sync_journal::JournalRollout {
                path: plain_path,
                recovery_path: Some(storage_path.clone()),
                before_sha256: p_sha.clone(),
                after_sha256: q_sha.clone(),
                before_bytes: Some(p_text.len() as u64),
                after_bytes: Some(q_text.len() as u64),
                history_offset: None,
                original_meta_lines: vec![meta_before.to_string()],
                original_mtime: None,
                applied: None,
                restored: false,
            };

            let error = restore_recovery_rollout_with_hook(&rollout, || {
                fs::write(&storage_path, &concurrent_bytes)
            })
            .unwrap_err();
            assert!(
                error
                    .chain()
                    .any(|cause| cause.to_string().contains(BULK_SESSION_SOURCE_CHANGED_ERROR)),
                "compressed={compressed}: {error:#}"
            );
            assert_eq!(
                fs::read(&storage_path).unwrap(),
                concurrent_bytes,
                "concurrent write must be preserved untouched"
            );
        }
    }
}

#[cfg(test)]
mod global_state_tests {
    use super::*;

    #[test]
    fn provider_sync_global_state_update_preserves_thread_sidebar_entries() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join(".codex-global-state.json");
        let original = json!({
            "electron-saved-workspace-roots": ["\\\\?\\C:\\workspace"],
            "projectless-thread-ids": ["thread-1"],
            "thread-workspace-root-hints": {"thread-1": "C:/keep"},
            "electron-persisted-atom-state": {
                "thread-client-id-v1:thread-1": {"title": "keep"}
            }
        });
        fs::write(&path, serde_json::to_vec(&original).unwrap()).unwrap();

        let mut journal = SyncJournal::new(temp.path()).unwrap();
        assert_eq!(apply_global_state_update(&path, &mut journal).unwrap(), 1);

        let updated: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(
            updated["projectless-thread-ids"],
            original["projectless-thread-ids"]
        );
        assert_eq!(
            updated["thread-workspace-root-hints"],
            original["thread-workspace-root-hints"]
        );
        assert_eq!(
            updated["electron-persisted-atom-state"],
            original["electron-persisted-atom-state"]
        );
    }

    #[test]
    fn global_state_write_refuses_to_overwrite_newer_sidebar_entries() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join(".codex-global-state.json");
        fs::write(
            &path,
            serde_json::to_vec(&json!({
                "electron-saved-workspace-roots": ["C:/old"]
            }))
            .unwrap(),
        )
        .unwrap();
        let (original_bytes, mut state) = global_state_snapshot(&path).unwrap();
        state.insert(
            "electron-saved-workspace-roots".to_string(),
            json!(["C:/normalized"]),
        );
        let newer_sidebar_state = json!({
            "projectless-thread-ids": ["thread-1"],
            "thread-workspace-root-hints": {"thread-1": "C:/keep"}
        });
        let newer_sidebar_bytes = serde_json::to_vec(&newer_sidebar_state).unwrap();
        fs::write(&path, &newer_sidebar_bytes).unwrap();

        let error = write_global_state_if_unchanged(&path, &original_bytes, &state).unwrap_err();

        assert!(
            error
                .to_string()
                .contains(GLOBAL_STATE_SOURCE_CHANGED_ERROR)
        );
        assert_eq!(fs::read(&path).unwrap(), newer_sidebar_bytes);
    }
}

#[cfg(test)]
mod lock_state_tests {
    use super::*;
    use codex_plus_core::watcher::ProcessInstanceState;

    fn owner(pid: u32) -> ProviderSyncLockOwner {
        ProviderSyncLockOwner {
            pid,
            started_at: 1234,
            process_started_at: Some(1200),
            process_birth_id: Some("birth-1200".to_string()),
            lock_id: Some("lock-1".to_string()),
        }
    }

    fn running(started_at_secs: Option<u64>) -> ProcessInstanceState {
        ProcessInstanceState::Running {
            started_at_secs,
            birth_id: started_at_secs.map(|started_at| format!("birth-{started_at}")),
        }
    }

    #[test]
    fn live_owner_counts_as_held() {
        let state = classify_lock(Some(&owner(42)), Some(0), |_| running(Some(1200)));

        assert_eq!(
            state,
            ProviderSyncLockState::Held {
                pid: 42,
                started_at: 1234
            }
        );
    }

    #[test]
    fn dead_owner_counts_as_stale() {
        let state = classify_lock(Some(&owner(42)), Some(0), |_| {
            ProcessInstanceState::NotRunning
        });

        assert_eq!(state, ProviderSyncLockState::Stale { pid: Some(42) });
    }

    #[test]
    fn reused_pid_with_a_different_process_start_is_stale() {
        let state = classify_lock(Some(&owner(42)), Some(9_999), |_| running(Some(5000)));

        assert_eq!(state, ProviderSyncLockState::Stale { pid: Some(42) });
    }

    #[test]
    fn matching_birth_id_tolerates_approximate_unix_start_time_drift() {
        let state = classify_lock(Some(&owner(42)), Some(0), |_| {
            ProcessInstanceState::Running {
                started_at_secs: Some(1201),
                birth_id: Some("birth-1200".to_string()),
            }
        });

        assert_eq!(
            state,
            ProviderSyncLockState::Held {
                pid: 42,
                started_at: 1234
            }
        );
    }

    #[test]
    fn legacy_owner_with_a_much_newer_process_is_stale() {
        let legacy_owner = ProviderSyncLockOwner {
            process_started_at: None,
            process_birth_id: None,
            lock_id: None,
            ..owner(42)
        };
        let state = classify_lock(
            Some(&legacy_owner),
            Some(LEGACY_PID_REUSE_MIN_LOCK_AGE_SECS),
            |_| {
                running(Some(
                    legacy_owner.started_at + LEGACY_PID_REUSE_TOLERANCE_SECS + 1,
                ))
            },
        );

        assert_eq!(state, ProviderSyncLockState::Stale { pid: Some(42) });
    }

    #[test]
    fn legacy_owner_keeps_a_process_started_before_the_lock() {
        let legacy_owner = ProviderSyncLockOwner {
            process_started_at: None,
            process_birth_id: None,
            lock_id: None,
            ..owner(42)
        };
        let state = classify_lock(Some(&legacy_owner), Some(9_999), |_| {
            running(Some(legacy_owner.started_at - 1))
        });

        assert_eq!(
            state,
            ProviderSyncLockState::Held {
                pid: 42,
                started_at: 1234
            }
        );
    }

    #[test]
    fn recent_legacy_lock_remains_held_even_if_wall_clock_evidence_looks_newer() {
        let legacy_owner = ProviderSyncLockOwner {
            process_started_at: None,
            process_birth_id: None,
            lock_id: None,
            ..owner(42)
        };
        let state = classify_lock(
            Some(&legacy_owner),
            Some(LEGACY_PID_REUSE_MIN_LOCK_AGE_SECS - 1),
            |_| {
                running(Some(
                    legacy_owner.started_at + LEGACY_PID_REUSE_TOLERANCE_SECS + 1,
                ))
            },
        );

        assert_eq!(
            state,
            ProviderSyncLockState::Held {
                pid: 42,
                started_at: 1234
            }
        );
    }

    #[test]
    fn unknown_process_identity_is_treated_as_held_rather_than_stolen() {
        let state = classify_lock(Some(&owner(42)), Some(9_999), |_| {
            ProcessInstanceState::Unknown
        });

        assert_eq!(
            state,
            ProviderSyncLockState::Held {
                pid: 42,
                started_at: 1234
            }
        );
    }

    #[test]
    fn aged_lock_without_owner_is_recoverable_interrupted_leftover() {
        let state = classify_lock(None, Some(LOCK_INTERRUPTED_GRACE_SECS), |_| {
            running(Some(1200))
        });

        assert_eq!(state, ProviderSyncLockState::Stale { pid: None });
    }

    #[test]
    fn fresh_lock_without_owner_is_left_alone_for_the_process_still_creating_it() {
        let state = classify_lock(None, Some(LOCK_INTERRUPTED_GRACE_SECS - 1), |_| {
            running(Some(1200))
        });

        assert_eq!(state, ProviderSyncLockState::Indeterminate);
    }

    #[test]
    fn unreadable_lock_age_is_left_alone() {
        let state = classify_lock(None, None, |_| running(Some(1200)));

        assert_eq!(state, ProviderSyncLockState::Indeterminate);
    }

    #[test]
    fn legacy_owner_json_remains_compatible() {
        let owner: ProviderSyncLockOwner =
            serde_json::from_str(r#"{"pid":42,"startedAt":1234}"#).unwrap();

        assert_eq!(owner.pid, 42);
        assert_eq!(owner.started_at, 1234);
        assert_eq!(owner.process_started_at, None);
        assert_eq!(owner.process_birth_id, None);
        assert_eq!(owner.lock_id, None);
    }

    #[test]
    fn lifecycle_guard_serializes_and_releases_the_legacy_directory() {
        let temp = tempfile::tempdir().unwrap();
        let lock_dir = temp.path().join("tmp/provider-sync.lock");
        let first = acquire_lock_inner(&lock_dir, false).unwrap();

        assert!(lock_dir.join("owner.json").is_file());
        let error = acquire_lock_inner(&lock_dir, false).unwrap_err();
        assert!(
            matches!(
                error.kind(),
                std::io::ErrorKind::AlreadyExists | std::io::ErrorKind::WouldBlock
            ),
            "unexpected lock contention error: {error:?}; raw={:?}",
            error.raw_os_error()
        );

        drop(first);
        assert!(!lock_dir.exists());
        let second = acquire_lock_inner(&lock_dir, false).unwrap();
        drop(second);
        assert!(!lock_dir.exists());
    }

    #[test]
    fn a_guard_cannot_remove_a_directory_owned_by_another_lock_id() {
        let temp = tempfile::tempdir().unwrap();
        let lock_dir = temp.path().join("tmp/provider-sync.lock");
        let guard = acquire_lock_inner(&lock_dir, false).unwrap();

        assert!(!release_owned_lock(&lock_dir, "not-the-owner").unwrap());
        assert!(lock_dir.join("owner.json").is_file());

        drop(guard);
        assert!(!lock_dir.exists());
    }

    #[test]
    fn explicit_release_rejects_changed_directory_ownership() {
        let temp = tempfile::tempdir().unwrap();
        let lock_dir = temp.path().join("tmp/provider-sync.lock");
        let guard = acquire_lock_inner(&lock_dir, false).unwrap();
        fs::write(
            lock_dir.join("owner.json"),
            json!({
                "pid": std::process::id(),
                "startedAt": now_secs(),
                "lockId": "replacement-owner",
            })
            .to_string(),
        )
        .unwrap();

        let error = guard.release().unwrap_err();

        assert_eq!(error.kind(), std::io::ErrorKind::Other);
        assert!(lock_dir.exists());
    }

    #[test]
    fn os_lock_authoritatively_recovers_an_orphaned_new_protocol_directory() {
        let temp = tempfile::tempdir().unwrap();
        let lock_dir = temp.path().join("tmp/provider-sync.lock");
        let guard = acquire_lock_inner(&lock_dir, false).unwrap();
        fs::write(
            lock_dir.join("owner.json"),
            json!({
                "pid": std::process::id(),
                "startedAt": now_secs(),
                "lockId": "orphaned-owner",
            })
            .to_string(),
        )
        .unwrap();
        drop(guard);
        assert!(lock_dir.exists());

        let recovered = acquire_lock_inner(&lock_dir, false).unwrap();
        recovered.release().unwrap();

        assert!(!lock_dir.exists());
    }
}

#[cfg(test)]
mod rollout_path_view_tests {
    use super::*;

    /// issue #1424：rollout 路径要按「原样 → 另一种视角」给候选，两种都试。
    #[test]
    fn candidates_include_both_path_views() {
        let home = Path::new("/home/user/.codex");

        let windows = rollout_path_candidates(home, "C:/work/sessions/rollout-a.jsonl");
        assert_eq!(
            windows,
            vec![
                PathBuf::from("C:/work/sessions/rollout-a.jsonl"),
                PathBuf::from("/mnt/c/work/sessions/rollout-a.jsonl"),
            ],
            "Windows 视角应同时给出 WSL 互转视角"
        );

        let wsl = rollout_path_candidates(home, "/mnt/d/work/sessions/rollout-b.jsonl");
        assert_eq!(
            wsl,
            vec![
                PathBuf::from("/mnt/d/work/sessions/rollout-b.jsonl"),
                PathBuf::from("D:/work/sessions/rollout-b.jsonl"),
            ],
            "WSL 视角应同时给出 Windows 互转视角"
        );
    }

    /// 相对路径按 home 拼接，仍然给出两种视角。
    #[test]
    fn candidates_join_relative_paths_to_home() {
        let home = Path::new("/home/user/.codex");

        assert_eq!(
            rollout_path_candidates(home, "sessions/rollout-c.jsonl"),
            vec![PathBuf::from("/home/user/.codex/sessions/rollout-c.jsonl")],
            "普通相对路径只有一种视角"
        );
    }

    /// 不属于两种视角形式的路径不会凭空造出第二个候选。
    #[test]
    fn candidates_keep_single_view_for_plain_paths() {
        let home = Path::new("/home/user/.codex");

        assert_eq!(
            rollout_path_candidates(home, "/var/data/rollout-d.jsonl"),
            vec![PathBuf::from("/var/data/rollout-d.jsonl")]
        );
    }

    /// 空 rollout_path 视为「没有 rollout 信息」，按旧行为返回 true（不算缺失候选）。
    #[test]
    fn catalog_rollout_path_exists_treats_blank_as_present() {
        let home = Path::new("/home/user/.codex");

        assert!(catalog_rollout_path_exists(home, ""));
        assert!(catalog_rollout_path_exists(home, "   "));
    }

    /// 两侧视角都确实不存在时才返回 false。
    #[test]
    fn catalog_rollout_path_exists_is_false_when_both_views_missing() {
        let home = Path::new("/definitely/not/here");

        assert!(!catalog_rollout_path_exists(
            home,
            "/mnt/z/nonexistent/rollout-e.jsonl"
        ));
    }
}

#[cfg(test)]
mod canonical_thread_rebuild_tests {
    use super::*;

    fn write_config(home: &Path, provider: &str) {
        fs::write(
            home.join("config.toml"),
            format!("model_provider = {provider:?}\n\n[model_providers.{provider:?}]\nname = {provider:?}\n"),
        )
        .unwrap();
    }

    fn write_rollout(home: &Path, thread_id: &str, provider: &str) {
        let path = home
            .join("sessions/2026/10/03")
            .join(format!("rollout-2026-10-03T10-00-00-{thread_id}.jsonl"));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            format!(
                "{}\n{}\n",
                json!({
                    "type": "session_meta",
                    "payload": {
                        "id": thread_id,
                        "model_provider": provider,
                        "cwd": "C:/workspace"
                    }
                }),
                json!({"type": "event_msg", "payload": {"type": "user_message"}}),
            ),
        )
        .unwrap();
    }

    fn create_catalog_db(path: &Path, rows: &[(&str, &str)]) {
        let db = Connection::open(path).unwrap();
        db.execute(
            "CREATE TABLE local_thread_catalog (
                host_id TEXT NOT NULL, thread_id TEXT NOT NULL, display_title TEXT NOT NULL,
                source_created_at REAL NOT NULL, source_updated_at REAL NOT NULL,
                cwd TEXT NOT NULL, source_kind TEXT NOT NULL, source_detail TEXT,
                model_provider TEXT NOT NULL, git_branch TEXT,
                observation_sequence INTEGER NOT NULL,
                missing_candidate INTEGER NOT NULL DEFAULT 0, thread_source TEXT,
                PRIMARY KEY (host_id, thread_id))",
            [],
        )
        .unwrap();
        db.execute(
            "CREATE TABLE local_thread_catalog_hosts (host_id TEXT PRIMARY KEY, host_kind TEXT NOT NULL)",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO local_thread_catalog_hosts VALUES ('local', 'local')",
            [],
        )
        .unwrap();
        db.execute(
            "CREATE TABLE local_thread_catalog_metadata (id INTEGER PRIMARY KEY, catalog_revision INTEGER NOT NULL DEFAULT 0)",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO local_thread_catalog_metadata VALUES (1, 0)",
            [],
        )
        .unwrap();
        for (index, (thread_id, provider)) in rows.iter().enumerate() {
            db.execute(
                "INSERT INTO local_thread_catalog
                 (host_id, thread_id, display_title, source_created_at, source_updated_at,
                  cwd, source_kind, source_detail, model_provider, git_branch,
                  observation_sequence, missing_candidate, thread_source)
                 VALUES ('local', ?1, ?1, 100.0, 200.0, 'C:/workspace', 'vscode', ?2,
                         ?3, 'main', ?4, 0, 'user')",
                rusqlite::params![thread_id, "", provider, index as i64 + 1],
            )
            .unwrap();
        }
    }

    fn create_threads_db(path: &Path, ids: &[&str]) {
        let db = Connection::open(path).unwrap();
        db.execute(
            "CREATE TABLE threads (
                id TEXT PRIMARY KEY, model_provider TEXT, archived INTEGER,
                has_user_event INTEGER, cwd TEXT, title TEXT, rollout_path TEXT,
                source TEXT, created_at_ms INTEGER, updated_at_ms INTEGER,
                git_branch TEXT, thread_source TEXT)",
            [],
        )
        .unwrap();
        for id in ids {
            db.execute(
                "INSERT INTO threads VALUES (?1, 'custom', 0, 1, 'C:/workspace', ?1, '', 'vscode', 100, 200, 'main', 'user')",
                [id],
            )
            .unwrap();
        }
    }

    fn thread_ids(path: &Path) -> Vec<String> {
        let db = Connection::open(path).unwrap();
        let mut ids = db
            .prepare("SELECT id FROM threads ORDER BY id")
            .unwrap()
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        ids.sort();
        ids
    }

    /// rollout 还在、canonical 行缺失时补建，只增不删。
    #[test]
    fn rebuilds_canonical_row_when_rollout_still_exists() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join(".codex");
        let sqlite_dir = home.join("sqlite");
        fs::create_dir_all(&sqlite_dir).unwrap();
        write_config(&home, "custom");

        let thread_id = "01a01579-4a5d-77e3-89c0-751d38ad21f8";
        write_rollout(&home, thread_id, "custom");
        create_threads_db(&home.join("state_5.sqlite"), &["already-there"]);
        create_catalog_db(&sqlite_dir.join("codex-dev.db"), &[(thread_id, "custom")]);

        let state_db = home.join("state_5.sqlite");
        let before = thread_ids(&state_db);

        let result = run_provider_sync(Some(&home));

        assert_eq!(
            result.status,
            ProviderSyncStatus::Synced,
            "{}",
            result.message
        );
        let after = thread_ids(&state_db);
        assert!(
            after.contains(&thread_id.to_string()),
            "缺失的 canonical 行应被补建：{after:?}"
        );
        for id in before {
            assert!(after.contains(&id), "原有行不允许丢失：{id}");
        }
    }

    /// rollout 文件已不在时**不**补建——否则会造出点开就报错的假条目。
    #[test]
    fn does_not_rebuild_without_a_rollout_file() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join(".codex");
        let sqlite_dir = home.join("sqlite");
        fs::create_dir_all(&sqlite_dir).unwrap();
        write_config(&home, "custom");

        let thread_id = "01a01579-4a5d-77e3-89c0-751d38ad21f9";
        create_threads_db(&home.join("state_5.sqlite"), &[]);
        create_catalog_db(&sqlite_dir.join("codex-dev.db"), &[(thread_id, "custom")]);

        let state_db = home.join("state_5.sqlite");
        let _ = run_provider_sync(Some(&home));

        assert!(
            !thread_ids(&state_db).contains(&thread_id.to_string()),
            "没有 rollout 的会话不该被补成 canonical 行"
        );
    }

    /// issue #240 关键回归：别的计数器都为 0、只有「缺 canonical 行」这一件事可做时，
    /// 不能被「already up to date」提前 return 掉。
    #[test]
    fn rebuilds_even_when_nothing_else_needs_work() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join(".codex");
        let sqlite_dir = home.join("sqlite");
        fs::create_dir_all(&sqlite_dir).unwrap();
        write_config(&home, "custom");

        let thread_id = "01a01579-4a5d-77e3-89c0-751d38ad21fb";
        write_rollout(&home, thread_id, "custom");
        // threads 表存在但一行都没有：没有 provider/cwd 可改，也没有可删的 catalog 行。
        create_threads_db(&home.join("state_5.sqlite"), &[]);
        create_catalog_db(&sqlite_dir.join("codex-dev.db"), &[(thread_id, "custom")]);

        let state_db = home.join("state_5.sqlite");
        let result = run_provider_sync(Some(&home));

        assert!(
            thread_ids(&state_db).contains(&thread_id.to_string()),
            "只有补建这一件事可做时也必须执行（消息：{}）",
            result.message
        );
    }

    /// 已有 canonical 行的会话不会被补建成第二行（INSERT OR IGNORE + 只补缺失 id）。
    #[test]
    fn does_not_duplicate_existing_canonical_row() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join(".codex");
        let sqlite_dir = home.join("sqlite");
        fs::create_dir_all(&sqlite_dir).unwrap();
        write_config(&home, "custom");

        let thread_id = "01a01579-4a5d-77e3-89c0-751d38ad21fa";
        write_rollout(&home, thread_id, "custom");
        let state_db = home.join("state_5.sqlite");
        create_threads_db(&state_db, &[thread_id]);
        // 该会话同时出现在 catalog 里，但它已有 canonical 行，不该被补。
        create_catalog_db(&sqlite_dir.join("codex-dev.db"), &[(thread_id, "custom")]);

        let _ = run_provider_sync(Some(&home));

        let count: i64 = Connection::open(&state_db)
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM threads WHERE id = ?1",
                [thread_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 1, "已存在的 canonical 行不能被补成两行");
    }
}

#[cfg(test)]
mod sync_diagnostics_tests {
    use super::*;

    fn write_config(home: &Path, provider: &str) {
        fs::write(
            home.join("config.toml"),
            format!(
                "model_provider = {provider:?}\n\n[model_providers.{provider:?}]\nname = {provider:?}\n"
            ),
        )
        .unwrap();
    }

    fn write_rollout(home: &Path, dirname: &str, thread_id: &str, provider: &str) {
        let path = home
            .join(dirname)
            .join("2026/10/03")
            .join(format!("rollout-2026-10-03T10-00-00-{thread_id}.jsonl"));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            format!(
                "{}\n{}\n",
                json!({
                    "type": "session_meta",
                    "payload": {
                        "id": thread_id,
                        "model_provider": provider,
                        "cwd": "C:/workspace"
                    }
                }),
                json!({"type": "event_msg", "payload": {"type": "user_message"}}),
            ),
        )
        .unwrap();
    }

    /// issue #982：没有任何会话文件时，结果必须说明「扫了哪些目录、扫到 0 个文件」，
    /// 而不是只留一句无从下手的「0 个会话文件，0 行索引」。
    #[test]
    fn audit_reports_scanned_scope_without_rollout_files() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join(".codex");
        fs::create_dir_all(&home).unwrap();
        write_config(&home, "relay-alpha");

        let result = run_provider_sync(Some(&home));

        assert_eq!(result.repair_audit.scanned_rollout_files, 0);
        assert!(result.repair_audit.scanned_session_dirs.is_empty());
        assert!(result.message.contains("均不存在"), "{}", result.message);
        assert!(
            result.message.contains("rollout 文件 0 个"),
            "{}",
            result.message
        );
    }

    /// issue #982：会话文件已全部指向目标供应商时，诊断要能区分出
    /// 「有文件、但都已就绪」，不能和「一个文件都没有」显示成同一个样子。
    #[test]
    fn audit_distinguishes_already_on_target_from_no_files() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join(".codex");
        fs::create_dir_all(&home).unwrap();
        write_config(&home, "relay-alpha");
        // 两个文件都已指向 relay-alpha，同步后无任何改写计划。
        write_rollout(
            &home,
            "sessions",
            "01a01579-4a5d-77e3-89c0-751d38ad21fa",
            "relay-alpha",
        );
        write_rollout(
            &home,
            "archived_sessions",
            "01a01579-4a5d-77e3-89c0-751d38ad21fb",
            "relay-alpha",
        );

        let result = run_provider_sync(Some(&home));

        assert_eq!(result.repair_audit.scanned_rollout_files, 2);
        assert_eq!(result.repair_audit.rollout_files_already_on_target, 2);
        assert_eq!(result.changed_session_files, 0);
        assert_eq!(
            result.repair_audit.scanned_session_dirs,
            vec!["sessions".to_string(), "archived_sessions".to_string()]
        );
        assert!(
            result.message.contains("其中 2 个已指向目标供应商无需改写"),
            "{}",
            result.message
        );
    }

    /// 诊断字段只统计「已就绪」的文件，真正需要改写的不该被算进去。
    #[test]
    fn already_on_target_count_excludes_files_needing_rewrite() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join(".codex");
        fs::create_dir_all(&home).unwrap();
        write_config(&home, "relay-alpha");
        write_rollout(
            &home,
            "sessions",
            "01a01579-4a5d-77e3-89c0-751d38ad21fa",
            "relay-alpha",
        );
        write_rollout(
            &home,
            "sessions",
            "01a01579-4a5d-77e3-89c0-751d38ad21fb",
            "openai",
        );

        let result = run_provider_sync(Some(&home));

        assert_eq!(result.repair_audit.scanned_rollout_files, 2);
        assert_eq!(
            result.repair_audit.rollout_files_already_on_target, 1,
            "只有已是 relay-alpha 的那个文件算已就绪"
        );
        assert_eq!(result.changed_session_files, 1);
    }

    /// 全局状态解析失败时，给用户的必须是「哪个文件 + 怎么修」，
    /// 不能只说一句 serde_json 的 `expected value at line 1 column 1`（issue #2160）。
    #[test]
    fn global_state_parse_failure_names_the_file_and_the_fix() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join(".codex");
        fs::create_dir_all(&home).unwrap();
        write_config(&home, "relay-alpha");
        let global_state = home.join(".codex-global-state.json");
        assert_eq!(
            global_state.file_name().unwrap(),
            ".codex-global-state.json"
        );
        // 空文件 / 被截断的文件：解析报 `expected value at line 1 column 1`。
        fs::write(&global_state, "{\"projectless-thread-ids\": [").unwrap();

        let result = run_provider_sync(Some(&home));

        assert_eq!(result.status, ProviderSyncStatus::Skipped);
        assert!(
            result.message.contains(".codex-global-state.json"),
            "报错要带上文件路径：{}",
            result.message
        );
        assert!(
            result.message.contains("合法 JSON"),
            "报错要给出可操作建议：{}",
            result.message
        );
        assert!(
            result.message.contains(GLOBAL_STATE_BACKUP_FILE_NAME),
            "报错要指出恢复来源：{}",
            result.message
        );
    }

    /// 预览同样要带上诊断字段，且依旧只读。
    #[test]
    fn preview_reports_scanned_scope_and_stays_read_only() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join(".codex");
        fs::create_dir_all(&home).unwrap();
        write_config(&home, "relay-alpha");
        write_rollout(
            &home,
            "sessions",
            "01a01579-4a5d-77e3-89c0-751d38ad21fa",
            "openai",
        );

        let preview = preview_provider_sync(Some(&home)).unwrap();

        assert_eq!(preview.audit.scanned_rollout_files, 1);
        assert_eq!(
            preview.audit.scanned_session_dirs,
            vec!["sessions".to_string()]
        );
        assert!(!home.join("tmp/provider-sync.lock").exists());
        assert!(!preview.backup_root.exists());
    }

    /// 可诊断字段不改变既有审计语义：没有 catalog-only 记录时仍然全为 0。
    #[test]
    fn diagnostics_do_not_change_catalog_only_semantics() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join(".codex");
        fs::create_dir_all(&home).unwrap();
        write_config(&home, "relay-alpha");

        let result = run_provider_sync(Some(&home));

        assert_eq!(result.repair_audit.catalog_only_sessions, 0);
        assert_eq!(result.repair_audit.catalog_only_without_recovery_source, 0);
    }
}

#[cfg(test)]
mod deleted_thread_tombstone_tests {
    use super::*;

    fn write_config(home: &Path, provider: &str) {
        fs::write(
            home.join("config.toml"),
            format!(
                "model_provider = {provider:?}\n\n[model_providers.{provider:?}]\nname = {provider:?}\n"
            ),
        )
        .unwrap();
    }

    fn write_rollout(home: &Path, thread_id: &str, provider: &str) {
        let path = home
            .join("sessions/2026/10/03")
            .join(format!("rollout-2026-10-03T10-00-00-{thread_id}.jsonl"));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            format!(
                "{}\n{}\n",
                json!({
                    "type": "session_meta",
                    "payload": {
                        "id": thread_id,
                        "model_provider": provider,
                        "cwd": "C:/workspace"
                    }
                }),
                json!({"type": "event_msg", "payload": {"type": "user_message"}}),
            ),
        )
        .unwrap();
    }

    fn create_catalog_db(path: &Path, thread_id: &str, provider: &str) {
        let db = Connection::open(path).unwrap();
        db.execute(
            "CREATE TABLE IF NOT EXISTS local_thread_catalog (
                host_id TEXT NOT NULL, thread_id TEXT NOT NULL, display_title TEXT NOT NULL,
                source_created_at REAL NOT NULL, source_updated_at REAL NOT NULL,
                cwd TEXT NOT NULL, source_kind TEXT NOT NULL, source_detail TEXT,
                model_provider TEXT NOT NULL, git_branch TEXT,
                observation_sequence INTEGER NOT NULL,
                missing_candidate INTEGER NOT NULL DEFAULT 0, thread_source TEXT,
                PRIMARY KEY (host_id, thread_id))",
            [],
        )
        .unwrap();
        db.execute(
            "CREATE TABLE IF NOT EXISTS local_thread_catalog_hosts (host_id TEXT PRIMARY KEY, host_kind TEXT NOT NULL)",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT OR IGNORE INTO local_thread_catalog_hosts VALUES ('local', 'local')",
            [],
        )
        .unwrap();
        db.execute(
            "CREATE TABLE IF NOT EXISTS local_thread_catalog_metadata (id INTEGER PRIMARY KEY, catalog_revision INTEGER NOT NULL DEFAULT 0)",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT OR IGNORE INTO local_thread_catalog_metadata VALUES (1, 0)",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO local_thread_catalog
             (host_id, thread_id, display_title, source_created_at, source_updated_at,
              cwd, source_kind, source_detail, model_provider, git_branch,
              observation_sequence, missing_candidate, thread_source)
             VALUES ('local', ?1, ?1, 100.0, 200.0, 'C:/workspace', 'vscode', ?2,
                     ?3, 'main', 1, 0, 'user')",
            rusqlite::params![thread_id, "", provider],
        )
        .unwrap();
    }

    fn create_threads_db(path: &Path) {
        let db = Connection::open(path).unwrap();
        db.execute(
            "CREATE TABLE threads (
                id TEXT PRIMARY KEY, model_provider TEXT, archived INTEGER,
                has_user_event INTEGER, cwd TEXT, title TEXT, rollout_path TEXT,
                source TEXT, created_at_ms INTEGER, updated_at_ms INTEGER,
                git_branch TEXT, thread_source TEXT)",
            [],
        )
        .unwrap();
    }

    fn canonical_ids(path: &Path) -> Vec<String> {
        let db = Connection::open(path).unwrap();
        let mut ids = db
            .prepare("SELECT id FROM threads ORDER BY id")
            .unwrap()
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        ids.sort();
        ids
    }

    fn catalog_ids(path: &Path) -> Vec<String> {
        let db = Connection::open(path).unwrap();
        let mut ids = db
            .prepare("SELECT thread_id FROM local_thread_catalog ORDER BY thread_id")
            .unwrap()
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        ids.sort();
        ids
    }

    /// issue #2199 回归：删掉的会话不会在下一次索引重建里复活。
    ///
    /// 复现的是真实场景：删除只清掉了 catalog 行，canonical `threads` 行（或 rollout
    /// 文件）因为删除失败/被占用留了下来。旧实现的重建只看资格判定（rollout 还在
    /// 就算数），于是重建把行写回去，用户切页面回来会话又出现了。
    #[test]
    fn deleted_thread_stays_deleted_after_a_rebuild() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join(".codex");
        let sqlite_dir = home.join("sqlite");
        fs::create_dir_all(&sqlite_dir).unwrap();
        write_config(&home, "custom");

        let thread_id = "01a01579-4a5d-77e3-89c0-751d38ad21f8";
        write_rollout(&home, thread_id, "custom");
        let state_db = home.join("state_5.sqlite");
        let catalog_db = sqlite_dir.join("codex-dev.db");
        create_threads_db(&state_db);
        create_catalog_db(&catalog_db, thread_id, "custom");

        // 第一次同步把 canonical 行补齐（既有行为，不该被墓碑影响）。
        let first = run_provider_sync(Some(&home));
        assert_eq!(
            first.status,
            ProviderSyncStatus::Synced,
            "{}",
            first.message
        );
        assert!(
            canonical_ids(&state_db).contains(&thread_id.to_string()),
            "同步正常补建 canonical 行"
        );

        // 用户删除：清侧边栏引用（catalog 行），并记下墓碑。
        remove_thread_sidebar_references(&home, thread_id).unwrap();
        assert!(
            !catalog_ids(&catalog_db).contains(&thread_id.to_string()),
            "删除应清掉 catalog 行"
        );

        // 重建：rollout 文件仍在，canonical 行仍在，旧实现会把它写回列表。
        let second = run_provider_sync(Some(&home));
        assert_eq!(
            second.status,
            ProviderSyncStatus::Synced,
            "{}",
            second.message
        );

        // catalog 行不能回来（这是列表的数据源），canonical 行也不该被当成待补建项。
        assert!(
            !catalog_ids(&catalog_db).contains(&thread_id.to_string()),
            "被删的会话不得被重建回 catalog：{:?}",
            second.message
        );
        assert!(
            collect_rebuildable_canonical_threads(&home, &[state_db.clone()], "custom")
                .unwrap()
                .iter()
                .all(|thread| thread.id != thread_id),
            "被删的会话不得进入 canonical 补建候选"
        );

        // 再同步一次，反复重建也不会复活。
        let third = run_provider_sync(Some(&home));
        assert_eq!(
            third.status,
            ProviderSyncStatus::Synced,
            "{}",
            third.message
        );
        assert!(
            !catalog_ids(&catalog_db).contains(&thread_id.to_string()),
            "反复重建依然不得复活被删的会话"
        );
    }

    /// 墓碑只挡「被删的那条」：同一批同步里的其他会话照常补建。
    #[test]
    fn tombstone_only_suppresses_the_deleted_thread() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join(".codex");
        let sqlite_dir = home.join("sqlite");
        fs::create_dir_all(&sqlite_dir).unwrap();
        write_config(&home, "custom");

        let deleted = "01a01579-4a5d-77e3-89c0-751d38ad21f8";
        let kept = "01a01579-4a5d-77e3-89c0-751d38ad21f9";
        write_rollout(&home, deleted, "custom");
        write_rollout(&home, kept, "custom");
        let state_db = home.join("state_5.sqlite");
        let catalog_db = sqlite_dir.join("codex-dev.db");
        create_threads_db(&state_db);
        create_catalog_db(&catalog_db, deleted, "custom");
        create_catalog_db(&catalog_db, kept, "custom");

        remove_thread_sidebar_references(&home, deleted).unwrap();

        let result = run_provider_sync(Some(&home));
        assert_eq!(
            result.status,
            ProviderSyncStatus::Synced,
            "{}",
            result.message
        );
        let ids = catalog_ids(&catalog_db);
        assert!(!ids.contains(&deleted.to_string()), "被删的不复活：{ids:?}");
        assert!(ids.contains(&kept.to_string()), "未删的照常补建：{ids:?}");
    }

    /// 撤销删除（undo）必须清掉墓碑，否则恢复出来的会话会被一直挡在列表外。
    #[test]
    fn undo_clears_the_tombstone() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join(".codex");
        let sqlite_dir = home.join("sqlite");
        fs::create_dir_all(&sqlite_dir).unwrap();
        fs::write(home.join("session_index.jsonl"), "").unwrap();
        write_config(&home, "custom");

        let thread_id = "01a01579-4a5d-77e3-89c0-751d38ad21f8";
        write_rollout(&home, thread_id, "custom");
        let state_db = home.join("state_5.sqlite");
        let catalog_db = sqlite_dir.join("codex-dev.db");
        create_threads_db(&state_db);
        create_catalog_db(&catalog_db, thread_id, "custom");
        // 先做一次同步，让会话的 canonical 行就位（这是「已经在列表里」的状态）。
        let _ = run_provider_sync(Some(&home));
        assert!(canonical_ids(&state_db).contains(&thread_id.to_string()));

        remove_thread_sidebar_references(&home, thread_id).unwrap();
        assert!(
            load_thread_tombstones(&home).contains(thread_id),
            "删除应写下墓碑"
        );

        // undo 走的是恢复 session_index 这一条（storage 的恢复流程）。
        let line = json!({
            "id": thread_id,
            "thread_name": thread_id,
            "updated_at": "2026-10-03T10:00:00Z"
        })
        .to_string();
        assert_eq!(restore_session_index_entries(&home, &[line]).unwrap(), 1);

        assert!(
            !load_thread_tombstones(&home).contains(thread_id),
            "撤销删除后墓碑必须清掉"
        );

        // 撤销之后重建能把会话写回列表——墓碑不残留，撤销看起来才是生效的。
        // （canonical 行本来就没被删除流程碰过，这里验证的是它不再被墓碑压制。）
        let result = run_provider_sync(Some(&home));
        assert_eq!(
            result.status,
            ProviderSyncStatus::Synced,
            "{}",
            result.message
        );
        assert!(
            canonical_ids(&state_db).contains(&thread_id.to_string()),
            "撤销后会话应回到列表"
        );
    }

    /// 墓碑文件损坏 / 不存在都不能让同步失败——最坏只是退回「可能复活」。
    #[test]
    fn damaged_tombstone_file_is_ignored() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join(".codex");
        let sqlite_dir = home.join("sqlite");
        fs::create_dir_all(&sqlite_dir).unwrap();
        write_config(&home, "custom");

        let thread_id = "01a01579-4a5d-77e3-89c0-751d38ad21f8";
        write_rollout(&home, thread_id, "custom");
        create_threads_db(&home.join("state_5.sqlite"));
        create_catalog_db(&sqlite_dir.join("codex-dev.db"), thread_id, "custom");

        // 写一半的墓碑文件。
        fs::create_dir_all(home.join("tmp")).unwrap();
        fs::write(home.join(THREAD_TOMBSTONE_RELATIVE_PATH), "[{\"thr").unwrap();

        assert!(load_thread_tombstones(&home).is_empty());
        let result = run_provider_sync(Some(&home));
        assert_eq!(
            result.status,
            ProviderSyncStatus::Synced,
            "{}",
            result.message
        );
    }

    /// 墓碑按上限裁剪，只丢最旧的；裁剪不会删除任何会话数据。
    #[test]
    fn tombstones_are_capped_by_dropping_the_oldest() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join(".codex");
        // 直接准备差一条满额的真实文件。只在达到上限和连续溢出时做原子写，
        // 不为构造夹具反复读写并刷盘 4095 次。
        let path = thread_tombstone_path(&home);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let ids: Vec<_> = (0..MAX_THREAD_TOMBSTONES + 3)
            .map(|index| format!("thread-{index:05}"))
            .collect();
        let seed = MAX_THREAD_TOMBSTONES - 1;
        fs::write(&path, serde_json::to_vec(&ids[..seed]).unwrap()).unwrap();
        for (dropped, id) in ids[seed..].iter().enumerate() {
            record_thread_tombstone(&home, id).unwrap();
            let saved: Vec<String> = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            assert_eq!(saved, ids[dropped..dropped + MAX_THREAD_TOMBSTONES]);
        }
        assert_eq!(load_thread_tombstones(&home), ids[3..].iter().cloned().collect());
    }

    /// 同一条会话重复删除只留一条墓碑。
    #[test]
    fn repeated_deletion_records_a_single_tombstone() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join(".codex");
        fs::create_dir_all(&home).unwrap();

        record_thread_tombstone(&home, "thread-1").unwrap();
        record_thread_tombstone(&home, "thread-1").unwrap();

        let ids: Vec<String> =
            serde_json::from_slice(&fs::read(thread_tombstone_path(&home)).unwrap()).unwrap();
        assert_eq!(ids, vec!["thread-1".to_string()]);
    }
}
