use codex_plus_core::models::{DeleteStatus, SessionRef};
use codex_plus_data::provider_sync::snapshot_thread_sidebar_references;
use codex_plus_data::{BackupStore, SQLiteStorageAdapter, delete_local_from_paths};
use rusqlite::Connection;
use serde_json::json;
use std::{
    fs,
    path::Path,
    thread,
    time::{Duration, Instant},
};

const RAW_SOURCE: &str = r#" { "subagent": { "other": "fixture" } } "#;
const RAW_ORIGINATOR: &str = " Fixture-Originator ";

fn session() -> SessionRef {
    SessionRef::new("t", "fixture").unwrap()
}
fn database(path: &Path, rollout: &Path) {
    let db = Connection::open(path).unwrap();
    db.execute_batch(
        "CREATE TABLE threads(id TEXT PRIMARY KEY,title TEXT,rollout_path TEXT,source TEXT,originator TEXT);",
    )
    .unwrap();
    db.execute(
        "INSERT INTO threads VALUES('t','fixture',?1,?2,?3)",
        [rollout.to_str().unwrap(), RAW_SOURCE, RAW_ORIGINATOR],
    )
    .unwrap();
}
fn thread_row(path: &Path) -> (String, String, String, String, String) {
    Connection::open(path)
        .unwrap()
        .query_row(
            "SELECT id,title,rollout_path,source,originator FROM threads WHERE id = 't'",
            [],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .unwrap()
}
fn sidebar(home: &Path) {
    fs::create_dir_all(home).unwrap();
    fs::write(
        home.join("session_index.jsonl"),
        "{\"id\":\"t\",\"thread_name\":\"fixture\",\"updated_at\":\"2026-10-17T00:00:00Z\"}\n",
    )
    .unwrap();
    fs::write(
        home.join(".codex-global-state.json"),
        json!({"projectless-thread-ids":["t"],"thread-workspace-root-hints":{"t":"C:/fixture"}})
            .to_string(),
    )
    .unwrap();
}
fn count(path: &Path) -> i64 {
    Connection::open(path)
        .unwrap()
        .query_row("SELECT count(*) FROM threads", [], |r| r.get(0))
        .unwrap()
}

#[test]
fn safety_undo_restores_exact_source_originator_rollout_and_sidebar_snapshot() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    sidebar(&home);
    let catalog_dir = home.join("sqlite");
    fs::create_dir(&catalog_dir).unwrap();
    Connection::open(catalog_dir.join("codex-dev.db"))
        .unwrap()
        .execute_batch(
            "CREATE TABLE local_thread_catalog (thread_id TEXT PRIMARY KEY);
             INSERT INTO local_thread_catalog VALUES ('t'), ('keep');",
        )
        .unwrap();
    let rollout = home.join("rollout.jsonl");
    let contents = b"{\"type\":\"session_meta\",\"payload\":{\"id\":\"t\"}}\n";
    fs::write(&rollout, contents).unwrap();
    let db = home.join("state.db");
    database(&db, &rollout);
    let original = thread_row(&db);
    let index = home.join("session_index.jsonl");
    let original_index = fs::read(&index).unwrap();
    let original_sidebar = snapshot_thread_sidebar_references(&home, "t").unwrap();
    assert_eq!(original_sidebar["catalog"].as_array().unwrap().len(), 1);
    let adapter = SQLiteStorageAdapter::new(&db, BackupStore::new(temp.path().join("backups")))
        .with_codex_home(&home);

    let deleted = adapter.delete_local(&session());
    assert_eq!(
        deleted.status,
        DeleteStatus::LocalDeleted,
        "{}",
        deleted.message
    );
    assert_eq!(count(&db), 0);
    assert!(!rollout.exists());
    assert_ne!(fs::read(&index).unwrap(), original_index);
    let deleted_sidebar = snapshot_thread_sidebar_references(&home, "t").unwrap();
    assert_ne!(
        deleted_sidebar["global_state"],
        original_sidebar["global_state"]
    );
    assert_eq!(deleted_sidebar["catalog"], json!([]));

    let restored = adapter.undo(deleted.undo_token.as_deref().unwrap());
    assert_eq!(restored.status, DeleteStatus::Undone, "{}", restored.message);
    assert_eq!(count(&db), 1);
    assert_eq!(thread_row(&db), original);
    assert_eq!(fs::read(&rollout).unwrap(), contents);
    assert_eq!(fs::read(&index).unwrap(), original_index);
    assert_eq!(
        snapshot_thread_sidebar_references(&home, "t").unwrap(),
        original_sidebar
    );
}

#[cfg(unix)]
#[test]
fn safety_delete_allows_a_linked_codex_home_entry() {
    let temp = tempfile::tempdir().unwrap();
    let target = temp.path().join("moved-codex-home");
    fs::create_dir(&target).unwrap();
    let home = temp.path().join(".codex");
    std::os::unix::fs::symlink(&target, &home).unwrap();

    let rollout = target.join("rollout.jsonl");
    fs::write(&rollout, b"{\"type\":\"session_meta\",\"payload\":{\"id\":\"t\"}}\n").unwrap();
    let db = target.join("state.db");
    database(&db, &rollout);
    sidebar(&home);
    let lock_dir = target.join("thread-writer-locks");
    fs::create_dir(&lock_dir).unwrap();
    fs::File::create(lock_dir.join(".coordination.lock")).unwrap();

    let adapter = SQLiteStorageAdapter::new(&db, BackupStore::new(temp.path().join("backups")))
        .with_codex_home(&home);
    let deleted = adapter.delete_local(&session());
    assert_eq!(
        deleted.status,
        DeleteStatus::LocalDeleted,
        "{}",
        deleted.message
    );
}

#[test]
fn safety_fork_reference_refuses_delete_without_touching_rows_or_rollouts() {
    let temp = tempfile::tempdir().unwrap();
    let base_id = "00000000-0000-4000-8000-000000000001";
    let fork_id = "00000000-0000-4000-8000-000000000002";
    let base = temp.path().join("base.jsonl");
    let fork = temp.path().join("fork.jsonl");
    let base_contents = json!({"type":"session_meta","payload":{"id":base_id}}).to_string();
    let fork_contents = json!({
        "type":"session_meta",
        "payload":{"id":fork_id,"history_base":{"thread_id":base_id}}
    })
    .to_string();
    fs::write(&base, &base_contents).unwrap();
    fs::write(&fork, &fork_contents).unwrap();
    let db = temp.path().join("state.db");
    database(&db, &base);
    let conn = Connection::open(&db).unwrap();
    conn.execute("UPDATE threads SET id = ?1 WHERE id = 't'", [base_id])
        .unwrap();
    conn.execute(
        "INSERT INTO threads (id,title,rollout_path) VALUES (?1,'fork',?2)",
        [fork_id, fork.to_str().unwrap()],
    )
    .unwrap();
    drop(conn);

    let adapter = SQLiteStorageAdapter::new(&db, BackupStore::new(temp.path().join("backups")));
    let result = adapter.delete_local(&SessionRef::new(base_id, "fixture").unwrap());
    assert_eq!(result.status, DeleteStatus::Failed);
    assert!(
        result.message.contains("forked history still references it"),
        "{}",
        result.message
    );
    assert!(result.message.contains(fork_id));
    assert!(result.undo_token.is_none());
    assert_eq!(count(&db), 2);
    assert_eq!(fs::read_to_string(&base).unwrap(), base_contents);
    assert_eq!(fs::read_to_string(&fork).unwrap(), fork_contents);
}

#[test]
fn safety_rollout_changed_during_delete_is_not_removed_or_overwritten_by_undo() {
    let temp = tempfile::tempdir().unwrap();
    let rollout = temp.path().join("rollout.jsonl");
    fs::write(&rollout, b"original").unwrap();
    let db = temp.path().join("state.db");
    database(&db, &rollout);
    let adapter = SQLiteStorageAdapter::new(&db, BackupStore::new(temp.path().join("backups")));
    let mut reader = Connection::open(&db).unwrap();
    reader.execute_batch("PRAGMA journal_mode=DELETE").unwrap();
    let read_transaction = reader.transaction().unwrap();
    read_transaction
        .query_row("SELECT id FROM threads", [], |_| Ok(()))
        .unwrap();
    let journal = temp.path().join("state.db-journal");
    let new_contents = b"modified";

    let deleted = thread::scope(|scope| {
        let worker = scope.spawn(|| adapter.delete_local(&session()));
        let deadline = Instant::now() + Duration::from_secs(3);
        while !journal.exists() && !worker.is_finished() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        let delete_waiting_to_commit = journal.exists();
        if delete_waiting_to_commit {
            fs::write(&rollout, new_contents).unwrap();
        }
        read_transaction.commit().unwrap();
        let result = worker.join().unwrap();
        assert!(
            delete_waiting_to_commit,
            "delete did not open the rollback journal: {}",
            result.message
        );
        result
    });
    assert_eq!(deleted.status, DeleteStatus::Partial);
    assert!(
        deleted.message.contains("rollout changed after backup"),
        "{}",
        deleted.message
    );
    assert_eq!(count(&db), 0);
    assert_eq!(fs::read(&rollout).unwrap(), new_contents);

    let token = deleted.undo_token.as_deref().unwrap();
    let restored = adapter.undo(token);
    assert_eq!(restored.status, DeleteStatus::Failed);
    assert!(restored.message.contains("restore conflict"), "{}", restored.message);
    assert_eq!(restored.undo_token.as_deref(), Some(token));
    assert_eq!(count(&db), 0);
    assert_eq!(fs::read(&rollout).unwrap(), new_contents);
}

#[test]
fn safety_top_level_backup_failure_does_not_remove_session_index_or_sidebar() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    sidebar(&home);
    let rollout = home.join("rollout.jsonl");
    fs::write(&rollout, b"original data").unwrap();
    let db = home.join("state.db");
    database(&db, &rollout);
    let original = thread_row(&db);
    let index = fs::read(home.join("session_index.jsonl")).unwrap();
    let state = fs::read(home.join(".codex-global-state.json")).unwrap();
    let result = delete_local_from_paths(
        [db.clone()],
        BackupStore::new(temp.path().join("backups")).with_file_byte_limit(1),
        &session(),
        Some(&home),
    );
    assert_eq!(result.status, DeleteStatus::Failed, "{}", result.message);
    assert!(result.message.contains("budget"));
    assert!(result.undo_token.is_none());
    assert_eq!(count(&db), 1);
    assert_eq!(thread_row(&db), original);
    assert!(fs::read(home.join("session_index.jsonl")).unwrap() == index);
    assert!(fs::read(home.join(".codex-global-state.json")).unwrap() == state);
    assert_eq!(fs::read(&rollout).unwrap(), b"original data");
}

#[test]
fn safety_multi_database_partial_delete_keeps_failure_and_all_undo_information() {
    for fail_first in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        sidebar(&home);
        let small = home.join("small.jsonl");
        let large = home.join("large.jsonl");
        fs::write(&small, b"ok").unwrap();
        fs::write(&large, b"larger than the byte budget").unwrap();
        let a = home.join("a.db");
        let b = home.join("b.db");
        database(&a, &small);
        database(&b, &large);
        let original_deleted_row = thread_row(&a);
        let untouched_row = thread_row(&b);
        let paths = if fail_first {
            vec![b.clone(), a.clone()]
        } else {
            vec![a.clone(), b.clone()]
        };
        let store = BackupStore::new(temp.path().join("backups")).with_file_byte_limit(8);
        let result = delete_local_from_paths(paths.clone(), store.clone(), &session(), Some(&home));
        assert_eq!(
            result.status,
            DeleteStatus::Partial,
            "partial deletion must not be full success: {}",
            result.message
        );
        assert!(result.message.contains("budget"));
        assert_eq!(count(&a), 0);
        assert_eq!(count(&b), 1);
        assert_eq!(thread_row(&b), untouched_row);
        assert!(!small.exists());
        assert!(large.exists());
        assert!(result.undo_token.is_some());
        assert!(result.backup_path.is_some());
        let restored = SQLiteStorageAdapter::new(&a, store)
            .with_allowed_db_paths(paths)
            .with_codex_home(&home)
            .undo(result.undo_token.as_deref().unwrap());
        assert_eq!(
            restored.status,
            DeleteStatus::Undone,
            "{}",
            restored.message
        );
        assert_eq!(count(&a), 1);
        assert_eq!(count(&b), 1);
        assert_eq!(thread_row(&a), original_deleted_row);
        assert_eq!(thread_row(&b), untouched_row);
        assert_eq!(fs::read(&small).unwrap(), b"ok");
        assert_eq!(fs::read(&large).unwrap(), b"larger than the byte budget");
    }
}

#[test]
fn safety_undo_recreates_a_missing_session_index() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    sidebar(&home);
    let rollout = home.join("rollout.jsonl");
    fs::write(&rollout, b"data").unwrap();
    let db = home.join("state.db");
    database(&db, &rollout);
    let adapter = SQLiteStorageAdapter::new(&db, BackupStore::new(temp.path().join("backups")))
        .with_codex_home(&home);
    let deleted = adapter.delete_local(&session());
    assert_eq!(deleted.status, DeleteStatus::LocalDeleted);
    fs::remove_file(home.join("session_index.jsonl")).unwrap();
    let restored = adapter.undo(deleted.undo_token.as_deref().unwrap());
    assert_eq!(
        restored.status,
        DeleteStatus::Undone,
        "{}",
        restored.message
    );
    assert!(
        home.join("session_index.jsonl").is_file(),
        "Undone requires restored index"
    );
    assert!(
        fs::read_to_string(home.join("session_index.jsonl"))
            .unwrap()
            .contains("\"id\":\"t\"")
    );
    assert_eq!(count(&db), 1);
    assert!(rollout.exists());
}

#[test]
fn safety_undo_index_io_failure_is_detected_before_restoring_database() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    sidebar(&home);
    let rollout = home.join("rollout.jsonl");
    fs::write(&rollout, b"data").unwrap();
    let db = home.join("state.db");
    database(&db, &rollout);
    let adapter = SQLiteStorageAdapter::new(&db, BackupStore::new(temp.path().join("backups")))
        .with_codex_home(&home);
    let deleted = adapter.delete_local(&session());
    assert_eq!(deleted.status, DeleteStatus::LocalDeleted);
    fs::remove_file(home.join("session_index.jsonl")).unwrap();
    fs::create_dir(home.join("session_index.jsonl")).unwrap();
    let restored = adapter.undo(deleted.undo_token.as_deref().unwrap());
    assert_eq!(
        restored.status,
        DeleteStatus::Failed,
        "{}",
        restored.message
    );
    assert!(restored.undo_token.is_some());
    assert_eq!(count(&db), 0);
    assert!(!rollout.exists());
}

#[test]
fn safety_corrupt_backup_structure_never_reports_undone_or_restores_rows() {
    for corruption in [
        json!(null),
        json!({}),
        json!({"threads":[]}),
        json!({"threads":[],"__sidebar":{"thread_id":"t","global_state":{},"catalog":[]}}),
        json!({"threads":"not an array"}),
        json!({"threads":["not a row"]}),
        json!({"threads":[{}]}),
        json!({"threads":[{"id":{}}]}),
        json!({"__files":[{}]}),
        json!({"__session_index":[3]}),
        json!({"__sidebar":"bad"}),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        sidebar(&home);
        let rollout = home.join("rollout.jsonl");
        fs::write(&rollout, b"data").unwrap();
        let db = home.join("state.db");
        database(&db, &rollout);
        let store = BackupStore::new(temp.path().join("backups"));
        let adapter = SQLiteStorageAdapter::new(&db, store.clone()).with_codex_home(&home);
        let deleted = adapter.delete_local(&session());
        let token = deleted.undo_token.unwrap();
        let mut backup = store.read_backup(&token).unwrap();
        if corruption.is_null() {
            backup = json!({});
        } else {
            backup["tables"] = corruption;
        }
        fs::write(store.path_for(&token), backup.to_string()).unwrap();
        let restored = adapter.undo(&token);
        assert_eq!(
            restored.status,
            DeleteStatus::Failed,
            "{}",
            restored.message
        );
        assert!(restored.undo_token.is_some());
        assert_eq!(count(&db), 0);
        assert!(!rollout.exists());
    }
}

#[test]
fn safety_unsupported_schema_is_a_hard_failure_without_index_cleanup() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    sidebar(&home);
    let db = home.join("unknown.db");
    Connection::open(&db)
        .unwrap()
        .execute_batch("CREATE TABLE unrelated(id TEXT)")
        .unwrap();
    let index = fs::read(home.join("session_index.jsonl")).unwrap();
    let state = fs::read(home.join(".codex-global-state.json")).unwrap();
    let result = delete_local_from_paths(
        [db],
        BackupStore::new(temp.path().join("backups")),
        &session(),
        Some(&home),
    );
    assert_eq!(result.status, DeleteStatus::Failed);
    assert!(result.message.contains("Unsupported"));
    assert_eq!(fs::read(home.join("session_index.jsonl")).unwrap(), index);
    assert_eq!(
        fs::read(home.join(".codex-global-state.json")).unwrap(),
        state
    );
}

#[test]
fn safety_failed_database_transaction_keeps_its_backup_alongside_successful_backups() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    sidebar(&home);
    let small = home.join("small.jsonl");
    let blocked = home.join("blocked.jsonl");
    fs::write(&small, b"ok").unwrap();
    fs::write(&blocked, b"ok").unwrap();
    let a = home.join("a.db");
    let b = home.join("b.db");
    database(&a, &small);
    database(&b, &blocked);
    Connection::open(&b).unwrap().execute_batch("CREATE TRIGGER keep_thread BEFORE DELETE ON threads BEGIN SELECT RAISE(ABORT, 'fixture transaction blocked'); END;").unwrap();
    let store = BackupStore::new(temp.path().join("backups"));
    let result = delete_local_from_paths(
        [a.clone(), b.clone()],
        store.clone(),
        &session(),
        Some(&home),
    );
    assert_eq!(result.status, DeleteStatus::Partial);
    assert!(result.message.contains("fixture transaction blocked"));
    assert!(result.backup_path.is_none());
    let token = result.undo_token.as_deref().unwrap();
    assert!(store.path_for(token).is_file());
    let backups = fs::read_dir(temp.path().join("backups")).unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .collect::<Vec<_>>();
    assert_eq!(backups.len(), 2);
    for path in backups {
        assert!(result.message.contains(path.to_string_lossy().as_ref()));
    }
    assert_eq!(count(&a), 0);
    assert_eq!(count(&b), 1);
    assert!(blocked.exists());
    let undo = SQLiteStorageAdapter::new(&a, store)
        .with_allowed_db_paths([b.clone()]).with_codex_home(&home).undo(token);
    assert_eq!(undo.status, DeleteStatus::Undone, "{}", undo.message);
    assert_eq!((count(&a), count(&b)), (1, 1));
    assert_eq!(fs::read(&small).unwrap(), b"ok");

}

#[test]
fn safety_session_index_only_backups_remain_undoable_for_legacy_and_v2() {
    for legacy in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        fs::create_dir(&home).unwrap();
        let db = home.join("state.db");
        Connection::open(&db)
            .unwrap()
            .execute_batch("CREATE TABLE threads(id TEXT PRIMARY KEY,title TEXT,rollout_path TEXT)")
            .unwrap();
        let store = BackupStore::new(temp.path().join("backups"));
        let token = store
            .write_backup(
                "t",
                &db,
                json!({"__session_index":["{\"id\":\"t\",\"thread_name\":\"fixture\"}"]}),
            )
            .unwrap();
        if legacy {
            let mut backup = store.read_backup(&token).unwrap();
            backup.as_object_mut().unwrap().remove("version");
            fs::write(store.path_for(&token), backup.to_string()).unwrap();
        }
        let adapter = SQLiteStorageAdapter::new(&db, store).with_codex_home(&home);
        for _ in 0..2 {
            let result = adapter.undo(&token);
            assert_eq!(result.status, DeleteStatus::Undone, "{}", result.message);
            let restored = fs::read_to_string(home.join("session_index.jsonl")).unwrap();
            assert_eq!(restored.matches("\"id\":\"t\"").count(), 1);
        }
    }
}

#[test]
fn safety_grouped_undo_validates_every_manifest_before_restoring_any_rows() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    sidebar(&home);
    let a_file = home.join("a.jsonl");
    let b_file = home.join("b.jsonl");
    fs::write(&a_file, b"ok").unwrap();
    fs::write(&b_file, b"ok").unwrap();
    let a = home.join("a.db");
    let b = home.join("b.db");
    database(&a, &a_file);
    database(&b, &b_file);
    let store = BackupStore::new(temp.path().join("backups"));
    let result = delete_local_from_paths(
        [a.clone(), b.clone()],
        store.clone(),
        &session(),
        Some(&home),
    );
    assert_eq!(result.status, DeleteStatus::LocalDeleted);
    let token = result.undo_token.unwrap();
    let tokens: Vec<String> = serde_json::from_str(&token).unwrap();
    let mut corrupt = store.read_backup(&tokens[1]).unwrap();
    corrupt["tables"] = json!({"threads":"bad"});
    fs::write(store.path_for(&tokens[1]), corrupt.to_string()).unwrap();
    let restored = SQLiteStorageAdapter::new(&a, store)
        .with_allowed_db_paths([b.clone()])
        .with_codex_home(&home)
        .undo(&token);
    assert_eq!(restored.status, DeleteStatus::Failed);
    assert_eq!(restored.undo_token, Some(token));
    assert_eq!(count(&a), 0);
    assert_eq!(count(&b), 0);
    assert!(!a_file.exists());
    assert!(!b_file.exists());
}

#[test]
fn manual_delete_rechecks_wal_rows_after_backup_and_refuses_untracked_side_effects() {
    for mode in ["wal", "ignore", "cascade"] {
        let root = tempfile::tempdir().unwrap();
        let db = root.path().join("state_5.sqlite");
        let path = root.path().join("rollout.jsonl");
        fs::write(&path, "fixture\n").unwrap();
        database(&db, &path);
        let writer = Connection::open(&db).unwrap();
        writer
            .execute_batch(
                "PRAGMA journal_mode=WAL;
            CREATE TABLE thread_goals(thread_id TEXT, goal TEXT);
            CREATE TABLE extra(id TEXT REFERENCES threads(id) ON DELETE CASCADE);
            INSERT INTO extra VALUES('t');",
            )
            .unwrap();
        if mode == "wal" {
            writer
                .execute_batch(
                    "BEGIN IMMEDIATE; UPDATE threads SET title='newer';
                INSERT INTO thread_goals VALUES('t','newer');",
                )
                .unwrap();
        } else if mode == "ignore" {
            writer
                .execute_batch(
                    "CREATE TRIGGER keep BEFORE DELETE ON threads BEGIN SELECT RAISE(IGNORE); END;",
                )
                .unwrap();
        }
        let backups = root.path().join("backups");
        let adapter = SQLiteStorageAdapter::new(&db, BackupStore::new(&backups));
        let result = thread::scope(|scope| {
            let worker = scope.spawn(|| adapter.delete_local(&session()));
            if mode == "wal" {
                let deadline = Instant::now() + Duration::from_secs(3);
                while !worker.is_finished() && Instant::now() < deadline {
                    if fs::read_dir(&backups).is_ok_and(|files| {
                        files
                            .flatten()
                            .any(|file| file.path().extension().is_some_and(|ext| ext == "json"))
                    }) {
                        break;
                    }
                    thread::sleep(Duration::from_millis(5));
                }
                writer.execute_batch("COMMIT").unwrap();
            }
            worker.join().unwrap()
        });
        assert_eq!(result.status, DeleteStatus::Failed, "{}", result.message);
        assert!(result.undo_token.is_none());
        assert!(result.backup_path.is_some(), "{}", result.message);
        assert_eq!(count(&db), 1);
        assert!(path.exists());
        assert_eq!(
            writer
                .query_row("SELECT count(*) FROM extra", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            1
        );
        if mode == "wal" {
            assert!(
                result.message.contains("changed after backup"),
                "{}",
                result.message
            );
            assert_eq!(
                writer
                    .query_row("SELECT goal FROM thread_goals", [], |r| r
                        .get::<_, String>(0))
                    .unwrap(),
                "newer"
            );
        }
    }
}

#[test]
fn undo_retries_partial_restore_verifies_ignored_inserts_and_roundtrips_blobs() {
    let root = tempfile::tempdir().unwrap();
    let db = root.path().join("state_5.sqlite");
    let dir = root.path().join("sessions");
    fs::create_dir(&dir).unwrap();
    let path = dir.join("rollout.jsonl");
    fs::write(&path, "fixture\n").unwrap();
    database(&db, &path);
    let con = Connection::open(&db).unwrap();
    con.execute_batch(
        "ALTER TABLE threads ADD COLUMN payload BLOB;
        UPDATE threads SET payload=x'00FF42';
        CREATE TABLE thread_goals(thread_id TEXT, goal TEXT);
        INSERT INTO thread_goals VALUES('t','same'),('t','same')",
    )
    .unwrap();
    let adapter = SQLiteStorageAdapter::new(&db, BackupStore::new(root.path().join("backups")));
    let deleted = adapter.delete_local(&session());
    let token = deleted.undo_token.as_deref().unwrap();
    con.execute_batch(
        "CREATE TRIGGER keep BEFORE INSERT ON threads BEGIN SELECT RAISE(IGNORE); END;",
    )
    .unwrap();
    assert_eq!(adapter.undo(token).status, DeleteStatus::Failed);
    assert_eq!(count(&db), 0);
    con.execute_batch("DROP TRIGGER keep").unwrap();
    fs::remove_dir(&dir).unwrap();
    fs::write(&dir, "blocked").unwrap();
    assert_eq!(adapter.undo(token).status, DeleteStatus::Failed);
    fs::remove_file(&dir).unwrap();
    for _ in 0..2 {
        let result = adapter.undo(token);
        assert_eq!(result.status, DeleteStatus::Undone, "{}", result.message);
        assert_eq!(fs::read(&path).unwrap(), b"fixture\n");
        assert_eq!(
            con.query_row(
                "SELECT typeof(payload) || hex(payload) FROM threads",
                [],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
            "blob00FF42"
        );
        assert_eq!(
            con.query_row("SELECT count(*) FROM thread_goals", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            2
        );
    }
}

#[test]
fn manual_delete_rejects_shared_or_misowned_rollouts_even_in_another_database() {
    for second in ["same", "other", "wrong", "unreadable", "not-a-rollout"] {
        let root = tempfile::tempdir().unwrap();
        let home = root.path();
        let db = home.join("state_5.sqlite");
        let path = home.join(if second == "not-a-rollout" {
            "other.txt"
        } else {
            "rollout.jsonl"
        });
        let owner = if second == "wrong" {
            "someone-else"
        } else {
            "t"
        };
        fs::write(
            &path,
            json!({"type":"session_meta","payload":{"id":owner}}).to_string(),
        )
        .unwrap();
        database(&db, &path);
        if second == "same" {
            Connection::open(&db)
                .unwrap()
                .execute(
                    "INSERT INTO threads(id,title,rollout_path) VALUES('other','other',?1)",
                    [path.to_str().unwrap()],
                )
                .unwrap();
        } else if matches!(second, "other" | "unreadable") {
            fs::create_dir(home.join("sqlite")).unwrap();
            let copy = home.join("sqlite/independent-backup.sqlite");
            if second == "other" {
                database(&copy, &path);
            } else {
                fs::write(copy, "unreadable database").unwrap();
            }
        }
        let store = BackupStore::new(home.join("backups"));
        let result = delete_local_from_paths(
            codex_plus_core::codex_sqlite::codex_session_db_paths_from_home(home),
            store,
            &session(),
            Some(home),
        );
        assert_eq!(result.status, DeleteStatus::Failed, "{}", result.message);
        assert!(result.undo_token.is_none());
        assert!(path.exists());
        assert_eq!(count(&db), if second == "same" { 2 } else { 1 });
    }
}

#[test]
fn manual_delete_and_undo_defer_to_a_native_writer_and_preserve_its_append() {
    use std::io::Write;

    let root = tempfile::tempdir().unwrap();
    let home = root.path();
    let db = home.join("state_5.sqlite");
    let rollout = home.join("rollout-t.jsonl");
    fs::write(&rollout, b"before\n").unwrap();
    database(&db, &rollout);
    let locks = home.join("thread-writer-locks");
    fs::create_dir(&locks).unwrap();
    fs::File::create(locks.join(".coordination.lock")).unwrap();
    let lock = fs::File::create(locks.join("t.lock")).unwrap();
    lock.try_lock().unwrap();
    let mut writer = fs::OpenOptions::new().append(true).open(&rollout).unwrap();
    let adapter = SQLiteStorageAdapter::new(&db, BackupStore::new(home.join("backups")))
        .with_codex_home(home);
    let request = SessionRef::new("local:t", "fixture").unwrap();
    let blocked = adapter.delete_local(&request);
    // 注入端靠这个状态改走 Codex 自己的删除（#4012）。
    assert_eq!(serde_json::to_value(&blocked.status).unwrap(), "writer_busy");
    assert!(blocked.undo_token.is_none());
    assert_eq!(count(&db), 1);
    writer.write_all(b"after\n").unwrap();
    writer.sync_all().unwrap();
    drop(writer);
    lock.unlock().unwrap();
    assert_eq!(fs::read(&rollout).unwrap(), b"before\nafter\n");

    let deleted = adapter.delete_local(&request);
    assert_eq!(
        deleted.status,
        DeleteStatus::LocalDeleted,
        "{}",
        deleted.message
    );
    let token = deleted.undo_token.unwrap();
    lock.try_lock().unwrap();
    assert_eq!(adapter.undo(&token).status, DeleteStatus::Failed);
    assert_eq!(count(&db), 0);
    assert!(!rollout.exists());
    lock.unlock().unwrap();
    assert_eq!(adapter.undo(&token).status, DeleteStatus::Undone);
    assert_eq!(fs::read(&rollout).unwrap(), b"before\nafter\n");
}

#[test]
fn explicit_managed_delete_checks_stale_shared_references_after_archive_or_compression() {
    for compressed in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let home = root.path();
        let db = home.join("state_5.sqlite");
        let copy = home.join("sqlite/extra.db");
        fs::create_dir(home.join("sqlite")).unwrap();
        fs::create_dir(home.join("archived_sessions")).unwrap();
        let name = "rollout-2026-12-26T00-00-00-019e1f2a-aaaa-7bbb-8ccc-0123456789ab.jsonl";
        let old = home.join("sessions").join(name);
        let mut archived = home.join("archived_sessions").join(name);
        let body = json!({"type":"session_meta","payload":{"id":"t"}}).to_string();
        let bytes = if compressed {
            archived.set_extension("jsonl.zst");
            zstd::encode_all(body.as_bytes(), 1).unwrap()
        } else {
            body.into_bytes()
        };
        fs::write(&archived, &bytes).unwrap();
        database(&db, &archived);
        database(&copy, &old);
        let adapter = SQLiteStorageAdapter::new(&db, BackupStore::new(home.join("backups")))
            .with_codex_home(home);
        let refused = adapter.delete_local(&session());
        assert_eq!(refused.status, DeleteStatus::Failed, "{}", refused.message);
        assert!(
            refused.message.contains("referenced"),
            "{}",
            refused.message
        );
        assert_eq!((count(&db), count(&copy)), (1, 1));
        assert_eq!(fs::read(&archived).unwrap(), bytes);
    }
}

#[test]
fn headerless_legacy_rollout_compression_alias_roundtrips_with_the_same_token() {
    for compressed in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let home = root.path();
        let db = home.join("state_5.sqlite");
        let plain = home.join("rollout-legacy.jsonl");
        let zst = home.join("rollout-legacy.jsonl.zst");
        let body = br#"{"type":"response_item","payload":{"type":"message"}}"#;
        let (recorded, actual, bytes) = if compressed {
            (&plain, &zst, zstd::encode_all(&body[..], 1).unwrap())
        } else {
            (&zst, &plain, body.to_vec())
        };
        database(&db, recorded);
        fs::write(actual, &bytes).unwrap();
        let adapter = SQLiteStorageAdapter::new(&db, BackupStore::new(home.join("backups")))
            .with_codex_home(home);
        let deleted = adapter.delete_local(&session());
        assert_eq!(
            deleted.status,
            DeleteStatus::LocalDeleted,
            "{}",
            deleted.message
        );
        assert!(!actual.exists());
        for _ in 0..2 {
            let undo = adapter.undo(deleted.undo_token.as_deref().unwrap());
            assert_eq!(undo.status, DeleteStatus::Undone, "{}", undo.message);
            assert_eq!(fs::read(actual).unwrap(), bytes);
            assert!(!recorded.exists());
            assert_eq!(thread_row(&db).2, recorded.to_string_lossy());
        }
    }
}

#[test]
fn automation_and_inbox_share_one_undo_with_mixed_split_or_absent_primary_rows() {
    for mode in [
        "mixed",
        "split",
        "automation-only",
        "inbox-only",
        "mixed-empty",
    ] {
        let root = tempfile::tempdir().unwrap();
        let home = root.path();
        let main = home.join("state_5.sqlite");
        let rollout = home.join("sessions/rollout-t.jsonl");
        fs::create_dir(home.join("sessions")).unwrap();
        fs::create_dir(home.join("sqlite")).unwrap();
        let body = json!({"type":"session_meta","payload":{"id":"t"}}).to_string();
        fs::write(&rollout, &body).unwrap();
        database(&main, &rollout);
        let has_thread = matches!(mode, "mixed" | "split" | "inbox-only");
        if !has_thread {
            Connection::open(&main)
                .unwrap()
                .execute("DELETE FROM threads", [])
                .unwrap();
        }
        let secondary = if mode.starts_with("mixed") {
            main.clone()
        } else {
            home.join("sqlite/codex-dev.db")
        };
        let db = Connection::open(&secondary).unwrap();
        if mode != "inbox-only" {
            let parent = if mode == "mixed" {
                "REFERENCES threads(id)"
            } else {
                ""
            };
            db.execute_batch(&format!(
                "CREATE TABLE automation_runs(thread_id TEXT PRIMARY KEY {parent}, thread_title TEXT);
                 INSERT INTO automation_runs VALUES ('t','Auto');
                 CREATE TABLE inbox_items(thread_id TEXT REFERENCES automation_runs(thread_id));"
            )).unwrap();
        } else {
            db.execute_batch("CREATE TABLE inbox_items(thread_id TEXT)")
                .unwrap();
        }
        db.execute("INSERT INTO inbox_items VALUES ('t')", [])
            .unwrap();
        let paths = codex_plus_core::codex_sqlite::writable_session_db_paths_from_home(home);
        let store = BackupStore::new(home.join("backups"));
        let deleted = delete_local_from_paths(paths.clone(), store.clone(), &session(), Some(home));
        assert_eq!(
            deleted.status,
            DeleteStatus::LocalDeleted,
            "{mode}: {}",
            deleted.message
        );
        let rows = |table: &str| {
            db.query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap()
        };
        assert_eq!(count(&main), 0);
        assert!(!rollout.exists(), "{mode}");
        assert_eq!(rows("inbox_items"), 0);
        if mode != "inbox-only" {
            assert_eq!(rows("automation_runs"), 0);
        }
        let adapter = SQLiteStorageAdapter::new(&main, store)
            .with_allowed_db_paths(paths)
            .with_codex_home(home);
        let undo = adapter.undo(deleted.undo_token.as_deref().unwrap());
        assert_eq!(
            undo.status,
            DeleteStatus::Undone,
            "{mode}: {}",
            undo.message
        );
        assert_eq!(fs::read_to_string(&rollout).unwrap(), body);
        assert_eq!(count(&main), i64::from(has_thread));
        assert_eq!(rows("inbox_items"), 1);
        if mode != "inbox-only" {
            assert_eq!(rows("automation_runs"), 1);
        }
    }
}

#[test]
fn archived_rollout_and_native_paging_are_deleted_and_restored_without_scanned_cache() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path();
    let db = home.join("state_5.sqlite");
    let old = home.join("sessions/rollout-t.jsonl");
    let archived = home.join("archived_sessions").join("rollout-t.jsonl.zst");
    fs::create_dir(archived.parent().unwrap()).unwrap();
    let meta = json!({"type":"session_meta","payload":{"id":"t"}}).to_string();
    let bytes = zstd::encode_all(meta.as_bytes(), 1).unwrap();
    database(&db, &old);
    let adapter = SQLiteStorageAdapter::new(&db, BackupStore::new(home.join("backups")))
        .with_codex_home(home);
    // 归档并压缩过的同名分片如果属于另一会话，也不能当作正文已经消失。
    let other = json!({"type":"session_meta","payload":{"id":"other"}}).to_string();
    fs::write(&archived, zstd::encode_all(other.as_bytes(), 1).unwrap()).unwrap();
    let refused = adapter.delete_local(&session());
    assert_eq!(refused.status, DeleteStatus::Failed);
    assert!(refused.undo_token.is_none());
    assert_eq!(count(&db), 1);
    assert!(archived.exists());
    fs::write(&archived, &bytes).unwrap();
    let history = Connection::open(home.join("thread_history_1.sqlite")).unwrap();
    history.execute_batch("CREATE TABLE thread_turns(thread_id TEXT PRIMARY KEY, turn_id TEXT);
        CREATE TABLE thread_items(thread_id TEXT REFERENCES thread_turns(thread_id), item_json TEXT);
        INSERT INTO thread_turns VALUES('t','turn'),('keep','k');
        INSERT INTO thread_items VALUES('t','private'),('keep','keep');").unwrap();
    fs::create_dir(home.join("session-index-repair")).unwrap();
    let cache = Connection::open(home.join("session-index-repair/scan-cache.sqlite")).unwrap();
    cache
        .execute_batch("CREATE TABLE files(path TEXT PRIMARY KEY, stamp TEXT, candidates TEXT)")
        .unwrap();
    cache
        .execute(
            "INSERT INTO files VALUES(?1,'stamp','private')",
            [archived.to_str().unwrap()],
        )
        .unwrap();
    let res = adapter.delete_local(&session());
    assert_eq!(res.status, DeleteStatus::LocalDeleted, "{}", res.message);
    assert!(!archived.exists());
    assert_eq!(
        history
            .query_row(
                "SELECT group_concat(item_json) FROM thread_items",
                [],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
        "keep"
    );
    assert_eq!(
        cache
            .query_row("SELECT count(*) FROM files", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        0
    );
    let undo = adapter.undo(res.undo_token.as_deref().unwrap());
    assert_eq!(undo.status, DeleteStatus::Undone, "{}", undo.message);
    assert_eq!(fs::read(&archived).unwrap(), bytes);
    assert_eq!(
        history
            .query_row("SELECT count(*) FROM thread_items", [], |r| r
                .get::<_, i64>(0))
            .unwrap(),
        2
    );
}

#[test]
fn native_history_failure_is_retryable_before_primary_deletion_even_without_sidebar() {
    for failure in ["trigger", "foreign-key"] {
        let root = tempfile::tempdir().unwrap();
        let home = root.path();
        let db = home.join("state_5.sqlite");
        let rollout = home.join("rollout-t.jsonl");
        database(&db, &rollout);
        fs::write(&rollout, "original").unwrap();
        let history = Connection::open(home.join("thread_history_1.sqlite")).unwrap();
        history.execute_batch(
            "CREATE TABLE thread_turns(thread_id TEXT PRIMARY KEY, turn_id TEXT);
             CREATE TABLE thread_items(thread_id TEXT REFERENCES thread_turns(thread_id), item_json TEXT);
             INSERT INTO thread_turns VALUES ('t','turn');
             INSERT INTO thread_items VALUES ('t','body');",
        ).unwrap();
        let (block, unblock) = if failure == "trigger" {
            (
                "CREATE TRIGGER hold BEFORE DELETE ON thread_items BEGIN SELECT RAISE(ABORT,'busy'); END;",
                "DROP TRIGGER hold",
            )
        } else {
            (
                "CREATE TABLE hold(thread_id TEXT REFERENCES thread_turns(thread_id));
                 INSERT INTO hold VALUES ('t')",
                "DROP TABLE hold",
            )
        };
        history.execute_batch(block).unwrap();
        let adapter = SQLiteStorageAdapter::new(&db, BackupStore::new(home.join("backups")))
            .with_codex_home(home);
        let failed = adapter.delete_local(&session());
        assert_eq!(failed.status, DeleteStatus::Failed, "{}", failed.message);
        assert!(failed.undo_token.is_none());
        assert_eq!(count(&db), 1);
        assert!(rollout.exists());
        let items = || {
            history
                .query_row("SELECT count(*) FROM thread_items", [], |row| {
                    row.get::<_, i64>(0)
                })
                .unwrap()
        };
        assert_eq!(items(), 1);
        history.execute_batch(unblock).unwrap();
        let retried = adapter.delete_local(&session());
        assert_eq!(
            retried.status,
            DeleteStatus::LocalDeleted,
            "{}",
            retried.message
        );
        assert_eq!(count(&db), 0);
        assert_eq!(items(), 0);
        assert!(!rollout.exists());

        Connection::open(&db)
            .unwrap()
            .execute_batch(
                "ALTER TABLE threads ADD COLUMN recency_at INTEGER;
             ALTER TABLE threads ADD COLUMN history_mode TEXT NOT NULL DEFAULT 'legacy';",
            )
            .unwrap();
        history
            .execute_batch("ALTER TABLE thread_items ADD COLUMN next_id TEXT")
            .unwrap();
        let token = retried.undo_token.unwrap();
        for _ in 0..2 {
            let undo = adapter.undo(&token);
            assert_eq!(undo.status, DeleteStatus::Undone, "{}", undo.message);
            assert_eq!(items(), 1);
            assert_eq!(fs::read_to_string(&rollout).unwrap(), "original");
            let current = Connection::open(&db).unwrap();
            let restored: bool = current
                .query_row(
                    "SELECT recency_at IS NULL AND history_mode='legacy' FROM threads WHERE id='t'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert!(restored);
        }
        history
            .execute("UPDATE thread_items SET item_json='newer'", [])
            .unwrap();
        assert_eq!(adapter.undo(&token).status, DeleteStatus::Failed);
        let body: String = history
            .query_row("SELECT item_json FROM thread_items", [], |row| row.get(0))
            .unwrap();
        assert_eq!(body, "newer");
    }
}

#[test]
fn missing_recorded_leaf_never_substitutes_a_different_physical_history_segment() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path();
    let db = home.join("state_5.sqlite");
    let early = home.join("sessions/rollout-019e1f2a-bbbb-7bbb-8ccc-0123456789ab.jsonl");
    let leaf = home.join("sessions/rollout-019e1f2a-cccc-7bbb-8ccc-0123456789ab.jsonl");
    fs::create_dir(home.join("sessions")).unwrap();
    let first = json!({"type":"session_meta","payload":{"id":"t"}}).to_string();
    fs::write(&early, &first).unwrap();
    database(&db, &leaf);
    let adapter = SQLiteStorageAdapter::new(&db, BackupStore::new(home.join("backups")))
        .with_codex_home(home);
    let deleted = adapter.delete_local(&session());
    assert_eq!(
        deleted.status,
        DeleteStatus::LocalDeleted,
        "{}",
        deleted.message
    );
    assert_eq!(fs::read_to_string(&early).unwrap(), first);
    let undone = adapter.undo(deleted.undo_token.as_deref().unwrap());
    assert_eq!(undone.status, DeleteStatus::Undone, "{}", undone.message);
    assert_eq!(thread_row(&db).2, leaf.to_string_lossy());
    assert!(!leaf.exists());
}

#[test]
fn long_rollout_headers_protect_history_bases_in_plain_and_compressed_forks() {
    let parent_id = "019e1f2a-aaaa-7bbb-8ccc-0123456789ab";
    let child_id = "019e1f2a-bbbb-7bbb-8ccc-0123456789ab";
    for (length, compressed) in [
        (1_050_000, false),
        (1_050_000, true),
        (16 * 1024 * 1024, true),
    ] {
        let root = tempfile::tempdir().unwrap();
        let home = root.path();
        let db = home.join("state_5.sqlite");
        fs::create_dir(home.join("sessions")).unwrap();
        let parent = home.join(format!("sessions/rollout-{parent_id}.jsonl"));
        fs::write(
            &parent,
            json!({"type":"session_meta","payload":{"id":parent_id}}).to_string(),
        )
        .unwrap();
        let mut child = home.join(format!("sessions/rollout-{child_id}.jsonl"));
        let header = json!({"type":"session_meta","payload":{
            "id":child_id, "base_instructions":{"text":"x".repeat(length)},
            "history_base":{"thread_id":parent_id,"end_ordinal_exclusive":2}
        }})
        .to_string();
        if compressed {
            child.set_extension("jsonl.zst");
            fs::write(&child, zstd::encode_all(header.as_bytes(), 1).unwrap()).unwrap();
        } else {
            fs::write(&child, header).unwrap();
        }
        let main = Connection::open(&db).unwrap();
        main.execute_batch(
            "CREATE TABLE threads(id TEXT PRIMARY KEY, title TEXT, rollout_path TEXT)",
        )
        .unwrap();
        for (id, path) in [(parent_id, &parent), (child_id, &child)] {
            main.execute(
                "INSERT INTO threads VALUES (?1,'test',?2)",
                [id, path.to_str().unwrap()],
            )
            .unwrap();
        }
        let adapter = SQLiteStorageAdapter::new(&db, BackupStore::new(home.join("backups")))
            .with_codex_home(home);
        let refused = adapter.delete_local(&SessionRef::new(parent_id, "test").unwrap());
        assert_eq!(refused.status, DeleteStatus::Failed, "{}", refused.message);
        assert!(refused.undo_token.is_none());
        assert_eq!(count(&db), 2);
        assert!(parent.exists() && child.exists());
    }
}

#[test]
fn mixed_name_index_lines_delete_and_restore_in_append_order_and_reject_new_names() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path();
    let db = home.join("state_5.sqlite");
    let rollout = home.join("rollout-t.jsonl");
    database(&db, &rollout);
    fs::write(&rollout, "original").unwrap();
    let index = home.join("session_index.jsonl");
    let kept = concat!(
        "{\"id\":\"ssh:t\",\"thread_name\":\"remote\"}\r\n",
        "{\"id\":\"t\",\"host_id\":\"remote\",\"thread_name\":\"remote\"}\n",
        "{\"id\":\"other\",\"thread_name\":\"other\"}\n",
        "not-json\n",
    );
    let local = concat!(
        "{\"id\":\"t\",\"thread_name\":\"first\",\"updated_at\":\"2026-01-01\"}\n",
        "{\"id\":\"t\",\"thread_name\":\"old format\"}\n",
        "{\"id\":\"t\",\"thread_name\":\"old format\"}\n",
        "{\"id\":\"local:t\",\"thread_name\":\"local alias\"}\n",
        "{\"id\":\"t\",\"thread_name\":\"latest\",\"updated_at\":\"2026-01-02\",\"extra\":true}\n",
    );
    let original = format!("{kept}{local}");
    fs::write(&index, &original).unwrap();
    let adapter = SQLiteStorageAdapter::new(&db, BackupStore::new(home.join("backups")))
        .with_codex_home(home);
    let deleted = adapter.delete_local(&session());
    assert_eq!(
        deleted.status,
        DeleteStatus::LocalDeleted,
        "{}",
        deleted.message
    );
    assert_eq!(fs::read_to_string(&index).unwrap(), kept);
    let token = deleted.undo_token.unwrap();
    fs::write(
        &index,
        format!("{kept}{{\"id\":\"local:t\",\"thread_name\":\"changed\"}}\n"),
    )
    .unwrap();
    assert_eq!(adapter.undo(&token).status, DeleteStatus::Failed);
    assert_eq!(count(&db), 0);
    assert!(!rollout.exists());
    fs::write(&index, kept).unwrap();
    for _ in 0..2 {
        let undo = adapter.undo(&token);
        assert_eq!(undo.status, DeleteStatus::Undone, "{}", undo.message);
        assert_eq!(fs::read_to_string(&index).unwrap(), original);
    }
}

#[test]
fn project_and_owner_maps_follow_only_local_references_through_delete_and_undo() {
    for owner in ["local", "remote", "assignment-only-remote"] {
        let root = tempfile::tempdir().unwrap();
        let home = root.path();
        let db = home.join("state_5.sqlite");
        let rollout = home.join("rollout-t.jsonl");
        database(&db, &rollout);
        fs::write(&rollout, "original").unwrap();
        let state = home.join(".codex-global-state.json");
        let kind = if owner == "local" { "local" } else { "remote" };
        let mut original = json!({
            "thread-project-membership-host-ids":{"t":kind,"local:t":"local"},
            "thread-project-assignments":{
                "t":{"projectKind":kind,"projectId":"p"},
                "local:t":{"projectKind":"local","projectId":"p"}
            },
            "thread-workspace-root-hints":{"t":"/old","local:t":"/here","other":"/other"},
            "electron-owner-value:thread-workspace-root-hints:owner":{
                "t":"/old","local:t":"/here","ssh:t":"/ssh"
            },
            "electron-owner-value:thread-projectless-output-directories:owner":{"t":"/old","local:t":"/here"}
        });
        if owner == "assignment-only-remote" {
            original["thread-project-membership-host-ids"]
                .as_object_mut()
                .unwrap()
                .remove("t");
        }
        fs::write(&state, original.to_string()).unwrap();
        let adapter = SQLiteStorageAdapter::new(&db, BackupStore::new(home.join("backups")))
            .with_codex_home(home);
        let deleted = adapter.delete_local(&session());
        assert_eq!(
            deleted.status,
            DeleteStatus::LocalDeleted,
            "{}",
            deleted.message
        );
        let read =
            || serde_json::from_slice::<serde_json::Value>(&fs::read(&state).unwrap()).unwrap();
        let mut remaining = original.clone();
        for value in remaining.as_object_mut().unwrap().values_mut() {
            let map = value.as_object_mut().unwrap();
            map.remove("local:t");
            if owner == "local" {
                map.remove("t");
            }
        }
        assert_eq!(read(), remaining);
        let token = deleted.undo_token.unwrap();
        if owner == "local" {
            let mut changed = remaining.clone();
            changed["thread-project-membership-host-ids"]["t"] = json!("new-remote");
            fs::write(&state, changed.to_string()).unwrap();
            assert_eq!(adapter.undo(&token).status, DeleteStatus::Failed);
            assert_eq!(read(), changed);
            assert_eq!(count(&db), 0);
            fs::write(&state, remaining.to_string()).unwrap();
        }
        for _ in 0..2 {
            let undo = adapter.undo(&token);
            assert_eq!(undo.status, DeleteStatus::Undone, "{}", undo.message);
            assert_eq!(read(), original);
        }
    }
}

#[test]
fn index_only_deletion_preserves_append_order_and_never_removes_ssh_projections() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path();
    fs::create_dir(home.join("sqlite")).unwrap();
    let catalog = Connection::open(home.join("sqlite/codex-dev.db")).unwrap();
    catalog.execute_batch("CREATE TABLE local_thread_catalog_hosts(host_id TEXT, host_kind TEXT);
        INSERT INTO local_thread_catalog_hosts VALUES('machine','local'),('remote','ssh');
        CREATE TABLE local_thread_catalog(thread_id TEXT, host_id TEXT);
        INSERT INTO local_thread_catalog VALUES('t','machine'),('t','remote'),('ssh-only','remote');").unwrap();
    let state = home.join(".codex-global-state.json");
    let both_hosts = json!({
        "thread-project-membership-host-ids":{"t":"remote"},
        "projectless-thread-ids":["t","local:t"],
        "thread-workspace-root-hints":{"t":"/ssh","local:t":"/local"},
        "electron-persisted-atom-state":{"thread-client-id-v1:t":"remote","thread-client-id-v1:local%3At":"local"}
    });
    fs::write(&state, both_hosts.to_string()).unwrap();
    let current_state =
        || serde_json::from_slice::<serde_json::Value>(&fs::read(&state).unwrap()).unwrap();
    let index = home.join("session_index.jsonl");
    let original = ["Old", "New"]
        .iter()
        .map(|title| {
            format!(
                "{}\n",
                json!({"id":"t","thread_name":title,"updated_at":"2026-10-17T00:00:00Z"})
            )
        })
        .collect::<String>();
    fs::write(&index, &original).unwrap();
    let store = BackupStore::new(home.join("backups"));
    let path = home.join("state_5.sqlite");
    let copy = home.join("sqlite/independent-backup.sqlite");
    database(&copy, &home.join("unrelated.jsonl"));
    let deleted = delete_local_from_paths(
        [copy.clone(), path.clone()],
        store.clone(),
        &session(),
        Some(home),
    );
    assert_eq!(
        deleted.status,
        DeleteStatus::LocalDeleted,
        "{}",
        deleted.message
    );
    assert_eq!(count(&copy), 1);
    assert_eq!(fs::read_to_string(&index).unwrap(), "");
    assert_eq!(
        current_state(),
        json!({
            "thread-project-membership-host-ids":{"t":"remote"},
            "projectless-thread-ids":["t"],
            "thread-workspace-root-hints":{"t":"/ssh"},
            "electron-persisted-atom-state":{"thread-client-id-v1:t":"remote"}
        })
    );
    let count = || {
        catalog
            .query_row("SELECT count(*) FROM local_thread_catalog", [], |r| {
                r.get::<_, i64>(0)
            })
            .unwrap()
    };
    assert_eq!(count(), 2);
    let ssh = SessionRef::new("ssh-only", "ssh").unwrap();
    assert_eq!(
        delete_local_from_paths([path.clone()], store.clone(), &ssh, Some(home)).status,
        DeleteStatus::Failed
    );
    assert_eq!(count(), 2);
    let adapter = SQLiteStorageAdapter::new(&path, store).with_codex_home(home);
    for _ in 0..2 {
        let result = adapter.undo(deleted.undo_token.as_deref().unwrap());
        assert_eq!(result.status, DeleteStatus::Undone, "{}", result.message);
        assert_eq!(fs::read_to_string(&index).unwrap(), original);
        assert_eq!(count(), 3);
        assert_eq!(current_state(), both_hosts);
    }
}

#[test]
fn sidebar_delete_and_restore_interruptions_can_retry_after_the_primary_commits() {
    for fail_delete in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let home = root.path();
        sidebar(home);
        fs::create_dir(home.join("sqlite")).unwrap();
        let catalog = Connection::open(home.join("sqlite/codex-dev.db")).unwrap();
        catalog
            .execute_batch(
                "CREATE TABLE local_thread_catalog(thread_id TEXT PRIMARY KEY, title TEXT);
             INSERT INTO local_thread_catalog VALUES('t','cached')",
            )
            .unwrap();
        let row_count = || {
            catalog.query_row(
            "SELECT count(*) FROM local_thread_catalog WHERE thread_id='t' AND title='cached'",
            [], |r| r.get::<_, i64>(0),
        ).unwrap()
        };
        let db = home.join("state_5.sqlite");
        let rollout = home.join("rollout.jsonl");
        fs::write(&rollout, b"fixture").unwrap();
        database(&db, &rollout);
        let adapter = SQLiteStorageAdapter::new(&db, BackupStore::new(home.join("backups")))
            .with_codex_home(home);
        if fail_delete {
            catalog
                .execute_batch(
                    "CREATE TRIGGER block BEFORE DELETE ON local_thread_catalog
                 BEGIN SELECT RAISE(ABORT, 'blocked'); END",
                )
                .unwrap();
        }
        let deleted = adapter.delete_local(&session());
        let token = deleted.undo_token.as_deref().unwrap();
        assert_eq!(count(&db), 0);
        assert!(!rollout.exists());
        if fail_delete {
            assert_eq!(deleted.status, DeleteStatus::Partial, "{}", deleted.message);
            assert_eq!(row_count(), 1);
        } else {
            assert_eq!(
                deleted.status,
                DeleteStatus::LocalDeleted,
                "{}",
                deleted.message
            );
            catalog
                .execute_batch(
                    "CREATE TRIGGER block BEFORE INSERT ON local_thread_catalog
                 BEGIN SELECT RAISE(IGNORE); END",
                )
                .unwrap();
            let first = adapter.undo(token);
            assert_eq!(first.status, DeleteStatus::Failed, "{}", first.message);
            assert_eq!(first.undo_token.as_deref(), Some(token));
            assert_eq!(count(&db), 1);
            assert_eq!(row_count(), 0);
        }
        catalog.execute_batch("DROP TRIGGER block").unwrap();
        let restored = adapter.undo(token);
        assert_eq!(
            restored.status,
            DeleteStatus::Undone,
            "{}",
            restored.message
        );
        assert_eq!(count(&db), 1);
        assert_eq!(row_count(), 1);
        assert_eq!(fs::read(&rollout).unwrap(), b"fixture");
        assert_eq!(
            fs::read_to_string(home.join("session_index.jsonl"))
                .unwrap()
                .lines()
                .count(),
            1
        );
    }
}

#[test]
fn external_history_base_reference_in_another_db_protects_the_entire_session() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path();
    fs::create_dir(home.join("sqlite")).unwrap();
    let base_id = "00000000-0000-4000-8000-000000000001";
    let fork_id = "00000000-0000-4000-8000-000000000002";
    let db = home.join("state_5.sqlite");
    let copy = home.join("sqlite/state_5.sqlite");
    for (database_path, file, id, base) in [
        (&db, "base.jsonl", base_id, None),
        (&copy, "fork.jsonl", fork_id, Some(base_id)),
    ] {
        let path = home.join(file);
        fs::write(
            &path,
            json!({"type":"session_meta","payload":{
                "id":id, "history_base":{"thread_id":base},
            }})
            .to_string(),
        )
        .unwrap();
        database(database_path, &path);
        Connection::open(database_path)
            .unwrap()
            .execute("UPDATE threads SET id=?1", [id])
            .unwrap();
    }
    let result = delete_local_from_paths(
        [db.clone(), copy.clone()],
        BackupStore::new(home.join("backups")),
        &SessionRef::new(base_id, "fixture").unwrap(),
        Some(home),
    );
    assert_eq!(result.status, DeleteStatus::Failed, "{}", result.message);
    assert!(result.message.contains(fork_id));
    assert!(result.undo_token.is_none());
    assert_eq!((count(&db), count(&copy)), (1, 1));
    assert!(home.join("base.jsonl").exists());
}

#[test]
fn grouped_undo_restores_parent_and_child_with_shared_foreign_keys_once() {
    let temp = tempfile::tempdir().unwrap();
    let db_path = temp.path().join("state_5.sqlite");
    fs::create_dir(temp.path().join("sqlite")).unwrap();
    let catalog = Connection::open(temp.path().join("sqlite/codex-dev.db")).unwrap();
    catalog
        .execute_batch(
            "CREATE TABLE local_thread_catalog(thread_id TEXT PRIMARY KEY, title TEXT);
         INSERT INTO local_thread_catalog VALUES ('parent','P'),('child','C')",
        )
        .unwrap();
    let db = Connection::open(&db_path).unwrap();
    db.execute_batch(
        "CREATE TABLE threads(id TEXT PRIMARY KEY,title TEXT,rollout_path TEXT);
         INSERT INTO threads VALUES ('parent','P','rollout.jsonl'),('child','C','');
         CREATE TABLE thread_spawn_edges(
            parent_thread_id TEXT REFERENCES threads(id),
            child_thread_id TEXT REFERENCES threads(id),
            status TEXT, PRIMARY KEY(parent_thread_id,child_thread_id));
         INSERT INTO thread_spawn_edges VALUES('parent','child','done');
         CREATE TRIGGER check_endpoints BEFORE INSERT ON thread_spawn_edges
         WHEN (SELECT count(*) FROM threads) <> 2
         BEGIN SELECT RAISE(ABORT,'missing endpoint'); END",
    )
    .unwrap();
    let rollout = temp.path().join("rollout.jsonl");
    fs::write(&rollout, b"fixture").unwrap();
    let adapter = SQLiteStorageAdapter::new(db_path, BackupStore::new(temp.path().join("backups")))
        .with_codex_home(temp.path());
    let mut tokens = Vec::new();
    for id in ["parent", "child"] {
        let result = adapter.delete_local(&SessionRef::new(id, id).unwrap());
        assert_eq!(
            result.status,
            DeleteStatus::LocalDeleted,
            "{}",
            result.message
        );
        tokens.push(result.undo_token.unwrap());
    }
    let token = json!(tokens).to_string();
    catalog
        .execute_batch(
            "CREATE TRIGGER interrupt BEFORE INSERT ON local_thread_catalog
         WHEN NEW.thread_id='child' BEGIN SELECT RAISE(IGNORE); END",
        )
        .unwrap();
    let first = adapter.undo(&token);
    assert_eq!(first.status, DeleteStatus::Failed, "{}", first.message);
    assert_eq!(first.undo_token.as_deref(), Some(token.as_str()));
    assert_eq!(
        db.query_row("SELECT count(*) FROM threads", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        2
    );
    assert_eq!(fs::read(&rollout).unwrap(), b"fixture");
    assert_eq!(
        catalog
            .query_row("SELECT count(*) FROM local_thread_catalog", [], |r| r
                .get::<_, i64>(0))
            .unwrap(),
        1
    );
    catalog.execute_batch("DROP TRIGGER interrupt").unwrap();
    db.execute_batch("UPDATE thread_spawn_edges SET status='newer'")
        .unwrap();
    let conflict = adapter.undo(&token);
    assert_eq!(conflict.status, DeleteStatus::Failed);
    assert!(
        conflict.message.contains("restore conflict"),
        "{}",
        conflict.message
    );
    assert_eq!(
        db.query_row("SELECT status FROM thread_spawn_edges", [], |r| r
            .get::<_, String>(0))
            .unwrap(),
        "newer"
    );
    db.execute_batch("UPDATE thread_spawn_edges SET status='done'")
        .unwrap();
    for _ in 0..2 {
        let restored = adapter.undo(&token);
        assert_eq!(
            restored.status,
            DeleteStatus::Undone,
            "{}",
            restored.message
        );
        assert_eq!(
            db.query_row("SELECT count(*) FROM threads", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            2
        );
        assert_eq!(
            db.query_row("SELECT count(*) FROM thread_spawn_edges", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            1
        );
        assert_eq!(
            catalog
                .query_row("SELECT count(*) FROM local_thread_catalog", [], |r| r
                    .get::<_, i64>(0))
                .unwrap(),
            2
        );
    }
}

#[test]
fn ignored_generic_and_automation_deletes_keep_rows_and_only_return_a_backup_path() {
    for (schema, primary, related) in [
        (
            "CREATE TABLE sessions(id TEXT PRIMARY KEY, title TEXT);
          CREATE TABLE messages(session_id TEXT, body BLOB);
          INSERT INTO sessions VALUES ('t','T');
          INSERT INTO messages VALUES ('t',x'FF')",
            "sessions",
            "messages",
        ),
        (
            "CREATE TABLE automation_runs(thread_id TEXT PRIMARY KEY, thread_title TEXT);
          CREATE TABLE inbox_items(thread_id TEXT, title TEXT);
          INSERT INTO automation_runs VALUES ('t','T');
          INSERT INTO inbox_items VALUES ('t','inbox')",
            "automation_runs",
            "inbox_items",
        ),
    ] {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("state_5.sqlite");
        let db = Connection::open(&path).unwrap();
        db.execute_batch(schema).unwrap();
        db.execute_batch(&format!(
            "CREATE TRIGGER reject BEFORE DELETE ON {primary}
            BEGIN SELECT RAISE(IGNORE); END"
        ))
        .unwrap();
        let adapter =
            SQLiteStorageAdapter::new(path, BackupStore::new(root.path().join("backups")));
        let result = adapter.delete_local(&session());
        assert_eq!(result.status, DeleteStatus::Failed);
        assert!(result.undo_token.is_none());
        assert!(result.backup_path.is_some());
        for table in [primary, related] {
            assert_eq!(
                db.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r
                    .get::<_, i64>(0))
                    .unwrap(),
                1
            );
        }
        db.execute_batch("DROP TRIGGER reject").unwrap();
        let result = adapter.delete_local(&session());
        let token = result.undo_token.unwrap();
        assert_eq!(adapter.undo(&token).status, DeleteStatus::Undone);
        if related == "messages" {
            assert!(
                db.query_row(
                    "SELECT typeof(body)='blob' AND hex(body)='FF' FROM messages",
                    [],
                    |r| r.get::<_, bool>(0)
                )
                .unwrap()
            );
        }
    }
}

#[test]
fn manual_undo_preserves_newer_sidebar_and_index_entries_until_the_conflict_is_resolved() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path();
    sidebar(home);
    let index = home.join("session_index.jsonl");
    let original = fs::read_to_string(&index).unwrap();
    let state = home.join(".codex-global-state.json");
    let before = snapshot_thread_sidebar_references(home, "t").unwrap();
    let db = home.join("state_5.sqlite");
    let file = home.join("rollout.jsonl");
    fs::write(&file, b"fixture").unwrap();
    database(&db, &file);
    let adapter = SQLiteStorageAdapter::new(&db, BackupStore::new(home.join("backups")))
        .with_codex_home(home);
    let deleted = adapter.delete_local(&session());
    let token = deleted.undo_token.as_deref().unwrap();
    let new_index = original.replace("fixture", "newer");
    let new_state = json!({"thread-workspace-root-hints":{"t":"C:/newer"}}).to_string();
    for (target, newer) in [(&index, new_index), (&state, new_state)] {
        let empty = fs::read(target).unwrap();
        fs::write(target, &newer).unwrap();
        let result = adapter.undo(token);
        assert_eq!(result.status, DeleteStatus::Failed, "{}", result.message);
        assert!(
            result.message.contains("restore conflict"),
            "{}",
            result.message
        );
        assert_eq!(fs::read_to_string(target).unwrap(), newer);
        assert_eq!(count(&db), 0);
        assert!(!file.exists());
        fs::write(target, empty).unwrap();
    }
    let result = adapter.undo(token);
    assert_eq!(result.status, DeleteStatus::Undone, "{}", result.message);
    assert_eq!(count(&db), 1);
    assert_eq!(fs::read_to_string(index).unwrap(), original);
    assert_eq!(
        snapshot_thread_sidebar_references(home, "t").unwrap(),
        before
    );
}
