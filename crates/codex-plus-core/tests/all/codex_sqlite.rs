use codex_plus_core::codex_sqlite::{
    apply_pending_thread_model_migration, backfill_thread_models_to_default,
    record_pending_thread_model_migration, sanitize_historical_model_suffixes,
};
use rusqlite::Connection;

#[test]
fn resume_model_metadata_is_read_only_and_reads_one_thread_tuple() {
    let _guard = super::common::global_state_lock();
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("state_5.sqlite");
    let db = Connection::open(&path).unwrap();
    db.execute_batch(
        "CREATE TABLE threads(id TEXT PRIMARY KEY, model TEXT, reasoning_effort TEXT);
         INSERT INTO threads VALUES('a','saved-model-a','ultra'),('b','saved-model-b','low'),('c','saved-model-c',NULL);"
    ).unwrap();
    drop(db);
    let before = std::fs::read(&path).unwrap();
    for (id, model, effort) in [("a", "saved-model-a", Some("ultra")), ("b", "saved-model-b", Some("low")), ("c", "saved-model-c", None)] {
        let value = codex_plus_core::codex_sqlite::thread_resume_model_metadata(home.path(), id).unwrap().unwrap();
        assert_eq!(value.model, model);
        assert_eq!(value.reasoning_effort.as_deref(), effort);
        assert_eq!(value.thread_id, id);
    }
    assert!(codex_plus_core::codex_sqlite::thread_resume_model_metadata(home.path(), "missing").unwrap().is_none());
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

#[test]
fn resume_model_metadata_does_not_create_a_missing_database_or_guess_missing_fields() {
    let _guard = super::common::global_state_lock();
    let home = tempfile::tempdir().unwrap();
    let read = |id| codex_plus_core::codex_sqlite::thread_resume_model_metadata(home.path(), id);
    assert!(read("a").unwrap().is_none());
    assert!(!home.path().join("state_5.sqlite").exists());
    assert!(read("").is_err());
    let db = Connection::open(home.path().join("state_5.sqlite")).unwrap();
    db.execute_batch("CREATE TABLE threads(id TEXT PRIMARY KEY, model TEXT); INSERT INTO threads VALUES('a','saved');").unwrap();
    assert!(read("a").is_err());
    db.execute_batch("ALTER TABLE threads ADD COLUMN reasoning_effort TEXT; UPDATE threads SET model='', reasoning_effort='high';").unwrap();
    assert!(read("a").is_err());
    db.execute_batch("UPDATE threads SET model='saved', reasoning_effort='';").unwrap();
    assert!(read("a").is_err());
}

#[test]
fn resume_model_metadata_rejects_conflicting_candidate_databases() {
    let _guard = super::common::global_state_lock();
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir(home.path().join("sqlite")).unwrap();
    for (path, model) in [(home.path().join("state_5.sqlite"), "old"), (home.path().join("sqlite/codex-dev.db"), "current")] {
        let db = Connection::open(path).unwrap();
        db.execute_batch("CREATE TABLE threads(id TEXT PRIMARY KEY, model TEXT, reasoning_effort TEXT);").unwrap();
        db.execute("INSERT INTO threads VALUES('a',?1,'high')", [model]).unwrap();
    }
    assert!(codex_plus_core::codex_sqlite::thread_resume_model_metadata(home.path(), "a").is_err());
}

#[test]
fn resume_model_metadata_skips_unrelated_legacy_rows_and_accepts_identical_tuples() {
    let _guard = super::common::global_state_lock();
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir(home.path().join("sqlite")).unwrap();
    let legacy = Connection::open(home.path().join("sqlite/codex-dev.db")).unwrap();
    legacy.execute_batch("CREATE TABLE threads(id TEXT PRIMARY KEY); INSERT INTO threads VALUES('other');").unwrap();
    let modern = Connection::open(home.path().join("state_5.sqlite")).unwrap();
    modern.execute_batch("CREATE TABLE threads(id TEXT PRIMARY KEY, model TEXT, reasoning_effort TEXT);
        INSERT INTO threads VALUES('a','saved','high');").unwrap();
    let read = || codex_plus_core::codex_sqlite::thread_resume_model_metadata(home.path(), "a");
    assert_eq!(read().unwrap().unwrap().model, "saved");
    legacy.execute_batch("ALTER TABLE threads ADD COLUMN model TEXT;
        ALTER TABLE threads ADD COLUMN reasoning_effort TEXT;
        INSERT INTO threads VALUES('a','saved','high');").unwrap();
    assert_eq!(read().unwrap().unwrap().reasoning_effort.as_deref(), Some("high"));
}

fn create_threads_table(conn: &Connection) {
    conn.execute(
        "CREATE TABLE threads (
            id TEXT PRIMARY KEY,
            model TEXT,
            updated_at INTEGER
        )",
        [],
    )
    .unwrap();
}

#[test]
fn sanitize_strips_suffix_from_thread_model() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join(".codex");
    std::fs::create_dir_all(&home).unwrap();
    let db_path = home.join("state_5.sqlite");
    let conn = Connection::open(&db_path).unwrap();
    create_threads_table(&conn);
    conn.execute(
        "INSERT INTO threads (id, model, updated_at) VALUES (?1, ?2, ?3)",
        ["t1", "deepseek/deepseek-v4-flash[1M]", "1000"],
    )
    .unwrap();
    drop(conn);

    let result = sanitize_historical_model_suffixes(&home).unwrap();
    assert_eq!(result.scanned, 1);
    assert_eq!(result.updated, 1);

    let conn = Connection::open(&db_path).unwrap();
    let model: String = conn
        .query_row("SELECT model FROM threads WHERE id = 't1'", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(model, "deepseek/deepseek-v4-flash");
}

#[test]
fn sanitize_skips_models_without_suffix() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join(".codex");
    std::fs::create_dir_all(&home).unwrap();
    let db_path = home.join("state_5.sqlite");
    let conn = Connection::open(&db_path).unwrap();
    create_threads_table(&conn);
    conn.execute(
        "INSERT INTO threads (id, model, updated_at) VALUES (?1, ?2, ?3)",
        ["t1", "gpt-5.5", "1000"],
    )
    .unwrap();
    drop(conn);

    let result = sanitize_historical_model_suffixes(&home).unwrap();
    assert_eq!(result.scanned, 0);
    assert_eq!(result.updated, 0);
}

#[test]
fn sanitize_skips_invalid_suffixes() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join(".codex");
    std::fs::create_dir_all(&home).unwrap();
    let db_path = home.join("state_5.sqlite");
    let conn = Connection::open(&db_path).unwrap();
    create_threads_table(&conn);
    conn.execute(
        "INSERT INTO threads (id, model, updated_at) VALUES (?1, ?2, ?3)",
        ["t1", "foo[bar]", "1000"],
    )
    .unwrap();
    drop(conn);

    let result = sanitize_historical_model_suffixes(&home).unwrap();
    assert_eq!(result.scanned, 1);
    assert_eq!(result.updated, 0);
}

#[test]
fn sanitize_handles_null_model() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join(".codex");
    std::fs::create_dir_all(&home).unwrap();
    let db_path = home.join("state_5.sqlite");
    let conn = Connection::open(&db_path).unwrap();
    create_threads_table(&conn);
    conn.execute(
        "INSERT INTO threads (id, model, updated_at) VALUES (?1, ?2, ?3)",
        rusqlite::params!["t1", rusqlite::types::Null, "1000"],
    )
    .unwrap();
    drop(conn);

    let result = sanitize_historical_model_suffixes(&home).unwrap();
    assert_eq!(result.scanned, 0);
    assert_eq!(result.updated, 0);
}

#[test]
fn sanitize_cleans_suffix_from_logs() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join(".codex");
    std::fs::create_dir_all(&home).unwrap();

    // logs_2.sqlite 不需要 threads 表，只需要 logs 表。
    let logs_path = home.join("logs_2.sqlite");
    let conn = Connection::open(&logs_path).unwrap();
    conn.execute(
        "CREATE TABLE logs (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            ts INTEGER NOT NULL,
            ts_nanos INTEGER NOT NULL,
            level TEXT NOT NULL,
            target TEXT NOT NULL,
            feedback_log_body TEXT,
            module_path TEXT,
            file TEXT,
            line INTEGER,
            thread_id TEXT,
            process_uuid TEXT,
            estimated_bytes INTEGER NOT NULL DEFAULT 0
        )",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO logs (ts, ts_nanos, level, target, feedback_log_body)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        [
            "1",
            "1",
            "INFO",
            "codex_models_manager::cache",
            r#"session_loop{model="deepseek-v4-flash[1M]"}: Unknown model deepseek-v4-flash[1M] is used."#,
        ],
    )
    .unwrap();
    drop(conn);

    let result = sanitize_historical_model_suffixes(&home).unwrap();
    // threads 表为空，所以 scanned/updated 都是 0；但日志应被清理。
    assert_eq!(result.scanned, 0);
    assert_eq!(result.updated, 0);

    let conn = Connection::open(&logs_path).unwrap();
    let body: String = conn
        .query_row(
            "SELECT feedback_log_body FROM logs WHERE id = 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(
        !body.contains("[1M]"),
        "expected suffix to be stripped from logs, got: {body}"
    );
    assert!(body.contains("deepseek-v4-flash"));
}

fn create_logs_table(conn: &Connection) {
    conn.execute(
        "CREATE TABLE logs (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            ts INTEGER NOT NULL,
            ts_nanos INTEGER NOT NULL,
            level TEXT NOT NULL,
            target TEXT NOT NULL,
            feedback_log_body TEXT,
            module_path TEXT,
            file TEXT,
            line INTEGER,
            thread_id TEXT,
            process_uuid TEXT,
            estimated_bytes INTEGER NOT NULL DEFAULT 0
        )",
        [],
    )
    .unwrap();
}

/// issue #2244：日志清理改成按 rowid 分批。命中行数跨过多批时，
/// 结果必须与不分批一致——每一批都要被处理，不能只清第一批。
#[test]
fn sanitize_cleans_logs_across_multiple_batches() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join(".codex");
    std::fs::create_dir_all(&home).unwrap();

    let logs_path = home.join("logs_2.sqlite");
    let mut conn = Connection::open(&logs_path).unwrap();
    create_logs_table(&conn);

    // 每批 500 行，这里给出 1201 行命中（第 1201 行落在第三批），
    // 再穿插若干不含 '[' 的行确保分批游标只走在命中行上。
    {
        let tx = conn.transaction().unwrap();
        {
            let mut insert = tx
                .prepare(
                    "INSERT INTO logs (ts, ts_nanos, level, target, feedback_log_body)
                     VALUES ('1', '1', 'INFO', 'codex_models_manager::cache', ?1)",
                )
                .unwrap();
            for index in 0..1201 {
                insert
                    .execute([format!("model=glm-5.2[1M] index={index}")])
                    .unwrap();
                if index % 100 == 0 {
                    insert.execute([format!("plain line {index}")]).unwrap();
                }
            }
        }
        tx.commit().unwrap();
    }

    let result = sanitize_historical_model_suffixes(&home).unwrap();
    assert_eq!(result.scanned, 0);
    assert_eq!(result.updated, 0);

    let conn = Connection::open(&logs_path).unwrap();
    let remaining: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM logs WHERE feedback_log_body LIKE '%[1M]%'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(remaining, 0, "跨批的命中行也必须被清理干净");

    // 无关行不能被误改。
    let plain: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM logs WHERE feedback_log_body = 'plain line 0'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(plain, 1);
}

/// issue #2244：没有命中行时短路返回——不打开写事务、不动表。
#[test]
fn sanitize_leaves_clean_logs_untouched() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join(".codex");
    std::fs::create_dir_all(&home).unwrap();

    let logs_path = home.join("logs_2.sqlite");
    let conn = Connection::open(&logs_path).unwrap();
    create_logs_table(&conn);
    conn.execute(
        "INSERT INTO logs (ts, ts_nanos, level, target, feedback_log_body)
         VALUES ('1', '1', 'INFO', 't', 'no brackets here')",
        [],
    )
    .unwrap();
    drop(conn);

    sanitize_historical_model_suffixes(&home).unwrap();

    let conn = Connection::open(&logs_path).unwrap();
    let body: String = conn
        .query_row("SELECT feedback_log_body FROM logs", [], |row| row.get(0))
        .unwrap();
    assert_eq!(body, "no brackets here");
}

/// issue #2081：回填只改「仍等于旧默认模型」的会话；
/// 用户手动改过模型的会话必须保留。
#[test]
fn backfill_only_rewrites_threads_still_on_previous_default() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join(".codex");
    std::fs::create_dir_all(&home).unwrap();
    let db_path = home.join("state_5.sqlite");
    let conn = Connection::open(&db_path).unwrap();
    create_threads_table(&conn);
    for (id, model) in [
        ("old-default", "gpt-5.4"),
        ("user-picked", "claude-opus-5"),
        ("already-new", "glm-5.2"),
    ] {
        conn.execute(
            "INSERT INTO threads (id, model, updated_at) VALUES (?1, ?2, ?3)",
            [id, model, "1000"],
        )
        .unwrap();
    }
    drop(conn);

    let updated = backfill_thread_models_to_default(&home, "gpt-5.4", "glm-5.2").unwrap();
    assert_eq!(updated, 1);

    let conn = Connection::open(&db_path).unwrap();
    let model_of = |id: &str| -> String {
        conn.query_row("SELECT model FROM threads WHERE id = ?1", [id], |row| {
            row.get(0)
        })
        .unwrap()
    };
    assert_eq!(model_of("old-default"), "glm-5.2");
    assert_eq!(model_of("user-picked"), "claude-opus-5");
    assert_eq!(model_of("already-new"), "glm-5.2");
}

/// 空值或新旧相同都不该触碰数据库。
#[test]
fn backfill_is_noop_for_empty_or_identical_models() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join(".codex");
    std::fs::create_dir_all(&home).unwrap();
    let db_path = home.join("state_5.sqlite");
    let conn = Connection::open(&db_path).unwrap();
    create_threads_table(&conn);
    conn.execute(
        "INSERT INTO threads (id, model, updated_at) VALUES ('t1', 'gpt-5.4', '1000')",
        [],
    )
    .unwrap();
    drop(conn);

    assert_eq!(
        backfill_thread_models_to_default(&home, "", "glm-5.2").unwrap(),
        0
    );
    assert_eq!(
        backfill_thread_models_to_default(&home, "gpt-5.4", "").unwrap(),
        0
    );
    assert_eq!(
        backfill_thread_models_to_default(&home, "gpt-5.4", "gpt-5.4").unwrap(),
        0
    );

    let conn = Connection::open(&db_path).unwrap();
    let model: String = conn
        .query_row("SELECT model FROM threads WHERE id = 't1'", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(model, "gpt-5.4");
}

/// 没有 threads 表时安静返回 0，而不是报错打断切换流程。
#[test]
fn backfill_skips_database_without_threads_table() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join(".codex");
    std::fs::create_dir_all(&home).unwrap();
    let db_path = home.join("state_5.sqlite");
    let conn = Connection::open(&db_path).unwrap();
    conn.execute("CREATE TABLE unrelated (id TEXT PRIMARY KEY)", [])
        .unwrap();
    drop(conn);

    assert_eq!(
        backfill_thread_models_to_default(&home, "gpt-5.4", "glm-5.2").unwrap(),
        0
    );
}

/// 连续切换 A→B→C：A、B 两类会话都迁到 C；切回曾经的默认模型时它不再算旧默认。
#[test]
fn pending_migration_chains_consecutive_switches() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join(".codex");
    std::fs::create_dir_all(&home).unwrap();
    let db_path = home.join("state_5.sqlite");
    let conn = Connection::open(&db_path).unwrap();
    create_threads_table(&conn);
    for (id, model) in [("a", "model-a"), ("b", "model-b"), ("c", "model-c")] {
        conn.execute(
            "INSERT INTO threads (id, model, updated_at) VALUES (?1, ?2, ?3)",
            [id, model, "1000"],
        )
        .unwrap();
    }
    drop(conn);

    record_pending_thread_model_migration(&home, "model-a", "model-b").unwrap();
    record_pending_thread_model_migration(&home, "model-b", "model-a").unwrap();
    record_pending_thread_model_migration(&home, "model-a", "model-c").unwrap();
    std::fs::write(home.join("config.toml"), "model = 'model-c'\n").unwrap();

    assert_eq!(apply_pending_thread_model_migration(&home, true).unwrap(), 2);
    let conn = Connection::open(&db_path).unwrap();
    for id in ["a", "b", "c"] {
        let model: String = conn
            .query_row("SELECT model FROM threads WHERE id = ?1", [id], |row| row.get(0))
            .unwrap();
        assert_eq!(model, "model-c", "thread {id}");
    }
}

#[test]
fn stale_pending_migration_cannot_move_threads_after_a_rollback_or_manual_edit() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let conn = Connection::open(home.join("state_5.sqlite")).unwrap();
    create_threads_table(&conn);
    conn.execute(
        "INSERT INTO threads (id, model, updated_at) VALUES ('one', 'model-a', 1000)",
        [],
    )
    .unwrap();
    for current in [None, Some("model = 'model-a'\n"), Some("model = 'manual'\n")] {
        if let Some(config) = current {
            std::fs::write(home.join("config.toml"), config).unwrap();
        }
        record_pending_thread_model_migration(home, "model-a", "model-b").unwrap();
        assert_eq!(apply_pending_thread_model_migration(home, true).unwrap(), 0);
        assert!(codex_plus_core::codex_sqlite::peek_pending_thread_model_migration_to(home).is_none());
        let model: String = conn
            .query_row("SELECT model FROM threads WHERE id = 'one'", [], |row| row.get(0))
            .unwrap();
        assert_eq!(model, "model-a");
    }
}

#[test]
fn pending_migration_retries_busy_native_databases_as_one_transaction() {
    let _guard = super::common::global_state_lock();
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    std::fs::create_dir(home.join("sqlite")).unwrap();
    std::fs::write(home.join("config.toml"), "model = 'new'\n").unwrap();
    let primary = Connection::open(home.join("state_5.sqlite")).unwrap();
    let nested = Connection::open(home.join("sqlite/codex-dev.db")).unwrap();
    for db in [&primary, &nested] {
        create_threads_table(db);
        db.execute_batch("INSERT INTO threads (id, model) VALUES ('first','old')").unwrap();
    }
    let model = |db: &Connection| {
        db.query_row("SELECT model FROM threads", [], |row| row.get::<_, String>(0)).unwrap()
    };
    for locked in [&primary, &nested] {
        for db in [&primary, &nested] {
            db.execute_batch("UPDATE threads SET model='old'").unwrap();
        }
        record_pending_thread_model_migration(home, "old", "new").unwrap();
        locked.execute_batch("PRAGMA journal_mode=DELETE; BEGIN EXCLUSIVE").unwrap();
        assert!(apply_pending_thread_model_migration(home, true).is_err());
        locked.execute_batch("ROLLBACK").unwrap();
        assert_eq!(model(&primary), "old");
        assert_eq!(model(&nested), "old");
        assert_eq!(
            codex_plus_core::codex_sqlite::peek_pending_thread_model_migration_to(home).as_deref(),
            Some("new")
        );
        assert_eq!(apply_pending_thread_model_migration(home, true).unwrap(), 2);
        assert_eq!(model(&primary), "new");
        assert_eq!(model(&nested), "new");
    }
}

#[test]
fn pending_migration_waits_for_the_explicit_database_instead_of_editing_an_old_copy() {
    let _guard = super::common::global_state_lock();
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let target = home.join("external");
    std::fs::write(
        home.join("config.toml"),
        format!("model = 'new'\nsqlite_home = '{}'\n", target.display()),
    ).unwrap();
    let open = |root: &std::path::Path| {
        let db = Connection::open(root.join("state_5.sqlite")).unwrap();
        create_threads_table(&db);
        db.execute_batch("INSERT INTO threads (id, model) VALUES ('first','old')").unwrap();
        db
    };
    let model = |db: &Connection| {
        db.query_row("SELECT model FROM threads", [], |row| row.get::<_, String>(0)).unwrap()
    };
    let legacy = open(home);
    record_pending_thread_model_migration(home, "old", "new").unwrap();
    assert!(apply_pending_thread_model_migration(home, true).is_err());
    assert!(!target.exists());
    std::fs::create_dir(&target).unwrap();
    assert!(apply_pending_thread_model_migration(home, true).is_err());
    let active = open(&target);
    assert_eq!(apply_pending_thread_model_migration(home, true).unwrap(), 1);
    assert_eq!(model(&legacy), "old");
    assert_eq!(model(&active), "new");
}

#[test]
fn launch_cleanup_does_not_use_the_old_database_when_the_configured_root_is_offline() {
    let _guard = super::common::global_state_lock();
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let external = home.join("external");
    std::fs::write(home.join("config.toml"), "sqlite_home = 'external'\n").unwrap();
    let create = |root: &std::path::Path| {
        let threads = Connection::open(root.join("state_5.sqlite")).unwrap();
        create_threads_table(&threads);
        threads.execute_batch("INSERT INTO threads (id, model) VALUES ('one','sample[1M]')").unwrap();
        let logs = Connection::open(root.join("logs_2.sqlite")).unwrap();
        logs.execute_batch(
            "CREATE TABLE logs (feedback_log_body TEXT);
             INSERT INTO logs VALUES ('sample[1M]');",
        ).unwrap();
        (threads, logs)
    };
    let check = |db: &(Connection, Connection), expected: &str| {
        let model: String = db.0.query_row("SELECT model FROM threads", [], |row| row.get(0)).unwrap();
        let log: String = db.1.query_row("SELECT feedback_log_body FROM logs", [], |row| row.get(0)).unwrap();
        assert_eq!(model, expected);
        assert_eq!(log, expected);
    };
    let legacy = create(home);
    assert!(sanitize_historical_model_suffixes(home).is_err());
    check(&legacy, "sample[1M]");
    std::fs::create_dir(&external).unwrap();
    let active = create(&external);
    assert_eq!(sanitize_historical_model_suffixes(home).unwrap().updated, 1);
    check(&active, "sample");
    check(&legacy, "sample[1M]");
}

#[test]
fn pending_migration_waits_for_a_readable_default_model() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let config = home.join("config.toml");
    record_pending_thread_model_migration(home, "model-a", "model-b").unwrap();
    std::fs::write(&config, "model = 'model-b'\n[broken\n").unwrap();
    assert!(apply_pending_thread_model_migration(home, true).is_err());
    assert_eq!(
        codex_plus_core::codex_sqlite::peek_pending_thread_model_migration_to(home).as_deref(),
        Some("model-b")
    );
    std::fs::write(&config, "model = 'model-b'\n").unwrap();
    assert_eq!(apply_pending_thread_model_migration(home, true).unwrap(), 0);
    assert!(codex_plus_core::codex_sqlite::peek_pending_thread_model_migration_to(home).is_none());
}

/// 新默认模型总会从「旧默认」集合里剔除：A→B→A→B 之后只剩 A→B。
#[test]
fn pending_migration_drops_new_default_from_sources() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join(".codex");
    std::fs::create_dir_all(&home).unwrap();

    record_pending_thread_model_migration(&home, "model-a", "model-b").unwrap();
    record_pending_thread_model_migration(&home, "model-b", "model-a").unwrap();
    record_pending_thread_model_migration(&home, "model-a", "model-b").unwrap();
    // 新旧相同是 no-op
    record_pending_thread_model_migration(&home, "model-b", "model-b").unwrap();
    let raw = std::fs::read_to_string(home.join("codex-plus-pending-thread-model-migration.json")).unwrap();
    let pending: serde_json::Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(pending["to"], "model-b");
    assert_eq!(pending["from"], serde_json::json!(["model-a"]));
}

#[test]
fn model_maintenance_writes_only_native_session_databases() {
    let _guard = super::common::global_state_lock();
    let fixture = tempfile::tempdir().unwrap();
    let home = fixture.path();
    std::fs::create_dir(home.join("sqlite")).unwrap();
    let primary = home.join("state_5.sqlite");
    let backup = home.join("sqlite/independent-backup.sqlite");
    for path in [&primary, &backup] {
        let db = Connection::open(path).unwrap();
        create_threads_table(&db);
        db.execute_batch("INSERT INTO threads(id, model, updated_at) VALUES
            ('old','previous',1),('large','sample[1M]',2);").unwrap();
    }
    assert!(codex_plus_core::codex_sqlite::codex_session_db_paths_from_home(home).contains(&backup));
    assert_eq!(backfill_thread_models_to_default(home, "previous", "new").unwrap(), 1);
    assert_eq!(sanitize_historical_model_suffixes(home).unwrap().updated, 1);
    let db = Connection::open(backup).unwrap();
    let unchanged: i64 = db.query_row("SELECT count(*) FROM threads WHERE model IN ('previous','sample[1M]')",
        [], |row| row.get(0)).unwrap();
    assert_eq!(unchanged, 2);
}
