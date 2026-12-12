use codex_plus_core::models::{DeleteStatus, SessionRef};
use codex_plus_core::session_retention::{DEFAULT_UNDO_PROTECTION_MS, SessionRetentionPolicy};
use codex_plus_core::session_sources::auto_group_key;
use codex_plus_core::settings::SettingsStore;
use codex_plus_data::{
    BackupFileSource, BackupStore, RetentionRecord, RetentionRecordStatus, RetentionStateStore,
    RetentionSweepLimits, SQLiteStorageAdapter, SweepStatus, UndoStatus, delete_local_from_paths,
    inspect_retention_undo, run_retention_sweep, try_acquire_provider_sync_lifecycle_guard,
    undo_retention_record,
};
use rusqlite::Connection;
use serde_json::json;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const ID: &str = "01924aa3-c9e8-7222-8333-0123456789ab";

struct Fixture {
    _dir: tempfile::TempDir,
    home: PathBuf,
    db: PathBuf,
    state: RetentionStateStore,
    backups: BackupStore,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let home = fs::canonicalize(dir.path()).unwrap();
        let db = home.join("state_5.sqlite");
        let backup_root = home.join("backups");
        let state =
            RetentionStateStore::in_backup_dir(&backup_root, &home).unwrap();
        fs::create_dir_all(home.join("thread-writer-locks")).unwrap();
        fs::File::create(home.join("thread-writer-locks/.coordination.lock")).unwrap();
        let backups = BackupStore::new(backup_root);
        Self {
            _dir: dir,
            home,
            db,
            state,
            backups,
        }
    }

    fn adapter(&self) -> SQLiteStorageAdapter {
        SQLiteStorageAdapter::new(&self.db, self.backups.clone()).with_codex_home(&self.home)
    }
}

fn clock_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

#[test]
fn manual_undo_isolated_between_two_homes_sharing_backups() {
    let fx = Fixture::new();
    let second = fx.home.join("second");
    fs::create_dir(&second).unwrap();
    let root = fx.home.join("backups");
    for (home, id) in [(&fx.home, "a"), (&second, "b")] {
        let db = home.join("state_5.sqlite");
        Connection::open(&db).unwrap().execute_batch("CREATE TABLE sessions(id TEXT PRIMARY KEY)").unwrap();
        let token = fx.backups.write_backup(id, &db, json!({"sessions":[{"id":id}]})).unwrap();
        let result = SQLiteStorageAdapter::new(&db, fx.backups.clone()).with_codex_home(home).undo(&token);
        assert_eq!(result.status, DeleteStatus::Undone, "{}", result.message);
    }
    for (home, id) in [(&fx.home, "a"), (&second, "b")] {
        let state = RetentionStateStore::in_backup_dir(&root, home).unwrap().load().unwrap();
        assert_eq!(state.protected_until_ms.len(), 1);
        assert!(state.protected_until_ms.contains_key(id));
    }
}

#[test]
fn manual_merged_undo_protects_every_normalized_id_across_restarts_and_failures() {
    let fx = Fixture::new();
    let db = Connection::open(&fx.db).unwrap();
    db.execute_batch(
        "CREATE TABLE sessions(id TEXT PRIMARY KEY,title TEXT NOT NULL);
        INSERT INTO sessions VALUES ('b', 'conflicting row');",
    )
    .unwrap();
    let a = fx
        .backups
        .write_backup(
            "local:a",
            &fx.db,
            json!({"sessions":[{"id":"a","title":"A"}]}),
        )
        .unwrap();
    let b = fx
        .backups
        .write_backup("b", &fx.db, json!({"sessions":[{"id":"b","title":"B"}]}))
        .unwrap();
    let token = json!([a, b]).to_string();
    assert_eq!(fx.adapter().undo(&token).status, DeleteStatus::Failed);
    let reopened = RetentionStateStore::new(fx.state.path(), &fx.home).unwrap();
    let state = reopened.load().unwrap();
    assert_eq!(
        state.pending_restore_ids.into_iter().collect::<Vec<_>>(),
        ["a", "b"]
    );
    assert!(state.protected_until_ms.is_empty());
    assert_eq!(
        db.query_row("SELECT count(*) FROM sessions", [], |row| row
            .get::<_, i64>(0))
            .unwrap(),
        1
    );
    db.execute("DELETE FROM sessions WHERE id='b'", []).unwrap();
    let before = clock_ms();
    assert_eq!(fx.adapter().undo(&token).status, DeleteStatus::Undone);
    let state = reopened.load().unwrap();
    assert!(state.pending_restore_ids.is_empty());
    for id in ["a", "b"] {
        assert!(state.protected_until_ms[id] >= before + DEFAULT_UNDO_PROTECTION_MS);
        assert!(state.protected_until_ms[id] <= clock_ms() + DEFAULT_UNDO_PROTECTION_MS);
    }
    assert_eq!(
        db.query_row("SELECT count(*) FROM sessions", [], |row| row
            .get::<_, i64>(0))
            .unwrap(),
        2
    );
}

#[test]
fn read_only_inspection_reports_missing_part_and_sqlite_error_without_losing_valid_parts() {
    let fx = Fixture::new();
    let db_copy = fx.home.join("other.sqlite");
    for path in [&fx.db, &db_copy] {
        Connection::open(path)
            .unwrap()
            .execute_batch(
                "CREATE TABLE threads(id TEXT PRIMARY KEY, rollout_path TEXT, title TEXT);",
            )
            .unwrap();
    }
    fs::create_dir(fx.home.join("sessions")).unwrap();
    let rollout = fx.home.join(format!("sessions/rollout-{ID}.jsonl"));
    fs::write(&rollout, b"rollout").unwrap();
    let thread = json!({"id":ID,"title":"test","rollout_path":rollout});
    let first = fx.backups.reserve_token();
    fx.backups
        .write_backup_with_reserved_token(
            &first,
            ID,
            &fx.db,
            json!({
                "threads":[thread],
                "__session_index": [],
                "__sidebar": {"thread_id":ID,"global_state":{},"catalog":[],"local_only":true}
            }),
            &[BackupFileSource {
                path: rollout.clone(),
                original_path: rollout.to_str().unwrap().into(),
            }],
        )
        .unwrap();
    let second = fx
        .backups
        .write_backup(ID, &db_copy, json!({"threads":[thread]}))
        .unwrap();
    fs::remove_file(&rollout).unwrap();
    fx.state
        .update(|state| {
            state.records.push(RetentionRecord {
                operation_id: "fixture".into(),
                thread_id: ID.into(),
                group_key: "group".into(),
                created_at_ms: clock_ms(),
                tokens: vec![first.clone(), second.clone()],
                status: RetentionRecordStatus::Deleted,
            });
            Ok(())
        })
        .unwrap();
    let before = fs::read(fx.state.path()).unwrap();
    let clean = inspect_retention_undo(&fx.home, &fx.state, "fixture").unwrap();
    assert!(clean.can_undo, "{clean:?}");
    assert!(
        clean
            .parts
            .iter()
            .all(|part| part.status == UndoStatus::Available)
    );
    let db = Connection::open(&db_copy).unwrap();
    db.execute_batch("BEGIN EXCLUSIVE").unwrap();
    let locked = inspect_retention_undo(&fx.home, &fx.state, "fixture").unwrap();
    assert!(!locked.can_undo);
    assert!(
        locked
            .parts
            .iter()
            .any(|part| part.status == UndoStatus::Unverified)
    );
    db.execute_batch("ROLLBACK").unwrap();
    fs::remove_file(fx.backups.path_for(&second)).unwrap();
    let missing = inspect_retention_undo(&fx.home, &fx.state, "fixture").unwrap();
    assert_eq!(missing.parts[0].status, UndoStatus::Available);
    assert_eq!(missing.parts[0].token, first);
    assert_eq!(missing.parts[1].status, UndoStatus::Missing);
    assert!(!missing.can_undo);
    assert!(
        !undo_retention_record(&fx.home, &fx.state, "fixture")
            .unwrap()
            .can_undo
    );
    assert_eq!(fs::read(fx.state.path()).unwrap(), before);
    assert!(!rollout.exists());
    assert_eq!(
        db.query_row("SELECT count(*) FROM threads", [], |row| row
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
}

#[test]
fn lifecycle_lock_child() {
    let Some(home) = std::env::var_os("CODEX_PLUS_RETENTION_TEST_LOCK_HOME") else {
        return;
    };
    let home = Path::new(&home);
    let _lifecycle = try_acquire_provider_sync_lifecycle_guard(Some(home)).unwrap();
    fs::write(home.join("ready"), b"yes").unwrap();
    let start = Instant::now();
    while !home.join("release").exists() {
        assert!(start.elapsed() < Duration::from_secs(25));
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn real_cross_process_lifecycle_contention_blocks_sweep_and_manual_entrypoints() {
    let fx = Fixture::new();
    let db = Connection::open(&fx.db).unwrap();
    db.execute_batch(
        "CREATE TABLE threads(id TEXT PRIMARY KEY,title TEXT,rollout_path TEXT);
        INSERT INTO threads VALUES ('a','A','');",
    )
    .unwrap();
    let settings = SettingsStore::new(fx.home.join("settings.json"));
    settings
        .save_session_retention_policy(
            SessionRetentionPolicy {
                group_key: auto_group_key(Some("cli"), None),
                enabled: true,
                older_than_days: Some(1),
                keep_latest_count: None,
                include_archived: false,
                approved_rules_digest: None,
            },
            Some("missing"),
        )
        .unwrap();
    let backup = fx
        .backups
        .write_backup(
            "b",
            &fx.db,
            json!({"threads":[{"id":"b","title":"B","rollout_path":""}]}),
        )
        .unwrap();
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "session_retention::lifecycle_lock_child"])
        .env("CODEX_PLUS_RETENTION_TEST_LOCK_HOME", &fx.home)
        .spawn()
        .unwrap();
    let start = Instant::now();
    while !fx.home.join("ready").exists() {
        assert!(start.elapsed() < Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(10));
    }
    let sweep = run_retention_sweep(
        &fx.home,
        &settings,
        &fx.state,
        RetentionSweepLimits::default(),
        || panic!("busy lifecycle must defer before the idle probe"),
    )
    .unwrap();
    let delete = delete_local_from_paths(
        [fx.db.clone()],
        fx.backups.clone(),
        &SessionRef {
            session_id: "a".into(),
            title: "A".into(),
            host_id: Some("local".into()),
        },
        Some(&fx.home),
    );
    let undo = fx.adapter().undo(&backup);
    fs::write(fx.home.join("release"), b"yes").unwrap();
    assert!(child.wait().unwrap().success());
    assert_eq!(sweep.status, SweepStatus::Deferred);
    assert_eq!(
        sweep.deferred_reason.as_deref(),
        Some("session_mutation_busy")
    );
    assert_eq!(delete.status, DeleteStatus::Failed);
    assert!(delete.message.contains("busy"));
    assert_eq!(undo.status, DeleteStatus::Failed);
    assert!(undo.message.contains("busy"));
    assert!(!fx.state.path().exists());
    assert_eq!(
        db.query_row("SELECT group_concat(id) FROM threads", [], |row| row
            .get::<_, String>(0))
            .unwrap(),
        "a"
    );
}
