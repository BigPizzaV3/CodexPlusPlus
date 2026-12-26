use codex_plus_core::models::SessionRef;
use codex_plus_data::{BackupStore, SQLiteStorageAdapter};
use rusqlite::Connection;
use std::{fs, path::Path};

fn database(path: &Path, thread: Option<(&str, &Path)>) {
    let db = Connection::open(path).unwrap();
    db.execute_batch("CREATE TABLE threads(id TEXT PRIMARY KEY, title TEXT, rollout_path TEXT);")
        .unwrap();
    if let Some((id, rollout)) = thread {
        db.execute(
            "INSERT INTO threads VALUES(?1,'fixture',?2)",
            (id, rollout.to_string_lossy().as_ref()),
        )
        .unwrap();
    }
}
fn rollout(path: &Path) {
    fs::write(path, "{\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\",\"info\":{\"total_token_usage\":{\"total_tokens\":23},\"last_token_usage\":{\"input_tokens\":11,\"output_tokens\":12,\"total_tokens\":23},\"model_context_window\":1000000}}}\n").unwrap();
}

fn write_usage(path: &Path, id: &str, input: u64) {
    let header = serde_json::json!({"type":"session_meta","payload":{"id":id}});
    let event = serde_json::json!({"type":"event_msg","payload":{"type":"token_count","info":{
        "last_token_usage":{"input_tokens":input,"output_tokens":0,"total_tokens":input},
        "total_token_usage":{"input_tokens":input,"output_tokens":0,"total_tokens":input}
    }}});
    let bytes = format!("{header}\n{event}\n").into_bytes();
    if path.extension().is_some_and(|e| e == "zst") {
        fs::write(path, zstd::encode_all(bytes.as_slice(), 1).unwrap()).unwrap();
    } else {
        fs::write(path, bytes).unwrap();
    }
}

#[test]
fn usage_refuses_foreign_headers_and_remote_hosts_then_recovers_the_local_compressed_file() {
    let home = tempfile::tempdir().unwrap();
    let id = "12345678-1234-4234-8234-123456789012";
    let dir = home.path().join("sessions");
    fs::create_dir(&dir).unwrap();
    let foreign = dir.join("other.jsonl");
    write_usage(&foreign, "other", 345);
    let db = home.path().join("state_5.sqlite");
    database(&db, Some((id, &foreign)));
    let adapter = SQLiteStorageAdapter::new(&db, BackupStore::new(home.path().join("backups")))
        .with_codex_home(home.path());
    let mut session = SessionRef::new(format!("local:{id}"), "").unwrap();
    let check_empty = |session: &SessionRef| {
        let history = adapter.codex_thread_usage_history(session);
        let live = adapter.codex_thread_usage_live(session);
        assert_eq!(history["status"], "failed");
        assert_eq!(live["status"], "failed");
        assert_eq!(history["history"], serde_json::json!([]));
        assert_eq!(live["events"], serde_json::json!([]));
    };
    check_empty(&session);
    let actual = dir.join(format!("rollout-x-{id}.jsonl.zst"));
    write_usage(&actual, id, 75);
    let check_own = |session: &SessionRef| {
        let history = adapter.codex_thread_usage_history(session);
        let live = adapter.codex_thread_usage_live(session);
        assert_eq!(history["history"][0]["usage"]["inputTokens"], 75, "{history}");
        assert_eq!(live["events"][0]["input_tokens"], 75, "{live}");
    };
    check_own(&session);
    let relative = format!("sessions/rollout-x-{id}.jsonl");
    Connection::open(&db).unwrap().execute("UPDATE threads SET rollout_path=?1", [relative]).unwrap();
    check_own(&session);
    session.host_id = Some("ssh:remote".into());
    check_empty(&session);
    session.host_id = Some("local".into());
    fs::write(&actual, b"broken zstd").unwrap();
    check_empty(&session);
}

#[test]
fn usage_prefers_the_latest_verified_copy_across_seconds_and_milliseconds() {
    let home = tempfile::tempdir().unwrap();
    let first = home.path().join("first.db");
    let second = home.path().join("second.db");
    let old = home.path().join("old.jsonl");
    let new = home.path().join("new.jsonl.zst");
    write_usage(&old, "target", 55);
    write_usage(&new, "target", 75);
    database(&first, Some(("target", &old)));
    database(&second, Some(("target", &new)));
    Connection::open(&first).unwrap().execute_batch("ALTER TABLE threads ADD COLUMN updated_at INTEGER DEFAULT 10").unwrap();
    Connection::open(&second).unwrap().execute_batch("ALTER TABLE threads ADD COLUMN updated_at_ms INTEGER DEFAULT 10001").unwrap();
    let adapter = SQLiteStorageAdapter::new(&first, BackupStore::new(home.path().join("backups")))
        .with_allowed_db_paths([second]);
    let session = SessionRef::new("target", "").unwrap();
    for expected in [75, 55] {
        let history = adapter.codex_thread_usage_history(&session);
        let live = adapter.codex_thread_usage_live(&session);
        assert_eq!(history["history"][0]["usage"]["inputTokens"], expected);
        assert_eq!(live["events"][0]["input_tokens"], expected);
        Connection::open(&first).unwrap().execute("UPDATE threads SET updated_at=11", []).unwrap();
    }
}

#[test]
fn both_usage_routes_find_target_after_empty_or_other_thread_primary() {
    for other in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let primary = temp.path().join("first.db");
        let second = temp.path().join("second.db");
        let file = temp.path().join("rollout.jsonl");
        rollout(&file);
        database(&primary, other.then_some(("other", file.as_path())));
        database(&second, Some(("target", &file)));
        let adapter =
            SQLiteStorageAdapter::new(&primary, BackupStore::new(temp.path().join("backups")))
                .with_allowed_db_paths([second]);
        let session = SessionRef::new("target", "fixture").unwrap();
        let history = adapter.codex_thread_usage_history(&session);
        let live = adapter.codex_thread_usage_live(&session);
        assert_eq!(history["status"], "ok", "{history}");
        assert_eq!(live["status"], "ok", "{live}");
        assert_eq!(history["history"].as_array().unwrap().len(), 1);
        assert_eq!(live["events"].as_array().unwrap().len(), 1);
    }
}
#[test]
fn unreadable_schema_empty_path_and_missing_rollout_do_not_shadow_later_target() {
    let temp = tempfile::tempdir().unwrap();
    let broken = temp.path().join("broken.db");
    fs::write(&broken, b"not SQLite").unwrap();
    let empty = temp.path().join("empty.db");
    database(&empty, Some(("target", Path::new(""))));
    let missing = temp.path().join("missing.db");
    database(
        &missing,
        Some(("target", &temp.path().join("absent.jsonl"))),
    );
    let good = temp.path().join("good.db");
    let file = temp.path().join("rollout.jsonl");
    rollout(&file);
    database(&good, Some(("target", &file)));
    let adapter = SQLiteStorageAdapter::new(&broken, BackupStore::new(temp.path().join("backups")))
        .with_allowed_db_paths([empty, missing, good]);
    let session = SessionRef::new("target", "fixture").unwrap();
    assert_eq!(adapter.codex_thread_usage_live(&session)["status"], "ok");
    assert_eq!(
        adapter.codex_thread_usage_history(&session)["rollout_path"],
        file.to_string_lossy().as_ref()
    );
}
#[test]
fn duplicate_target_is_stable_and_all_candidate_errors_are_distinct_from_missing() {
    let temp = tempfile::tempdir().unwrap();
    let first = temp.path().join("first.db");
    let second = temp.path().join("second.db");
    let a = temp.path().join("a.jsonl");
    let b = temp.path().join("b.jsonl");
    rollout(&a);
    rollout(&b);
    database(&first, Some(("target", &a)));
    database(&second, Some(("target", &b)));
    let adapter = SQLiteStorageAdapter::new(&first, BackupStore::new(temp.path().join("backups")))
        .with_allowed_db_paths([second]);
    let session = SessionRef::new("target", "fixture").unwrap();
    assert_eq!(
        adapter.codex_thread_usage_live(&session)["rollout_path"],
        a.to_string_lossy().as_ref()
    );
    let broken = temp.path().join("broken.db");
    fs::write(&broken, b"not SQLite").unwrap();
    let adapter = SQLiteStorageAdapter::new(broken, BackupStore::new(temp.path().join("unused")));
    assert!(
        adapter.codex_thread_usage_live(&session)["message"]
            .as_str()
            .unwrap()
            .contains("candidate errors")
    );
    let adapter = SQLiteStorageAdapter::new(
        temp.path().join("not-there.db"),
        BackupStore::new(temp.path().join("unused")),
    );
    assert!(
        adapter.codex_thread_usage_live(&session)["message"]
            .as_str()
            .unwrap()
            .contains("database missing")
    );
}

#[test]
fn both_usage_routes_find_unindexed_local_rollouts() {
    let id = "12345678-1234-4234-8234-123456789012";
    for (folder, moved_to) in [
        ("sessions/2026/01/01", "sessions/2026/01/02"),
        ("archived_sessions", "archived_sessions/older"),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let legacy = temp.path().join("state_5.sqlite");
        database(&legacy, None);
        let catalog = temp.path().join("codex.db");
        let db = Connection::open(&catalog).unwrap();
        db.execute_batch("CREATE TABLE local_thread_catalog(id TEXT PRIMARY KEY);")
            .unwrap();
        db.execute("INSERT INTO local_thread_catalog VALUES (?1)", [id])
            .unwrap();
        let directory = temp.path().join(folder);
        fs::create_dir_all(&directory).unwrap();
        let path = directory.join(format!("rollout-2026-01-01T00-00-00-{id}.jsonl"));
        rollout(&path);
        let usage = fs::read_to_string(&path).unwrap();
        fs::write(
            &path,
            format!("{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"{id}\"}}}}\n{usage}"),
        )
        .unwrap();

        let adapter =
            SQLiteStorageAdapter::new(&legacy, BackupStore::new(temp.path().join("backups")))
                .with_allowed_db_paths([catalog])
                .with_codex_home(temp.path());
        let mut session = SessionRef::new(format!("local:{id}"), "fixture").unwrap();
        let live = adapter.codex_thread_usage_live(&session);
        let history = adapter.codex_thread_usage_history(&session);
        assert_eq!(live["status"], "ok", "{live}");
        assert_eq!(live["events"][0]["total_tokens"], 23);
        assert_eq!(history["status"], "ok", "{history}");
        assert_eq!(history["history"][0]["usage"]["totalTokens"], 23);

        // 找到的路径会被记住；文件挪了位置后要重新查找，不能一直指着旧路径。
        let moved = temp.path().join(moved_to);
        fs::create_dir_all(&moved).unwrap();
        let moved = moved.join(path.file_name().unwrap());
        fs::rename(&path, &moved).unwrap();
        let live = adapter.codex_thread_usage_live(&session);
        assert_eq!(live["status"], "ok", "{live}");
        let path = moved;

        session.host_id = Some("remote".into());
        assert_eq!(adapter.codex_thread_usage_live(&session)["status"], "failed");
        session.host_id = None;
        fs::write(
            path,
            format!(
                "{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"87654321-4321-4321-8321-210987654321\"}}}}\n{usage}"
            ),
        )
        .unwrap();
        assert_eq!(
            adapter.codex_thread_usage_history(&session)["status"],
            "failed"
        );
    }
}
