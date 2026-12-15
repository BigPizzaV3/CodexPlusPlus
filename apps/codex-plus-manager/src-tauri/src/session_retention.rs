use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, Once, TryLockError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, ensure};
use codex_plus_core::agent_collaboration::{self, Store};
use codex_plus_core::codex_sqlite::default_codex_home_dir;
use codex_plus_core::settings::SettingsStore;
use codex_plus_data::{
    RetentionRecord, RetentionState, RetentionStateStore, RetentionSweepLimits, SweepStatus,
    SweepSummary, reconcile_pending_retention_records, run_retention_sweep,
};
use serde::Serialize;
use tokio::sync::Notify;

const INITIAL_DELAY: Duration = Duration::from_secs(120);
const SWEEP_INTERVAL: Duration = Duration::from_secs(60 * 60);
const SHUTTING_DOWN: &str = "shutdown";

static RUNTIME: RetentionRuntime = RetentionRuntime::new();

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionRetentionStatusPayload {
    pub running: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_sweep: Option<SweepSummary>,
    pub records: Vec<RetentionRecord>,
    pub protected_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deferred_reason: Option<String>,
}

#[derive(Default)]
struct Observation {
    startup_error: Option<String>,
    last_sweep: Option<SweepSummary>,
    deferred_reason: Option<String>,
}

struct RetentionRuntime {
    shutdown: AtomicBool,
    running: AtomicBool,
    wake: Notify,
    mutation: Mutex<()>,
    observation: Mutex<Observation>,
}

impl RetentionRuntime {
    const fn new() -> Self {
        Self {
            shutdown: AtomicBool::new(false),
            running: AtomicBool::new(false),
            wake: Notify::const_new(),
            mutation: Mutex::new(()),
            observation: Mutex::new(Observation {
                startup_error: None,
                last_sweep: None,
                deferred_reason: None,
            }),
        }
    }

    fn observation(&self) -> MutexGuard<'_, Observation> {
        self.observation
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    fn is_shutting_down(&self) -> bool {
        self.shutdown.load(Ordering::SeqCst)
    }

    fn lock_mutation(&self) -> Result<MutexGuard<'_, ()>, &'static str> {
        if self.is_shutting_down() {
            return Err("应用正在退出，未开始会话操作。");
        }
        let guard = self.mutation.lock().map_err(|_| "会话操作锁不可用。")?;
        if self.is_shutting_down() {
            return Err("应用正在退出，未开始会话操作。");
        }
        Ok(guard)
    }

    fn begin_shutdown(&self) {
        self.shutdown.store(true, Ordering::SeqCst);
        self.wake.notify_one();
    }

    fn wait_for_mutations(&self) {
        drop(self.mutation.lock());
    }

    async fn sleep_until_next(&self, delay: Duration) -> bool {
        if !self.is_shutting_down() {
            // notify_one 保留唤醒许可，覆盖退出发生在检查与开始等待之间的窗口。
            let _ = tokio::time::timeout(delay, self.wake.notified()).await;
        }
        !self.is_shutting_down()
    }

    fn reconcile(&self, home: &Path, store: &RetentionStateStore) -> anyhow::Result<()> {
        let _mutation = self.lock_mutation().map_err(anyhow::Error::msg)?;
        reconcile_pending_retention_records(home, store)?;
        Ok(())
    }

    fn try_sweep(&self, sweep: impl FnOnce() -> anyhow::Result<SweepSummary>) {
        if self.is_shutting_down() {
            return;
        }
        if self.running.swap(true, Ordering::SeqCst) {
            self.observation().deferred_reason = Some("retention_already_running".into());
            return;
        }
        struct Running<'a>(&'a AtomicBool);
        impl Drop for Running<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::SeqCst);
            }
        }
        let _running = Running(&self.running);
        let _mutation = match self.mutation.try_lock() {
            Ok(guard) => guard,
            Err(TryLockError::WouldBlock) => {
                self.observation().deferred_reason = Some("session_mutation_busy".into());
                return;
            }
            Err(TryLockError::Poisoned(_)) => {
                self.record_sweep_failure("session_mutation_lock_unavailable".into());
                return;
            }
        };
        if self.is_shutting_down() {
            return;
        }
        self.observation().deferred_reason = None;
        match sweep() {
            Ok(summary) => {
                let mut observation = self.observation();
                observation
                    .deferred_reason
                    .clone_from(&summary.deferred_reason);
                observation.last_sweep = Some(summary);
            }
            Err(error) => self.record_sweep_failure(format!("{error:#}")),
        }
    }

    fn record_sweep_failure(&self, reason: String) {
        let mut summary = empty_summary(SweepStatus::Failed);
        summary.failed = 1;
        summary.deferred_reason = Some(reason);
        let mut observation = self.observation();
        observation
            .deferred_reason
            .clone_from(&summary.deferred_reason);
        observation.last_sweep = Some(summary);
    }

    fn status(
        &self,
        state: anyhow::Result<Option<RetentionState>>,
    ) -> SessionRetentionStatusPayload {
        let observation = self.observation();
        let mut payload = SessionRetentionStatusPayload {
            running: self.running.load(Ordering::SeqCst),
            state_error: observation.startup_error.clone(),
            last_sweep: observation.last_sweep.clone(),
            deferred_reason: if self.is_shutting_down() {
                Some(SHUTTING_DOWN.into())
            } else {
                observation.deferred_reason.clone()
            },
            ..SessionRetentionStatusPayload::default()
        };
        match state {
            Ok(Some(state)) => {
                let now = now_ms();
                let timed_only = state
                    .protected_until_ms
                    .iter()
                    .filter(|(id, until)| **until > now && !state.pending_restore_ids.contains(*id))
                    .count();
                payload.protected_count = state.pending_restore_ids.len() + timed_only;
                payload.records = state.records;
                if let Some(persisted) = state.last_sweep
                    && payload
                        .last_sweep
                        .as_ref()
                        .is_none_or(|current| persisted.finished_at_ms > current.finished_at_ms)
                {
                    payload.last_sweep = Some(persisted);
                }
            }
            Ok(None) => {}
            Err(error) => payload.state_error = Some(format!("{error:#}")),
        }
        if payload.deferred_reason.is_none() {
            payload.deferred_reason = payload
                .last_sweep
                .as_ref()
                .and_then(|summary| summary.deferred_reason.clone());
        }
        payload
    }
}

pub(crate) fn lock_session_mutation() -> Result<MutexGuard<'static, ()>, &'static str> {
    RUNTIME.lock_mutation()
}

pub(crate) fn begin_shutdown() {
    RUNTIME.begin_shutdown();
}

pub(crate) fn wait_for_mutations() {
    RUNTIME.wait_for_mutations();
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or_default()
}

fn empty_summary(status: SweepStatus) -> SweepSummary {
    let timestamp = now_ms();
    SweepSummary {
        started_at_ms: timestamp,
        finished_at_ms: timestamp,
        status,
        deferred_reason: None,
        scanned: 0,
        eligible: 0,
        deleted: 0,
        skipped: Default::default(),
        failed: 0,
        backup_bytes: 0,
        operation_ids: Vec::new(),
    }
}

fn missing_entry(path: &Path) -> anyhow::Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(false),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(true),
        Err(error) => Err(error).with_context(|| format!("cannot inspect {}", path.display())),
    }
}

fn state_store(home: &Path, backup_root: &Path) -> anyhow::Result<Option<RetentionStateStore>> {
    let path = backup_root.join("session-retention.json");
    // A fresh installation may not have created CODEX_HOME yet. Existing state
    // still needs a verified home fingerprint, even if that home is missing.
    if missing_entry(home)?
        && missing_entry(&path)?
        && missing_entry(&backup_root.join("session-retention.lock"))?
    {
        return Ok(None);
    }
    RetentionStateStore::in_backup_dir(backup_root, home).map(Some)
}

fn default_state_store(home: &Path) -> anyhow::Result<Option<RetentionStateStore>> {
    state_store(
        home,
        &codex_plus_core::paths::default_app_state_dir().join("backups"),
    )
}

pub(crate) fn status() -> SessionRetentionStatusPayload {
    let state = default_state_store(&default_codex_home_dir())
        .and_then(|store| store.map(|store| store.load()).transpose());
    RUNTIME.status(state)
}

fn collaboration_tasks_active(store: &Store) -> anyhow::Result<bool> {
    if missing_entry(store.path())? {
        return Ok(false);
    }
    // snapshot keeps all nonterminal tasks, including queued tasks that have
    // not started a CLI process yet. The extension summary is capped and stale in WAL mode.
    let snapshot = store.snapshot()?;
    let tasks = snapshot["tasks"]
        .as_array()
        .context("invalid collaboration task snapshot")?;
    for task in tasks {
        let status = task["status"].as_str().context("missing task status")?;
        if !agent_collaboration::is_terminal(status) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn run_if_enabled(
    settings: &SettingsStore,
    sweep: impl FnOnce() -> anyhow::Result<SweepSummary>,
) -> anyhow::Result<SweepSummary> {
    let enabled = settings.with_revision_lock(|_, committed| {
        Ok(committed
            .session_retention_policies
            .iter()
            .any(|policy| policy.enabled))
    })?;
    if enabled {
        sweep()
    } else {
        Ok(empty_summary(SweepStatus::Disabled))
    }
}

fn sweep_once() {
    RUNTIME.try_sweep(|| {
        let home = default_codex_home_dir();
        let store = default_state_store(&home)?;
        if let Some(store) = &store {
            store.load()?;
        }
        let settings = SettingsStore::default();
        run_if_enabled(&settings, || {
            let Some(store) = &store else {
                let mut summary = empty_summary(SweepStatus::Deferred);
                summary.deferred_reason = Some("codex_home_missing".into());
                return Ok(summary);
            };
            run_retention_sweep(
                &home,
                &settings,
                store,
                RetentionSweepLimits::default(),
                || {
                    ensure!(!RUNTIME.is_shutting_down(), SHUTTING_DOWN);
                    collaboration_tasks_active(&Store::default())
                },
            )
        })
    });
}

async fn reconcile_startup() -> bool {
    let result = tauri::async_runtime::spawn_blocking(|| {
        let home = default_codex_home_dir();
        if let Some(store) = default_state_store(&home)? {
            RUNTIME.reconcile(&home, &store)?;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await;
    let error = match result {
        Ok(Ok(())) => None,
        Ok(Err(error)) => Some(format!("{error:#}")),
        Err(error) => Some(format!("retention startup task failed: {error}")),
    };
    let reconciled = error.is_none();
    RUNTIME.observation().startup_error = error;
    reconciled
}

pub(crate) fn start_scheduler() {
    static START: Once = Once::new();
    START.call_once(|| {
        tauri::async_runtime::spawn(async {
            let mut delay = INITIAL_DELAY;
            let mut reconciled = !RUNTIME.is_shutting_down() && reconcile_startup().await;
            while RUNTIME.sleep_until_next(delay).await {
                if !reconciled {
                    reconciled = reconcile_startup().await;
                }
                if reconciled
                    && !RUNTIME.is_shutting_down()
                    && let Err(error) = tauri::async_runtime::spawn_blocking(sweep_once).await
                {
                    RUNTIME.record_sweep_failure(format!("retention sweep task failed: {error}"));
                }
                delay = SWEEP_INTERVAL;
            }
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::{
        SessionRetentionOperationRequest, inspect_session_retention_undo_with_store,
        retention_status_result, undo_session_retention_with_store,
    };
    use codex_plus_core::session_retention::SessionRetentionPolicy;
    use codex_plus_core::session_sources::auto_group_key;
    use codex_plus_data::{BackupFileSource, BackupStore, RetentionRecordStatus};
    use rusqlite::Connection;
    use serde_json::{Value, json};
    use std::fs;
    use std::path::PathBuf;
    use std::sync::mpsc;

    const ID: &str = "01924aa3-c9e8-7222-8333-0123456789ab";
    const OPERATION: &str = "retention-fixture";
    const ROLLOUT: &[u8] = b"test rollout\n";
    const TEST_TIMEOUT: Duration = Duration::from_secs(5);

    fn operation() -> SessionRetentionOperationRequest {
        SessionRetentionOperationRequest {
            operation_id: OPERATION.into(),
        }
    }

    struct PendingFixture {
        _temp: tempfile::TempDir,
        home: PathBuf,
        store: RetentionStateStore,
        rollout: PathBuf,
        db: PathBuf,
    }

    impl PendingFixture {
        fn removed() -> Self {
            let temp = tempfile::tempdir().unwrap();
            let home = fs::canonicalize(temp.path()).unwrap().join("codex");
            fs::create_dir_all(home.join("thread-writer-locks")).unwrap();
            fs::write(home.join("thread-writer-locks/.coordination.lock"), b"").unwrap();
            fs::create_dir(home.join("sessions")).unwrap();
            let db = home.join("state_5.sqlite");
            Connection::open(&db)
                .unwrap()
                .execute_batch("CREATE TABLE threads (id TEXT PRIMARY KEY, rollout_path TEXT)")
                .unwrap();
            let rollout = home.join(format!("sessions/rollout-{ID}.jsonl"));
            fs::write(&rollout, ROLLOUT).unwrap();
            let backup_root = home.join("backups");
            let store = state_store(&home, &backup_root).unwrap().unwrap();
            let backups = BackupStore::new(backup_root);
            let token = backups.reserve_token();
            backups.write_backup_with_reserved_token(
                &token,
                ID,
                &db,
                json!({
                    "threads": [{"id": ID, "rollout_path": rollout}],
                    "__session_index": [],
                    "__sidebar": {"thread_id": ID, "local_only": true, "global_state": {}, "catalog": []},
                }),
                &[BackupFileSource {
                    original_path: rollout.to_str().unwrap().into(),
                    path: rollout.clone(),
                }],
            ).unwrap();
            store
                .update(|state| {
                    state.records.push(RetentionRecord {
                        operation_id: OPERATION.into(),
                        thread_id: ID.into(),
                        group_key: auto_group_key(Some("cli"), None),
                        created_at_ms: now_ms(),
                        tokens: vec![token],
                        status: RetentionRecordStatus::Pending,
                    });
                    Ok(())
                })
                .unwrap();
            fs::rename(&rollout, temp.path().join("simulated-deletion")).unwrap();
            Self {
                _temp: temp,
                home,
                store,
                rollout,
                db,
            }
        }

        fn rows(&self) -> i64 {
            Connection::open(&self.db)
                .unwrap()
                .query_row("SELECT count(*) FROM threads", [], |row| row.get(0))
                .unwrap()
        }
    }

    #[test]
    fn disabled_policy_skips_the_sweep_and_database_discovery() {
        let temp = tempfile::tempdir().unwrap();
        let home = fs::canonicalize(temp.path()).unwrap();
        let settings = SettingsStore::new(home.join("settings.json"));
        let mut policy = SessionRetentionPolicy {
            group_key: auto_group_key(Some("cli"), None),
            enabled: false,
            older_than_days: Some(1),
            keep_latest_count: None,
            include_archived: false,
            approved_rules_digest: None,
        };
        let bogus_db = home.join("state_5.sqlite");
        fs::write(&bogus_db, b"not a database").unwrap();
        settings
            .save_session_retention_policy(policy.clone(), None)
            .unwrap();
        let runtime = RetentionRuntime::new();
        runtime.try_sweep(|| run_if_enabled(&settings, || panic!("scanned while disabled")));
        let summary = runtime.status(Ok(None)).last_sweep.unwrap();
        assert_eq!(summary.status, SweepStatus::Disabled);
        assert_eq!(summary.scanned, 0);
        assert_eq!(fs::read(bogus_db).unwrap(), b"not a database");
        policy.enabled = true;
        settings
            .save_session_retention_policy(policy, Some(&settings.revision().unwrap()))
            .unwrap();
        assert_eq!(
            run_if_enabled(&settings, || Ok(empty_summary(SweepStatus::Completed)))
                .unwrap()
                .status,
            SweepStatus::Completed,
        );
    }

    #[test]
    fn status_reports_real_records_distinct_protections_and_corruption() {
        let fx = PendingFixture::removed();
        let runtime = RetentionRuntime::new();
        fx.store
            .update(|state| {
                state
                    .pending_restore_ids
                    .extend([ID.into(), "pending".into()]);
                state.protected_until_ms.insert(ID.into(), i64::MAX);
                state.protected_until_ms.insert("timed".into(), i64::MAX);
                state.protected_until_ms.insert("expired".into(), 1);
                state.last_sweep = Some(empty_summary(SweepStatus::Completed));
                Ok(())
            })
            .unwrap();
        let status = || retention_status_result(runtime.status(fx.store.load().map(Some)));
        let healthy = status();
        let wire = serde_json::to_value(&healthy).unwrap();
        assert_eq!(healthy.status, "ok");
        assert_eq!(wire["records"][0]["operationId"], OPERATION);
        assert_eq!(wire["protectedCount"], 3);
        assert_eq!(wire["lastSweep"]["status"], "completed");
        assert!(wire.get("stateError").is_none());

        fs::write(fx.store.path(), b"{").unwrap();
        assert!(runtime.reconcile(&fx.home, &fx.store).is_err());
        let damaged = status();
        assert_eq!(damaged.status, "failed");
        assert!(
            damaged
                .payload
                .state_error
                .unwrap()
                .contains("invalid retention state")
        );
        assert_eq!(fs::read(fx.store.path()).unwrap(), b"{");
    }

    #[test]
    fn missing_state_on_fresh_install_is_healthy_without_creating_files() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("not-created");
        let backups = temp.path().join("backups");
        assert!(state_store(&home, &backups).unwrap().is_none());
        assert!(!home.exists() && !backups.exists());

        fs::create_dir(&home).unwrap();
        let store = state_store(&home, &backups).unwrap().unwrap();
        RetentionRuntime::new().reconcile(&home, &store).unwrap();
        assert!(store.load().unwrap().records.is_empty());
        assert!(!backups.exists());
    }

    #[test]
    fn collaboration_probe_detects_queued_and_running_codex_tasks() {
        use agent_collaboration::{CollaborationConfig, TaskRequest};

        let temp = tempfile::tempdir().unwrap();
        let store = Store::new(temp.path().join("collaboration.sqlite3"));
        assert!(!collaboration_tasks_active(&store).unwrap());
        assert!(!store.path().exists());
        let mut config = CollaborationConfig {
            enabled: true,
            ..CollaborationConfig::default()
        };
        let codex = config
            .agents
            .iter_mut()
            .find(|agent| agent.id == "codex")
            .unwrap();
        codex.enabled = true;
        codex.executable = std::env::current_exe().unwrap().to_str().unwrap().into();
        store.save_config(config).unwrap();
        let task = store
            .submit(TaskRequest {
                agent_id: "codex".into(),
                prompt: "retention test".into(),
                cwd: temp.path().to_str().unwrap().into(),
                continue_task_id: None,
                role: None,
                model_group: None,
                requires_approval: false,
            })
            .unwrap();
        assert!(collaboration_tasks_active(&store).unwrap());
        assert!(store.claim(&task.id).unwrap());
        assert!(collaboration_tasks_active(&store).unwrap());
        store.finish(&task.id, "completed", "", "", "").unwrap();
        assert!(!collaboration_tasks_active(&store).unwrap());
    }

    #[test]
    fn startup_reconciles_a_pending_crash_then_undo_is_read_only_until_requested() {
        let fx = PendingFixture::removed();
        assert_eq!(
            fx.store.load().unwrap().records[0].status,
            RetentionRecordStatus::Pending
        );
        RetentionRuntime::new()
            .reconcile(&fx.home, &fx.store)
            .unwrap();
        assert_eq!(
            fx.store.load().unwrap().records[0].status,
            RetentionRecordStatus::Deleted
        );
        let before = fs::read(fx.store.path()).unwrap();
        let db_before = fs::read(&fx.db).unwrap();
        let inspected = inspect_session_retention_undo_with_store(operation(), &fx.home, &fx.store);
        let raw = serde_json::to_string(&inspected).unwrap();
        let wire: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(raw.matches(r#""status":"#).count(), 2); // envelope and one part
        assert_eq!(wire["status"], "ok");
        assert_eq!(wire["undoStatus"], "available", "{wire}");
        assert_eq!(wire["operationId"], OPERATION);
        assert_eq!(wire["threadId"], ID);
        assert_eq!(wire["canUndo"], true);
        assert_eq!(wire["parts"][0]["status"], "available");
        assert_eq!(fs::read(fx.store.path()).unwrap(), before);
        assert_eq!(fs::read(&fx.db).unwrap(), db_before);
        assert!(!fx.rollout.exists());

        let restored = undo_session_retention_with_store(operation(), &fx.home, &fx.store);
        let wire = serde_json::to_value(restored).unwrap();
        assert_eq!(wire["status"], "ok", "{wire}");
        assert_eq!(wire["undoStatus"], "alreadyRestored");
        assert_eq!(fx.rows(), 1);
        assert_eq!(fs::read(fx.rollout).unwrap(), ROLLOUT);
        assert!(fx.store.load().unwrap().protected_until_ms[ID] > now_ms());
    }

    #[test]
    fn undo_failure_keeps_partial_status_and_protection_and_rejects_raw_targets() {
        let fx = PendingFixture::removed();
        RetentionRuntime::new()
            .reconcile(&fx.home, &fx.store)
            .unwrap();
        Connection::open(&fx.db).unwrap().execute_batch(
            "CREATE TRIGGER block_restore BEFORE INSERT ON threads BEGIN SELECT RAISE(ABORT, 'restore blocked'); END;",
        ).unwrap();
        let wire = serde_json::to_value(undo_session_retention_with_store(
            operation(),
            &fx.home,
            &fx.store,
        ))
        .unwrap();
        assert_eq!(wire["status"], "failed", "{wire}");
        assert_eq!(wire["undoStatus"], "partial", "{wire}");
        assert_eq!(wire["parts"][0]["status"], "available");
        assert_eq!(fx.rows(), 0);
        assert!(!fx.rollout.exists());
        assert!(fx.store.load().unwrap().pending_restore_ids.contains(ID));
        for field in ["dbPath", "backupPath", "token", "sessionIds"] {
            let mut input = json!({"operationId": OPERATION});
            input[field] = json!("unexpected");
            assert!(serde_json::from_value::<SessionRetentionOperationRequest>(input).is_err());
        }
    }

    #[test]
    fn busy_mutation_defers_and_sweep_is_not_reentrant() {
        let runtime = RetentionRuntime::new();
        let manual = runtime.lock_mutation().unwrap();
        std::thread::scope(|scope| {
            let (done, result) = mpsc::channel();
            let reference = &runtime;
            scope.spawn(move || {
                reference.try_sweep(|| panic!("sweep ran during manual mutation"));
                done.send(()).unwrap();
            });
            let deferred = result.recv_timeout(TEST_TIMEOUT);
            drop(manual);
            deferred.unwrap();
        });
        assert_eq!(
            runtime.status(Ok(None)).deferred_reason.as_deref(),
            Some("session_mutation_busy")
        );
        runtime.try_sweep(|| {
            assert!(runtime.status(Ok(None)).running);
            runtime.try_sweep(|| panic!("reentrant sweep ran"));
            assert_eq!(
                runtime.status(Ok(None)).deferred_reason.as_deref(),
                Some("retention_already_running")
            );
            Ok(empty_summary(SweepStatus::Completed))
        });
        assert!(!runtime.status(Ok(None)).running);
    }

    #[tokio::test]
    async fn shutdown_wakes_sleeping_scheduler_and_rejects_new_work() {
        let runtime = RetentionRuntime::new();
        let mut sleeping = std::pin::pin!(runtime.sleep_until_next(INITIAL_DELAY));
        std::future::poll_fn(|cx| {
            assert!(sleeping.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        runtime.begin_shutdown();
        assert!(!tokio::time::timeout(TEST_TIMEOUT, sleeping).await.unwrap());
        runtime.try_sweep(|| panic!("sweep ran after shutdown"));
        assert!(runtime.lock_mutation().is_err());
    }

    #[test]
    fn shutdown_waits_for_an_in_flight_sweep() {
        let runtime = RetentionRuntime::new();
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        std::thread::scope(|scope| {
            let reference = &runtime;
            scope.spawn(move || {
                reference.try_sweep(|| {
                    entered_tx.send(()).unwrap();
                    release_rx.recv_timeout(TEST_TIMEOUT).unwrap();
                    Ok(empty_summary(SweepStatus::Completed))
                });
            });
            entered_rx.recv_timeout(TEST_TIMEOUT).unwrap();
            runtime.begin_shutdown();
            let (drained_tx, drained_rx) = mpsc::channel();
            scope.spawn(move || {
                reference.wait_for_mutations();
                drained_tx.send(()).unwrap();
            });
            assert_eq!(
                drained_rx.recv_timeout(Duration::from_millis(50)),
                Err(mpsc::RecvTimeoutError::Timeout)
            );
            release_tx.send(()).unwrap();
            drained_rx.recv_timeout(TEST_TIMEOUT).unwrap();
        });
        assert!(!runtime.status(Ok(None)).running);
    }
}
