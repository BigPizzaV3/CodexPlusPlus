pub mod backup;
pub mod markdown;
pub mod provider_sync;
pub mod retention_state;
mod rollout;
mod rollout_rewrite;
pub mod session_index_repair;
mod session_index_scan;
pub mod session_relocate;
pub mod storage;
mod sync_journal;
pub mod usage_archive;
pub mod usage_history;
pub mod whale_history;
pub mod whale_usage;
pub use session_index_repair::{
    SessionIndexRepairReport, load_session_index_repair_report, repair_session_index,
};

pub use backup::{BackupFileSource, BackupStore, BackupTokenInspection, preflight_retention_disk_space};
pub use retention_state::{
    MAX_RETENTION_RECORDS, RETENTION_STATE_VERSION, RetentionRecord, RetentionRecordStatus,
    RetentionState, RetentionStateStore, SweepStatus, SweepSummary, UndoInspection,
    UndoPartInspection, UndoStatus,
};
pub use codex_plus_core::session_sources::SessionSourceGroupSummary;
pub use markdown::{MarkdownExportService, export_markdown_from_paths};
pub use provider_sync::{
    ProviderSyncAudit, ProviderSyncDatabaseOutcome, ProviderSyncLifecycleGuard,
    ProviderSyncLockState, ProviderSyncProgress, ProviderSyncProgressPhase,
    ProviderSyncRecoveryReport, ProviderSyncResult, ProviderSyncStatus, ProviderSyncTargetList,
    ProviderSyncTargetOption, ProviderSyncTargetSource, SessionIndexCleanupApplyError,
    SessionIndexCleanupCandidate, SessionIndexCleanupPreview, SessionIndexCleanupResult,
    ThreadSidebarCleanupResult, apply_session_index_cleanup, inspect_provider_sync_lock,
    is_provider_sync_internal_alias, load_provider_sync_targets, pending_recovery_journal,
    prepare_thread_provider, preview_session_index_cleanup, recover_provider_sync_from_backup,
    remote_control_session_recovery_candidate_exists, remove_thread_sidebar_references,
    run_provider_sync, run_provider_sync_with_target, run_provider_sync_with_target_and_progress,
    run_remote_control_session_catalog_recovery_for_thread_with_target,
    run_remote_control_session_finalization_for_thread_with_target,
    try_acquire_provider_sync_lifecycle_guard, validate_provider_sync_target,
};
pub use session_relocate::{
    SessionRelocationItem, SessionRelocationPlan, SessionRelocationReport, SessionRelocationRequest,
    SessionRelocationRoot, apply_session_relocation, plan_session_relocation,
};
pub use storage::{
    LocalSession, LocalSessionFilter, LocalSessionPage, LocalSessionPager, SQLiteStorageAdapter,
    delete_local_from_paths, normalized_project_path,
    local_session_titles,
};
pub use storage::session_retention::{
    RetentionSweepLimits, inspect_retention_undo, reconcile_pending_retention_records,
    run_retention_sweep, undo_retention_record,
};

/// 测试不许碰用户的真实目录：main 之前进家目录沙箱（见 `codex_plus_core::test_sandbox`）。
#[cfg(test)]
#[ctor::ctor]
fn enter_test_sandbox() {
    codex_plus_core::test_sandbox::enter();
}
