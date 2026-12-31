use codex_plus_data::{
    ProviderSyncProgressPhase, ProviderSyncStatus, ProviderSyncTargetSource,
    apply_session_index_cleanup, is_provider_sync_internal_alias,
    load_provider_sync_targets, prepare_thread_provider, preview_session_index_cleanup,
    remote_control_session_recovery_candidate_exists, run_provider_sync,
    run_provider_sync_with_target, run_provider_sync_with_target_and_progress,
    run_remote_control_session_catalog_recovery_for_thread_with_target,
    run_remote_control_session_finalization_for_thread_with_target, validate_provider_sync_target,
};
use rusqlite::Connection;
use serde_json::json;
use std::ffi::OsString;
use std::fs;
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tempfile::tempdir;

static CODEX_HOME_ENV_LOCK: Mutex<()> = Mutex::new(());

fn thread_provider_prepare_request() -> serde_json::Value {
    json!({
        "host_id": "local", "thread_id": "thread-1",
        "source_provider": "openai", "target_provider": "custom",
    })
}

#[test]
fn thread_provider_prepare_preserves_history_settings_and_supports_metadata_restore() {
    let temp = tempdir().unwrap();
    let home = temp.path();
    write_provider_config(home, "custom");
    let rollout = home.join("sessions/rollout-thread-1.jsonl.zst");
    fs::create_dir_all(rollout.parent().unwrap()).unwrap();
    let compressed = zstd::stream::encode_all(
        &b"{\"type\":\"session_meta\",\"payload\":{\"id\":\"thread-1\",\"model_provider\":\"custom\"}}\n"[..], 0,
    ).unwrap();
    fs::write(&rollout, &compressed).unwrap();
    let encrypted = home.join("sessions/rollout-thread-2.jsonl.enc");
    fs::write(&encrypted, b"\0opaque encrypted history\xff").unwrap();
    let index = home.join("session_index.jsonl");
    fs::write(&index, b"{\"id\":\"thread-1\",\"thread_name\":\"kept remark\",\"updated_at\":\"old\"}\n").unwrap();
    let index_before = fs::read(&index).unwrap();
    let rollout_mtime = fs::metadata(&rollout).unwrap().modified().unwrap();
    let db_path = home.join("state_5.sqlite");
    create_remote_control_state_db(&db_path, &[
        ("thread-1", "openai", 0, &rollout), ("thread-2", "other", 1, &encrypted),
    ]);
    create_local_thread_catalog_db(&db_path, &[("thread-1", "openai")]);
    let db = Connection::open(&db_path).unwrap();
    db.execute_batch(
        "PRAGMA journal_mode = WAL;
         ALTER TABLE threads ADD COLUMN model TEXT DEFAULT 'gpt-5.4';
         ALTER TABLE threads ADD COLUMN reasoning_effort TEXT DEFAULT 'high';
         UPDATE local_thread_catalog_hosts SET host_id = 'desktop-local';
         UPDATE local_thread_catalog SET host_id = 'desktop-local', display_title = 'kept catalog title';
         INSERT INTO local_thread_catalog_hosts VALUES ('remote', 'ssh');
         INSERT INTO local_thread_catalog (host_id,thread_id,display_title,source_created_at,source_updated_at,cwd,source_kind,model_provider,observation_sequence)
           VALUES ('remote','thread-1','remote title',1,2,'/remote','cli','remote-provider',3);",
    ).unwrap();
    let settings_before = db.query_row(
        "SELECT model,reasoning_effort,cwd,title,created_at_ms,updated_at_ms,rollout_path,archived FROM threads WHERE id='thread-1'",
        [], |row| Ok((
            row.get::<_, String>(0)?, row.get::<_, String>(1)?,
            row.get::<_, String>(2)?, row.get::<_, String>(3)?,
            row.get::<_, i64>(4)?, row.get::<_, i64>(5)?,
            row.get::<_, String>(6)?, row.get::<_, i64>(7)?,
        )),
    ).unwrap();
    let catalog_before = db.query_row(
        "SELECT display_title,source_updated_at,cwd,observation_sequence,missing_candidate FROM local_thread_catalog WHERE host_id='desktop-local'",
        [], |row| Ok((row.get::<_, String>(0)?, row.get::<_, f64>(1)?, row.get::<_, String>(2)?, row.get::<_, i64>(3)?, row.get::<_, i64>(4)?)),
    ).unwrap();

    let result = prepare_thread_provider(home, true, &thread_provider_prepare_request()).unwrap();
    assert_eq!(result["status"], "ok");
    assert_eq!(result["changed"], true);
    assert_eq!(result["sqlite_rows_updated"], 2);
    assert_eq!(db.query_row(
        "SELECT model_provider FROM threads WHERE id='thread-1'", [], |row| row.get::<_, String>(0),
    ).unwrap(), "custom");
    assert_eq!(db.query_row(
        "SELECT model_provider FROM local_thread_catalog WHERE host_id='desktop-local'", [], |row| row.get::<_, String>(0),
    ).unwrap(), "custom");
    assert_eq!(db.query_row(
        "SELECT model,reasoning_effort,cwd,title,created_at_ms,updated_at_ms,rollout_path,archived FROM threads WHERE id='thread-1'",
        [], |row| Ok((
            row.get::<_, String>(0)?, row.get::<_, String>(1)?,
            row.get::<_, String>(2)?, row.get::<_, String>(3)?,
            row.get::<_, i64>(4)?, row.get::<_, i64>(5)?,
            row.get::<_, String>(6)?, row.get::<_, i64>(7)?,
        )),
    ).unwrap(), settings_before);
    assert_eq!(db.query_row(
        "SELECT display_title,source_updated_at,cwd,observation_sequence,missing_candidate FROM local_thread_catalog WHERE host_id='desktop-local'",
        [], |row| Ok((row.get::<_, String>(0)?, row.get::<_, f64>(1)?, row.get::<_, String>(2)?, row.get::<_, i64>(3)?, row.get::<_, i64>(4)?)),
    ).unwrap(), catalog_before);
    assert_eq!(db.query_row(
        "SELECT model_provider FROM threads WHERE id='thread-2'", [], |row| row.get::<_, String>(0),
    ).unwrap(), "other");
    assert_eq!(db.query_row(
        "SELECT model_provider FROM local_thread_catalog WHERE host_id='remote'", [], |row| row.get::<_, String>(0),
    ).unwrap(), "remote-provider");
    assert_eq!(db.query_row(
        "SELECT catalog_revision FROM local_thread_catalog_metadata", [], |row| row.get::<_, i64>(0),
    ).unwrap(), 0);
    assert_eq!(fs::read(&rollout).unwrap(), compressed);
    assert_eq!(fs::metadata(&rollout).unwrap().modified().unwrap(), rollout_mtime);
    assert_eq!(fs::read(&encrypted).unwrap(), b"\0opaque encrypted history\xff");
    assert_eq!(fs::read(&index).unwrap(), index_before);

    let backup_path = Path::new(result["backup_path"].as_str().unwrap());
    assert!(backup_path.starts_with(home.join("backups_state/thread-provider-prepare")));
    let backup: serde_json::Value = serde_json::from_slice(&fs::read(backup_path).unwrap()).unwrap();
    assert_eq!(Path::new(backup["changes"][0]["database"].as_str().unwrap()), fs::canonicalize(&db_path).unwrap());
    assert_eq!(backup["changes"].as_array().unwrap().len(), 2);
    let mut restore_db = Connection::open(&db_path).unwrap();
    let restore = restore_db.transaction().unwrap();
    for change in backup["changes"].as_array().unwrap() {
        let before = change["before"]["model_provider"].as_str().unwrap();
        let after = change["after"]["model_provider"].as_str().unwrap();
        assert_eq!(before, "openai");
        assert_eq!(after, "custom");
        let count = match change["table"].as_str().unwrap() {
            "threads" => restore.execute(
                "UPDATE threads SET model_provider=?1 WHERE id=?2 AND model_provider=?3",
                (before, change["keys"]["id"].as_str().unwrap(), after),
            ).unwrap(),
            "local_thread_catalog" => restore.execute(
                "UPDATE local_thread_catalog SET model_provider=?1 WHERE host_id=?2 AND thread_id=?3 AND model_provider=?4",
                (before, change["keys"]["host_id"].as_str().unwrap(), change["keys"]["thread_id"].as_str().unwrap(), after),
            ).unwrap(),
            other => panic!("unexpected backup table: {other}"),
        };
        assert_eq!(count, 1);
    }
    restore.commit().unwrap();
    assert_eq!(db.query_row(
        "SELECT model_provider FROM threads WHERE id='thread-1'", [], |row| row.get::<_, String>(0),
    ).unwrap(), "openai");
}

#[test]
fn thread_provider_prepare_prunes_only_old_owned_backups() {
    let temp = tempdir().unwrap();
    let home = temp.path();
    write_provider_config(home, "custom");
    create_state_db_with_providers(&home.join("state_5.sqlite"), &[("thread-1", "openai", 0)]);
    let root = home.join("backups_state/thread-provider-prepare");
    fs::create_dir_all(&root).unwrap();

    let mut previous = Vec::new();
    for index in 0..101 {
        let path = root.join(format!("{}.json", uuid::Uuid::new_v4()));
        fs::write(&path, br#"{"version":1,"operation":"thread-provider-prepare","changes":[]}"#).unwrap();
        let file = fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.set_times(fs::FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(index + 1))).unwrap();
        previous.push(path);
    }
    let unrelated = root.join("notes.json");
    fs::write(&unrelated, b"keep this file").unwrap();
    let unrelated_uuid = root.join(format!("{}.json", uuid::Uuid::new_v4()));
    fs::write(&unrelated_uuid, br#"{"version":1,"operation":"another-operation"}"#).unwrap();
    let truncated = root.join(format!("{}.json", uuid::Uuid::new_v4()));
    fs::write(&truncated, br#"{"version":"#).unwrap();

    let result = prepare_thread_provider(home, true, &thread_provider_prepare_request()).unwrap();
    let current = Path::new(result["backup_path"].as_str().unwrap());
    assert!(current.is_file());
    assert!(previous[..2].iter().all(|path| !path.exists()));
    assert!(previous[2..].iter().all(|path| path.is_file()));
    assert_eq!(fs::read(&unrelated).unwrap(), b"keep this file");
    assert!(unrelated_uuid.is_file());
    assert!(truncated.is_file());
    assert!(result["backup_retention_warnings"][0].as_str().unwrap()
        .contains(truncated.to_str().unwrap()));
}

#[test]
fn thread_provider_prepare_rollback_does_not_prune_old_backups() {
    let temp = tempdir().unwrap();
    let home = temp.path();
    write_provider_config(home, "custom");
    let db_path = home.join("state_5.sqlite");
    create_state_db_with_providers(&db_path, &[("thread-1", "openai", 0)]);
    create_local_thread_catalog_db(&db_path, &[("thread-1", "openai")]);
    let db = Connection::open(&db_path).unwrap();
    db.execute_batch(
        "CREATE TRIGGER reject_catalog BEFORE UPDATE ON local_thread_catalog BEGIN SELECT RAISE(IGNORE); END;",
    ).unwrap();
    let root = home.join("backups_state/thread-provider-prepare");
    fs::create_dir_all(&root).unwrap();
    let previous: Vec<_> = (0..100).map(|_| {
        let path = root.join(format!("{}.json", uuid::Uuid::new_v4()));
        fs::write(&path, br#"{"version":1,"operation":"thread-provider-prepare","changes":[]}"#).unwrap();
        path
    }).collect();

    for _ in 0..2 {
        let error = prepare_thread_provider(home, true, &thread_provider_prepare_request()).unwrap_err();
        assert!(error.to_string().contains("CAS conflict"), "{error}");
    }
    assert!(previous.iter().all(|path| path.is_file()));
    assert_eq!(fs::read_dir(&root).unwrap().count(), 102);
}

#[cfg(windows)]
#[test]
fn thread_provider_prepare_reports_retention_failure_after_commit() {
    use std::os::windows::fs::OpenOptionsExt;

    let temp = tempdir().unwrap();
    let home = temp.path();
    write_provider_config(home, "custom");
    let db_path = home.join("state_5.sqlite");
    create_state_db_with_providers(&db_path, &[("thread-1", "openai", 0)]);
    let root = home.join("backups_state/thread-provider-prepare");
    fs::create_dir_all(&root).unwrap();
    let mut oldest = None;
    for index in 0..100 {
        let path = root.join(format!("{}.json", uuid::Uuid::new_v4()));
        fs::write(&path, br#"{"version":1,"operation":"thread-provider-prepare","changes":[]}"#).unwrap();
        let file = fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.set_times(fs::FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(index + 1))).unwrap();
        if index == 0 {
            oldest = Some(path);
        }
    }
    let oldest = oldest.unwrap();
    let held = fs::OpenOptions::new().read(true).share_mode(0x3).open(&oldest).unwrap();
    let result = prepare_thread_provider(home, true, &thread_provider_prepare_request());
    drop(held);

    let result = result.unwrap();
    assert_eq!(result["status"], "ok");
    assert_eq!(result["changed"], true);
    assert!(result["backup_retention_warnings"][0].as_str().unwrap()
        .contains(oldest.to_str().unwrap()));
    assert_eq!(Connection::open(&db_path).unwrap().query_row(
        "SELECT model_provider FROM threads WHERE id='thread-1'",
        [], |row| row.get::<_, String>(0),
    ).unwrap(), "custom");
}

#[test]
fn thread_provider_prepare_rejects_identity_and_provider_conflicts_without_backup() {
    for scenario in ["remote", "missing_host", "conflicting_host", "internal_source", "internal_target", "bad_target", "source_changed", "catalog_changed", "missing_thread"] {
        let temp = tempdir().unwrap();
        let home = temp.path();
        write_provider_config(home, "custom");
        let db_path = home.join("state_5.sqlite");
        create_state_db_with_providers(&db_path, &[("thread-1", "openai", 0)]);
        create_local_thread_catalog_db(&db_path, &[("thread-1", "openai")]);
        let mut request = thread_provider_prepare_request();
        match scenario {
            "remote" => request["host_id"] = json!("ssh"),
            "missing_host" => { request.as_object_mut().unwrap().remove("host_id"); },
            "conflicting_host" => request["hostId"] = json!("remote"),
            "internal_source" => request["source_provider"] = json!("codex_plus_managed"),
            "internal_target" => request["target_provider"] = json!("codex_plus_managed"),
            "bad_target" => request["target_provider"] = json!("another"),
            "source_changed" => request["source_provider"] = json!("another"),
            "catalog_changed" => {
                Connection::open(&db_path).unwrap().execute("UPDATE local_thread_catalog SET model_provider='another'", []).unwrap();
            }
            "missing_thread" => request["thread_id"] = json!("missing"),
            _ => unreachable!(),
        }
        let before = fs::read(&db_path).unwrap();
        let error = prepare_thread_provider(home, true, &request).unwrap_err();
        if scenario == "bad_target" {
            assert!(error.to_string().contains("not resolvable"), "{error}");
        }
        assert_eq!(fs::read(&db_path).unwrap(), before, "{scenario}");
        assert!(!home.join("backups_state").exists(), "{scenario}");
    }
}

#[test]
fn thread_provider_prepare_managed_resume_only_changes_the_selected_index() {
    let managed = "codex_plus_managed";
    for source in ["custom", "openai", "retired-provider"] {
        let temp = tempdir().unwrap();
        let home = temp.path();
        write_provider_config_with_tables(home, "custom", &[managed]);
        let path = home.join("state_5.sqlite");
        create_state_db_with_providers(&path, &[("thread-1", source, 0), ("other", source, 0)]);
        create_local_thread_catalog_db(&path, &[("thread-1", source)]);
        let mut request = thread_provider_prepare_request();
        request["source_provider"] = json!(source);
        request["target_provider"] = json!(managed);
        assert_eq!(prepare_thread_provider(home, false, &request).unwrap()["status"], "disabled");
        let result = prepare_thread_provider(home, true, &request).unwrap();
        assert_eq!(result["sqlite_rows_updated"], 2);
        let db = Connection::open(&path).unwrap();
        let providers = db.prepare("SELECT model_provider FROM threads ORDER BY id").unwrap()
            .query_map([], |row| row.get(0)).unwrap().collect::<rusqlite::Result<Vec<String>>>().unwrap();
        assert_eq!(providers, [source, managed]);
        request["source_provider"] = json!(managed);
        request["target_provider"] = json!("openai");
        assert!(prepare_thread_provider(home, true, &request).is_err());
        request["target_provider"] = json!("custom");
        assert_eq!(prepare_thread_provider(home, true, &request).unwrap()["sqlite_rows_updated"], 2);
    }
}

#[test]
fn thread_provider_prepare_disabled_and_already_aligned_do_not_write() {
    for enabled in [false, true] {
        let temp = tempdir().unwrap();
        let home = temp.path();
        write_provider_config(home, "custom");
        let db_path = home.join("state_5.sqlite");
        create_state_db_with_providers(&db_path, &[("thread-1", "custom", 0)]);
        let before = fs::read(&db_path).unwrap();
        let mut request = thread_provider_prepare_request();
        request["source_provider"] = json!("custom");
        let result = prepare_thread_provider(home, enabled, &request).unwrap();
        assert_eq!(result["status"], if enabled { "ok" } else { "disabled" });
        assert_eq!(result["changed"], false);
        if enabled {
            assert_eq!(result["sqlite_rows_updated"], 0);
            assert!(result["backup_path"].is_null());
        }
        assert_eq!(fs::read(&db_path).unwrap(), before);
        assert!(!home.join("backups_state").exists());
    }
}

#[test]
fn thread_provider_prepare_canonical_only_updates_exactly_one_thread() {
    let temp = tempdir().unwrap();
    let home = temp.path();
    write_provider_config(home, "custom");
    let db_path = home.join("state_5.sqlite");
    create_state_db_with_providers(&db_path, &[("thread-1", "openai", 0), ("other", "openai", 0)]);
    let result = prepare_thread_provider(home, true, &thread_provider_prepare_request()).unwrap();
    assert_eq!(result["sqlite_rows_updated"], 1);
    let db = Connection::open(&db_path).unwrap();
    let providers: Vec<String> = db.prepare("SELECT model_provider FROM threads ORDER BY id").unwrap()
        .query_map([], |row| row.get(0)).unwrap().collect::<rusqlite::Result<_>>().unwrap();
    assert_eq!(providers, ["openai", "custom"]);
}

#[test]
fn thread_provider_prepare_supports_return_to_native_default_provider() {
    let temp = tempdir().unwrap();
    let home = temp.path();
    fs::write(home.join("config.toml"), "model = 'current-default'\n").unwrap();
    let db_path = home.join("state_5.sqlite");
    create_state_db_with_providers(&db_path, &[("thread-1", "custom", 0)]);
    let mut request = thread_provider_prepare_request();
    request["source_provider"] = json!("custom");
    request["target_provider"] = json!("openai");
    let result = prepare_thread_provider(home, true, &request).unwrap();
    assert_eq!(result["status"], "ok");
    assert_eq!(Connection::open(&db_path).unwrap().query_row(
        "SELECT model_provider FROM threads", [], |row| row.get::<_, String>(0),
    ).unwrap(), "openai");
}

#[test]
fn thread_provider_prepare_explicit_target_overrides_root_without_changing_config() {
    for target in ["openai", "relay-beta"] {
        let temp = tempdir().unwrap();
        let home = temp.path();
        write_provider_config_with_tables(home, "custom", &["relay-beta"]);
        let config_before = fs::read(home.join("config.toml")).unwrap();
        let db_path = home.join("state_5.sqlite");
        create_state_db_with_providers(&db_path, &[("thread-1", "custom", 0), ("other", "custom", 0)]);
        create_local_thread_catalog_db(&db_path, &[("thread-1", "custom")]);
        let mut request = thread_provider_prepare_request();
        request["source_provider"] = json!("custom");
        request["target_provider"] = json!(target);

        let result = prepare_thread_provider(home, true, &request).unwrap();
        assert_eq!(result["status"], "ok");
        assert_eq!(result["target_provider"], target);
        assert_eq!(result["changed"], true);
        assert_eq!(result["sqlite_rows_updated"], 2);
        let db = Connection::open(&db_path).unwrap();
        for (table, key) in [("threads", "id"), ("local_thread_catalog", "thread_id")] {
            assert_eq!(db.query_row(
                &format!("SELECT model_provider FROM {table} WHERE {key}='thread-1'"),
                [], |row| row.get::<_, String>(0),
            ).unwrap(), target);
        }
        assert_eq!(db.query_row(
            "SELECT model_provider FROM threads WHERE id='other'", [], |row| row.get::<_, String>(0),
        ).unwrap(), "custom");
        let backup: serde_json::Value = serde_json::from_slice(
            &fs::read(result["backup_path"].as_str().unwrap()).unwrap(),
        ).unwrap();
        assert_eq!(backup["changes"].as_array().unwrap().len(), 2);
        for change in backup["changes"].as_array().unwrap() {
            assert_eq!(change["before"]["model_provider"], "custom");
            assert_eq!(change["after"]["model_provider"], target);
        }

        request["source_provider"] = json!(target);
        let aligned = prepare_thread_provider(home, true, &request).unwrap();
        assert_eq!(aligned["changed"], false);
        assert_eq!(aligned["sqlite_rows_updated"], 0);
        assert!(aligned["backup_path"].is_null());
        assert_eq!(fs::read(home.join("config.toml")).unwrap(), config_before);
        assert_eq!(fs::read_dir(home.join("backups_state/thread-provider-prepare")).unwrap().count(), 1);
    }
}

#[test]
fn thread_provider_prepare_invalid_live_config_never_writes_indexes() {
    for (target, config) in [
        ("custom", Some("model_provider = 'custom'\n")),
        ("custom", Some("model_provider = 'other'\n[model_providers.other]\nname='other'\n")),
        ("custom", Some("model_provider = 'custom'\n[model_providers]\ncustom='invalid'\n")),
        ("custom", Some("model_provider = 'openai'\n[profiles.project.model_providers.custom]\nname='custom'\n")),
        ("custom", Some("model_provider = [\n")),
        ("openai", Some("model_provider = [\n")),
        ("openai", Some("model_providers = 'invalid'\n")),
        ("openai", None),
    ] {
        let temp = tempdir().unwrap();
        let home = temp.path();
        if let Some(config) = config {
            fs::write(home.join("config.toml"), config).unwrap();
        }
        let db_path = home.join("state_5.sqlite");
        create_state_db_with_providers(&db_path, &[("thread-1", "openai", 0)]);
        let before = fs::read(&db_path).unwrap();
        let mut request = thread_provider_prepare_request();
        request["target_provider"] = json!(target);
        assert!(prepare_thread_provider(home, true, &request).is_err(), "{target}: {config:?}");
        assert_eq!(fs::read(&db_path).unwrap(), before);
        assert!(!home.join("backups_state").exists());
    }
}

#[test]
fn thread_provider_prepare_catalog_cas_failure_rolls_back_canonical_in_wal() {
    let temp = tempdir().unwrap();
    let home = temp.path();
    write_provider_config(home, "custom");
    let db_path = home.join("state_5.sqlite");
    create_state_db_with_providers(&db_path, &[("thread-1", "openai", 0)]);
    create_local_thread_catalog_db(&db_path, &[("thread-1", "openai")]);
    let db = Connection::open(&db_path).unwrap();
    db.execute_batch(
        "PRAGMA journal_mode=WAL;
         CREATE TRIGGER reject_catalog BEFORE UPDATE ON local_thread_catalog BEGIN SELECT RAISE(IGNORE); END;",
    ).unwrap();
    let error = prepare_thread_provider(home, true, &thread_provider_prepare_request()).unwrap_err();
    assert!(error.to_string().contains("CAS conflict"), "{error}");
    for table in ["threads", "local_thread_catalog"] {
        assert_eq!(db.query_row(
            &format!("SELECT model_provider FROM {table}"), [], |row| row.get::<_, String>(0),
        ).unwrap(), "openai");
    }
    assert_eq!(fs::read_dir(home.join("backups_state/thread-provider-prepare")).unwrap().count(), 1);
}

#[test]
fn thread_provider_prepare_aligned_catalog_only_changes_and_backs_up_canonical() {
    for split_database in [false, true] {
        let temp = tempdir().unwrap();
        let home = temp.path();
        fs::create_dir_all(home.join("sqlite")).unwrap();
        write_provider_config(home, "custom");
        let canonical = home.join("state_5.sqlite");
        let catalog = if split_database {
            home.join("sqlite/codex-dev.db")
        } else {
            canonical.clone()
        };
        create_state_db_with_providers(&canonical, &[("thread-1", "openai", 0)]);
        create_local_thread_catalog_db(&catalog, &[("thread-1", "custom")]);
        let catalog_db = Connection::open(&catalog).unwrap();
        catalog_db.execute_batch(
            "CREATE TRIGGER reject_catalog_write BEFORE UPDATE ON local_thread_catalog
             BEGIN SELECT RAISE(ABORT, 'aligned catalog must not be written'); END;",
        ).unwrap();

        let result = prepare_thread_provider(home, true, &thread_provider_prepare_request()).unwrap();
        assert_eq!(result["status"], "ok");
        assert_eq!(result["changed"], true);
        assert_eq!(result["sqlite_rows_updated"], 1);
        for (path, table) in [(&canonical, "threads"), (&catalog, "local_thread_catalog")] {
            assert_eq!(Connection::open(path).unwrap().query_row(
                &format!("SELECT model_provider FROM {table}"), [], |row| row.get::<_, String>(0),
            ).unwrap(), "custom");
        }
        let backup: serde_json::Value = serde_json::from_slice(
            &fs::read(result["backup_path"].as_str().unwrap()).unwrap(),
        ).unwrap();
        assert_eq!(backup["changes"].as_array().unwrap().len(), 1);
        assert_eq!(backup["changes"][0]["table"], "threads");
        assert_eq!(backup["changes"][0]["before"]["model_provider"], "openai");
        assert_eq!(backup["changes"][0]["after"]["model_provider"], "custom");
        assert_eq!(Path::new(backup["changes"][0]["database"].as_str().unwrap()), fs::canonicalize(&canonical).unwrap());
    }
}

#[test]
fn thread_provider_prepare_split_indexes_commit_or_roll_back_together_in_wal() {
    for reject_catalog in [false, true] {
        let temp = tempdir().unwrap();
        let home = temp.path();
        fs::create_dir_all(home.join("sqlite")).unwrap();
        write_provider_config(home, "custom");
        let canonical = home.join("state_5.sqlite");
        let other = home.join("sqlite/codex-dev.db");
        create_state_db_with_providers(&canonical, &[("thread-1", "openai", 0)]);
        create_local_thread_catalog_db(&other, &[("thread-1", "openai")]);
        let canonical_db = Connection::open(&canonical).unwrap();
        let catalog_db = Connection::open(&other).unwrap();
        canonical_db.execute_batch("PRAGMA journal_mode=WAL;").unwrap();
        catalog_db.execute_batch("PRAGMA journal_mode=WAL;").unwrap();
        if reject_catalog {
            catalog_db.execute_batch(
                "CREATE TRIGGER reject_catalog BEFORE UPDATE ON local_thread_catalog BEGIN SELECT RAISE(IGNORE); END;",
            ).unwrap();
        }
        let result = prepare_thread_provider(home, true, &thread_provider_prepare_request());
        if reject_catalog {
            assert!(result.unwrap_err().to_string().contains("CAS conflict"));
        } else {
            let result = result.unwrap();
            assert_eq!(result["sqlite_rows_updated"], 2);
            let backup: serde_json::Value = serde_json::from_slice(
                &fs::read(result["backup_path"].as_str().unwrap()).unwrap(),
            ).unwrap();
            assert_eq!(Path::new(backup["changes"][0]["database"].as_str().unwrap()), fs::canonicalize(&canonical).unwrap());
            assert_eq!(Path::new(backup["changes"][1]["database"].as_str().unwrap()), fs::canonicalize(&other).unwrap());
        }
        for (db, table) in [(&canonical_db, "threads"), (&catalog_db, "local_thread_catalog")] {
            assert_eq!(db.query_row(
                &format!("SELECT model_provider FROM {table}"), [], |row| row.get::<_, String>(0),
            ).unwrap(), if reject_catalog { "openai" } else { "custom" });
        }
    }
}

#[test]
fn thread_provider_prepare_duplicate_indexes_fail_before_any_write() {
    for duplicate_canonical in [false, true] {
        let temp = tempdir().unwrap();
        let home = temp.path();
        fs::create_dir_all(home.join("sqlite")).unwrap();
        write_provider_config(home, "custom");
        let canonical = home.join("state_5.sqlite");
        let other = home.join("sqlite/codex-dev.db");
        create_state_db_with_providers(&canonical, &[("thread-1", "openai", 0)]);
        if duplicate_canonical {
            create_state_db_with_providers(&other, &[("thread-1", "openai", 0)]);
        } else {
            create_local_thread_catalog_db(&canonical, &[("thread-1", "openai")]);
            create_local_thread_catalog_db(&other, &[("thread-1", "openai")]);
        }
        let before_canonical = fs::read(&canonical).unwrap();
        let before_other = fs::read(&other).unwrap();
        let error = prepare_thread_provider(home, true, &thread_provider_prepare_request()).unwrap_err();
        assert!(error.to_string().contains(if duplicate_canonical { "Ambiguous canonical" } else { "Ambiguous local catalog" }), "{error}");
        assert_eq!(fs::read(&canonical).unwrap(), before_canonical);
        assert_eq!(fs::read(&other).unwrap(), before_other);
        assert!(!home.join("backups_state").exists());
    }
}

#[test]
fn thread_provider_prepare_honors_lifecycle_lock_and_pending_recovery() {
    let temp = tempdir().unwrap();
    let home = temp.path();
    write_provider_config(home, "custom");
    let db_path = home.join("state_5.sqlite");
    create_state_db_with_providers(&db_path, &[("thread-1", "openai", 0)]);
    let before = fs::read(&db_path).unwrap();
    let guard = codex_plus_data::try_acquire_provider_sync_lifecycle_guard(Some(home)).unwrap();
    assert!(prepare_thread_provider(home, true, &thread_provider_prepare_request()).is_err());
    guard.release().unwrap();
    let pending = home.join("backups_state/provider-sync/unfinished");
    fs::create_dir_all(&pending).unwrap();
    fs::write(pending.join("metadata.json"), br#"{"version":2,"managedBy":"Codex++ provider sync","namespace":"provider-sync"}"#).unwrap();
    fs::write(pending.join("recovery-journal.json"), br#"{"version":1,"state":"prepared","entries":[]}"#).unwrap();
    let error = prepare_thread_provider(home, true, &thread_provider_prepare_request()).unwrap_err();
    assert!(error.to_string().contains("recovery is pending"), "{error}");
    assert!(error.to_string().contains("恢复未完成修复"));
    assert!(error.to_string().contains("unfinished"));
    assert_eq!(fs::read(&db_path).unwrap(), before);
    assert!(!home.join("backups_state/thread-provider-prepare").exists());
}

#[test]
fn recovery_follows_only_an_unambiguous_archived_rollout_and_preserves_appends() {
    for compressed in [false, true] {
        let temp = tempdir().unwrap();
        let home = temp.path();
        write_provider_config(home, "custom");
        let original = home.join("sessions/old/rollout-thread-1.jsonl");
        write_rollout(&original, "openai", "thread-1", "/source");
        let before = fs::read_to_string(&original).unwrap();
        let db_path = home.join("state_5.sqlite");
        create_remote_control_state_db(&db_path, &[("thread-1", "openai", 0, &original)]);
        let backup = interrupt_after_rewrite(home);
        let after = fs::read_to_string(&original).unwrap();
        let append = "{\"type\":\"event_msg\",\"payload\":{\"text\":\"new\"}}\n";
        let mut archived = home.join("archived_sessions/year/rollout-thread-1.jsonl");
        fs::create_dir_all(archived.parent().unwrap()).unwrap();
        let content = format!("{after}{append}");
        if compressed {
            archived.set_extension("jsonl.zst");
            fs::write(&archived, zstd::encode_all(content.as_bytes(), 0).unwrap()).unwrap();
        } else {
            fs::write(&archived, &content).unwrap();
        }
        fs::remove_file(&original).unwrap();
        fs::remove_dir(original.parent().unwrap()).unwrap();
        let db = Connection::open(db_path).unwrap();
        db.execute(
            "UPDATE threads SET archived=1, rollout_path=?1",
            [archived.to_str().unwrap()],
        )
        .unwrap();
        let duplicate = home.join("sessions/rollout-thread-1.jsonl");
        fs::write(&duplicate, &after).unwrap();
        assert!(codex_plus_data::recover_provider_sync_from_backup(home, &backup).is_err());
        assert_eq!(decoded_rollout(&archived), content);
        fs::remove_file(duplicate).unwrap();
        let report = codex_plus_data::recover_provider_sync_from_backup(home, &backup).unwrap();
        assert!(report.completed, "{report:?}");
        assert_eq!(decoded_rollout(&archived), before + append);
        assert!(!original.exists());
        assert!(codex_plus_data::pending_recovery_journal(home).is_none());
    }
}

#[test]
fn active_native_writer_defers_sync_remote_and_both_recovery_paths() {
    use std::io::Write;
    let temp = tempdir().unwrap();
    let home = fs::canonicalize(temp.path()).unwrap();
    let home = home.as_path();
    write_provider_config(home, "custom");
    let path = home.join("sessions/rollout-thread-1.jsonl");
    write_rollout(&path, "openai", "thread-1", "/source");
    let before = fs::read_to_string(&path).unwrap();
    let db_path = home.join("state_5.sqlite");
    create_remote_control_state_db(&db_path, &[("thread-1", "openai", 0, &path)]);
    create_local_thread_catalog_db(&db_path, &[("thread-1", "openai")]);
    let locks = home.join("thread-writer-locks");
    fs::create_dir(&locks).unwrap();
    fs::File::create(locks.join(".coordination.lock")).unwrap();
    let native = fs::File::create(locks.join("thread-1.lock")).unwrap();
    native.try_lock().unwrap();
    let mut handle = fs::OpenOptions::new().append(true).open(&path).unwrap();
    let sync = run_provider_sync(Some(home));
    assert_eq!(sync.changed_session_files, 0);
    assert_eq!(sync.sqlite_rows_updated, 0);
    assert_eq!(
        sync.skipped_locked_rollout_files,
        vec![path.clone()],
        "{sync:?}"
    );
    let remote = run_remote_control_session_finalization_for_thread_with_target(
        Some(home),
        "thread-1",
        "custom",
    );
    assert_eq!(remote.status, ProviderSyncStatus::Skipped, "{remote:?}");
    let db = Connection::open(&db_path).unwrap();
    for table in ["threads", "local_thread_catalog"] {
        let provider: String = db
            .query_row(&format!("SELECT model_provider FROM {table}"), [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(provider, "openai");
    }
    let append = "{\"type\":\"event_msg\",\"payload\":{\"message\":\"preserved\"}}\n";
    handle.write_all(append.as_bytes()).unwrap();
    handle.sync_all().unwrap();
    drop(handle);
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        format!("{before}{append}")
    );
    native.unlock().unwrap();

    let backup = interrupt_after_rewrite(home);
    let after = fs::read_to_string(&path).unwrap();
    native.try_lock().unwrap();
    let mut handle = fs::OpenOptions::new().append(true).open(&path).unwrap();
    let report = codex_plus_data::recover_provider_sync_from_backup(home, &backup).unwrap();
    assert!(!report.completed);
    assert_eq!(report.remaining_rollout_files, 1);
    assert!(prepare_thread_provider(home, true, &thread_provider_prepare_request()).is_err());
    handle.write_all(append.as_bytes()).unwrap();
    handle.sync_all().unwrap();
    drop(handle);
    assert_eq!(fs::read_to_string(&path).unwrap(), after + append);
    native.unlock().unwrap();
    let report = codex_plus_data::recover_provider_sync_from_backup(home, &backup).unwrap();
    assert!(report.completed, "{report:?}");
    assert_eq!(fs::read_to_string(&path).unwrap(), before + append + append);
}

#[test]
fn compressed_rollout_recovery_preserves_conflicts_without_blocking_an_unrelated_thread() {
    use sha2::{Digest, Sha256};
    let temp = tempdir().unwrap();
    let home = temp.path();
    let sessions = home.join("sessions");
    let backup = home.join("backups_state/provider-sync/unfinished");
    fs::create_dir_all(&sessions).unwrap();
    fs::create_dir_all(&backup).unwrap();
    write_provider_config(home, "custom");
    let db = home.join("state_5.sqlite");
    create_state_db_with_providers(&db, &[("thread-1", "openai", 0)]);
    create_local_thread_catalog_db(&db, &[("thread-1", "openai")]);
    let history = sessions.join("rollout-thread-1.jsonl");
    write_rollout(&history, "custom", "thread-1", "/fixture");
    let history_before = fs::read(&history).unwrap();
    let meta = r#"{"type":"session_meta","payload":{"id":"older","model_provider":"openai"}}"#;
    let original = format!("{meta}\r\n{{\"type\":\"turn_context\",\"payload\":{{\"model\":\"fixture\",\"effort\":\"high\"}}}}\n");
    let rewritten = original.replace("openai", "custom");
    let compressed = |text: &str| zstd::stream::encode_all(text.as_bytes(), 1).unwrap();
    let names = ["applied", "unapplied", "missing", "conflict", "plain"];
    let rollout = |name: &str| sessions.join(format!("rollout-{name}.jsonl"));
    let archive = |name: &str| rollout(name).with_extension("jsonl.zst");
    let changes: Vec<_> = names.iter().map(|name| json!({
        "path": rollout(name), "before_sha256": format!("{:x}", Sha256::digest(original.as_bytes())),
        "after_sha256": format!("{:x}", Sha256::digest(rewritten.as_bytes())),
        "original_meta_lines": [meta], "original_mtime": null, "applied": null, "restored": false
    })).collect();
    fs::write(backup.join("metadata.json"), br#"{"version":2,"managedBy":"Codex++ provider sync","namespace":"provider-sync"}"#).unwrap();
    let journal = backup.join("recovery-journal.json");
    fs::write(&journal, json!({"version":1,"state":"prepared","entries":[],"rollouts":changes}).to_string()).unwrap();
    fs::write(archive("applied"), compressed(&rewritten)).unwrap();
    let unchanged = compressed(&original);
    fs::write(archive("unapplied"), &unchanged).unwrap();
    let conflict = compressed("new data\n");
    fs::write(archive("conflict"), &conflict).unwrap();
    fs::write(rollout("plain"), &rewritten).unwrap();
    let prepare = || prepare_thread_provider(home, true, &thread_provider_prepare_request());
    let recover = || codex_plus_data::recover_provider_sync_from_backup(home, &backup).unwrap();
    let first = recover();
    assert!(!first.completed);
    assert_eq!(first.remaining_rollout_files, 2);
    for name in ["missing", "conflict"] {
        assert!(first.recovery_errors.iter().any(|error| error.contains(&format!("rollout-{name}.jsonl"))));
    }
    assert_eq!(fs::read(archive("conflict")).unwrap(), conflict);
    assert_eq!(fs::read(archive("unapplied")).unwrap(), unchanged);
    assert_eq!(fs::read(rollout("plain")).unwrap(), original.as_bytes());
    assert_eq!(zstd::stream::decode_all(fs::File::open(archive("applied")).unwrap()).unwrap(), original.as_bytes());
    assert!(!rollout("applied").exists());
    let journal_before = fs::read(&journal).unwrap();
    assert_eq!(prepare().unwrap()["sqlite_rows_updated"], 2);
    assert_eq!(fs::read(&journal).unwrap(), journal_before);
    assert_eq!(codex_plus_data::pending_recovery_journal(home), Some(journal));
    assert_eq!(run_provider_sync(Some(home)).status, ProviderSyncStatus::PartialFailure);
    for name in ["missing", "conflict"] { fs::write(archive(name), compressed(&rewritten)).unwrap(); }
    assert!(recover().completed);
    assert!(codex_plus_data::pending_recovery_journal(home).is_none());
    assert_eq!(fs::read(history).unwrap(), history_before);
}

#[test]
fn thread_provider_prepare_blocks_overlapping_or_unverifiable_journals() {
    let temp = tempdir().unwrap();
    let home = temp.path();
    write_provider_config(home, "custom");
    let db = home.join("state_5.sqlite");
    create_state_db_with_providers(&db, &[("thread-1", "openai", 0)]);
    let db_before = fs::read(&db).unwrap();
    let backup = home.join("backups_state/provider-sync/unfinished");
    fs::create_dir_all(&backup).unwrap();
    fs::write(backup.join("metadata.json"), br#"{"version":2,"managedBy":"Codex++ provider sync","namespace":"provider-sync"}"#).unwrap();
    let journal = backup.join("recovery-journal.json");
    for (meta, entries) in [
        (r#"{"type":"session_meta","payload":{"id":"thread-1"}}"#, json!([])),
        (r#"{"type":"session_meta","payload":{}}"#, json!([])),
        (r#"{"type":"session_meta","payload":{"id":"other"}}"#, json!([
            {"database": db, "state": "commit_intent", "changes": [{
                "table": "threads", "keys": {"id": {"Text": "thread-1"}},
                "before": {"model_provider": {"Text": "openai"}},
                "after": {"model_provider": {"Text": "custom"}}
            }]}
        ])),
    ] {
        fs::write(&journal, json!({
            "version": 1, "state": "prepared", "entries": entries,
            "rollouts": [{
                "path": home.join("sessions/rollout-old.jsonl"),
                "before_sha256": "", "after_sha256": "",
                "original_meta_lines": [meta],
                "original_mtime": null, "applied": null, "restored": false
            }]
        }).to_string()).unwrap();
        let error = prepare_thread_provider(home, true, &thread_provider_prepare_request()).unwrap_err();
        assert!(error.to_string().contains("恢复未完成修复"), "{error}");
    }
    assert_eq!(fs::read(db).unwrap(), db_before);
    assert!(!home.join("backups_state/thread-provider-prepare").exists());
}

#[test]
fn rollout_recovery_handles_provable_append_only_for_plain_and_compressed_and_unblocks_prepare() {
    use sha2::{Digest, Sha256};

    let meta_before = r#"{"type":"session_meta","payload":{"id":"thread-1","model_provider":"openai","cwd":"/fixture"}}"#;
    let history_event = r#"{"type":"turn_context","payload":{"model":"fixture","effort":"high"}}"#;
    let p_text = format!("{meta_before}\r\n{history_event}\n");
    let q_text = p_text.replace(r#""model_provider":"openai""#, r#""model_provider":"custom""#);
    // 故意保留非规范空格与键序，验证追加区 E 必须逐字节原样保留而不被重新序列化。
    let appended_e = "{\"type\":\"thread_settings_applied\",  \"payload\": { \"b\": 2, \"a\": 1 }}\n{\"type\":\"event_msg\",\"payload\":{\"type\":\"agent_message\",\"text\":\"keep-exact\"}}\n";
    let p_sha = format!("{:x}", Sha256::digest(p_text.as_bytes()));
    let q_sha = format!("{:x}", Sha256::digest(q_text.as_bytes()));
    let compress = |bytes: &[u8]| zstd::stream::encode_all(bytes, 1).unwrap();

    for compressed in [false, true] {
        for include_lengths in [false, true] {
            for (label, current_text, expect_unchanged_file) in [
                ("p_only", p_text.clone(), true),
                ("q_only", q_text.clone(), false),
                ("p_append", format!("{p_text}{appended_e}"), true),
                ("q_append", format!("{q_text}{appended_e}"), false),
            ] {
                let temp = tempdir().unwrap();
                let home = temp.path();
                let sessions = home.join("sessions");
                let backup = home.join("backups_state/provider-sync/unfinished");
                fs::create_dir_all(&sessions).unwrap();
                fs::create_dir_all(&backup).unwrap();
                write_provider_config(home, "custom");
                let db = home.join("state_5.sqlite");
                create_state_db_with_providers(&db, &[("thread-1", "openai", 0)]);
                create_local_thread_catalog_db(&db, &[("thread-1", "openai")]);

                let plain_path = sessions.join("rollout-thread-1.jsonl");
                let storage_path = if compressed {
                    plain_path.with_extension("jsonl.zst")
                } else {
                    plain_path.clone()
                };
                let initial_bytes = if compressed {
                    compress(current_text.as_bytes())
                } else {
                    current_text.as_bytes().to_vec()
                };
                fs::write(&storage_path, &initial_bytes).unwrap();

                let mut rollout_entry = json!({
                    "path": plain_path,
                    "before_sha256": p_sha,
                    "after_sha256": q_sha,
                    "original_meta_lines": [meta_before],
                    "original_mtime": null,
                    "applied": null,
                    "restored": false
                });
                if include_lengths {
                    rollout_entry["before_bytes"] = json!(p_text.len() as u64);
                    rollout_entry["after_bytes"] = json!(q_text.len() as u64);
                }
                fs::write(
                    backup.join("metadata.json"),
                    br#"{"version":2,"managedBy":"Codex++ provider sync","namespace":"provider-sync"}"#,
                )
                .unwrap();
                fs::write(
                    backup.join("recovery-journal.json"),
                    json!({
                        "version": 1,
                        "state": "partial_failure",
                        "entries": [],
                        "files": [],
                        "rollouts": [rollout_entry]
                    })
                    .to_string(),
                )
                .unwrap();

                let first = codex_plus_data::recover_provider_sync_from_backup(home, &backup)
                    .expect("recover should succeed");
                assert!(
                    first.completed,
                    "case {label} (compressed={compressed}, lengths={include_lengths}) failed: {:?}",
                    first.recovery_errors
                );
                assert_eq!(first.remaining_rollout_files, 0, "case {label}");
                assert!(first.recovery_errors.is_empty(), "case {label}");

                let raw_after = fs::read(&storage_path).unwrap();
                if expect_unchanged_file {
                    assert_eq!(
                        raw_after, initial_bytes,
                        "case {label} should not rewrite file when history is already P"
                    );
                }
                let decoded_after = if compressed {
                    assert!(!plain_path.exists());
                    zstd::stream::decode_all(fs::File::open(&storage_path).unwrap()).unwrap()
                } else {
                    raw_after
                };
                let expected_decoded = if label.ends_with("append") {
                    format!("{p_text}{appended_e}")
                } else {
                    p_text.clone()
                };
                assert_eq!(
                    decoded_after,
                    expected_decoded.as_bytes(),
                    "case {label} decoded bytes mismatch"
                );

                // 重复恢复幂等
                let second = codex_plus_data::recover_provider_sync_from_backup(home, &backup)
                    .expect("second recover should be idempotent");
                assert!(second.completed, "case {label} repeat failed");
                assert_eq!(second.remaining_rollout_files, 0);
                assert!(codex_plus_data::pending_recovery_journal(home).is_none());

                // 恢复后准备发送索引应成功对齐 A -> B
                let prepared = prepare_thread_provider(home, true, &thread_provider_prepare_request())
                    .expect("prepare_thread_provider should succeed after recovery");
                assert_eq!(prepared["status"], "ok");
                assert_eq!(prepared["sqlite_rows_updated"], 2);
            }
        }
    }
}

#[test]
fn prepare_thread_provider_resolves_provable_append_for_current_thread_even_with_unrelated_conflict() {
    use sha2::{Digest, Sha256};

    let meta_before = r#"{"type":"session_meta","payload":{"id":"thread-1","model_provider":"openai","cwd":"/fixture"}}"#;
    let history_event = r#"{"type":"event_msg","payload":{"type":"user_message","text":"hi"}}"#;
    let p_text = format!("{meta_before}\n{history_event}\n");
    let q_text = p_text.replace(r#""model_provider":"openai""#, r#""model_provider":"custom""#);
    let appended_e = "{\"type\":\"thread_settings_applied\", \"payload\": {\"effort\":\"high\"}}\n";
    let p_sha = format!("{:x}", Sha256::digest(p_text.as_bytes()));
    let q_sha = format!("{:x}", Sha256::digest(q_text.as_bytes()));
    let other_meta = r#"{"type":"session_meta","payload":{"id":"thread-other","model_provider":"openai"}}"#;
    let compress = |bytes: &[u8]| zstd::stream::encode_all(bytes, 1).unwrap();

    for compressed in [false, true] {
        for is_q_prefix in [false, true] {
            let temp = tempdir().unwrap();
            let home = temp.path();
            let sessions = home.join("sessions");
            let backup = home.join("backups_state/provider-sync/unfinished");
            fs::create_dir_all(&sessions).unwrap();
            fs::create_dir_all(&backup).unwrap();
            write_provider_config(home, "custom");
            let db = home.join("state_5.sqlite");
            create_state_db_with_providers(&db, &[("thread-1", "openai", 0)]);
            create_local_thread_catalog_db(&db, &[("thread-1", "openai")]);

            let plain_t = sessions.join("rollout-thread-1.jsonl");
            let storage_t = if compressed {
                plain_t.with_extension("jsonl.zst")
            } else {
                plain_t.clone()
            };
            let current_t = format!("{}{}", if is_q_prefix { &q_text } else { &p_text }, appended_e);
            let initial_t_bytes = if compressed {
                compress(current_t.as_bytes())
            } else {
                current_t.as_bytes().to_vec()
            };
            fs::write(&storage_t, &initial_t_bytes).unwrap();

            // 另一个无关会话存在真实内容冲突，不能因为放行当前会话就跳过整个 journal。
            let plain_other = sessions.join("rollout-thread-other.jsonl");
            let other_conflict_bytes = b"{\"type\":\"session_meta\",\"payload\":{\"id\":\"thread-other\",\"model_provider\":\"tampered\"}}\n";
            fs::write(&plain_other, other_conflict_bytes).unwrap();

            fs::write(
                backup.join("metadata.json"),
                br#"{"version":2,"managedBy":"Codex++ provider sync","namespace":"provider-sync"}"#,
            )
            .unwrap();
            let journal_path = backup.join("recovery-journal.json");
            fs::write(
                &journal_path,
                json!({
                    "version": 1,
                    "state": "partial_failure",
                    "entries": [],
                    "files": [],
                    "rollouts": [
                        {
                            "path": plain_t,
                            "before_sha256": p_sha,
                            "after_sha256": q_sha,
                            "original_meta_lines": [meta_before],
                            "original_mtime": null,
                            "applied": null,
                            "restored": false
                        },
                        {
                            "path": plain_other,
                            "before_sha256": "0000000000000000000000000000000000000000000000000000000000000000",
                            "after_sha256": "1111111111111111111111111111111111111111111111111111111111111111",
                            "original_meta_lines": [other_meta],
                            "original_mtime": null,
                            "applied": null,
                            "restored": false
                        }
                    ]
                })
                .to_string(),
            )
            .unwrap();

            let prepared = prepare_thread_provider(home, true, &thread_provider_prepare_request())
                .unwrap_or_else(|err| {
                    panic!(
                        "prepare should resolve provable append (compressed={compressed}, is_q={is_q_prefix}): {err:#}"
                    )
                });
            assert_eq!(prepared["status"], "ok");
            assert_eq!(prepared["sqlite_rows_updated"], 2);

            let raw_t_after = fs::read(&storage_t).unwrap();
            if !is_q_prefix {
                assert_eq!(raw_t_after, initial_t_bytes, "P||E should not be rewritten");
            }
            let decoded_t_after = if compressed {
                zstd::stream::decode_all(fs::File::open(&storage_t).unwrap()).unwrap()
            } else {
                raw_t_after
            };
            assert_eq!(decoded_t_after, format!("{p_text}{appended_e}").as_bytes());

            // 无关冲突会话文件与 journal 仍须保留，不能跳过整个 journal。
            assert_eq!(fs::read(&plain_other).unwrap(), other_conflict_bytes);
            assert_eq!(
                codex_plus_data::pending_recovery_journal(home),
                Some(journal_path.clone())
            );
            let journal_value: serde_json::Value =
                serde_json::from_slice(&fs::read(&journal_path).unwrap()).unwrap();
            assert_eq!(journal_value["state"], "partial_failure");
            assert_eq!(journal_value["rollouts"][0]["restored"], true);
            assert_eq!(journal_value["rollouts"][1]["restored"], false);
        }
    }
}

#[test]
fn rollout_recovery_and_prepare_reject_tampered_truncated_conflicting_meta_or_db_entries() {
    use sha2::{Digest, Sha256};

    let meta_before = r#"{"type":"session_meta","payload":{"id":"thread-1","model_provider":"openai","cwd":"/fixture"}}"#;
    let history_event = r#"{"type":"event_msg","payload":{"type":"user_message","text":"history"}}"#;
    let p_text = format!("{meta_before}\n{history_event}\n");
    let q_text = p_text.replace(r#""model_provider":"openai""#, r#""model_provider":"custom""#);
    let valid_append = r#"{"type":"thread_settings_applied","payload":{}}"#;
    let p_sha = format!("{:x}", Sha256::digest(p_text.as_bytes()));
    let q_sha = format!("{:x}", Sha256::digest(q_text.as_bytes()));
    let compress = |bytes: &[u8]| zstd::stream::encode_all(bytes, 1).unwrap();

    // 1. 历史中间被修改、历史被截断、追加区截断、追加区含冲突 session_meta、原始元数据身份不符/额外字段变更
    let cases: Vec<(&str, String, String, String, String)> = vec![
        (
            "history_modified",
            format!("{}\n{valid_append}\n", q_text.replace("history", "tampered")),
            meta_before.to_string(),
            p_sha.clone(),
            q_sha.clone(),
        ),
        (
            "history_truncated",
            q_text[..q_text.len() - 10].to_string(),
            meta_before.to_string(),
            p_sha.clone(),
            q_sha.clone(),
        ),
        (
            "append_truncated",
            format!("{q_text}{{\"type\":\"thread_settings_applied\",\"payload\":"),
            meta_before.to_string(),
            p_sha.clone(),
            q_sha.clone(),
        ),
        (
            "append_conflicting_session_meta",
            format!(
                "{q_text}{valid_append}\n{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"thread-1\",\"model_provider\":\"other\"}}}}\n"
            ),
            meta_before.to_string(),
            p_sha.clone(),
            q_sha.clone(),
        ),
        (
            "meta_identity_mismatch",
            format!("{}{valid_append}\n", q_text.replace("thread-1", "thread-other")),
            meta_before.to_string(),
            p_sha.clone(),
            format!(
                "{:x}",
                Sha256::digest(q_text.replace("thread-1", "thread-other").as_bytes())
            ),
        ),
        (
            "meta_extra_field_changed",
            format!("{}{valid_append}\n", q_text.replace("/fixture", "/other-cwd")),
            meta_before.to_string(),
            p_sha.clone(),
            format!(
                "{:x}",
                Sha256::digest(q_text.replace("/fixture", "/other-cwd").as_bytes())
            ),
        ),
    ];

    for compressed in [false, true] {
        for (name, file_text, original_meta, case_p_sha, case_q_sha) in &cases {
            let temp = tempdir().unwrap();
            let home = temp.path();
            let sessions = home.join("sessions");
            let backup = home.join("backups_state/provider-sync/unfinished");
            fs::create_dir_all(&sessions).unwrap();
            fs::create_dir_all(&backup).unwrap();
            write_provider_config(home, "custom");
            let db = home.join("state_5.sqlite");
            create_state_db_with_providers(&db, &[("thread-1", "openai", 0)]);
            let db_before = fs::read(&db).unwrap();

            let plain_path = sessions.join("rollout-thread-1.jsonl");
            let storage_path = if compressed {
                plain_path.with_extension("jsonl.zst")
            } else {
                plain_path.clone()
            };
            let initial_bytes = if compressed {
                compress(file_text.as_bytes())
            } else {
                file_text.as_bytes().to_vec()
            };
            fs::write(&storage_path, &initial_bytes).unwrap();

            fs::write(
                backup.join("metadata.json"),
                br#"{"version":2,"managedBy":"Codex++ provider sync","namespace":"provider-sync"}"#,
            )
            .unwrap();
            fs::write(
                backup.join("recovery-journal.json"),
                json!({
                    "version": 1,
                    "state": "partial_failure",
                    "entries": [],
                    "files": [],
                    "rollouts": [{
                        "path": plain_path,
                        "before_sha256": case_p_sha,
                        "after_sha256": case_q_sha,
                        "original_meta_lines": [original_meta],
                        "original_mtime": null,
                        "applied": null,
                        "restored": false
                    }]
                })
                .to_string(),
            )
            .unwrap();

            let report = codex_plus_data::recover_provider_sync_from_backup(home, &backup).unwrap();
            assert!(
                !report.completed,
                "case {name} (compressed={compressed}) must NOT auto-complete"
            );
            assert_eq!(report.remaining_rollout_files, 1, "case {name}");
            assert!(!report.recovery_errors.is_empty(), "case {name}");
            assert_eq!(
                fs::read(&storage_path).unwrap(),
                initial_bytes,
                "case {name} must preserve original file untouched"
            );

            let prepare_err =
                prepare_thread_provider(home, true, &thread_provider_prepare_request()).unwrap_err();
            assert!(
                prepare_err.to_string().contains("recovery is pending"),
                "case {name}: {prepare_err}"
            );
            assert_eq!(fs::read(&storage_path).unwrap(), initial_bytes);
            assert_eq!(fs::read(&db).unwrap(), db_before);
        }
    }

    // 2. 当 journal 仍有数据库 entries 待补偿时，即使当前会话是可证明的 Q || E，也不得绕过事务约束放行。
    let temp = tempdir().unwrap();
    let home = temp.path();
    let sessions = home.join("sessions");
    let backup = home.join("backups_state/provider-sync/unfinished");
    fs::create_dir_all(&sessions).unwrap();
    fs::create_dir_all(&backup).unwrap();
    write_provider_config(home, "custom");
    let db = home.join("state_5.sqlite");
    create_state_db_with_providers(&db, &[("thread-1", "openai", 0)]);
    let db_before = fs::read(&db).unwrap();
    let plain_path = sessions.join("rollout-thread-1.jsonl");
    let q_append = format!("{q_text}{valid_append}\n");
    fs::write(&plain_path, &q_append).unwrap();
    fs::write(
        backup.join("metadata.json"),
        br#"{"version":2,"managedBy":"Codex++ provider sync","namespace":"provider-sync"}"#,
    )
    .unwrap();
    fs::write(
        backup.join("recovery-journal.json"),
        json!({
            "version": 1,
            "state": "partial_failure",
            "entries": [{
                "database": db,
                "state": "commit_intent",
                "changes": [{
                    "table": "threads",
                    "keys": {"id": {"Text": "thread-1"}},
                    "before": {"model_provider": {"Text": "openai"}},
                    "after": {"model_provider": {"Text": "custom"}}
                }]
            }],
            "files": [],
            "rollouts": [{
                "path": plain_path,
                "before_sha256": p_sha,
                "after_sha256": q_sha,
                "original_meta_lines": [meta_before],
                "original_mtime": null,
                "applied": null,
                "restored": false
            }]
        })
        .to_string(),
    )
    .unwrap();

    let err = prepare_thread_provider(home, true, &thread_provider_prepare_request()).unwrap_err();
    assert!(err.to_string().contains("recovery is pending"), "{err}");
    assert_eq!(fs::read_to_string(&plain_path).unwrap(), q_append);
    assert_eq!(fs::read(&db).unwrap(), db_before);
}

#[test]
fn provider_sync_journal_records_before_and_after_byte_lengths() {
    let temp = tempdir().unwrap();
    let home = temp.path().join("home");
    fs::create_dir_all(home.join("sqlite")).unwrap();
    write_provider_config(&home, "target");
    let rollout = home.join("sessions/rollout-thread-1.jsonl");
    write_rollout(&rollout, "openai", "thread-1", "C:/workspace");
    let expected_before_len = fs::metadata(&rollout).unwrap().len();
    let expected_after_len = fs::read_to_string(&rollout)
        .unwrap()
        .replace(r#""model_provider":"openai""#, r#""model_provider":"target""#)
        .len() as u64;
    let db = home.join("sqlite/state_5.sqlite");
    create_state_db_with_providers(&db, &[("thread-1", "openai", 0)]);
    Connection::open(&db)
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER fixture_abort BEFORE UPDATE ON threads BEGIN SELECT RAISE(ABORT,'fixture failure'); END;",
        )
        .unwrap();

    let result = run_provider_sync(Some(&home));
    assert_eq!(result.status, ProviderSyncStatus::Failed);
    let journal_path = result.recovery_journal_path.unwrap();
    let journal: serde_json::Value =
        serde_json::from_slice(&fs::read(&journal_path).unwrap()).unwrap();
    assert_eq!(
        journal["rollouts"][0]["before_bytes"].as_u64(),
        Some(expected_before_len)
    );
    assert_eq!(
        journal["rollouts"][0]["after_bytes"].as_u64(),
        Some(expected_after_len)
    );
}

#[test]
fn pending_full_sync_journal_blocks_both_remote_control_writers_without_changes() {
    let temp=tempdir().unwrap();let home=temp.path().join("home");fs::create_dir_all(&home).unwrap();write_provider_config(&home,"apigather");
    let db=home.join("state_5.sqlite");create_state_db_with_providers(&db,&[("thread-1","openai",0)]);
    let rollout=home.join("sessions/rollout-thread-1.jsonl");write_rollout(&rollout,"openai","thread-1","C:/workspace");
    let before_db=fs::read(&db).unwrap();let before_rollout=fs::read(&rollout).unwrap();
    let backup=home.join("backups_state/provider-sync/unfinished");fs::create_dir_all(&backup).unwrap();
    fs::write(backup.join("metadata.json"),br#"{"version":2,"managedBy":"Codex++ provider sync","namespace":"provider-sync"}"#).unwrap();
    let journal=backup.join("recovery-journal.json");fs::write(&journal,br#"{"version":1,"state":"prepared","entries":[]}"#).unwrap();
    let catalog=run_remote_control_session_catalog_recovery_for_thread_with_target(Some(&home),"thread-1","apigather");
    let finalization=run_remote_control_session_finalization_for_thread_with_target(Some(&home),"thread-1","apigather");
    for result in [catalog,finalization] {
        assert_eq!(result.status,ProviderSyncStatus::PartialFailure);assert_eq!(result.recovery_journal_path.as_ref(),Some(&journal));assert_eq!(result.changed_session_files,0);assert_eq!(result.sqlite_rows_updated,0);
    }
    assert!(fs::read(&db).unwrap()==before_db);assert!(fs::read(&rollout).unwrap()==before_rollout);
    assert_eq!(fs::read_dir(home.join("backups_state/provider-sync")).unwrap().count(),1);
}

#[test]
fn cross_database_failure_reports_backup_and_complete_or_conditional_partial_recovery() {
    for concurrent in [false, true] {
        let temp = tempdir().unwrap();
        let home = temp.path().join("home");
        fs::create_dir_all(home.join("sqlite")).unwrap();
        write_provider_config(&home, "target");
        let rollout = home.join("sessions/rollout-thread-1.jsonl");
        write_rollout(&rollout, "openai", "thread-1", "C:/workspace");
        let a = home.join("sqlite/state_5.sqlite");
        let b = home.join("state_5.sqlite");
        create_state_db_with_providers(&a, &[("thread-1", "openai", 0)]);
        create_state_db_with_providers(&b, &[("thread-1", "openai", 0)]);
        Connection::open(&b).unwrap().execute_batch("CREATE TRIGGER fixture_abort BEFORE UPDATE ON threads BEGIN SELECT RAISE(ABORT,'fixture failure'); END;").unwrap();
        let result = run_provider_sync_with_target_and_progress(Some(&home), None, |progress| {
            if concurrent && progress.phase == ProviderSyncProgressPhase::RollingBack {
                Connection::open(&a)
                    .unwrap()
                    .execute("UPDATE threads SET model_provider='concurrent'", [])
                    .unwrap();
            }
        });
        assert_eq!(
            result.status,
            if concurrent {
                ProviderSyncStatus::PartialFailure
            } else {
                ProviderSyncStatus::Failed
            },
            "{result:?}"
        );
        assert!(result.backup_dir.as_ref().unwrap().is_dir());
        assert!(result.recovery_journal_path.as_ref().unwrap().is_file());
        assert_eq!(
            Connection::open(&a)
                .unwrap()
                .query_row("SELECT model_provider FROM threads LIMIT 1", [], |r| r
                    .get::<_, String>(
                    0
                ))
                .unwrap(),
            if concurrent { "concurrent" } else { "openai" }
        );
        assert!(fs::read_to_string(&rollout).unwrap().contains("openai"));
        if concurrent {
            assert!(result.sqlite_rows_updated > 0);
            assert!(!result.recovery_errors.is_empty());
            let blocked = run_provider_sync(Some(&home));
            assert_eq!(blocked.status, ProviderSyncStatus::PartialFailure);
            assert_eq!(blocked.recovery_journal_path, result.recovery_journal_path);
            let first = codex_plus_data::recover_provider_sync_from_backup(
                &home,
                result.backup_dir.as_ref().unwrap(),
            )
            .unwrap();
            assert!(!first.completed);
            Connection::open(&a)
                .unwrap()
                .execute("UPDATE threads SET model_provider='target'", [])
                .unwrap();
            let recovered = codex_plus_data::recover_provider_sync_from_backup(
                &home,
                result.backup_dir.as_ref().unwrap(),
            )
            .unwrap();
            assert!(recovered.completed, "{recovered:?}");
            assert!(codex_plus_data::pending_recovery_journal(&home).is_none());
            let journal: serde_json::Value =
                serde_json::from_slice(&fs::read(recovered.recovery_journal_path).unwrap())
                    .unwrap();
            assert_eq!(journal["state"], "rolled_back");
        } else {
            assert_eq!(result.sqlite_rows_updated, 0);
            assert!(result.recovery_errors.is_empty());
            let recovered = codex_plus_data::recover_provider_sync_from_backup(
                &home,
                result.backup_dir.as_ref().unwrap(),
            )
            .unwrap();
            assert!(recovered.completed);
        }
    }
}

struct CodexHomeEnvGuard {
    previous: Option<OsString>,
}

impl CodexHomeEnvGuard {
    fn set(path: &Path) -> Self {
        let previous = std::env::var_os("CODEX_HOME");
        unsafe {
            std::env::set_var("CODEX_HOME", path);
        }
        Self { previous }
    }
}

impl Drop for CodexHomeEnvGuard {
    fn drop(&mut self) {
        unsafe {
            match &self.previous {
                Some(value) => std::env::set_var("CODEX_HOME", value),
                None => std::env::remove_var("CODEX_HOME"),
            }
        }
    }
}

fn write_rollout(path: &Path, provider: &str, thread_id: &str, cwd: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let first = json!({
        "type": "session_meta",
        "payload": {
            "id": thread_id,
            "model_provider": provider,
            "cwd": cwd
        }
    });
    let event = json!({"type": "event_msg", "payload": {"type": "user_message"}});
    fs::write(path, format!("{first}\n{event}\n")).unwrap();
}

fn write_provider_config(home: &Path, current_provider: &str) {
    write_provider_config_with_tables(home, current_provider, &[]);
}

fn write_provider_config_with_tables(
    home: &Path,
    current_provider: &str,
    additional_providers: &[&str],
) {
    let mut providers = vec![current_provider];
    providers.extend_from_slice(additional_providers);
    providers.sort_unstable();
    providers.dedup();

    let mut config = format!("model_provider = {current_provider:?}\n");
    for provider in providers {
        config.push_str(&format!(
            "\n[model_providers.{provider:?}]\nname = {provider:?}\n"
        ));
    }
    fs::write(home.join("config.toml"), config).unwrap();
}

fn write_catalog_rollout(path: &Path) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, "").unwrap();
}

fn catalog_eligibility_thread_snapshot(path: &Path) -> Vec<serde_json::Value> {
    let db = Connection::open(path).unwrap();
    db.prepare(
        "SELECT id, model_provider, archived, has_user_event, cwd, title, rollout_path, source,
                created_at_ms, updated_at_ms, thread_source, git_branch, agent_role
         FROM threads ORDER BY id",
    )
    .unwrap()
    .query_map([], |row| {
        Ok(json!({
            "id": row.get::<_, String>(0)?,
            "model_provider": row.get::<_, String>(1)?,
            "archived": row.get::<_, i64>(2)?,
            "has_user_event": row.get::<_, i64>(3)?,
            "cwd": row.get::<_, String>(4)?,
            "title": row.get::<_, String>(5)?,
            "rollout_path": row.get::<_, String>(6)?,
            "source": row.get::<_, String>(7)?,
            "created_at_ms": row.get::<_, i64>(8)?,
            "updated_at_ms": row.get::<_, i64>(9)?,
            "thread_source": row.get::<_, Option<String>>(10)?,
            "git_branch": row.get::<_, Option<String>>(11)?,
            "agent_role": row.get::<_, String>(12)?,
        }))
    })
    .unwrap()
    .collect::<rusqlite::Result<Vec<_>>>()
    .unwrap()
}

fn rollout_files_snapshot(path: &Path) -> Vec<(String, Vec<u8>, SystemTime)> {
    let mut snapshot = fs::read_dir(path)
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            let path = entry.path();
            (
                entry.file_name().to_string_lossy().to_string(),
                fs::read(&path).unwrap(),
                fs::metadata(path).unwrap().modified().unwrap(),
            )
        })
        .collect::<Vec<_>>();
    snapshot.sort_by(|left, right| left.0.cmp(&right.0));
    snapshot
}

fn catalog_rows_snapshot(path: &Path) -> Vec<(String, String)> {
    let db = Connection::open(path).unwrap();
    db.prepare("SELECT host_id, thread_id FROM local_thread_catalog ORDER BY host_id, thread_id")
        .unwrap()
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap()
}

fn write_subagent_rollout(path: &Path, provider: &str, thread_id: &str, cwd: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let first = json!({
        "type": "session_meta",
        "payload": {
            "id": thread_id,
            "model_provider": provider,
            "cwd": cwd,
            "source": { "subagent": { "thread_spawn": { "depth": 1 } } }
        }
    });
    let event = json!({"type": "event_msg", "payload": {"type": "user_message"}});
    fs::write(path, format!("{first}\n{event}\n")).unwrap();
}

fn session_index_line(id: &str, title: &str) -> String {
    json!({
        "id": id,
        "thread_name": title,
        "updated_at": "2026-07-13T12:00:00.000Z"
    })
    .to_string()
}

fn write_rollout_with_providers(path: &Path, providers: &[&str], thread_id: &str, cwd: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut lines = Vec::new();
    for provider in providers {
        lines.push(
            json!({
                "type": "session_meta",
                "payload": {
                    "id": thread_id,
                    "model_provider": provider,
                    "cwd": cwd
                }
            })
            .to_string(),
        );
        lines.push(json!({"type": "event_msg", "payload": {"type": "task_started"}}).to_string());
    }
    lines.push(json!({"type": "event_msg", "payload": {"type": "user_message"}}).to_string());
    fs::write(path, format!("{}\n", lines.join("\n"))).unwrap();
}

fn create_state_db(path: &Path) {
    let db = Connection::open(path).unwrap();
    db.execute(
        "CREATE TABLE threads (id TEXT PRIMARY KEY, model_provider TEXT, archived INTEGER, has_user_event INTEGER, cwd TEXT)",
        [],
    )
    .unwrap();
    db.execute(
        "INSERT INTO threads VALUES ('thread-1', 'old-provider', 0, 0, 'C:/old')",
        [],
    )
    .unwrap();
}

fn create_state_db_with_providers(path: &Path, rows: &[(&str, &str, i64)]) {
    let db = Connection::open(path).unwrap();
    db.execute(
        "CREATE TABLE threads (id TEXT PRIMARY KEY, model_provider TEXT, archived INTEGER, has_user_event INTEGER, cwd TEXT)",
        [],
    )
    .unwrap();
    for (id, provider, archived) in rows {
        db.execute(
            "INSERT INTO threads VALUES (?1, ?2, ?3, 1, 'C:/workspace')",
            (id, provider, archived),
        )
        .unwrap();
    }
}

fn create_remote_control_state_db(path: &Path, rows: &[(&str, &str, i64, &Path)]) {
    let db = Connection::open(path).unwrap();
    db.execute(
        "CREATE TABLE threads (
            id TEXT PRIMARY KEY, model_provider TEXT, archived INTEGER, has_user_event INTEGER,
            cwd TEXT, title TEXT, rollout_path TEXT, source TEXT, created_at_ms INTEGER,
            updated_at_ms INTEGER, thread_source TEXT, git_branch TEXT
        )",
        [],
    )
    .unwrap();
    for (id, provider, archived, rollout_path) in rows {
        db.execute(
            "INSERT INTO threads VALUES (?1, ?2, ?3, 1, 'C:/workspace', ?1, ?4, 'vscode', 100000, 200000, NULL, NULL)",
            (
                id,
                provider,
                archived,
                rollout_path.to_string_lossy().to_string(),
            ),
        )
        .unwrap();
    }
}

fn create_local_thread_catalog_db(path: &Path, rows: &[(&str, &str)]) {
    let db = Connection::open(path).unwrap();
    db.execute(
        "CREATE TABLE local_thread_catalog (
            host_id TEXT NOT NULL,
            thread_id TEXT NOT NULL,
            display_title TEXT NOT NULL,
            source_created_at REAL NOT NULL,
            source_updated_at REAL NOT NULL,
            cwd TEXT NOT NULL,
            source_kind TEXT NOT NULL,
            source_detail TEXT,
            model_provider TEXT NOT NULL,
            git_branch TEXT,
            observation_sequence INTEGER NOT NULL,
            missing_candidate INTEGER NOT NULL DEFAULT 0,
            thread_source TEXT,
            PRIMARY KEY (host_id, thread_id)
        )",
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
    db.execute(
        "CREATE TABLE local_thread_catalog_sync_state (
            host_id TEXT PRIMARY KEY,
            watermark_updated_at REAL,
            initial_build_complete INTEGER NOT NULL DEFAULT 0,
            observation_sequence INTEGER NOT NULL DEFAULT 0,
            last_full_reconciled_at INTEGER
        )",
        [],
    )
    .unwrap();
    db.execute(
        "INSERT INTO local_thread_catalog_sync_state VALUES ('local', 100, 1, 0, 100)",
        [],
    )
    .unwrap();
    for (index, (thread_id, provider)) in rows.iter().enumerate() {
        db.execute(
            "INSERT INTO local_thread_catalog (
                host_id, thread_id, display_title, source_created_at, source_updated_at, cwd,
                source_kind, source_detail, model_provider, git_branch, observation_sequence,
                missing_candidate, thread_source
            ) VALUES ('local', ?1, ?1, 100, 100, 'C:/workspace', 'cli', '', ?2, NULL, ?3, 0, 'user')",
            (thread_id, provider, index as i64 + 1),
        )
        .unwrap();
    }
}

#[test]
fn remote_control_recovery_candidate_requires_a_recent_unarchived_openai_thread() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join(".codex");
    fs::create_dir_all(&home).unwrap();
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let db = Connection::open(home.join("state_5.sqlite")).unwrap();
    db.execute(
        "CREATE TABLE threads (
            id TEXT PRIMARY KEY,
            model_provider TEXT,
            archived INTEGER,
            created_at_ms INTEGER
        )",
        [],
    )
    .unwrap();
    for (id, provider, archived, created_at_ms) in [
        ("recent", "openai", 0, now_ms),
        ("stale", "openai", 0, now_ms - 16 * 60 * 1000),
        ("archived", "openai", 1, now_ms),
        ("custom", "custom", 0, now_ms),
    ] {
        db.execute(
            "INSERT INTO threads VALUES (?1, ?2, ?3, ?4)",
            (id, provider, archived, created_at_ms),
        )
        .unwrap();
    }
    drop(db);

    assert!(remote_control_session_recovery_candidate_exists(Some(&home), "recent").unwrap());
    assert!(!remote_control_session_recovery_candidate_exists(Some(&home), "stale").unwrap());
    assert!(!remote_control_session_recovery_candidate_exists(Some(&home), "archived").unwrap());
    assert!(!remote_control_session_recovery_candidate_exists(Some(&home), "custom").unwrap());
}

#[test]
fn provider_sync_targets_default_to_codex_home_env() {
    let _lock = CODEX_HOME_ENV_LOCK.lock().unwrap();
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("custom-codex-home");
    fs::create_dir_all(&home).unwrap();
    write_provider_config(&home, "custom");
    let _guard = CodexHomeEnvGuard::set(&home);

    let targets = load_provider_sync_targets(None);

    assert_eq!(targets.current_provider, "custom");
    assert!(targets.targets.iter().any(|target| target.id == "custom"));
}

#[test]
fn provider_sync_targets_merge_config_rollout_sqlite_and_sort_current_first() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join(".codex");
    fs::create_dir(&home).unwrap();
    fs::write(
        home.join("config.toml"),
        r#"model_provider = "custom"

[model_providers.custom]
name = "custom"

[model_providers.apigather]
name = "apigather"
"#,
    )
    .unwrap();
    write_rollout(
        &home.join("sessions/2026/rollout-openai.jsonl"),
        "openai",
        "thread-openai",
        "C:/workspace/openai",
    );
    write_rollout(
        &home.join("archived_sessions/rollout-legacy.jsonl"),
        "legacy-provider",
        "thread-legacy",
        "C:/workspace/legacy",
    );
    create_state_db_with_providers(
        &home.join("state_5.sqlite"),
        &[
            ("thread-sqlite", "sqlite-provider", 0),
            ("thread-openai", "openai", 1),
        ],
    );

    let targets = load_provider_sync_targets(Some(&home));

    assert_eq!(targets.current_provider, "custom");
    let ids = targets
        .targets
        .iter()
        .map(|target| target.id.as_str())
        .collect::<Vec<_>>();
    assert_eq!(
        ids,
        vec![
            "custom",
            "apigather",
            "legacy-provider",
            "openai",
            "sqlite-provider",
        ]
    );
    let custom = targets
        .targets
        .iter()
        .find(|target| target.id == "custom")
        .unwrap();
    assert!(custom.is_current_provider);
    assert!(custom.is_resolvable);
    assert!(custom.unavailable_reason.is_none());
    assert!(custom.sources.contains(&ProviderSyncTargetSource::Config));
    let apigather = targets
        .targets
        .iter()
        .find(|target| target.id == "apigather")
        .unwrap();
    assert!(apigather.is_resolvable);
    assert!(apigather.unavailable_reason.is_none());
    let openai = targets
        .targets
        .iter()
        .find(|target| target.id == "openai")
        .unwrap();
    assert!(openai.sources.contains(&ProviderSyncTargetSource::Config));
    assert!(openai.sources.contains(&ProviderSyncTargetSource::Rollout));
    assert!(openai.sources.contains(&ProviderSyncTargetSource::Sqlite));
    assert!(openai.is_resolvable);
    assert!(openai.unavailable_reason.is_none());
    let legacy = targets
        .targets
        .iter()
        .find(|target| target.id == "legacy-provider")
        .unwrap();
    assert_eq!(legacy.sources, vec![ProviderSyncTargetSource::Rollout]);
    assert!(!legacy.is_resolvable);
    assert!(legacy.unavailable_reason.is_some());
    let sqlite_only = targets
        .targets
        .iter()
        .find(|target| target.id == "sqlite-provider")
        .unwrap();
    assert!(!sqlite_only.is_resolvable);
    assert!(sqlite_only.unavailable_reason.is_some());
}

#[test]
fn provider_sync_resolves_exact_generic_provider_ids_case_sensitively() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join(".codex");
    fs::create_dir(&home).unwrap();
    write_provider_config_with_tables(
        &home,
        "relay-alpha",
        &["relay-beta", "relay.alpha", "relay/prod", "中转甲"],
    );
    write_rollout(
        &home.join("sessions/rollout-history-only.jsonl"),
        "RELAY-ALPHA",
        "thread-history",
        "C:/workspace",
    );

    assert_eq!(
        validate_provider_sync_target(Some(&home), None).unwrap(),
        "relay-alpha"
    );
    assert_eq!(
        validate_provider_sync_target(Some(&home), Some("relay-beta")).unwrap(),
        "relay-beta"
    );
    assert_eq!(
        validate_provider_sync_target(Some(&home), Some("relay.alpha")).unwrap(),
        "relay.alpha"
    );
    assert!(validate_provider_sync_target(Some(&home), Some("RELAY-ALPHA")).is_err());

    let targets = load_provider_sync_targets(Some(&home));
    let current = targets.targets.first().unwrap();
    assert_eq!(current.id, "relay-alpha");
    assert!(current.is_current_provider);
    assert!(current.is_resolvable);
    for provider in ["relay-beta", "relay.alpha", "relay/prod", "中转甲"] {
        assert_eq!(
            validate_provider_sync_target(Some(&home), Some(provider)).unwrap(),
            provider
        );
        let target = targets
            .targets
            .iter()
            .find(|target| target.id == provider)
            .unwrap();
        assert!(target.is_resolvable, "{provider}");
        assert!(target.unavailable_reason.is_none(), "{provider}");
    }
    let history_only = targets
        .targets
        .iter()
        .find(|target| target.id == "RELAY-ALPHA")
        .unwrap();
    assert!(!history_only.is_resolvable);
    assert!(history_only.unavailable_reason.is_some());
}

#[test]
fn provider_sync_targets_hide_the_internal_managed_session_alias() {
    // #2791：受管会话的 session_meta 记下了内部别名 codex_plus_managed，当前配置没有
    // 对应表时，它以「选不了」的状态一直挂在同步目标下拉里。
    let tmp = tempdir().unwrap();
    let home = tmp.path().join(".codex");
    fs::create_dir(&home).unwrap();
    write_provider_config_with_tables(&home, "custom", &[]);
    write_rollout(
        &home.join("sessions/rollout-managed.jsonl"),
        "codex_plus_managed",
        "thread-managed",
        "C:/workspace",
    );

    let targets = load_provider_sync_targets(Some(&home));
    assert!(
        targets
            .targets
            .iter()
            .all(|target| target.id != "codex_plus_managed")
    );
    let current = targets.targets.first().unwrap();
    assert_eq!(current.id, "custom");
    assert!(current.is_resolvable);

    // 配置里即便有同名兼容表，也不能把历史会话迁移到内部别名上。
    write_provider_config_with_tables(&home, "custom", &["codex_plus_managed"]);
    let targets = load_provider_sync_targets(Some(&home));
    assert!(
        targets
            .targets
            .iter()
            .all(|target| target.id != "codex_plus_managed")
    );
    assert!(validate_provider_sync_target(Some(&home), Some("codex_plus_managed")).is_err());
    assert!(is_provider_sync_internal_alias("codex_plus_managed"));
    assert!(!is_provider_sync_internal_alias("custom"));
}

#[test]
fn provider_sync_requires_an_exact_live_table_before_writing_history() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join(".codex");
    fs::create_dir(&home).unwrap();
    fs::write(
        home.join("config.toml"),
        "model_provider = \"relay-alpha\"\n\n[model_providers]\nrelay-beta = \"not-a-table\"\n",
    )
    .unwrap();
    let rollout = home.join("sessions/rollout-exact-target.jsonl");
    write_rollout(&rollout, "openai", "thread-1", "C:/workspace");
    let original_rollout = fs::read_to_string(&rollout).unwrap();

    assert!(validate_provider_sync_target(Some(&home), None).is_err());
    assert!(validate_provider_sync_target(Some(&home), Some("relay-beta")).is_err());
    let result = run_provider_sync(Some(&home));

    assert_eq!(result.status, ProviderSyncStatus::Skipped);
    assert!(result.message.contains("not resolvable"));
    assert!(result.backup_dir.is_none());
    assert_eq!(fs::read_to_string(rollout).unwrap(), original_rollout);
    assert!(!home.join("backups_state/provider-sync").exists());
}

#[test]
fn provider_sync_treats_openai_as_builtin_in_a_valid_live_config() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join(".codex");
    fs::create_dir(&home).unwrap();
    fs::write(home.join("config.toml"), "# use the built-in provider\n").unwrap();

    assert_eq!(
        validate_provider_sync_target(Some(&home), None).unwrap(),
        "openai"
    );
    let targets = load_provider_sync_targets(Some(&home));
    let openai = targets
        .targets
        .iter()
        .find(|target| target.id == "openai")
        .unwrap();
    assert!(openai.is_current_provider);
    assert!(openai.is_resolvable);
}

#[test]
fn provider_sync_follows_external_switches_without_changing_config_or_auth() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join(".codex");
    fs::create_dir(&home).unwrap();
    let rollout = home.join("sessions/rollout-switch.jsonl");
    write_rollout(&rollout, "openai", "thread-1", "C:/workspace");
    let original_body = fs::read_to_string(&rollout)
        .unwrap()
        .split_once('\n')
        .unwrap()
        .1
        .to_string();
    let db_path = home.join("state_5.sqlite");
    create_state_db(&db_path);
    let auth = b"{\"OPENAI_API_KEY\":\"fixture-only\"}\n";
    fs::write(home.join("auth.json"), auth).unwrap();

    for provider in ["relay-alpha", "relay-beta", "relay-alpha", "openai"] {
        // Model an external switcher replacing config before repair starts.
        if provider == "openai" {
            fs::write(home.join("config.toml"), "# built-in provider\n").unwrap();
        } else {
            write_provider_config(&home, provider);
        }
        let config = fs::read(home.join("config.toml")).unwrap();
        let result = run_provider_sync(Some(&home));
        assert_eq!(
            result.status,
            ProviderSyncStatus::Synced,
            "{}",
            result.message
        );
        assert_eq!(result.target_provider, provider);
        assert_eq!(fs::read(home.join("config.toml")).unwrap(), config);
        assert_eq!(fs::read(home.join("auth.json")).unwrap(), auth);
        let text = fs::read_to_string(&rollout).unwrap();
        let (meta, body) = text.split_once('\n').unwrap();
        assert_eq!(body, original_body);
        let meta: serde_json::Value = serde_json::from_str(meta).unwrap();
        assert_eq!(meta["payload"]["model_provider"], provider);
        let db = Connection::open(&db_path).unwrap();
        let actual: String = db
            .query_row(
                "SELECT model_provider FROM threads WHERE id = 'thread-1'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(actual, provider);
    }
}

#[test]
fn provider_sync_rejects_missing_or_malformed_config_without_writes_or_secret_errors() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join(".codex");
    fs::create_dir(&home).unwrap();
    let rollout = home.join("sessions/rollout-invalid-config.jsonl");
    write_rollout(&rollout, "relay-alpha", "thread-1", "C:/workspace");
    let original = fs::read(&rollout).unwrap();
    let missing = run_provider_sync(Some(&home));
    assert_eq!(missing.status, ProviderSyncStatus::Skipped);
    assert_eq!(load_provider_sync_targets(Some(&home)).current_provider, "");
    let config = "model_provider = \"relay-alpha\"\nsecret = \"fixture-private-token\"\nbroken = [";
    fs::write(home.join("config.toml"), config).unwrap();
    let result = run_provider_sync(Some(&home));
    assert_eq!(result.status, ProviderSyncStatus::Skipped);
    assert!(!result.message.contains("fixture-private-token"));
    assert!(
        load_provider_sync_targets(Some(&home))
            .targets
            .iter()
            .all(|target| !target.is_resolvable)
    );
    assert_eq!(fs::read(&rollout).unwrap(), original);
    assert_eq!(fs::read_to_string(home.join("config.toml")).unwrap(), config);
    assert!(!home.join("backups_state/provider-sync").exists());
    assert!(!home.join("tmp/provider-sync.lock").exists());
}

#[test]
fn provider_sync_maps_official_mixed_to_custom_provider_id() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join(".codex");
    fs::create_dir(&home).unwrap();
    fs::write(
        home.join("config.toml"),
        r#"model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://example.com/v1"
experimental_bearer_token = "sk-test"
"#,
    )
    .unwrap();
    let rollout = home.join("sessions/2026/rollout-official-mix.jsonl");
    write_rollout(&rollout, "openai", "thread-1", "C:/workspace");
    create_state_db(&home.join("state_5.sqlite"));

    let result = run_provider_sync(Some(&home));

    assert_eq!(result.status, ProviderSyncStatus::Synced);
    assert_eq!(result.target_provider, "custom");
    assert_eq!(result.changed_session_files, 1);
    assert_eq!(result.sqlite_provider_rows_updated, 1);
    let first: serde_json::Value = serde_json::from_str(
        fs::read_to_string(&rollout)
            .unwrap()
            .lines()
            .next()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(first["payload"]["model_provider"], "custom");
    let db = Connection::open(home.join("state_5.sqlite")).unwrap();
    let provider: String = db
        .query_row(
            "SELECT model_provider FROM threads WHERE id = 'thread-1'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(provider, "custom");
}

fn interrupt_after_rewrite(home: &Path) -> std::path::PathBuf {
    let interrupted = std::panic::catch_unwind(|| {
        run_provider_sync_with_target_and_progress(Some(home), None, |progress| {
            if progress.phase == ProviderSyncProgressPhase::UpdatingIndexes
                && progress.applied_rewrite_files > 0
            {
                panic!("模拟写入后中断");
            }
        })
    });
    assert!(interrupted.is_err());
    codex_plus_data::pending_recovery_journal(home)
        .unwrap()
        .parent()
        .unwrap()
        .to_owned()
}

fn decoded_rollout(path: &Path) -> String {
    if path.extension().unwrap() == "zst" {
        String::from_utf8(zstd::decode_all(fs::File::open(path).unwrap()).unwrap()).unwrap()
    } else {
        fs::read_to_string(path).unwrap()
    }
}

#[test]
fn provider_sync_recalculates_inherited_bytes_and_prefers_registered_leaf_cwd() {
    const ROOT: &str = "019e1f2a-aaaa-7bbb-8ccc-0123456789ab";
    const MIDDLE: &str = "019e1f2a-bbbb-7bbb-8ccc-0123456789ab";
    const LEAF: &str = "019e1f2a-cccc-7bbb-8ccc-0123456789ab";
    let target = "long_provider_for_history";
    for compressed in [false, true] {
        let home = tempdir().unwrap();
        let home = home.path();
        write_provider_config(home, target);
        let save = |dir: &str, id: &str, body: &str| {
            let ext = if compressed { "jsonl.zst" } else { "jsonl" };
            let path = home.join(dir).join(format!("rollout-{id}.{ext}"));
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            if compressed {
                fs::write(&path, zstd::encode_all(body.as_bytes(), 0).unwrap()).unwrap();
            } else {
                fs::write(&path, body).unwrap();
            }
            path
        };
        let first = json!({"type":"session_meta","ordinal":0,
            "payload":{"id":ROOT,"model_provider":"old","cwd":"/old"}});
        let event = json!({"type":"event_msg","ordinal":1,"payload":{"text":"先前的消息"}});
        let mut prefix = format!("{first}\r\n{event}");
        // 使父片的截止点由三位增长为四位，第三片还要计入第二片元数据的增量。
        prefix.push_str(&" ".repeat(990 - prefix.len()));
        if compressed {
            prefix.push_str("\r\n");
        }
        let original = if compressed {
            format!("{prefix}{{\"type\":\"discarded\",\"ordinal\":2}}\n")
        } else {
            prefix.clone()
        };
        let root = save("sessions", ROOT, &original);
        let middle_text = format!(
            "{}\n",
            json!({"type":"session_meta","ordinal":2,
            "payload":{"id":ROOT,"model_provider":target,"cwd":"/middle","history_base":{
                "thread_id":ROOT,"end_ordinal_exclusive":2,"end_byte_offset":prefix.len()}}})
        );
        let middle = save("sessions", MIDDLE, &middle_text);
        let leaf_text = format!(
            "{}\n",
            json!({"type":"session_meta","ordinal":3,
            "payload":{"id":ROOT,"model_provider":"old","cwd":"/current","history_base":{
                "thread_id":MIDDLE,"end_ordinal_exclusive":3,"end_byte_offset":middle_text.len()}}})
        );
        let leaf = save("archived_sessions", LEAF, &leaf_text);
        let db_path = home.join("state_5.sqlite");
        create_remote_control_state_db(&db_path, &[(ROOT, "old", 1, &leaf)]);
        let db = Connection::open(&db_path).unwrap();
        db.execute("UPDATE threads SET cwd='/current'", []).unwrap();
        let backup = interrupt_after_rewrite(home);
        let recovery = codex_plus_data::recover_provider_sync_from_backup(home, &backup).unwrap();
        assert!(recovery.completed, "{recovery:?}");
        assert_eq!(decoded_rollout(&root), original);
        assert_eq!(decoded_rollout(&middle), middle_text);
        assert_eq!(decoded_rollout(&leaf), leaf_text);

        let synced = run_provider_sync(Some(home));
        assert_eq!(synced.status, ProviderSyncStatus::Synced, "{synced:?}");
        assert_eq!(synced.changed_session_files, 3);
        let rewritten = decoded_rollout(&root);
        let cutoff = rewritten
            .split_inclusive('\n')
            .take(2)
            .map(str::len)
            .sum::<usize>();
        assert!(cutoff > 1000);
        let middle_body = decoded_rollout(&middle);
        let mid: serde_json::Value = serde_json::from_str(&middle_body).unwrap();
        let last: serde_json::Value = serde_json::from_str(&decoded_rollout(&leaf)).unwrap();
        assert_eq!(mid["payload"]["history_base"]["end_byte_offset"], cutoff);
        assert_eq!(
            last["payload"]["history_base"]["end_byte_offset"],
            middle_body.len()
        );
        assert_eq!(
            db.query_row("SELECT cwd FROM threads", [], |row| row.get::<_, String>(0))
                .unwrap(),
            "/current"
        );
        assert_eq!(run_provider_sync(Some(home)).changed_session_files, 0);
    }
}

#[test]
fn provider_sync_skips_invalid_history_and_external_dependencies_as_a_unit() {
    let root = "019e1f2a-aaaa-7bbb-8ccc-0123456789ab";
    for child in [root, "fork"] {
        let home = tempdir().unwrap();
        let home = home.path();
        write_provider_config(home, "target");
        let source = home.join(format!("sessions/rollout-{root}.jsonl"));
        write_rollout(&source, "old", root, "/old");
        let leaf = home.join("sessions/rollout-page.jsonl");
        let bytes = if child == root {
            7
        } else {
            fs::metadata(&source).unwrap().len()
        };
        let record = json!({"type":"session_meta","payload":{"id":child,"model_provider":"old",
            "history_base":{"thread_id":root,"end_byte_offset":bytes}}});
        fs::write(&leaf, format!("{record}\n")).unwrap();
        let (before_source, before_leaf) = (fs::read(&source).unwrap(), fs::read(&leaf).unwrap());
        create_remote_control_state_db(&home.join("state_5.sqlite"), &[(root, "old", 0, &source)]);
        let sync = run_provider_sync(Some(home));
        assert_eq!(sync.changed_session_files, 0, "{sync:?}");
        assert_eq!(sync.skipped_locked_rollout_files.len(), 2);
        assert_eq!(fs::read(&source).unwrap(), before_source);
        assert_eq!(fs::read(&leaf).unwrap(), before_leaf);
        assert_eq!(sync.sqlite_rows_updated, 0);
    }
}

#[test]
fn provider_sync_defers_a_new_page_and_its_already_scanned_parent() {
    const ROOT: &str = "019e1f2a-aaaa-7bbb-8ccc-0123456789ab";
    for owner in [ROOT, "fork"] {
        let temp = tempdir().unwrap();
        let home = temp.path();
        write_provider_config(home, "long-target-name");
        let parent = home.join(format!("sessions/rollout-{ROOT}.jsonl"));
        let leaf = home.join("sessions/rollout-new.jsonl");
        write_rollout(&parent, "old", ROOT, "/old");
        let initial = fs::read(&parent).unwrap();
        let db_path = home.join("state_5.sqlite");
        create_remote_control_state_db(&db_path, &[(ROOT, "old", 0, &parent)]);
        let page = format!(
            "{}\n",
            json!({
                "type":"session_meta",
                "payload":{"id":owner,"model_provider":"old",
                    "history_base":{"thread_id":ROOT,"end_byte_offset":initial.len()}}
            })
        );
        let sync = run_provider_sync_with_target_and_progress(Some(home), None, |progress| {
            if progress.phase == ProviderSyncProgressPhase::Planning {
                fs::write(&leaf, &page).unwrap();
            }
        });
        assert_eq!(sync.status, ProviderSyncStatus::Synced, "{sync:?}");
        assert_eq!(sync.changed_session_files, 0);
        assert_eq!(sync.skipped_locked_rollout_files.len(), 2);
        assert_eq!(sync.sqlite_rows_updated, 0);
        assert_eq!(fs::read(parent).unwrap(), initial);
        assert_eq!(fs::read_to_string(leaf).unwrap(), page);
        assert!(codex_plus_data::pending_recovery_journal(home).is_none());
    }
}

#[test]
fn provider_sync_defers_metadata_without_a_recoverable_identity() {
    for with_identified_sibling in [false, true] {
        let temp = tempdir().unwrap();
        let home = temp.path();
        write_provider_config(home, "target");
        let path = home.join("sessions/rollout-test.jsonl");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut source = format!(
            "{}\n",
            json!({"type":"session_meta","payload":{"model_provider":"old"}})
        );
        if with_identified_sibling {
            source.push_str(&format!(
                "{}\n",
                json!({"type":"session_meta","payload":{"id":"same","model_provider":"old"}})
            ));
        }
        fs::write(&path, &source).unwrap();
        let db_path = home.join("state_5.sqlite");
        create_remote_control_state_db(&db_path, &[("same", "old", 0, &path)]);
        let result = run_provider_sync(Some(home));
        assert_eq!(result.changed_session_files, 0, "{result:?}");
        assert_eq!(result.skipped_locked_rollout_files, vec![path.clone()]);
        assert_eq!(result.sqlite_rows_updated, 0);
        assert_eq!(fs::read_to_string(path).unwrap(), source);
        assert!(codex_plus_data::pending_recovery_journal(home).is_none());
    }
}

#[test]
fn provider_sync_compensates_an_earlier_sibling_after_a_late_append() {
    use std::io::Write;
    let temp = tempdir().unwrap();
    let home = temp.path();
    write_provider_config(home, "target");
    let first = home.join("sessions/rollout-a.jsonl");
    let second = home.join("sessions/rollout-b.jsonl");
    let other = home.join("sessions/rollout-c.jsonl");
    write_rollout(&first, "old", "same", "/first");
    write_rollout(&second, "old", "same", "/second");
    write_rollout(&other, "old", "other", "/other");
    let before_a = fs::read(&first).unwrap();
    let before_b = fs::read_to_string(&second).unwrap();
    let db_path = home.join("state_5.sqlite");
    create_remote_control_state_db(
        &db_path,
        &[("same", "old", 0, &second), ("other", "old", 0, &other)],
    );
    let mut appended = false;
    let append = "{\"type\":\"event_msg\",\"payload\":{\"message\":\"later\"}}\n";
    let result = run_provider_sync_with_target_and_progress(Some(home), None, |progress| {
        if progress.phase == ProviderSyncProgressPhase::Rewriting
            && progress.applied_rewrite_files == 1
            && !appended
        {
            fs::OpenOptions::new()
                .append(true)
                .open(&second)
                .unwrap()
                .write_all(append.as_bytes())
                .unwrap();
            appended = true;
        }
    });
    assert!(appended);
    assert_eq!(result.status, ProviderSyncStatus::Synced, "{result:?}");
    assert_eq!(result.changed_session_files, 1);
    assert_eq!(
        result.skipped_locked_rollout_files,
        vec![first.clone(), second.clone()]
    );
    assert_eq!(fs::read(first).unwrap(), before_a);
    assert_eq!(fs::read_to_string(second).unwrap(), before_b + append);
    assert!(fs::read_to_string(other).unwrap().contains("target"));
    let db = Connection::open(db_path).unwrap();
    let row: (String, String) = db
        .query_row(
            "SELECT model_provider, cwd FROM threads WHERE id='same'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(row, ("old".into(), "C:/workspace".into()));
    assert!(codex_plus_data::pending_recovery_journal(home).is_none());
}

#[test]
fn provider_sync_rolls_back_ignored_and_reverted_forward_writes() {
    for trigger in [
        "BEFORE UPDATE OF model_provider ON threads BEGIN SELECT RAISE(IGNORE); END;",
        "AFTER UPDATE OF model_provider ON threads BEGIN UPDATE threads SET model_provider=OLD.model_provider; END;",
        "AFTER UPDATE OF cwd ON threads BEGIN UPDATE threads SET model_provider='old-provider'; END;",
        "BEFORE UPDATE OF model_provider ON local_thread_catalog BEGIN SELECT RAISE(IGNORE); END;",
        "BEFORE UPDATE OF cwd ON threads BEGIN SELECT RAISE(IGNORE); END;",
        "BEFORE UPDATE OF has_user_event ON threads BEGIN SELECT RAISE(IGNORE); END;",
    ] {
        let home = tempdir().unwrap();
        let home = home.path();
        write_provider_config(home, "target");
        let path = home.join("sessions/rollout-record.jsonl");
        write_rollout(&path, "old-provider", "thread-1", "/current");
        let original = fs::read(&path).unwrap();
        let db_path = home.join("state_5.sqlite");
        create_state_db(&db_path);
        create_local_thread_catalog_db(&db_path, &[("thread-1", "old-provider")]);
        let db = Connection::open(db_path).unwrap();
        db.execute_batch(&format!("CREATE TRIGGER fixture {trigger}"))
            .unwrap();
        let result = run_provider_sync(Some(home));
        assert_eq!(
            result.status,
            ProviderSyncStatus::Failed,
            "{trigger}: {result:?}"
        );
        assert_eq!(fs::read(&path).unwrap(), original);
        for table in ["threads", "local_thread_catalog"] {
            let value: String = db
                .query_row(&format!("SELECT model_provider FROM {table}"), [], |r| {
                    r.get(0)
                })
                .unwrap();
            assert_eq!(value, "old-provider");
        }
        assert!(codex_plus_data::pending_recovery_journal(home).is_none());
    }
}

#[test]
fn provider_sync_rewrites_all_session_meta_model_providers() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join(".codex");
    fs::create_dir(&home).unwrap();
    write_provider_config(&home, "apigather");
    let rollout = home.join("sessions/2026/rollout-multi-meta.jsonl");
    write_rollout_with_providers(
        &rollout,
        &["openai", "ccx", "CodexPlusPlus"],
        "thread-1",
        "C:/workspace",
    );
    create_state_db(&home.join("state_5.sqlite"));

    let result = run_provider_sync(Some(&home));

    assert_eq!(result.status, ProviderSyncStatus::Synced);
    assert_eq!(result.target_provider, "apigather");
    assert_eq!(result.changed_session_files, 1);

    let providers = fs::read_to_string(&rollout)
        .unwrap()
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|record| record["type"] == "session_meta")
        .map(|record| {
            record["payload"]["model_provider"]
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect::<Vec<_>>();
    assert_eq!(providers, vec!["apigather", "apigather", "apigather"]);
}

#[test]
fn provider_sync_streams_large_rollout_without_losing_non_meta_content() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join(".codex");
    fs::create_dir(&home).unwrap();
    write_provider_config(&home, "apigather");
    let rollout = home.join("sessions/2026/rollout-large.jsonl");
    fs::create_dir_all(rollout.parent().unwrap()).unwrap();
    let session_meta = json!({
        "type": "session_meta",
        "payload": {
            "id": "large-thread",
            "model_provider": "openai",
            "cwd": "C:/workspace"
        }
    })
    .to_string();
    let large_event = json!({
        "type": "event_msg",
        "payload": { "blob": "x".repeat(2 * 1024 * 1024) }
    })
    .to_string();
    let tail_event = json!({"type": "event_msg", "payload": {"type": "user_message"}})
        .to_string();
    let original = format!("{session_meta}\n{large_event}\n{tail_event}\n");
    fs::write(&rollout, &original).unwrap();

    let result = run_provider_sync(Some(&home));

    assert_eq!(result.status, ProviderSyncStatus::Synced);
    assert_eq!(result.changed_session_files, 1);
    let next = fs::read_to_string(&rollout).unwrap();
    let mut lines = next.lines();
    let rewritten_meta: serde_json::Value = serde_json::from_str(lines.next().unwrap()).unwrap();
    assert_eq!(rewritten_meta["payload"]["model_provider"], "apigather");
    assert_eq!(lines.next(), Some(large_event.as_str()));
    assert_eq!(lines.next(), Some(tail_event.as_str()));
    assert_eq!(lines.next(), None);
}

#[test]
fn provider_sync_reports_stream_progress() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join(".codex");
    fs::create_dir(&home).unwrap();
    write_provider_config(&home, "apigather");
    for index in 0..3 {
        write_rollout(
            &home.join(format!("sessions/rollout-progress-{index}.jsonl")),
            "openai",
            &format!("thread-{index}"),
            "C:/workspace",
        );
    }
    let mut progress = Vec::new();

    let result = run_provider_sync_with_target_and_progress(Some(&home), None, |event| {
        progress.push(event);
    });

    assert_eq!(result.status, ProviderSyncStatus::Synced);
    assert!(progress.iter().any(|event| {
        event.phase == ProviderSyncProgressPhase::Scanning
            && event.total_rollout_files == 3
            && event.scanned_rollout_files == 3
    }));
    assert!(progress.iter().any(|event| {
        event.phase == ProviderSyncProgressPhase::Planning && event.planned_rewrite_files == 3
    }));
    assert!(progress.iter().any(|event| {
        event.phase == ProviderSyncProgressPhase::Rewriting
            && event.planned_rewrite_files == 3
            && event.applied_rewrite_files == 3
    }));
    assert_eq!(progress.last().map(|event| &event.phase), Some(&ProviderSyncProgressPhase::Complete));
}

#[cfg(not(windows))]
#[test]
fn provider_sync_reports_rollback_when_rewrite_write_fails() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join(".codex");
    fs::create_dir(&home).unwrap();
    write_provider_config(&home, "apigather");
    let first_rollout = home.join("sessions/rollout-a.jsonl");
    // 原文件名合法，但带唯一临时后缀的文件名超过文件系统上限。
    let blocked_rollout = home
        .join("sessions")
        .join(format!("rollout-b-{}.jsonl", "x".repeat(239)));
    let untouched = home.join("sessions/rollout-c.jsonl");
    write_rollout(&first_rollout, "openai", "thread-a", "C:/workspace");
    write_rollout(&blocked_rollout, "openai", "thread-b", "C:/workspace");
    write_rollout(&untouched, "openai", "thread-c", "C:/workspace");
    let original_first_rollout = fs::read(&first_rollout).unwrap();
    let mut progress = Vec::new();

    let result = run_provider_sync_with_target_and_progress(Some(&home), None, |event| {
        if event.phase == ProviderSyncProgressPhase::Rewriting && event.applied_rewrite_files == 1 {
            write_rollout(&untouched, "external", "thread-c", "/external");
        }
        progress.push(event);
    });

    assert_eq!(result.status, ProviderSyncStatus::Failed);
    assert!(result.recovery_errors.is_empty());
    assert!(codex_plus_data::pending_recovery_journal(&home).is_none());
    assert!(fs::read_to_string(untouched).unwrap().contains("external"));
    assert_eq!(fs::read(&first_rollout).unwrap(), original_first_rollout);
    assert!(
        progress
            .iter()
            .any(|event| event.phase == ProviderSyncProgressPhase::RollingBack)
    );
}

#[test]
fn provider_sync_continues_rollback_after_a_conflicted_rollout() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join(".codex");
    fs::create_dir(&home).unwrap();
    write_provider_config(&home, "apigather");
    let first_rollout = home.join("sessions/rollout-a.jsonl");
    let conflicted_rollout = home.join("sessions/rollout-b.jsonl");
    write_rollout(&first_rollout, "openai", "thread-a", "C:/workspace");
    write_rollout(&conflicted_rollout, "openai", "thread-b", "C:/workspace");
    let original_first_rollout = fs::read(&first_rollout).unwrap();
    let external_contents = b"{\"type\":\"event_msg\",\"payload\":{\"changed\":true}}\n";
    let db = Connection::open(home.join("state_5.sqlite")).unwrap();
    db.execute(
        "CREATE TABLE threads (id TEXT PRIMARY KEY, model_provider TEXT, archived INTEGER, has_user_event INTEGER, cwd TEXT)",
        [],
    )
    .unwrap();
    db.execute(
        "INSERT INTO threads VALUES ('thread-a', 'old-provider', 0, 0, 'C:/old')",
        [],
    )
    .unwrap();
    db.execute(
        "INSERT INTO threads VALUES ('thread-b', 'old-provider', 0, 0, 'C:/old')",
        [],
    )
    .unwrap();
    db.execute(
        "CREATE TRIGGER fail_provider_sync_update BEFORE UPDATE ON threads BEGIN SELECT RAISE(ABORT, 'boom'); END",
        [],
    )
    .unwrap();
    drop(db);
    let mut progress = Vec::new();
    let mut conflicted = false;

    let result = run_provider_sync_with_target_and_progress(Some(&home), None, |event| {
        if !conflicted && event.phase == ProviderSyncProgressPhase::UpdatingIndexes {
            fs::write(&conflicted_rollout, external_contents).unwrap();
            conflicted = true;
        }
        progress.push(event);
    });

    assert!(conflicted);
    assert_eq!(result.status, ProviderSyncStatus::PartialFailure);
    assert_eq!(fs::read(&first_rollout).unwrap(), original_first_rollout);
    assert_eq!(fs::read(&conflicted_rollout).unwrap(), external_contents);
    assert!(progress
        .iter()
        .any(|event| event.phase == ProviderSyncProgressPhase::RollingBack));
}

#[cfg(windows)]
#[test]
fn provider_sync_skips_rollout_locked_after_planning() {
    use std::os::windows::fs::OpenOptionsExt;

    let tmp = tempdir().unwrap();
    let home = tmp.path().join(".codex");
    fs::create_dir(&home).unwrap();
    write_provider_config(&home, "apigather");
    let rollout = home.join("sessions/rollout-locked.jsonl");
    write_rollout(&rollout, "openai", "thread-1", "C:/workspace");
    let original_rollout = fs::read(&rollout).unwrap();
    let mut held_rollout: Option<fs::File> = None;

    let result = run_provider_sync_with_target_and_progress(Some(&home), None, |event| {
        if held_rollout.is_none() && event.phase == ProviderSyncProgressPhase::Planning {
            held_rollout = Some(
                fs::OpenOptions::new()
                    .read(true)
                    .share_mode(0)
                    .open(&rollout)
                    .unwrap(),
            );
        }
    });

    assert!(held_rollout.is_some());
    drop(held_rollout);
    assert_eq!(result.status, ProviderSyncStatus::Synced, "{result:?}");
    assert!(result.skipped_locked_rollout_files.contains(&rollout));
    assert_eq!(result.changed_session_files, 0);
    assert_eq!(result.sqlite_rows_updated, 0);
    assert!(codex_plus_data::pending_recovery_journal(&home).is_none());
    assert_eq!(fs::read(&rollout).unwrap(), original_rollout);
}

/// 上面 Windows 用例的 unix 对照：规划后文件变得不可读（PermissionDenied 与共享冲突
/// 同样按「被锁」处理），备份后的哈希复核要跳过它，而不是把整次同步打成失败。
#[cfg(unix)]
#[test]
fn provider_sync_skips_rollout_unreadable_after_planning() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempdir().unwrap();
    let home = tmp.path().join(".codex");
    fs::create_dir(&home).unwrap();
    write_provider_config(&home, "apigather");
    let rollout = home.join("sessions/rollout-blocked.jsonl");
    let writable = home.join("sessions/rollout-writable.jsonl");
    write_rollout(&rollout, "openai", "thread-blocked", "C:/workspace");
    write_rollout(&writable, "openai", "thread-writable", "C:/workspace");
    let original_rollout = fs::read(&rollout).unwrap();
    let permissions = fs::metadata(&rollout).unwrap().permissions();
    let mut blocked = false;
    let mut read_denied = false;

    let result = run_provider_sync_with_target_and_progress(Some(&home), None, |event| {
        if !blocked && event.phase == ProviderSyncProgressPhase::Planning {
            fs::set_permissions(&rollout, fs::Permissions::from_mode(0)).unwrap();
            read_denied = fs::File::open(&rollout).is_err();
            blocked = true;
        }
    });

    fs::set_permissions(&rollout, permissions).unwrap();
    assert!(blocked);
    // 特权用户可能绕过权限位，此时没有产生本用例需要的 IO 拒绝。
    if !read_denied {
        return;
    }
    assert_eq!(result.status, ProviderSyncStatus::Synced, "{result:?}");
    assert_eq!(result.changed_session_files, 1);
    assert!(result.skipped_locked_rollout_files.contains(&rollout));
    assert_eq!(fs::read(&rollout).unwrap(), original_rollout);
    assert!(fs::read_to_string(writable).unwrap().contains("apigather"));
}

#[test]
fn provider_sync_skips_rollout_changed_after_scanning() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join(".codex");
    fs::create_dir(&home).unwrap();
    write_provider_config(&home, "apigather");
    let rollout = home.join("sessions/rollout-changed.jsonl");
    write_rollout(&rollout, "openai", "thread-1", "C:/workspace");
    let externally_changed = "{\"type\":\"event_msg\",\"payload\":{\"changed\":true}}\n";
    let mut changed = false;

    let result = run_provider_sync_with_target_and_progress(Some(&home), None, |event| {
        if !changed && event.phase == ProviderSyncProgressPhase::Planning {
            fs::write(&rollout, externally_changed).unwrap();
            changed = true;
        }
    });

    assert_eq!(result.status, ProviderSyncStatus::Synced);
    assert_eq!(result.changed_session_files, 0);
    assert!(result.skipped_locked_rollout_files.contains(&rollout));
    assert_eq!(fs::read_to_string(&rollout).unwrap(), externally_changed);
}

#[test]
fn provider_sync_ignores_spawned_subagent_threads() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join(".codex");
    fs::create_dir(&home).unwrap();
    write_provider_config(&home, "apigather");
    let parent_rollout = home.join("sessions/2026/rollout-parent.jsonl");
    let child_rollout = home.join("sessions/2026/rollout-child.jsonl");
    write_rollout(&parent_rollout, "openai", "parent", "C:/workspace");
    write_rollout(&child_rollout, "openai", "child", "C:/child-new");
    let state = home.join("state_5.sqlite");
    let db = Connection::open(&state).unwrap();
    db.execute(
        "CREATE TABLE threads (id TEXT PRIMARY KEY, model_provider TEXT, archived INTEGER, has_user_event INTEGER, cwd TEXT)",
        [],
    )
    .unwrap();
    db.execute(
        "CREATE TABLE thread_spawn_edges (parent_thread_id TEXT, child_thread_id TEXT)",
        [],
    )
    .unwrap();
    db.execute(
        "INSERT INTO threads VALUES ('parent', 'openai', 0, 1, 'C:/workspace')",
        [],
    )
    .unwrap();
    db.execute(
        "INSERT INTO threads VALUES ('child', 'openai', 0, 0, 'C:/child-old')",
        [],
    )
    .unwrap();
    db.execute(
        "INSERT INTO thread_spawn_edges VALUES ('parent', 'child')",
        [],
    )
    .unwrap();
    drop(db);

    let result = run_provider_sync(Some(&home));

    assert_eq!(result.status, ProviderSyncStatus::Synced);
    assert_eq!(result.changed_session_files, 1);
    let child_first: serde_json::Value = serde_json::from_str(
        fs::read_to_string(&child_rollout)
            .unwrap()
            .lines()
            .next()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(child_first["payload"]["model_provider"], "openai");
    let db = Connection::open(state).unwrap();
    let child: (String, i64, String) = db
        .query_row(
            "SELECT model_provider, has_user_event, cwd FROM threads WHERE id = 'child'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        child,
        ("openai".to_string(), 0, "C:/child-old".to_string())
    );
}

#[test]
fn provider_sync_preserves_marked_subagents_and_explicit_user_priority() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join(".codex");
    fs::create_dir(&home).unwrap();
    write_provider_config(&home, "apigather");

    let structured_rollout = home.join("sessions/2026/rollout-structured-child.jsonl");
    let rollout_child = home.join("sessions/2026/rollout-source-child.jsonl");
    let marked_rollout = home.join("sessions/2026/rollout-marked-child.jsonl");
    let explicit_user_rollout = home.join("sessions/2026/rollout-explicit-user.jsonl");
    let guardian_user_rollout = home.join("sessions/2026/rollout-guardian-user.jsonl");
    write_rollout(
        &structured_rollout,
        "openai",
        "structured-child",
        "C:/structured-new",
    );
    write_subagent_rollout(&rollout_child, "openai", "rollout-child", "C:/rollout-new");
    write_rollout(&marked_rollout, "openai", "marked-child", "C:/marked-new");
    write_rollout(
        &explicit_user_rollout,
        "openai",
        "explicit-user",
        "C:/user-new",
    );
    write_subagent_rollout(
        &guardian_user_rollout,
        "openai",
        "guardian-user",
        "C:/guardian-new",
    );

    let state = home.join("state_5.sqlite");
    let db = Connection::open(&state).unwrap();
    db.execute(
        "CREATE TABLE threads (
            id TEXT PRIMARY KEY, model_provider TEXT, archived INTEGER, has_user_event INTEGER,
            cwd TEXT, source TEXT, thread_source TEXT
        )",
        [],
    )
    .unwrap();
    let structured_source = json!({"subagent": {"thread_spawn": {"depth": 1}}}).to_string();
    for (id, cwd, source, thread_source) in [
        (
            "structured-child",
            "C:/structured-old",
            structured_source.as_str(),
            None,
        ),
        ("rollout-child", "C:/rollout-old", "cli", None),
        ("marked-child", "C:/marked-old", "cli", Some("subagent")),
        (
            "explicit-user",
            "C:/user-old",
            "subagent_review",
            Some("user"),
        ),
        (
            "guardian-user",
            "C:/guardian-old",
            structured_source.as_str(),
            Some("user"),
        ),
    ] {
        db.execute(
            "INSERT INTO threads VALUES (?1, 'openai', 0, 0, ?2, ?3, ?4)",
            rusqlite::params![id, cwd, source, thread_source],
        )
        .unwrap();
    }
    db.execute(
        "CREATE TABLE thread_spawn_edges (parent_thread_id TEXT, child_thread_id TEXT)",
        [],
    )
    .unwrap();
    db.execute(
        "INSERT INTO thread_spawn_edges VALUES ('parent', 'explicit-user')",
        [],
    )
    .unwrap();
    drop(db);

    let result = run_provider_sync(Some(&home));

    assert_eq!(result.status, ProviderSyncStatus::Synced);
    assert_eq!(result.changed_session_files, 1);
    for (path, provider) in [
        (&structured_rollout, "openai"),
        (&rollout_child, "openai"),
        (&marked_rollout, "openai"),
        (&explicit_user_rollout, "apigather"),
        (&guardian_user_rollout, "openai"),
    ] {
        let first: serde_json::Value =
            serde_json::from_str(fs::read_to_string(path).unwrap().lines().next().unwrap())
                .unwrap();
        assert_eq!(first["payload"]["model_provider"], provider);
    }

    let db = Connection::open(state).unwrap();
    for (id, expected) in [
        ("structured-child", ("openai", 0_i64, "C:/structured-old")),
        ("rollout-child", ("openai", 0_i64, "C:/rollout-old")),
        ("marked-child", ("openai", 0_i64, "C:/marked-old")),
        ("explicit-user", ("apigather", 1_i64, "C:/user-new")),
        ("guardian-user", ("openai", 0_i64, "C:/guardian-old")),
    ] {
        let actual: (String, i64, String) = db
            .query_row(
                "SELECT model_provider, has_user_event, cwd FROM threads WHERE id = ?1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(actual, (expected.0.to_string(), expected.1, expected.2.to_string()));
    }
}

#[test]
fn provider_sync_target_discovery_reads_all_session_meta_providers() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join(".codex");
    fs::create_dir(&home).unwrap();
    write_provider_config(&home, "custom");
    write_rollout_with_providers(
        &home.join("sessions/2026/rollout-multi-meta.jsonl"),
        &["openai", "ccx", "CodexPlusPlus"],
        "thread-1",
        "C:/workspace",
    );

    let targets = load_provider_sync_targets(Some(&home));
    let ids = targets
        .targets
        .iter()
        .map(|target| target.id.as_str())
        .collect::<Vec<_>>();

    assert!(ids.contains(&"openai"));
    assert!(ids.contains(&"ccx"));
    assert!(ids.contains(&"CodexPlusPlus"));
}

#[test]
fn provider_sync_updates_rollout_sqlite_visibility_and_creates_backup() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join(".codex");
    fs::create_dir(&home).unwrap();
    write_provider_config(&home, "apigather");
    let rollout = home.join("sessions/2026/rollout-abc.jsonl");
    write_rollout(&rollout, "openai", "thread-1", "C:/workspace");
    create_state_db(&home.join("state_5.sqlite"));

    let result = run_provider_sync(Some(&home));

    assert_eq!(result.status, ProviderSyncStatus::Synced);
    assert_eq!(result.target_provider, "apigather");
    assert_eq!(result.changed_session_files, 1);
    assert_eq!(result.sqlite_rows_updated, 3);
    assert_eq!(result.sqlite_provider_rows_updated, 1);
    assert_eq!(result.sqlite_user_event_rows_updated, 1);
    assert_eq!(result.sqlite_cwd_rows_updated, 1);
    let first: serde_json::Value = serde_json::from_str(
        fs::read_to_string(&rollout)
            .unwrap()
            .lines()
            .next()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(first["payload"]["model_provider"], "apigather");
    let db = Connection::open(home.join("state_5.sqlite")).unwrap();
    let row = db
        .query_row(
            "SELECT model_provider, has_user_event, cwd FROM threads WHERE id = 'thread-1'",
            [],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(
        row,
        ("apigather".to_string(), 1, "C:/workspace".to_string())
    );
    let backup_dir = result.backup_dir.unwrap();
    assert!(backup_dir.join("session-meta-backup.json").exists());
    assert!(backup_dir.join("db/state_5.sqlite").exists());
}

#[test]
fn provider_sync_writes_empty_session_meta_manifest_for_index_only_updates() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join(".codex");
    fs::create_dir(&home).unwrap();
    write_provider_config(&home, "apigather");
    write_rollout(
        &home.join("sessions/rollout-current.jsonl"),
        "apigather",
        "thread-1",
        "C:/workspace",
    );
    create_state_db(&home.join("state_5.sqlite"));

    let result = run_provider_sync(Some(&home));

    assert_eq!(result.status, ProviderSyncStatus::Synced);
    assert_eq!(result.changed_session_files, 0);
    let backup_dir = result
        .backup_dir
        .expect("index-only sync still needs a backup");
    let manifest: Vec<serde_json::Value> = serde_json::from_str(
        &fs::read_to_string(backup_dir.join("session-meta-backup.json")).unwrap(),
    )
    .unwrap();
    assert!(manifest.is_empty());
    let metadata: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(backup_dir.join("metadata.json")).unwrap())
            .unwrap();
    assert_eq!(metadata["changedSessionFiles"], 0);
}

#[test]
fn provider_sync_updates_new_codex_sqlite_directory_db() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join(".codex");
    let sqlite_dir = home.join("sqlite");
    fs::create_dir_all(&sqlite_dir).unwrap();
    write_provider_config(&home, "apigather");
    let rollout = home.join("sessions/2026/rollout-abc.jsonl");
    write_rollout(&rollout, "openai", "thread-1", "C:/workspace");
    let db_path = sqlite_dir.join("codex-dev.db");
    create_state_db(&db_path);

    let result = run_provider_sync(Some(&home));

    assert_eq!(result.status, ProviderSyncStatus::Synced);
    assert_eq!(result.sqlite_rows_updated, 3);
    let db = Connection::open(&db_path).unwrap();
    let row = db
        .query_row(
            "SELECT model_provider, has_user_event, cwd FROM threads WHERE id = 'thread-1'",
            [],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(
        row,
        ("apigather".to_string(), 1, "C:/workspace".to_string())
    );
    let backup_dir = result.backup_dir.unwrap();
    assert!(backup_dir.join("db/sqlite/codex-dev.db").exists());
}

#[test]
fn provider_sync_updates_and_discovers_local_thread_catalog() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join(".codex");
    let sqlite_dir = home.join("sqlite");
    fs::create_dir_all(&sqlite_dir).unwrap();
    write_provider_config(&home, "apigather");
    let db_path = sqlite_dir.join("codex-dev.db");
    create_local_thread_catalog_db(&db_path, &[("thread-1", "openai"), ("thread-2", "custom")]);

    let targets = load_provider_sync_targets(Some(&home));
    let ids = targets
        .targets
        .iter()
        .map(|target| target.id.as_str())
        .collect::<Vec<_>>();
    assert!(ids.contains(&"openai"));
    assert!(ids.contains(&"custom"));

    let result = run_provider_sync(Some(&home));

    assert_eq!(result.status, ProviderSyncStatus::Synced);
    assert_eq!(result.sqlite_rows_updated, 2);
    assert_eq!(result.sqlite_provider_rows_updated, 2);
    let db = Connection::open(&db_path).unwrap();
    let remaining = db
        .query_row(
            "SELECT COUNT(*) FROM local_thread_catalog WHERE model_provider <> 'apigather'",
            [],
            |row| row.get::<_, i64>(0),
        )
        .unwrap();
    assert_eq!(remaining, 0);
    let backup_dir = result.backup_dir.unwrap();
    assert!(backup_dir.join("db/sqlite/codex-dev.db").exists());
}

#[test]
fn provider_sync_repairs_missing_local_thread_catalog_rows_from_threads() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join(".codex");
    let sqlite_dir = home.join("sqlite");
    fs::create_dir_all(&sqlite_dir).unwrap();
    write_provider_config(&home, "apigather");
    let state_db = home.join("state_5.sqlite");
    let db = Connection::open(&state_db).unwrap();
    db.execute(
        "CREATE TABLE threads (
            id TEXT PRIMARY KEY,
            model_provider TEXT,
            archived INTEGER,
            has_user_event INTEGER,
            cwd TEXT,
            title TEXT,
            rollout_path TEXT,
            source TEXT,
            created_at_ms INTEGER,
            updated_at_ms INTEGER,
            thread_source TEXT,
            git_branch TEXT
        )",
        [],
    )
    .unwrap();
    let rollout_path = home.join("sessions/rollout-thread-1.jsonl");
    write_catalog_rollout(&rollout_path);
    db.execute(
        "INSERT INTO threads VALUES (
            'thread-1', 'old-provider', 0, 1, 'C:/workspace', 'Thread One',
            ?1, 'cli', 100000, 200000, 'user', 'main'
        )",
        [rollout_path.to_string_lossy().to_string()],
    )
    .unwrap();
    drop(db);
    let catalog_db = sqlite_dir.join("codex-dev.db");
    create_local_thread_catalog_db(&catalog_db, &[]);

    let result = run_provider_sync(Some(&home));

    assert_eq!(result.status, ProviderSyncStatus::Synced);
    assert_eq!(result.sqlite_catalog_rows_inserted, 1);
    assert_eq!(result.sqlite_rows_updated, 2);
    let db = Connection::open(&catalog_db).unwrap();
    let row = db
        .query_row(
            "SELECT display_title, source_created_at, source_updated_at, cwd, source_kind, source_detail, model_provider, git_branch, thread_source FROM local_thread_catalog WHERE thread_id = 'thread-1'",
            [],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, f64>(1)?,
                    row.get::<_, f64>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, String>(6)?,
                    row.get::<_, String>(7)?,
                    row.get::<_, String>(8)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(row.0, "Thread One");
    assert_eq!(row.1, 100.0);
    assert_eq!(row.2, 200.0);
    assert_eq!(row.3, "C:/workspace");
    assert_eq!(row.4, "cli");
    assert_eq!(row.5, rollout_path.to_string_lossy());
    assert_eq!(row.6, "apigather");
    assert_eq!(row.7, "main");
    assert_eq!(row.8, "user");
    let sync_state = db
        .query_row(
            "SELECT initial_build_complete, watermark_updated_at >= 200, observation_sequence FROM local_thread_catalog_sync_state WHERE host_id = 'local'",
            [],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?, row.get::<_, i64>(2)?)),
        )
        .unwrap();
    assert_eq!(sync_state.0, 1);
    assert_eq!(sync_state.1, 1);
    assert_eq!(sync_state.2, 1);
}

#[test]
fn provider_sync_audits_catalog_only_sessions_without_claiming_recovery() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join(".codex");
    let sqlite_dir = home.join("sqlite");
    fs::create_dir_all(&sqlite_dir).unwrap();
    write_provider_config(&home, "apigather");

    let state_db = home.join("state_5.sqlite");
    create_state_db_with_providers(&state_db, &[("canonical", "openai", 0)]);
    let current_rollout_id = "01a01579-4a5d-77e3-89c0-751d38ad21f8";
    write_rollout(
        &home.join("sessions/2026/08/18").join(format!(
            "rollout-2026-08-18T23-24-25-{current_rollout_id}.jsonl"
        )),
        "custom",
        current_rollout_id,
        "C:/workspace",
    );

    let catalog_db = sqlite_dir.join("codex-dev.db");
    create_local_thread_catalog_db(
        &catalog_db,
        &[
            (current_rollout_id, "custom"),
            ("backup-only", "custom"),
            ("no-source", "custom"),
            ("agent-only", "custom"),
        ],
    );
    Connection::open(&catalog_db)
        .unwrap()
        .execute(
            "UPDATE local_thread_catalog SET thread_source = 'subagent' WHERE thread_id = 'agent-only'",
            [],
        )
        .unwrap();

    let backup_db = home.join("backups_state/provider-sync/20260818233010/db/state_5.sqlite");
    fs::create_dir_all(backup_db.parent().unwrap()).unwrap();
    create_state_db_with_providers(&backup_db, &[("backup-only", "custom", 0)]);
    fs::write(
        home.join("backups_state/provider-sync/20260818233010/db/broken.sqlite"),
        b"not a sqlite database",
    )
    .unwrap();

    let result = run_provider_sync(Some(&home));

    assert_eq!(result.status, ProviderSyncStatus::Synced);
    assert_eq!(result.repair_audit.catalog_only_sessions, 3);
    assert_eq!(result.repair_audit.catalog_only_with_current_rollout, 1);
    assert_eq!(result.repair_audit.catalog_only_with_backup_database, 1);
    assert_eq!(result.repair_audit.catalog_only_without_recovery_source, 1);
    assert!(result.message.contains("未自动重建缺失的 canonical 会话"));
}

#[test]
fn provider_sync_blocks_when_recovery_namespace_is_not_directory() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join(".codex");
    let sqlite_dir = home.join("sqlite");
    fs::create_dir_all(&sqlite_dir).unwrap();
    write_provider_config(&home, "apigather");
    create_state_db_with_providers(&home.join("state_5.sqlite"), &[]);
    create_local_thread_catalog_db(
        &sqlite_dir.join("codex-dev.db"),
        &[("catalog-only", "apigather")],
    );

    let backup_root = home.join("backups_state/provider-sync");
    fs::create_dir_all(backup_root.parent().unwrap()).unwrap();
    fs::write(&backup_root, b"unreadable backup root").unwrap();

    let result = run_provider_sync(Some(&home));

    assert_eq!(
        result.status,
        ProviderSyncStatus::PartialFailure,
        "{}",
        result.message
    );
    assert_eq!(result.recovery_journal_path, Some(backup_root));
    assert_eq!(result.changed_session_files,0);
    assert_eq!(result.sqlite_rows_updated, 0);
    assert_eq!(result.repair_audit.catalog_only_sessions, 0);
}

#[cfg(unix)]
#[test]
fn provider_sync_repair_audit_skips_cyclic_backup_symlinks() {
    use std::os::unix::fs::symlink;

    let tmp = tempdir().unwrap();
    let home = tmp.path().join(".codex");
    let sqlite_dir = home.join("sqlite");
    fs::create_dir_all(&sqlite_dir).unwrap();
    write_provider_config(&home, "apigather");
    create_state_db_with_providers(&home.join("state_5.sqlite"), &[]);
    create_local_thread_catalog_db(
        &sqlite_dir.join("codex-dev.db"),
        &[("catalog-only", "apigather")],
    );

    let backup_root = home.join("backups_state/provider-sync");
    let cycle = backup_root.join("cycle");
    fs::create_dir_all(&backup_root).unwrap();
    symlink(&backup_root, &cycle).unwrap();

    let result = run_provider_sync(Some(&home));

    assert_eq!(result.status, ProviderSyncStatus::Synced);
    assert_eq!(result.sqlite_rows_updated, 0);
}

#[test]
fn provider_sync_catalogs_user_threads_but_skips_subagents() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join(".codex");
    let sqlite_dir = home.join("sqlite");
    fs::create_dir_all(&sqlite_dir).unwrap();
    write_provider_config(&home, "apigather");

    let state_db = home.join("state_5.sqlite");
    let db = Connection::open(&state_db).unwrap();
    db.execute(
        "CREATE TABLE threads (
            id TEXT PRIMARY KEY, model_provider TEXT, archived INTEGER, has_user_event INTEGER,
            cwd TEXT, title TEXT, rollout_path TEXT, source TEXT, created_at_ms INTEGER,
            updated_at_ms INTEGER, thread_source TEXT, git_branch TEXT
        )",
        [],
    )
    .unwrap();
    let rollout_dir = home.join("sessions/catalog-eligibility");
    for (id, source, thread_source, updated_at) in [
        ("user-one", "vscode", "user", 200000_i64),
        ("explicit-user", "subagent_review", "user", 205000_i64),
        (
            "guardian-user",
            r#"{"subagent":{"other":"guardian"}}"#,
            "user",
            207000_i64,
        ),
        ("marked-child", "vscode", "subagent", 210000_i64),
        (
            "memory-child",
            "internal_memory_consolidation",
            "memory_consolidation",
            215000_i64,
        ),
    ] {
        let rollout_path = rollout_dir.join(format!("{id}.jsonl"));
        write_catalog_rollout(&rollout_path);
        db.execute(
            "INSERT INTO threads VALUES (
                ?1, 'apigather', 0, 1, 'C:/workspace', 'Same title',
                ?2, ?3, 100000, ?4, ?5, 'main'
            )",
            rusqlite::params![
                id,
                rollout_path.to_string_lossy().to_string(),
                source,
                updated_at,
                thread_source
            ],
        )
        .unwrap();
    }
    let null_source_rollout = rollout_dir.join("null-source-child.jsonl");
    write_catalog_rollout(&null_source_rollout);
    db.execute(
        "INSERT INTO threads VALUES (
            'null-source-child', 'apigather', 0, 1, 'C:/workspace', 'Same title',
            ?1, '{\"sub_agent\":{\"other\":\"guardian\"}}',
            100000, 217000, NULL, 'main'
        )",
        [null_source_rollout.to_string_lossy().to_string()],
    )
    .unwrap();
    drop(db);

    let legacy_state_db = sqlite_dir.join("state_5.sqlite");
    let db = Connection::open(&legacy_state_db).unwrap();
    db.execute(
        "CREATE TABLE threads (
            id TEXT PRIMARY KEY, model_provider TEXT, archived INTEGER, has_user_event INTEGER,
            cwd TEXT, title TEXT, rollout_path TEXT, source TEXT, created_at_ms INTEGER,
            updated_at_ms INTEGER, git_branch TEXT
        )",
        [],
    )
    .unwrap();
    for (id, source, updated_at) in [
        ("user-two", "custom-subagent-bridge", 220000_i64),
        ("malformed-user", r#"{"sub_agent":"#, 221000_i64),
        ("nested-user", r#"{"origin":"subagent"}"#, 222000_i64),
        (
            "source-child",
            r#"{"subagent":{"other":"guardian"}}"#,
            230000_i64,
        ),
        (
            "serde-source-child",
            r#"{"sub_agent":{"other":"review"}}"#,
            235000_i64,
        ),
        (
            "internal-child",
            "internal_memory_consolidation",
            237000_i64,
        ),
        ("edge-child", "cli", 240000_i64),
    ] {
        let rollout_path = rollout_dir.join(format!("{id}.jsonl"));
        write_catalog_rollout(&rollout_path);
        db.execute(
            "INSERT INTO threads VALUES (
                ?1, 'apigather', 0, 1, 'C:/workspace', 'Same title',
                ?2, ?3, 100000, ?4, 'main'
            )",
            rusqlite::params![
                id,
                rollout_path.to_string_lossy().to_string(),
                source,
                updated_at
            ],
        )
        .unwrap();
    }
    db.execute(
        "CREATE TABLE thread_spawn_edges (
            parent_thread_id TEXT NOT NULL, child_thread_id TEXT NOT NULL, status TEXT
        )",
        [],
    )
    .unwrap();
    db.execute(
        "INSERT INTO thread_spawn_edges VALUES
            ('user-one', 'edge-child', 'open'),
            ('user-one', 'explicit-user', 'open')",
        [],
    )
    .unwrap();
    drop(db);

    let catalog_db = sqlite_dir.join("codex-dev.db");
    create_local_thread_catalog_db(&catalog_db, &[]);

    let result = run_provider_sync(Some(&home));

    assert_eq!(result.status, ProviderSyncStatus::Synced);
    assert_eq!(result.sqlite_catalog_rows_inserted, 5);
    assert_eq!(result.sqlite_catalog_rows_removed, 0);
    assert_eq!(result.sqlite_rows_updated, 5);
    let db = Connection::open(&catalog_db).unwrap();
    let mut stmt = db
        .prepare(
            "SELECT thread_id FROM local_thread_catalog WHERE host_id = 'local' ORDER BY thread_id",
        )
        .unwrap();
    let ids = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(
        ids,
        vec![
            "explicit-user",
            "malformed-user",
            "nested-user",
            "user-one",
            "user-two",
        ]
    );
    let duplicate_titles = db
        .query_row(
            "SELECT COUNT(*) FROM local_thread_catalog WHERE display_title = 'Same title'",
            [],
            |row| row.get::<_, i64>(0),
        )
        .unwrap();
    assert_eq!(duplicate_titles, 5);
}

#[test]
fn provider_sync_prunes_existing_local_subagent_catalog_rows() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join(".codex");
    let sqlite_dir = home.join("sqlite");
    fs::create_dir_all(&sqlite_dir).unwrap();
    write_provider_config(&home, "apigather");

    let state_db = home.join("state_5.sqlite");
    let db = Connection::open(&state_db).unwrap();
    db.execute(
        "CREATE TABLE threads (
            id TEXT PRIMARY KEY, model_provider TEXT, archived INTEGER, has_user_event INTEGER,
            cwd TEXT, title TEXT, rollout_path TEXT, source TEXT, created_at_ms INTEGER,
            updated_at_ms INTEGER, thread_source TEXT, git_branch TEXT
        )",
        [],
    )
    .unwrap();
    let rollout_dir = home.join("sessions/catalog-pruning");
    for (id, thread_source) in [("root", "user"), ("child", "subagent")] {
        let rollout_path = rollout_dir.join(format!("{id}.jsonl"));
        write_catalog_rollout(&rollout_path);
        db.execute(
            "INSERT INTO threads VALUES (
                ?1, 'apigather', 0, 1, 'C:/workspace', ?1,
                ?2, 'vscode', 100000, 200000, ?3, 'main'
            )",
            rusqlite::params![
                id,
                rollout_path.to_string_lossy().to_string(),
                thread_source
            ],
        )
        .unwrap();
    }
    drop(db);

    let catalog_db = sqlite_dir.join("codex-dev.db");
    create_local_thread_catalog_db(
        &catalog_db,
        &[
            ("root", "apigather"),
            ("child", "apigather"),
            ("orphan", "apigather"),
            ("stale-child", "apigather"),
        ],
    );
    let secondary_catalog_db = sqlite_dir.join("state_5.sqlite");
    create_local_thread_catalog_db(
        &secondary_catalog_db,
        &[("root", "apigather"), ("stale-child", "apigather")],
    );
    let db = Connection::open(&catalog_db).unwrap();
    db.execute(
        "UPDATE local_thread_catalog SET source_kind = 'subagent_review', thread_source = 'subagent' WHERE thread_id = 'stale-child'",
        [],
    )
    .unwrap();
    db.execute(
        "INSERT INTO local_thread_catalog_hosts VALUES ('remote', 'ssh')",
        [],
    )
    .unwrap();
    db.execute(
        "INSERT INTO local_thread_catalog (
            host_id, thread_id, display_title, source_created_at, source_updated_at, cwd,
            source_kind, source_detail, model_provider, git_branch, observation_sequence,
            missing_candidate, thread_source
        ) VALUES ('remote', 'child', 'Remote child', 100, 100, '/remote', 'cli', '',
            'apigather', NULL, 1, 0, 'subagent')",
        [],
    )
    .unwrap();
    drop(db);

    let result = run_provider_sync(Some(&home));

    assert_eq!(result.status, ProviderSyncStatus::Synced);
    assert_eq!(result.sqlite_catalog_rows_inserted, 0);
    assert_eq!(result.sqlite_catalog_rows_removed, 2);
    assert_eq!(result.sqlite_rows_updated, 2);
    let backup_dir = result.backup_dir.unwrap();
    assert!(backup_dir.join("db/sqlite/codex-dev.db").exists());

    let db = Connection::open(&catalog_db).unwrap();
    let mut stmt = db
        .prepare("SELECT host_id, thread_id FROM local_thread_catalog ORDER BY host_id, thread_id")
        .unwrap();
    let rows = stmt
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(
        rows,
        vec![
            ("local".to_string(), "orphan".to_string()),
            ("local".to_string(), "root".to_string()),
            ("remote".to_string(), "child".to_string()),
        ]
    );
    let revision = db
        .query_row(
            "SELECT catalog_revision FROM local_thread_catalog_metadata WHERE id = 1",
            [],
            |row| row.get::<_, i64>(0),
        )
        .unwrap();
    assert_eq!(revision, 2);
    let sync_state = db
        .query_row(
            "SELECT watermark_updated_at, initial_build_complete, observation_sequence FROM local_thread_catalog_sync_state WHERE host_id = 'local'",
            [],
            |row| {
                Ok((
                    row.get::<_, f64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(sync_state, (100.0, 1, 4));
    drop(stmt);
    drop(db);
    let secondary = Connection::open(&secondary_catalog_db).unwrap();
    let secondary_stale_row = secondary
        .query_row(
            "SELECT thread_source FROM local_thread_catalog WHERE thread_id = 'stale-child'",
            [],
            |row| row.get::<_, String>(0),
        )
        .unwrap();
    assert_eq!(secondary_stale_row, "user");
    let secondary_rows = secondary
        .prepare("SELECT thread_id FROM local_thread_catalog ORDER BY thread_id")
        .unwrap()
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(secondary_rows, vec!["root", "stale-child"]);
    let secondary_revision = secondary
        .query_row(
            "SELECT catalog_revision FROM local_thread_catalog_metadata WHERE id = 1",
            [],
            |row| row.get::<_, i64>(0),
        )
        .unwrap();
    assert_eq!(secondary_revision, 0);
    let secondary_sync_state = secondary
        .query_row(
            "SELECT watermark_updated_at, initial_build_complete, observation_sequence FROM local_thread_catalog_sync_state WHERE host_id = 'local'",
            [],
            |row| {
                Ok((
                    row.get::<_, f64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(secondary_sync_state, (100.0, 1, 0));
    drop(secondary);

    let second = run_provider_sync(Some(&home));
    assert_eq!(second.status, ProviderSyncStatus::Synced);
    assert_eq!(second.sqlite_catalog_rows_inserted, 0);
    assert_eq!(second.sqlite_catalog_rows_removed, 0);
    assert_eq!(second.sqlite_rows_updated, 0);
    assert!(second.backup_dir.is_none());
}

#[test]
fn provider_sync_catalog_uses_preview_on_modern_schema_without_rewriting_history() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join(".codex");
    let sqlite_dir = home.join("sqlite");
    fs::create_dir_all(&sqlite_dir).unwrap();
    write_provider_config(&home, "custom");
    let global_state = json!({
        "thread-project-assignments": {"missing": {"projectId":"project","projectKind":"local"}},
        "projectless-thread-ids": ["projectless"]
    })
    .to_string();
    fs::write(home.join(".codex-global-state.json"), &global_state).unwrap();
    let state_db = home.join("state_5.sqlite");
    let db = Connection::open(&state_db).unwrap();
    db.execute_batch(
        "CREATE TABLE threads (
            id TEXT PRIMARY KEY, model_provider TEXT, archived INTEGER, has_user_event INTEGER,
            cwd TEXT, title TEXT, rollout_path TEXT, source TEXT, created_at_ms INTEGER,
            updated_at_ms INTEGER, thread_source TEXT, git_branch TEXT, agent_role TEXT,
            preview TEXT, history_mode TEXT, project_id TEXT
        );",
    )
    .unwrap();
    let rollout_dir = home.join("sessions");
    for (id, preview, user_event, archived, source, thread_source, role) in [
        ("retained", Some("User message"), 0, 0, "vscode", "user", ""),
        ("missing", Some("User message"), 0, 0, "vscode", "user", ""),
        ("projectless", Some("User message"), 0, 0, "cli", "user", ""),
        ("empty", Some(""), 1, 0, "vscode", "user", ""),
        ("null", None, 1, 0, "vscode", "user", ""),
        ("archived", Some("User message"), 0, 1, "vscode", "user", ""),
        (
            "child",
            Some("User message"),
            0,
            0,
            "subagent",
            "subagent",
            "",
        ),
        (
            "role",
            Some("User message"),
            0,
            0,
            "vscode",
            "user",
            "reviewer",
        ),
        (
            "ambient",
            Some("User message"),
            0,
            0,
            "vscode",
            "ambient_suggestions",
            "",
        ),
        ("exec", Some("User message"), 0, 0, "exec", "user", ""),
    ] {
        let path = rollout_dir.join(format!("{id}.jsonl"));
        fs::create_dir_all(&rollout_dir).unwrap();
        // Paginated history has no legacy event_msg/user_message record.
        let meta = json!({"type":"session_meta","payload":{"id":id,"model_provider":"custom"}});
        let message = json!({"type":"response_item","payload":{
            "type":"message","role":"user","content":[{"type":"input_text","text":"User message"}]
        }});
        fs::write(&path, format!("{meta}\n{message}\n")).unwrap();
        db.execute(
            "INSERT INTO threads VALUES (
                ?1, 'custom', ?2, ?3, ?4, ?1, ?5, ?6, 100000, 300000, ?7,
                'main', ?8, ?9, 'paginated', NULL
            )",
            rusqlite::params![
                id,
                archived,
                user_event,
                if id == "projectless" {
                    "C:/original-output"
                } else {
                    "E:/project"
                },
                path.to_string_lossy(),
                source,
                thread_source,
                role,
                preview
            ],
        )
        .unwrap();
    }
    drop(db);
    let threads_before = catalog_eligibility_thread_snapshot(&state_db);
    let rollouts_before = rollout_files_snapshot(&rollout_dir);
    let catalog_db = sqlite_dir.join("codex-dev.db");
    create_local_thread_catalog_db(
        &catalog_db,
        &[
            ("retained", "custom"),
            ("empty", "custom"),
            ("null", "custom"),
            ("archived", "custom"),
            ("child", "custom"),
            ("role", "custom"),
            ("ambient", "custom"),
            ("exec", "custom"),
        ],
    );

    let result = run_provider_sync(Some(&home));
    assert_eq!(result.status, ProviderSyncStatus::Synced, "{result:?}");
    assert!(
        catalog_rows_snapshot(&catalog_db).contains(&("local".into(), "retained".into())),
        "a visible paginated user thread must not be deleted from the sidebar catalog"
    );
    assert_eq!(result.sqlite_catalog_rows_inserted, 2);
    assert_eq!(result.sqlite_catalog_rows_removed, 7);
    assert_eq!(
        catalog_rows_snapshot(&catalog_db),
        vec![
            ("local".into(), "missing".into()),
            ("local".into(), "projectless".into()),
            ("local".into(), "retained".into()),
        ]
    );
    assert_eq!(
        catalog_eligibility_thread_snapshot(&state_db),
        threads_before
    );
    assert_eq!(rollout_files_snapshot(&rollout_dir), rollouts_before);
    assert_eq!(
        fs::read_to_string(home.join(".codex-global-state.json")).unwrap(),
        global_state
    );

    let second = run_provider_sync(Some(&home));
    assert_eq!(second.status, ProviderSyncStatus::Synced);
    assert_eq!(second.sqlite_rows_updated, 0);
    assert!(second.backup_dir.is_none());

    // A future schema may remove the deprecated flag entirely.
    Connection::open(&state_db)
        .unwrap()
        .execute("ALTER TABLE threads DROP COLUMN has_user_event", [])
        .unwrap();
    Connection::open(&catalog_db)
        .unwrap()
        .execute(
            "DELETE FROM local_thread_catalog WHERE thread_id = 'missing'",
            [],
        )
        .unwrap();
    let without_legacy_flag = run_provider_sync(Some(&home));
    assert_eq!(without_legacy_flag.status, ProviderSyncStatus::Synced);
    assert_eq!(without_legacy_flag.sqlite_catalog_rows_inserted, 1);
    assert_eq!(without_legacy_flag.sqlite_catalog_rows_removed, 0);
    assert_eq!(rollout_files_snapshot(&rollout_dir), rollouts_before);
}

#[test]
fn provider_sync_catalog_preserves_paginated_threads_without_rollout_files() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join(".codex");
    let sqlite_dir = home.join("sqlite");
    fs::create_dir_all(&sqlite_dir).unwrap();
    write_provider_config(&home, "custom");
    let global_state = json!({
        "thread-project-assignments": {"missing": {"projectId":"project","projectKind":"local"}},
        "projectless-thread-ids": ["projectless"]
    })
    .to_string();
    fs::write(home.join(".codex-global-state.json"), &global_state).unwrap();
    let state_db = home.join("state_5.sqlite");
    let db = Connection::open(&state_db).unwrap();
    db.execute_batch(
        "CREATE TABLE threads (
            id TEXT PRIMARY KEY, model_provider TEXT, archived INTEGER, has_user_event INTEGER,
            cwd TEXT, title TEXT, rollout_path TEXT, source TEXT, created_at_ms INTEGER,
            updated_at_ms INTEGER, thread_source TEXT, git_branch TEXT, agent_role TEXT,
            preview TEXT, history_mode TEXT, model TEXT, reasoning_effort TEXT, project_id TEXT
        );",
    )
    .unwrap();
    for (id, mode, archived, preview, source, thread_source, role) in [
        ("retained", Some("paginated"), 0, "User", "vscode", "user", ""),
        ("missing", Some("paginated"), 0, "User", "vscode", "user", ""),
        ("projectless", Some("paginated"), 0, "User", "cli", "user", ""),
        ("legacy", Some("legacy"), 0, "User", "vscode", "user", ""),
        ("unknown", Some("future"), 0, "User", "vscode", "user", ""),
        ("null-mode", None, 0, "User", "vscode", "user", ""),
        ("archived", Some("paginated"), 1, "User", "vscode", "user", ""),
        ("empty", Some("paginated"), 0, "", "vscode", "user", ""),
        ("child", Some("paginated"), 0, "User", "subagent", "subagent", ""),
        ("role", Some("paginated"), 0, "User", "vscode", "user", "reviewer"),
        ("ambient", Some("paginated"), 0, "User", "vscode", "ambient_suggestions", ""),
        ("exec", Some("paginated"), 0, "User", "exec", "user", ""),
        ("deleted", Some("paginated"), 0, "User", "vscode", "user", ""),
    ] {
        db.execute(
            "INSERT INTO threads VALUES (
                ?1, 'custom', ?2, 0, 'E:/project', ?1, ?3, ?4, 100000, 300000, ?5,
                'main', ?6, ?7, ?8, 'saved-model', 'high', 'saved-project'
            )",
            rusqlite::params![
                id, archived, format!("sessions/{id}.jsonl"), source, thread_source,
                role, preview, mode
            ],
        )
        .unwrap();
    }
    drop(db);
    let state_before = fs::read(&state_db).unwrap();
    fs::create_dir_all(home.join("tmp")).unwrap();
    fs::write(home.join("tmp/provider-sync-tombstones.json"), r#"["deleted"]"#).unwrap();
    let catalogs = [sqlite_dir.join("codex-dev.db"), sqlite_dir.join("codex.db")];
    for path in &catalogs {
        create_local_thread_catalog_db(path, &[("retained", "custom")]);
        let db = Connection::open(path).unwrap();
        db.execute("INSERT INTO local_thread_catalog_hosts VALUES ('remote', 'ssh')", [])
            .unwrap();
        db.execute(
            "INSERT INTO local_thread_catalog SELECT 'remote', 'archived', display_title,
                source_created_at, source_updated_at, cwd, source_kind, source_detail,
                model_provider, git_branch, observation_sequence, missing_candidate, thread_source
             FROM local_thread_catalog WHERE thread_id = 'retained'",
            [],
        )
        .unwrap();
    }

    // 迁移删掉旧 JSONL 后，原生历史可能完全存在 SQLite 里。
    // 第一次修复也要能在不打开、不创建历史库的情况下完成。
    let first = run_provider_sync(Some(&home));
    assert_eq!(first.status, ProviderSyncStatus::Synced, "{first:?}");
    for path in &catalogs {
        assert!(
            catalog_rows_snapshot(path).contains(&("local".into(), "retained".into())),
            "a paginated thread must not disappear when its old JSONL is gone"
        );
        assert_eq!(
            catalog_rows_snapshot(path),
            vec![
                ("local".into(), "missing".into()),
                ("local".into(), "projectless".into()),
                ("local".into(), "retained".into()),
                ("remote".into(), "archived".into()),
            ]
        );
        let db = Connection::open(path).unwrap();
        let restored: (String, String, String) = db.query_row(
            "SELECT cwd, model_provider, thread_source FROM local_thread_catalog
             WHERE host_id='local' AND thread_id='missing'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        ).unwrap();
        assert_eq!(restored, ("E:/project".into(), "custom".into(), "user".into()));
    }
    assert_eq!(first.sqlite_catalog_rows_inserted, 4);
    assert_eq!(first.sqlite_catalog_rows_removed, 0);
    assert_eq!(fs::read(&state_db).unwrap(), state_before);
    assert!(!home.join("sessions").exists());
    let history = home.join("thread_history_1.sqlite");
    assert!(!history.exists());
    let history_db = Connection::open(&history).unwrap();
    history_db.execute_batch(
        "CREATE TABLE thread_items (thread_id TEXT, item_json TEXT);
         INSERT INTO thread_items VALUES ('missing', 'native history sentinel');",
    ).unwrap();
    drop(history_db);
    let history_before = fs::read(&history).unwrap();
    let history_mtime = fs::metadata(&history).unwrap().modified().unwrap();
    let second = run_provider_sync(Some(&home));
    assert_eq!(second.status, ProviderSyncStatus::Synced, "{second:?}");
    assert_eq!(second.sqlite_rows_updated, 0);
    assert!(second.backup_dir.is_none());
    assert_eq!(fs::read(&state_db).unwrap(), state_before);
    assert_eq!(fs::read(&history).unwrap(), history_before);
    assert_eq!(fs::metadata(&history).unwrap().modified().unwrap(), history_mtime);
    assert_eq!(
        fs::read_to_string(home.join(".codex-global-state.json")).unwrap(),
        global_state
    );
}

#[test]
fn provider_sync_catalog_merges_equal_timestamp_storage_copies() {
    for modern_first in [false, true] {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join(".codex");
        let sqlite_dir = home.join("sqlite");
        fs::create_dir_all(&sqlite_dir).unwrap();
        write_provider_config(&home, "custom");
        let global = json!({"thread-project-assignments": {
            "missing": {"projectId": "project", "projectKind": "local"}
        }}).to_string();
        fs::write(home.join(".codex-global-state.json"), &global).unwrap();
        let ids = [
            "retained", "missing", "archived-modern", "archived-legacy", "role", "child",
            "exec", "ambient", "empty", "newer-legacy", "newer-modern", "legacy-only",
        ];
        let root = home.join("state_5.sqlite");
        let old = sqlite_dir.join("state_5.sqlite");
        let (modern, legacy) = if modern_first { (&old, &root) } else { (&root, &old) };
        create_catalog_storage_copy_db(modern, true, &ids[..ids.len() - 1]);
        create_catalog_storage_copy_db(legacy, false, &ids);
        Connection::open(modern).unwrap().execute_batch(
            "UPDATE threads SET archived = 1 WHERE id = 'archived-modern';
             UPDATE threads SET updated_at_ms = 400000 WHERE id = 'newer-modern';",
        ).unwrap();
        Connection::open(legacy).unwrap().execute_batch(
            "UPDATE threads SET archived = 1 WHERE id IN ('archived-legacy', 'newer-modern');
             UPDATE threads SET agent_role = 'reviewer' WHERE id = 'role';
             UPDATE threads SET source = 'subagent', thread_source = 'subagent' WHERE id = 'child';
             UPDATE threads SET source = 'exec' WHERE id = 'exec';
             UPDATE threads SET thread_source = 'ambient_suggestions' WHERE id = 'ambient';
             UPDATE threads SET preview = '' WHERE id = 'empty';
             UPDATE threads SET updated_at_ms = 400000 WHERE id = 'newer-legacy';",
        ).unwrap();
        let sources_before = [fs::read(&root).unwrap(), fs::read(&old).unwrap()];
        let history = home.join("thread_history_1.sqlite");
        Connection::open(&history).unwrap().execute_batch(
            "CREATE TABLE thread_items (thread_id TEXT, item_json TEXT);
             INSERT INTO thread_items VALUES ('missing', 'native history sentinel');",
        ).unwrap();
        let history_before = fs::read(&history).unwrap();
        let catalogs = [sqlite_dir.join("codex-dev.db"), sqlite_dir.join("codex.db")];
        let initial = ids.iter().filter(|id| !matches!(**id, "missing" | "newer-modern"))
            .map(|id| (*id, "custom")).collect::<Vec<_>>();
        for path in &catalogs {
            create_local_thread_catalog_db(path, &initial);
            Connection::open(path).unwrap().execute_batch(
                "INSERT INTO local_thread_catalog_hosts VALUES ('remote', 'ssh');
                 INSERT INTO local_thread_catalog SELECT 'remote', thread_id, display_title,
                    source_created_at, source_updated_at, cwd, source_kind, source_detail,
                    model_provider, git_branch, observation_sequence, missing_candidate, thread_source
                 FROM local_thread_catalog WHERE thread_id = 'archived-modern';",
            ).unwrap();
        }

        let first = run_provider_sync(Some(&home));
        assert_eq!(first.status, ProviderSyncStatus::Synced, "{first:?}");
        for path in &catalogs {
            assert!(
                catalog_rows_snapshot(path).contains(&("local".into(), "retained".into())),
                "a legacy copy missing JSONL must not veto equal-timestamp paginated history"
            );
            assert_eq!(
                catalog_rows_snapshot(path),
                vec![
                    ("local".into(), "missing".into()),
                    ("local".into(), "newer-modern".into()),
                    ("local".into(), "retained".into()),
                    ("remote".into(), "archived-modern".into()),
                ],
                "metadata exclusions and newer observations must retain their priority"
            );
        }
        assert_eq!(first.sqlite_catalog_rows_inserted, 4);
        assert_eq!(first.sqlite_catalog_rows_removed, 18);
        assert_eq!([fs::read(&root).unwrap(), fs::read(&old).unwrap()], sources_before);
        assert_eq!(fs::read(&history).unwrap(), history_before);
        assert_eq!(fs::read_to_string(home.join(".codex-global-state.json")).unwrap(), global);
        assert!(!home.join("sessions").exists());

        let second = run_provider_sync(Some(&home));
        assert_eq!(second.status, ProviderSyncStatus::Synced, "{second:?}");
        assert_eq!(second.sqlite_rows_updated, 0);
        assert!(second.backup_dir.is_none());
        assert_eq!([fs::read(&root).unwrap(), fs::read(&old).unwrap()], sources_before);
        assert_eq!(fs::read(&history).unwrap(), history_before);
    }
}

#[test]
fn provider_sync_catalog_equal_timestamp_exclusions_are_order_independent() {
    // 历史可用、缺旧版存储、已归档副本三种情况可能以任意顺序出现。
    for order in [[0, 1, 2], [0, 2, 1], [1, 0, 2], [1, 2, 0], [2, 0, 1], [2, 1, 0]] {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join(".codex");
        let sqlite_dir = home.join("sqlite");
        fs::create_dir_all(&sqlite_dir).unwrap();
        write_provider_config(&home, "custom");
        for (path, kind) in [
            sqlite_dir.join("state_5.sqlite"), sqlite_dir.join("codex-dev.db"), home.join("state_5.sqlite"),
        ].iter().zip(order) {
            create_catalog_storage_copy_db(path, kind == 0, &["shared"]);
            if kind == 2 {
                Connection::open(path).unwrap()
                    .execute("UPDATE threads SET archived = 1", []).unwrap();
            }
        }
        let catalog = sqlite_dir.join("codex-dev.db");
        create_local_thread_catalog_db(&catalog, &[("shared", "custom")]);
        let result = run_provider_sync(Some(&home));
        assert_eq!(result.status, ProviderSyncStatus::Synced, "{result:?}");
        assert_eq!(result.sqlite_catalog_rows_inserted, 0);
        assert_eq!(result.sqlite_catalog_rows_removed, 1);
        assert!(catalog_rows_snapshot(&catalog).is_empty(), "order={order:?}");
    }
}

fn create_catalog_storage_copy_db(path: &Path, paginated: bool, ids: &[&str]) {
    let db = Connection::open(path).unwrap();
    db.execute_batch(
        "CREATE TABLE threads (
            id TEXT PRIMARY KEY, model_provider TEXT, archived INTEGER, has_user_event INTEGER,
            cwd TEXT, title TEXT, rollout_path TEXT, source TEXT, created_at_ms INTEGER,
            updated_at_ms INTEGER, thread_source TEXT, git_branch TEXT, agent_role TEXT,
            preview TEXT, model TEXT, reasoning_effort TEXT, project_id TEXT
        );",
    ).unwrap();
    for id in ids {
        db.execute(
            "INSERT INTO threads VALUES (
                ?1, 'custom', 0, 1, 'E:/project', ?1, ?2, 'vscode', 100000,
                300000, 'user', 'main', '', 'User', 'saved-model', 'high', 'saved-project'
            )",
            rusqlite::params![id, format!("sessions/{id}.jsonl")],
        ).unwrap();
    }
    if paginated {
        db.execute("ALTER TABLE threads ADD COLUMN history_mode TEXT DEFAULT 'paginated'", [])
            .unwrap();
    }
}

#[test]
fn provider_sync_prunes_archived_and_ineligible_catalog_rows() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join(".codex");
    let sqlite_dir = home.join("sqlite");
    fs::create_dir_all(&sqlite_dir).unwrap();
    write_provider_config(&home, "apigather");

    let rollout_dir = home.join("sessions");
    let state_db = home.join("state_5.sqlite");
    let db = Connection::open(&state_db).unwrap();
    db.execute(
        "CREATE TABLE threads (
            id TEXT PRIMARY KEY, model_provider TEXT, archived INTEGER, has_user_event INTEGER,
            cwd TEXT, title TEXT, rollout_path TEXT, source TEXT, created_at_ms INTEGER,
            updated_at_ms INTEGER, thread_source TEXT, git_branch TEXT, agent_role TEXT
        )",
        [],
    )
    .unwrap();
    for (id, archived, has_user_event, source, thread_source, agent_role, updated_at) in [
        ("active", 0, 1, "vscode", "user", "", 300000_i64),
        ("archived", 1, 1, "vscode", "user", "", 310000_i64),
        ("no-user-event", 0, 0, "vscode", "user", "", 320000_i64),
        ("role-owned", 0, 1, "vscode", "user", "reviewer", 330000_i64),
        ("exec", 0, 1, "exec", "user", "", 340000_i64),
        ("subagent", 0, 1, "subagent", "subagent", "", 350000_i64),
        (
            "guardian",
            0,
            1,
            r#"{"subagent":{"other":"guardian"}}"#,
            "user",
            "",
            355000_i64,
        ),
    ] {
        let rollout_path = rollout_dir.join(format!("{id}.jsonl"));
        write_catalog_rollout(&rollout_path);
        db.execute(
            "INSERT INTO threads VALUES (
                ?1, 'apigather', ?2, ?3, 'C:/workspace', ?1, ?4, ?5,
                100000, ?6, ?7, 'main', ?8
            )",
            rusqlite::params![
                id,
                archived,
                has_user_event,
                rollout_path.to_string_lossy().to_string(),
                source,
                updated_at,
                thread_source,
                agent_role
            ],
        )
        .unwrap();
    }
    let archived_rollout = rollout_dir.join("archived.jsonl");
    fs::write(&archived_rollout, "archived rollout sentinel\n").unwrap();

    let relative_rollout = Path::new("sessions").join("relative-rollout.jsonl");
    write_catalog_rollout(&home.join(&relative_rollout));
    db.execute(
        "INSERT INTO threads VALUES (
            'relative-rollout', 'apigather', 0, 1, 'C:/workspace', 'relative-rollout',
            ?1, 'vscode', 100000, 357000, 'user', 'main', ''
        )",
        [relative_rollout.to_string_lossy().to_string()],
    )
    .unwrap();
    db.execute(
        "INSERT INTO threads VALUES (
            'empty-rollout', 'apigather', 0, 1, 'C:/workspace', 'empty-rollout',
            '', 'vscode', 100000, 358000, 'user', 'main', ''
        )",
        [],
    )
    .unwrap();
    db.execute(
        "INSERT INTO threads VALUES (
            'missing-rollout', 'apigather', 0, 1, 'C:/workspace', 'missing-rollout',
            'sessions/missing-rollout.jsonl', 'vscode', 100000, 360000, 'user', 'main', ''
        )",
        [],
    )
    .unwrap();
    drop(db);
    let threads_before = catalog_eligibility_thread_snapshot(&state_db);

    // An equally recent active copy must not override the archived canonical state.
    let stale_rollout = rollout_dir.join("archived-stale.jsonl");
    write_catalog_rollout(&stale_rollout);
    let stale_db = sqlite_dir.join("state_5.sqlite");
    let db = Connection::open(&stale_db).unwrap();
    db.execute(
        "CREATE TABLE threads (
            id TEXT PRIMARY KEY, model_provider TEXT, archived INTEGER, has_user_event INTEGER,
            cwd TEXT, title TEXT, rollout_path TEXT, source TEXT, created_at_ms INTEGER,
            updated_at_ms INTEGER, thread_source TEXT, git_branch TEXT, agent_role TEXT
        )",
        [],
    )
    .unwrap();
    db.execute(
        "INSERT INTO threads VALUES (
            'archived', 'apigather', 0, 1, 'C:/workspace', 'archived', ?1,
            'vscode', 100000, 310000, 'user', 'main', ''
        )",
        [stale_rollout.to_string_lossy().to_string()],
    )
    .unwrap();
    drop(db);

    let catalog_db = sqlite_dir.join("codex-dev.db");
    create_local_thread_catalog_db(
        &catalog_db,
        &[
            ("active", "apigather"),
            ("archived", "apigather"),
            ("no-user-event", "apigather"),
            ("role-owned", "apigather"),
            ("exec", "apigather"),
            ("subagent", "apigather"),
            ("guardian", "apigather"),
            ("relative-rollout", "apigather"),
            ("empty-rollout", "apigather"),
            ("missing-rollout", "apigather"),
            ("orphan", "apigather"),
        ],
    );
    let db = Connection::open(&catalog_db).unwrap();
    db.execute(
        "INSERT INTO local_thread_catalog_hosts VALUES ('remote', 'remote')",
        [],
    )
    .unwrap();
    db.execute(
        "INSERT INTO local_thread_catalog (
            host_id, thread_id, display_title, source_created_at, source_updated_at, cwd,
            source_kind, source_detail, model_provider, git_branch, observation_sequence,
            missing_candidate, thread_source
        ) VALUES (
            'remote', 'archived', 'archived', 100, 100, 'C:/workspace', 'cli', '',
            'apigather', NULL, 1, 0, 'user'
        )",
        [],
    )
    .unwrap();
    drop(db);
    let rollout_files_before = rollout_files_snapshot(&rollout_dir);

    let result = run_provider_sync(Some(&home));

    assert_eq!(result.status, ProviderSyncStatus::Synced);
    assert_eq!(result.sqlite_catalog_rows_inserted, 0);
    assert_eq!(result.sqlite_catalog_rows_removed, 7);
    assert_eq!(
        catalog_rows_snapshot(&catalog_db),
        vec![
            ("local".to_string(), "active".to_string()),
            ("local".to_string(), "empty-rollout".to_string()),
            ("local".to_string(), "orphan".to_string()),
            ("local".to_string(), "relative-rollout".to_string()),
            ("remote".to_string(), "archived".to_string()),
        ]
    );
    assert_eq!(
        catalog_eligibility_thread_snapshot(&state_db),
        threads_before
    );
    assert_eq!(rollout_files_snapshot(&rollout_dir), rollout_files_before);

    let stale = Connection::open(&stale_db).unwrap();
    let stale_archived_state = stale
        .query_row(
            "SELECT archived, updated_at_ms FROM threads WHERE id = 'archived'",
            [],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
        )
        .unwrap();
    assert_eq!(stale_archived_state, (0, 310000));
    drop(stale);

    let second = run_provider_sync(Some(&home));
    assert_eq!(second.status, ProviderSyncStatus::Synced);
    assert_eq!(second.sqlite_catalog_rows_inserted, 0);
    assert_eq!(second.sqlite_catalog_rows_removed, 0);
    assert_eq!(second.sqlite_rows_updated, 0);
    assert!(second.backup_dir.is_none());
    assert_eq!(
        catalog_eligibility_thread_snapshot(&state_db),
        threads_before
    );
    assert_eq!(rollout_files_snapshot(&rollout_dir), rollout_files_before);
    assert_eq!(
        catalog_rows_snapshot(&catalog_db),
        vec![
            ("local".to_string(), "active".to_string()),
            ("local".to_string(), "empty-rollout".to_string()),
            ("local".to_string(), "orphan".to_string()),
            ("local".to_string(), "relative-rollout".to_string()),
            ("remote".to_string(), "archived".to_string()),
        ]
    );
}

#[test]
fn remote_control_catalog_recovery_for_thread_does_not_touch_other_candidates() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join(".codex");
    let sqlite_dir = home.join("sqlite");
    fs::create_dir_all(&sqlite_dir).unwrap();
    write_provider_config(&home, "custom");

    let state_db = home.join("state_5.sqlite");
    let db = Connection::open(&state_db).unwrap();
    db.execute(
        "CREATE TABLE threads (
            id TEXT PRIMARY KEY, model_provider TEXT, archived INTEGER, has_user_event INTEGER,
            cwd TEXT, title TEXT, rollout_path TEXT, source TEXT, created_at_ms INTEGER,
            updated_at_ms INTEGER, thread_source TEXT, git_branch TEXT
        )",
        [],
    )
    .unwrap();
    for id in ["mobile-one", "mobile-two"] {
        let rollout = home.join(format!("sessions/rollout-{id}.jsonl"));
        write_rollout(&rollout, "openai", id, "C:/workspace");
        db.execute(
            "INSERT INTO threads VALUES (?1, 'openai', 0, 1, 'C:/workspace', ?1, ?2, 'vscode', 100000, 200000, NULL, NULL)",
            (id, rollout.to_string_lossy().to_string()),
        )
        .unwrap();
    }
    drop(db);
    let catalog_db = sqlite_dir.join("codex-dev.db");
    create_local_thread_catalog_db(&catalog_db, &[]);

    let result = run_remote_control_session_catalog_recovery_for_thread_with_target(
        Some(&home),
        "mobile-one",
        "custom",
    );

    assert_eq!(result.status, ProviderSyncStatus::Synced);
    assert_eq!(result.changed_session_files, 0);
    assert_eq!(result.sqlite_catalog_rows_inserted, 1);
    let db = Connection::open(&state_db).unwrap();
    let providers = ["mobile-one", "mobile-two"]
        .into_iter()
        .map(|id| {
            db.query_row(
                "SELECT model_provider FROM threads WHERE id = ?1",
                [id],
                |row| row.get::<_, String>(0),
            )
            .unwrap()
        })
        .collect::<Vec<_>>();
    assert_eq!(providers, vec!["openai", "openai"]);
    let catalog = Connection::open(&catalog_db).unwrap();
    assert_eq!(
        catalog
            .query_row(
                "SELECT COUNT(*) FROM local_thread_catalog WHERE thread_id = 'mobile-one' AND model_provider = 'custom'",
                [],
                |row| row.get::<_, i64>(0),
            )
            .unwrap(),
        1
    );
    assert_eq!(
        catalog
            .query_row(
                "SELECT COUNT(*) FROM local_thread_catalog WHERE thread_id = 'mobile-two'",
                [],
                |row| row.get::<_, i64>(0),
            )
            .unwrap(),
        0
    );
    for id in ["mobile-one", "mobile-two"] {
        let rollout = home.join(format!("sessions/rollout-{id}.jsonl"));
        let first: serde_json::Value =
            serde_json::from_str(fs::read_to_string(rollout).unwrap().lines().next().unwrap())
                .unwrap();
        assert_eq!(first["payload"]["model_provider"], "openai");
    }
}

#[test]
fn remote_control_catalog_recovery_does_not_insert_subagent() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join(".codex");
    let sqlite_dir = home.join("sqlite");
    fs::create_dir_all(&sqlite_dir).unwrap();
    write_provider_config(&home, "custom");

    let state_db = home.join("state_5.sqlite");
    let db = Connection::open(&state_db).unwrap();
    db.execute(
        "CREATE TABLE threads (
            id TEXT PRIMARY KEY, model_provider TEXT, archived INTEGER, has_user_event INTEGER,
            cwd TEXT, title TEXT, rollout_path TEXT, source TEXT, created_at_ms INTEGER,
            updated_at_ms INTEGER, thread_source TEXT, git_branch TEXT
        )",
        [],
    )
    .unwrap();
    for id in ["requested-child", "existing-child"] {
        db.execute(
            "INSERT INTO threads VALUES (
                ?1, 'openai', 0, 1, 'C:/workspace', 'Parent title',
                ?2, 'vscode', 100000, 200000, 'subagent', NULL
            )",
            rusqlite::params![id, format!("C:/{id}.jsonl")],
        )
        .unwrap();
    }
    drop(db);

    let catalog_db = sqlite_dir.join("codex-dev.db");
    create_local_thread_catalog_db(&catalog_db, &[("existing-child", "openai")]);
    Connection::open(&catalog_db)
        .unwrap()
        .execute(
            "UPDATE local_thread_catalog SET source_kind = 'subagent_review', thread_source = 'subagent' WHERE thread_id = 'existing-child'",
            [],
        )
        .unwrap();

    let result = run_remote_control_session_catalog_recovery_for_thread_with_target(
        Some(&home),
        "requested-child",
        "custom",
    );

    assert_eq!(result.status, ProviderSyncStatus::Synced);
    assert_eq!(result.sqlite_catalog_rows_inserted, 0);
    assert_eq!(result.sqlite_catalog_rows_removed, 0);
    assert_eq!(result.sqlite_rows_updated, 0);
    let catalog = Connection::open(&catalog_db).unwrap();
    let ids = catalog
        .prepare("SELECT thread_id FROM local_thread_catalog ORDER BY thread_id")
        .unwrap()
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(ids, vec!["existing-child"]);
    drop(catalog);

    let existing = run_remote_control_session_catalog_recovery_for_thread_with_target(
        Some(&home),
        "existing-child",
        "custom",
    );
    assert_eq!(existing.status, ProviderSyncStatus::Synced);
    assert_eq!(existing.sqlite_provider_rows_updated, 1);
    assert_eq!(existing.sqlite_catalog_rows_inserted, 0);
    assert_eq!(existing.sqlite_catalog_rows_removed, 0);
    assert_eq!(existing.sqlite_rows_updated, 1);
    let catalog = Connection::open(&catalog_db).unwrap();
    let existing_provider = catalog
        .query_row(
            "SELECT model_provider FROM local_thread_catalog WHERE thread_id = 'existing-child'",
            [],
            |row| row.get::<_, String>(0),
        )
        .unwrap();
    assert_eq!(existing_provider, "custom");
    assert_eq!(
        catalog
            .query_row(
                "SELECT COUNT(*) FROM local_thread_catalog WHERE thread_id = 'requested-child'",
                [],
                |row| row.get::<_, i64>(0),
            )
            .unwrap(),
        0
    );
}

#[test]
fn remote_control_catalog_recovery_for_thread_only_repairs_the_local_catalog_host() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join(".codex");
    let sqlite_dir = home.join("sqlite");
    fs::create_dir_all(&sqlite_dir).unwrap();
    write_provider_config(&home, "custom");
    let rollout = home.join("sessions/rollout-mobile.jsonl");
    write_rollout(&rollout, "openai", "mobile", "C:/workspace");
    create_state_db_with_providers(&home.join("state_5.sqlite"), &[("mobile", "openai", 0)]);

    let catalog_db = sqlite_dir.join("codex-dev.db");
    create_local_thread_catalog_db(&catalog_db, &[]);
    let before_sync_state = Connection::open(&catalog_db)
        .unwrap()
        .query_row(
            "SELECT watermark_updated_at, initial_build_complete, observation_sequence, last_full_reconciled_at FROM local_thread_catalog_sync_state WHERE host_id = 'local'",
            [],
            |row| {
                Ok((
                    row.get::<_, f64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                ))
            },
        )
        .unwrap();
    let db = Connection::open(&catalog_db).unwrap();
    db.execute(
        "INSERT INTO local_thread_catalog_hosts VALUES ('aaa-remote', 'ssh')",
        [],
    )
    .unwrap();
    db.execute(
        "INSERT INTO local_thread_catalog (
            host_id, thread_id, display_title, source_created_at, source_updated_at, cwd,
            source_kind, source_detail, model_provider, git_branch, observation_sequence,
            missing_candidate, thread_source
        ) VALUES ('aaa-remote', 'mobile', 'Remote copy', 100, 100, '/remote', 'cli', '', 'openai', NULL, 1, 0, 'user')",
        [],
    )
    .unwrap();
    drop(db);

    let result = run_remote_control_session_catalog_recovery_for_thread_with_target(
        Some(&home),
        "mobile",
        "custom",
    );

    assert_eq!(result.status, ProviderSyncStatus::Synced);
    assert_eq!(result.changed_session_files, 0);
    assert_eq!(result.sqlite_catalog_rows_inserted, 1);
    let db = Connection::open(&catalog_db).unwrap();
    let rows = db
        .prepare(
            "SELECT host_id, model_provider FROM local_thread_catalog WHERE thread_id = 'mobile' ORDER BY host_id",
        )
        .unwrap()
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(
        rows,
        vec![
            ("aaa-remote".to_string(), "openai".to_string()),
            ("local".to_string(), "custom".to_string()),
        ]
    );
    let state = Connection::open(home.join("state_5.sqlite")).unwrap();
    let provider: String = state
        .query_row(
            "SELECT model_provider FROM threads WHERE id = 'mobile'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(provider, "openai");
    let after_sync_state = Connection::open(&catalog_db)
        .unwrap()
        .query_row(
            "SELECT watermark_updated_at, initial_build_complete, observation_sequence, last_full_reconciled_at FROM local_thread_catalog_sync_state WHERE host_id = 'local'",
            [],
            |row| {
                Ok((
                    row.get::<_, f64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(after_sync_state, before_sync_state);
}

#[test]
fn remote_control_finalization_repairs_a_local_catalog_overwritten_after_profile_switch() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join(".codex");
    let sqlite_dir = home.join("sqlite");
    fs::create_dir_all(&sqlite_dir).unwrap();
    let rollout = home.join("sessions/rollout-mobile.jsonl");
    write_rollout(&rollout, "openai", "mobile", "C:/workspace");
    let state_db = home.join("state_5.sqlite");
    create_remote_control_state_db(&state_db, &[("mobile", "openai", 0, &rollout)]);
    let catalog_db = sqlite_dir.join("codex-dev.db");
    create_local_thread_catalog_db(&catalog_db, &[("mobile", "provider-b")]);
    let catalog = Connection::open(&catalog_db).unwrap();
    catalog.execute_batch(
        "INSERT INTO local_thread_catalog_hosts VALUES ('remote', 'ssh');
         INSERT INTO local_thread_catalog
         SELECT 'remote', thread_id, display_title, source_created_at, source_updated_at, cwd,
                source_kind, source_detail, model_provider, git_branch, observation_sequence,
                missing_candidate, thread_source
         FROM local_thread_catalog WHERE host_id = 'local';",
    ).unwrap();

    let result = run_remote_control_session_finalization_for_thread_with_target(
        Some(&home), "mobile", "provider-a",
    );
    assert_eq!(result.status, ProviderSyncStatus::Synced, "{}", result.message);
    let state = Connection::open(state_db).unwrap();
    let provider: String = state.query_row(
        "SELECT model_provider FROM threads WHERE id = 'mobile'", [], |row| row.get(0),
    ).unwrap();
    assert_eq!(provider, "provider-a");
    let first: serde_json::Value = serde_json::from_str(
        fs::read_to_string(rollout).unwrap().lines().next().unwrap(),
    ).unwrap();
    assert_eq!(first["payload"]["model_provider"], provider);
    for (host, expected) in [("local", "provider-a"), ("remote", "provider-b")] {
        let actual: String = catalog.query_row(
            "SELECT model_provider FROM local_thread_catalog WHERE host_id = ?1 AND thread_id = 'mobile'",
            [host], |row| row.get(0),
        ).unwrap();
        assert_eq!(actual, expected);
    }
}

#[test]
fn remote_control_finalization_checks_every_registration_and_ignores_archived_copies() {
    for mode in [
        "different",
        "archived",
        "other",
        "same",
        "shared-archived",
        "busy",
    ] {
        let temp = tempdir().unwrap();
        let home = temp.path();
        fs::create_dir_all(home.join("sqlite")).unwrap();
        let path = home.join("sessions/rollout-mobile.jsonl");
        let second = home.join("sessions/rollout-another.jsonl");
        write_rollout(&path, "openai", "mobile", "/workspace");
        write_rollout(&second, "openai", "mobile", "/copy");
        let before = fs::read(&path).unwrap();
        let copy_before = fs::read(&second).unwrap();
        let first_db = home.join("state_5.sqlite");
        let second_db = home.join("sqlite/codex-dev.db");
        let archived = i64::from(matches!(mode, "archived" | "shared-archived"));
        let other_provider = if mode == "other" { "other" } else { "openai" };
        let recorded = if matches!(mode, "same" | "shared-archived") {
            &path
        } else {
            &second
        };
        create_remote_control_state_db(&first_db, &[("mobile", "openai", 0, &path)]);
        create_remote_control_state_db(
            &second_db,
            &[("mobile", other_provider, archived, recorded)],
        );
        create_local_thread_catalog_db(&second_db, &[("mobile", other_provider)]);
        let copy = Connection::open(&second_db).unwrap();
        if mode == "busy" {
            copy.execute_batch("BEGIN EXCLUSIVE").unwrap();
        }
        let sync = run_remote_control_session_finalization_for_thread_with_target(
            Some(home),
            "mobile",
            "custom",
        );
        let changed = matches!(mode, "archived" | "other" | "same");
        if changed {
            assert_eq!(sync.status, ProviderSyncStatus::Synced, "{mode}: {sync:?}");
            assert_eq!(sync.changed_session_files, 1);
            assert!(decoded_rollout(&path).contains("custom"));
        } else {
            assert_eq!(sync.status, ProviderSyncStatus::Skipped, "{mode}: {sync:?}");
            assert_eq!(fs::read(&path).unwrap(), before);
        }
        assert_eq!(fs::read(&second).unwrap(), copy_before);
        let primary: String = Connection::open(first_db)
            .unwrap()
            .query_row("SELECT model_provider FROM threads", [], |r| r.get(0))
            .unwrap();
        assert_eq!(primary, if changed { "custom" } else { "openai" });
        for table in ["threads", "local_thread_catalog"] {
            let value: String = copy
                .query_row(&format!("SELECT model_provider FROM {table}"), [], |r| {
                    r.get(0)
                })
                .unwrap();
            assert_eq!(
                value,
                if mode == "same" {
                    "custom"
                } else {
                    other_provider
                },
                "{mode}"
            );
        }
    }
}

#[test]
fn remote_control_finalization_handles_both_compression_names_and_refuses_truncated_targets() {
    for mode in [
        "zstd",
        "stale",
        "decompressed",
        "duplicate",
        "broken",
        "header-only",
        "mixed",
    ] {
        let temp = tempdir().unwrap();
        let home = temp.path();
        let plain = home.join("sessions/rollout-mobile.jsonl");
        let zstd = plain.with_extension("jsonl.zst");
        write_rollout(&plain, "openai", "mobile", "/current");
        let original = decoded_rollout(&plain);
        if matches!(mode, "zstd" | "stale" | "duplicate") {
            fs::write(&zstd, zstd::encode_all(original.as_bytes(), 1).unwrap()).unwrap();
            if mode != "duplicate" {
                fs::remove_file(&plain).unwrap();
            }
        }
        if matches!(mode, "broken" | "header-only") {
            let first = original.lines().next().unwrap().replace("openai", "custom");
            let suffix = if mode == "broken" {
                "{\"type\":\"response_item\""
            } else {
                ""
            };
            fs::write(&plain, format!("{first}\n{suffix}")).unwrap();
        }
        if mode == "mixed" {
            fs::write(
                &plain,
                format!("{original}{}", original.replace("mobile", "other")),
            )
            .unwrap();
        }
        let recorded = if matches!(mode, "zstd" | "decompressed") {
            &zstd
        } else {
            &plain
        };
        let actual = if matches!(mode, "zstd" | "stale") {
            &zstd
        } else {
            &plain
        };
        let before = fs::read(actual).unwrap();
        let db_path = home.join("state_5.sqlite");
        create_remote_control_state_db(&db_path, &[("mobile", "openai", 0, recorded)]);
        let finish = || {
            run_remote_control_session_finalization_for_thread_with_target(
                Some(home),
                "mobile",
                "custom",
            )
        };
        let result = finish();
        let provider: String = Connection::open(db_path)
            .unwrap()
            .query_row("SELECT model_provider FROM threads", [], |r| r.get(0))
            .unwrap();
        if matches!(mode, "duplicate" | "broken" | "header-only" | "mixed") {
            assert_eq!(
                result.status,
                ProviderSyncStatus::Skipped,
                "{mode}: {result:?}"
            );
            assert_eq!(provider, "openai");
            assert_eq!(fs::read(actual).unwrap(), before);
            continue;
        }
        assert_eq!(
            result.status,
            ProviderSyncStatus::Synced,
            "{mode}: {result:?}"
        );
        assert_eq!(result.changed_session_files, 1);
        assert_eq!(provider, "custom");
        assert_eq!(
            decoded_rollout(actual),
            original.replace("openai", "custom")
        );
        assert_ne!(plain.exists(), zstd.exists());
        let retry = finish();
        assert_eq!(retry.status, ProviderSyncStatus::Synced, "{retry:?}");
        assert_eq!(retry.changed_session_files, 0);
        assert_eq!(retry.sqlite_rows_updated, 0);
    }
}

#[test]
fn remote_control_finalization_compensates_a_second_database_refusing_a_write() {
    let temp = tempdir().unwrap();
    let home = temp.path();
    fs::create_dir_all(home.join("sqlite")).unwrap();
    let path = home.join("sessions/rollout-mobile.jsonl");
    write_rollout(&path, "openai", "mobile", "/current");
    let original = fs::read(&path).unwrap();
    let first = home.join("state_5.sqlite");
    let second = home.join("sqlite/codex-dev.db");
    for db in [&first, &second] {
        create_remote_control_state_db(db, &[("mobile", "openai", 0, &path)]);
    }
    Connection::open(&second).unwrap().execute_batch(
        "CREATE TRIGGER ignore_remote BEFORE UPDATE OF model_provider ON threads BEGIN SELECT RAISE(IGNORE); END;",
    ).unwrap();
    let result = run_remote_control_session_finalization_for_thread_with_target(
        Some(home),
        "mobile",
        "custom",
    );
    assert_eq!(result.status, ProviderSyncStatus::Skipped, "{result:?}");
    assert_eq!(fs::read(&path).unwrap(), original);
    assert!(codex_plus_data::pending_recovery_journal(home).is_none());
    assert_eq!(result.database_outcomes[0].restored_rows, 1);
    for db in [first, second] {
        let provider: String = Connection::open(db)
            .unwrap()
            .query_row("SELECT model_provider FROM threads", [], |r| r.get(0))
            .unwrap();
        assert_eq!(provider, "openai");
    }
}

#[test]
fn remote_control_finalization_uses_only_recorded_rollout_and_preserves_full_sync_state() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join(".codex");
    let sqlite_dir = home.join("sqlite");
    fs::create_dir_all(&sqlite_dir).unwrap();
    let target_rollout = home.join("sessions/rollout-mobile.jsonl");
    let other_rollout = home.join("sessions/rollout-other.jsonl");
    write_rollout(&target_rollout, "openai", "mobile", "C:/workspace");
    write_rollout(&other_rollout, "openai", "other", "C:/workspace");
    create_remote_control_state_db(
        &home.join("state_5.sqlite"),
        &[
            ("mobile", "openai", 0, &target_rollout),
            ("other", "openai", 0, &other_rollout),
        ],
    );
    let catalog_db = sqlite_dir.join("codex-dev.db");
    create_local_thread_catalog_db(&catalog_db, &[]);

    let before_sync_state = Connection::open(&catalog_db)
        .unwrap()
        .query_row(
            "SELECT watermark_updated_at, initial_build_complete, observation_sequence, last_full_reconciled_at FROM local_thread_catalog_sync_state WHERE host_id = 'local'",
            [],
            |row| {
                Ok((
                    row.get::<_, f64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                ))
            },
        )
        .unwrap();

    let result = run_remote_control_session_finalization_for_thread_with_target(
        Some(&home),
        "mobile",
        "custom",
    );

    assert_eq!(result.status, ProviderSyncStatus::Synced);
    assert_eq!(result.changed_session_files, 1);
    assert_eq!(result.sqlite_catalog_rows_inserted, 1);
    let target_first: serde_json::Value = serde_json::from_str(
        fs::read_to_string(&target_rollout)
            .unwrap()
            .lines()
            .next()
            .unwrap(),
    )
    .unwrap();
    let other_first: serde_json::Value = serde_json::from_str(
        fs::read_to_string(&other_rollout)
            .unwrap()
            .lines()
            .next()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(target_first["payload"]["model_provider"], "custom");
    assert_eq!(other_first["payload"]["model_provider"], "openai");

    let state = Connection::open(home.join("state_5.sqlite")).unwrap();
    let providers = ["mobile", "other"]
        .into_iter()
        .map(|id| {
            state
                .query_row(
                    "SELECT model_provider FROM threads WHERE id = ?1",
                    [id],
                    |row| row.get::<_, String>(0),
                )
                .unwrap()
        })
        .collect::<Vec<_>>();
    assert_eq!(providers, vec!["custom", "openai"]);

    let catalog = Connection::open(&catalog_db).unwrap();
    assert_eq!(
        catalog
            .query_row(
                "SELECT COUNT(*) FROM local_thread_catalog WHERE thread_id = 'mobile' AND model_provider = 'custom'",
                [],
                |row| row.get::<_, i64>(0),
            )
            .unwrap(),
        1
    );
    assert_eq!(
        catalog
            .query_row(
                "SELECT COUNT(*) FROM local_thread_catalog WHERE thread_id = 'other'",
                [],
                |row| row.get::<_, i64>(0),
            )
            .unwrap(),
        0
    );
    let after_sync_state = catalog
        .query_row(
            "SELECT watermark_updated_at, initial_build_complete, observation_sequence, last_full_reconciled_at FROM local_thread_catalog_sync_state WHERE host_id = 'local'",
            [],
            |row| {
                Ok((
                    row.get::<_, f64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(after_sync_state, before_sync_state);
}

#[test]
fn remote_control_finalization_ignores_archived_and_other_provider_threads() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join(".codex");
    let sqlite_dir = home.join("sqlite");
    fs::create_dir_all(&sqlite_dir).unwrap();
    let archived_rollout = home.join("sessions/rollout-archived.jsonl");
    let other_rollout = home.join("sessions/rollout-other.jsonl");
    write_rollout(&archived_rollout, "openai", "archived", "C:/workspace");
    write_rollout(&other_rollout, "other", "other", "C:/workspace");
    create_remote_control_state_db(
        &home.join("state_5.sqlite"),
        &[
            ("archived", "openai", 1, &archived_rollout),
            ("other", "other", 0, &other_rollout),
        ],
    );
    let catalog_db = sqlite_dir.join("codex-dev.db");
    create_local_thread_catalog_db(&catalog_db, &[]);

    let archived = run_remote_control_session_finalization_for_thread_with_target(
        Some(&home),
        "archived",
        "custom",
    );
    let other = run_remote_control_session_finalization_for_thread_with_target(
        Some(&home),
        "other",
        "custom",
    );

    assert_eq!(archived.status, ProviderSyncStatus::Synced);
    assert_eq!(other.status, ProviderSyncStatus::Synced);
    assert!(archived.message.contains("archived"));
    assert!(other.message.contains("another provider"));
    for (id, provider) in [("archived", "openai"), ("other", "other")] {
        let first: serde_json::Value = serde_json::from_str(
            fs::read_to_string(home.join(format!("sessions/rollout-{id}.jsonl")))
                .unwrap()
                .lines()
                .next()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(first["payload"]["model_provider"], provider);
    }
    assert_eq!(
        Connection::open(&catalog_db)
            .unwrap()
            .query_row("SELECT COUNT(*) FROM local_thread_catalog", [], |row| row
                .get::<_, i64>(
                0
            ),)
            .unwrap(),
        0
    );
}

#[test]
fn remote_control_finalization_defers_when_rollout_changes_after_collection() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join(".codex");
    let sqlite_dir = home.join("sqlite");
    fs::create_dir_all(&sqlite_dir).unwrap();
    write_provider_config(&home, "custom");
    let rollout = home.join("sessions/rollout-mobile.jsonl");
    write_rollout(&rollout, "openai", "mobile", "C:/workspace");
    let state_db = home.join("state_5.sqlite");
    create_remote_control_state_db(&state_db, &[("mobile", "openai", 0, &rollout)]);
    let db = Connection::open(&state_db).unwrap();
    db.execute("CREATE TABLE backup_padding (data BLOB)", [])
        .unwrap();
    db.execute("INSERT INTO backup_padding VALUES (zeroblob(33554432))", [])
        .unwrap();
    drop(db);
    let catalog_db = sqlite_dir.join("codex-dev.db");
    create_local_thread_catalog_db(&catalog_db, &[]);

    let backup_root = home.join("backups_state/provider-sync");
    let watched_rollout = rollout.clone();
    let writer = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let backup_started = backup_root.exists()
                && fs::read_dir(&backup_root)
                    .map(|mut entries| entries.next().is_some())
                    .unwrap_or(false);
            if backup_started {
                let mut file = fs::OpenOptions::new()
                    .append(true)
                    .open(&watched_rollout)
                    .unwrap();
                use std::io::Write as _;
                writeln!(
                    file,
                    "{}",
                    json!({"type": "event_msg", "payload": {"type": "task_started"}})
                )
                .unwrap();
                return;
            }
            assert!(Instant::now() < deadline, "backup did not start in time");
            std::thread::sleep(Duration::from_millis(1));
        }
    });

    let result = run_remote_control_session_finalization_for_thread_with_target(
        Some(&home),
        "mobile",
        "custom",
    );
    writer.join().unwrap();

    assert_eq!(result.status, ProviderSyncStatus::Skipped);
    assert_eq!(result.changed_session_files, 0);
    assert_eq!(result.skipped_locked_rollout_files.len(), 1);
    assert_eq!(
        fs::canonicalize(&result.skipped_locked_rollout_files[0]).unwrap(),
        fs::canonicalize(&rollout).unwrap()
    );
    let text = fs::read_to_string(&rollout).unwrap();
    assert!(text.contains("task_started"));
    let first: serde_json::Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
    assert_eq!(first["payload"]["model_provider"], "openai");
    let state = Connection::open(&state_db).unwrap();
    let provider: String = state
        .query_row(
            "SELECT model_provider FROM threads WHERE id = 'mobile'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(provider, "openai");
    let catalog = Connection::open(&catalog_db).unwrap();
    let catalog_rows: i64 = catalog
        .query_row(
            "SELECT COUNT(*) FROM local_thread_catalog WHERE thread_id = 'mobile'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(catalog_rows, 0);
}

#[test]
fn remote_control_finalization_compensates_catalog_and_rollout_and_retries_once() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join(".codex");
    let sqlite_dir = home.join("sqlite");
    fs::create_dir_all(&sqlite_dir).unwrap();
    write_provider_config(&home, "custom");
    let rollout = home.join("sessions/rollout-mobile.jsonl");
    write_rollout(&rollout, "openai", "mobile", "C:/workspace");
    let state_db = home.join("state_5.sqlite");
    create_remote_control_state_db(&state_db, &[("mobile", "openai", 0, &rollout)]);
    let db = Connection::open(&state_db).unwrap();
    db.execute(
        "CREATE TRIGGER fail_remote_recovery BEFORE UPDATE OF model_provider ON threads BEGIN SELECT RAISE(ABORT, 'boom'); END",
        [],
    )
    .unwrap();
    drop(db);
    let catalog_db = sqlite_dir.join("codex-dev.db");
    create_local_thread_catalog_db(&catalog_db, &[]);

    let first = run_remote_control_session_finalization_for_thread_with_target(
        Some(&home),
        "mobile",
        "custom",
    );

    assert_eq!(first.status, ProviderSyncStatus::Skipped);
    assert_eq!(first.changed_session_files, 0);
    assert!(first.backup_dir.as_ref().is_some_and(|path| path.is_dir()));
    assert!(
        first
            .recovery_journal_path
            .as_ref()
            .is_some_and(|path| path.is_file())
    );
    assert!(codex_plus_data::pending_recovery_journal(&home).is_none());
    let first_line: serde_json::Value = serde_json::from_str(
        fs::read_to_string(&rollout)
            .unwrap()
            .lines()
            .next()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(first_line["payload"]["model_provider"], "openai");
    let catalog = Connection::open(&catalog_db).unwrap();
    let catalog_count: usize = catalog
        .query_row(
            "SELECT COUNT(*) FROM local_thread_catalog WHERE host_id = 'local' AND thread_id = 'mobile'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(catalog_count, 0);
    let state = Connection::open(&state_db).unwrap();
    let state_provider: String = state
        .query_row(
            "SELECT model_provider FROM threads WHERE id = 'mobile'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(state_provider, "openai");
    state
        .execute("DROP TRIGGER fail_remote_recovery", [])
        .unwrap();
    drop(state);

    let second = run_remote_control_session_finalization_for_thread_with_target(
        Some(&home),
        "mobile",
        "custom",
    );

    assert_eq!(second.status, ProviderSyncStatus::Synced);
    assert_eq!(second.changed_session_files, 1);
    assert_eq!(second.sqlite_catalog_rows_inserted, 1);
    let third = run_remote_control_session_finalization_for_thread_with_target(
        Some(&home),
        "mobile",
        "custom",
    );
    assert_eq!(third.status, ProviderSyncStatus::Synced, "{third:?}");
    assert_eq!(third.changed_session_files, 0);
    assert_eq!(third.sqlite_rows_updated, 0);
    assert!(third.backup_dir.is_none());
    let state = Connection::open(&state_db).unwrap();
    let state_provider: String = state
        .query_row(
            "SELECT model_provider FROM threads WHERE id = 'mobile'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(state_provider, "custom");
}

#[test]
fn provider_sync_backup_metadata_contains_reference_fields_and_managed_marker() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join(".codex");
    fs::create_dir(&home).unwrap();
    write_provider_config(&home, "apigather");
    write_rollout(
        &home.join("sessions/rollout-backup.jsonl"),
        "openai",
        "thread-1",
        "C:/workspace",
    );
    create_state_db(&home.join("state_5.sqlite"));

    let result = run_provider_sync(Some(&home));

    assert_eq!(result.status, ProviderSyncStatus::Synced);
    let backup_dir = result.backup_dir.unwrap();
    let metadata: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(backup_dir.join("metadata.json")).unwrap())
            .unwrap();
    assert_eq!(metadata["version"], 2);
    assert_eq!(metadata["namespace"], "provider-sync");
    assert_eq!(metadata["codexHome"], home.to_string_lossy().to_string());
    assert_eq!(metadata["targetProvider"], "apigather");
    assert_eq!(metadata["changedSessionFiles"], 1);
    assert_eq!(metadata["managedBy"], "Codex++ provider sync");
    assert!(metadata["createdAt"].as_str().unwrap().contains('T'));
    assert!(
        metadata["dbFiles"]
            .as_array()
            .unwrap()
            .contains(&json!("state_5.sqlite"))
    );
}

#[test]
fn provider_sync_explicit_target_overrides_config_without_switching_config() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join(".codex");
    fs::create_dir(&home).unwrap();
    write_provider_config_with_tables(&home, "apigather", &["custom"]);
    let original_config = fs::read_to_string(home.join("config.toml")).unwrap();
    let rollout = home.join("sessions/2026/rollout-target.jsonl");
    write_rollout(&rollout, "openai", "thread-1", "C:/workspace");
    create_state_db(&home.join("state_5.sqlite"));

    let result = run_provider_sync_with_target(Some(&home), Some("custom"));

    assert_eq!(result.status, ProviderSyncStatus::Synced);
    assert_eq!(result.target_provider, "custom");
    assert_eq!(
        fs::read_to_string(home.join("config.toml")).unwrap(),
        original_config
    );
    let first: serde_json::Value = serde_json::from_str(
        fs::read_to_string(&rollout)
            .unwrap()
            .lines()
            .next()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(first["payload"]["model_provider"], "custom");
    let db = Connection::open(home.join("state_5.sqlite")).unwrap();
    let provider: String = db
        .query_row(
            "SELECT model_provider FROM threads WHERE id = 'thread-1'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(provider, "custom");
}

#[test]
fn provider_sync_rejects_invalid_explicit_target_before_writes() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join(".codex");
    fs::create_dir(&home).unwrap();
    write_provider_config(&home, "apigather");
    let rollout = home.join("sessions/rollout-invalid-target.jsonl");
    write_rollout(&rollout, "openai", "thread-1", "C:/workspace");
    let original = fs::read_to_string(&rollout).unwrap();

    let result = run_provider_sync_with_target(Some(&home), Some("bad\nprovider"));

    assert_eq!(result.status, ProviderSyncStatus::Skipped);
    assert!(result.message.contains("Invalid provider sync target"));
    assert_eq!(fs::read_to_string(&rollout).unwrap(), original);
    assert!(result.backup_dir.is_none());
}

#[test]
fn provider_sync_repairs_sqlite_when_rollout_provider_matches_and_normalizes_paths() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join(".codex");
    fs::create_dir(&home).unwrap();
    write_provider_config(&home, "apigather");
    write_rollout(
        &home.join("archived_sessions/rollout-current.jsonl"),
        "apigather",
        "thread-1",
        "\\\\?\\C:\\workspace",
    );
    create_state_db(&home.join("state_5.sqlite"));
    fs::write(
        home.join(".codex-global-state.json"),
        json!({
            "electron-saved-workspace-roots": ["\\\\?\\C:\\workspace"],
            "project-order": ["\\\\?\\C:\\workspace"],
            "active-workspace-roots": "\\\\?\\C:\\workspace",
            "electron-workspace-root-labels": {"\\\\?\\C:\\workspace": "Workspace"}
        })
        .to_string(),
    )
    .unwrap();

    let result = run_provider_sync(Some(&home));

    assert_eq!(result.status, ProviderSyncStatus::Synced);
    assert_eq!(result.changed_session_files, 0);
    assert_eq!(result.sqlite_rows_updated, 3);
    assert_eq!(result.sqlite_provider_rows_updated, 1);
    assert_eq!(result.sqlite_user_event_rows_updated, 1);
    assert_eq!(result.sqlite_cwd_rows_updated, 1);
    let db = Connection::open(home.join("state_5.sqlite")).unwrap();
    let row: String = db
        .query_row("SELECT cwd FROM threads WHERE id = 'thread-1'", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(row, "C:/workspace");
    let state: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(home.join(".codex-global-state.json")).unwrap())
            .unwrap();
    assert_eq!(
        state["electron-saved-workspace-roots"],
        json!(["C:/workspace"])
    );
    assert_eq!(state["project-order"], json!(["C:/workspace"]));
    assert_eq!(state["active-workspace-roots"], json!("C:/workspace"));
    assert_eq!(
        state["electron-workspace-root-labels"],
        json!({"C:/workspace": "Workspace"})
    );
}

#[test]
fn provider_sync_does_not_restore_cwd_for_projectless_threads() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join(".codex");
    fs::create_dir(&home).unwrap();
    write_provider_config(&home, "apigather");
    write_rollout(
        &home.join("sessions/rollout-projectless.jsonl"),
        "apigather",
        "thread-1",
        "C:/old/project",
    );
    create_state_db(&home.join("state_5.sqlite"));
    fs::write(
        home.join(".codex-global-state.json"),
        json!({
            "projectless-thread-ids": ["thread-1"]
        })
        .to_string(),
    )
    .unwrap();

    let result = run_provider_sync(Some(&home));

    assert_eq!(result.status, ProviderSyncStatus::Synced);
    assert_eq!(result.sqlite_cwd_rows_updated, 0);
    let db = Connection::open(home.join("state_5.sqlite")).unwrap();
    let row: String = db
        .query_row("SELECT cwd FROM threads WHERE id = 'thread-1'", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(row, "C:/old");
}

#[test]
fn provider_sync_normalizes_open_in_target_preferences_per_path() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join(".codex");
    fs::create_dir(&home).unwrap();
    write_provider_config(&home, "apigather");
    write_rollout(
        &home.join("sessions/rollout-current.jsonl"),
        "apigather",
        "thread-1",
        "\\\\?\\C:\\workspace",
    );
    create_state_db(&home.join("state_5.sqlite"));
    fs::write(
        home.join(".codex-global-state.json"),
        json!({
            "electron-saved-workspace-roots": ["\\\\?\\C:\\workspace"],
            "project-order": ["\\\\?\\C:\\workspace"],
            "active-workspace-roots": ["\\\\?\\C:\\workspace"],
            "electron-workspace-root-labels": {"\\\\?\\C:\\workspace": "Workspace"},
            "open-in-target-preferences": {
                "perPath": {
                    "\\\\?\\C:\\workspace": "terminal"
                }
            }
        })
        .to_string(),
    )
    .unwrap();

    let result = run_provider_sync(Some(&home));

    assert_eq!(result.status, ProviderSyncStatus::Synced);
    let state: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(home.join(".codex-global-state.json")).unwrap())
            .unwrap();
    assert_eq!(
        state["open-in-target-preferences"]["perPath"],
        json!({"C:/workspace": "terminal"})
    );
    assert!(home.join(".codex-global-state.json.bak").exists());
}

#[test]
fn provider_sync_restores_rollout_first_line_when_later_step_fails() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join(".codex");
    fs::create_dir(&home).unwrap();
    write_provider_config(&home, "apigather");
    let rollout = home.join("sessions/rollout-needs-rewrite.jsonl");
    write_rollout(&rollout, "openai", "thread-1", "C:/workspace");
    let original_rollout = fs::read(&rollout).unwrap();
    let db = Connection::open(home.join("state_5.sqlite")).unwrap();
    db.execute(
        "CREATE TABLE threads (id TEXT PRIMARY KEY, model_provider TEXT, archived INTEGER, has_user_event INTEGER, cwd TEXT)",
        [],
    )
    .unwrap();
    db.execute(
        "INSERT INTO threads VALUES ('thread-1', 'old-provider', 0, 0, 'C:/old')",
        [],
    )
    .unwrap();
    db.execute(
        "CREATE TRIGGER fail_provider_sync_update BEFORE UPDATE ON threads BEGIN SELECT RAISE(ABORT, 'boom'); END",
        [],
    )
    .unwrap();
    drop(db);

    let result = run_provider_sync(Some(&home));

    assert_eq!(result.status, ProviderSyncStatus::Failed);
    assert!(result.message.contains("Provider sync failed"));
    assert_eq!(fs::read(&rollout).unwrap(), original_rollout);
}

#[test]
fn provider_sync_rolls_back_sqlite_provider_update_when_later_update_fails() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join(".codex");
    fs::create_dir(&home).unwrap();
    write_provider_config(&home, "apigather");
    write_rollout(
        &home.join("sessions/rollout-current.jsonl"),
        "apigather",
        "thread-1",
        "C:/workspace",
    );
    let db = Connection::open(home.join("state_5.sqlite")).unwrap();
    db.execute(
        "CREATE TABLE threads (id TEXT PRIMARY KEY, model_provider TEXT, archived INTEGER, has_user_event INTEGER, cwd TEXT)",
        [],
    )
    .unwrap();
    db.execute(
        "INSERT INTO threads VALUES ('thread-1', 'old-provider', 0, 1, 'C:/old')",
        [],
    )
    .unwrap();
    db.execute(
        "CREATE TRIGGER fail_cwd_update BEFORE UPDATE OF cwd ON threads BEGIN SELECT RAISE(ABORT, 'boom'); END",
        [],
    )
    .unwrap();
    drop(db);

    let result = run_provider_sync(Some(&home));

    assert_eq!(result.status, ProviderSyncStatus::Failed);
    let db = Connection::open(home.join("state_5.sqlite")).unwrap();
    let row = db
        .query_row(
            "SELECT model_provider, has_user_event, cwd FROM threads WHERE id = 'thread-1'",
            [],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(row, ("old-provider".to_string(), 1, "C:/old".to_string()));
}

#[test]
fn provider_sync_restores_global_state_when_later_step_fails() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join(".codex");
    fs::create_dir(&home).unwrap();
    write_provider_config(&home, "apigather");
    write_rollout(
        &home.join("sessions/rollout-current.jsonl"),
        "apigather",
        "thread-1",
        "\\\\?\\C:\\workspace",
    );
    create_state_db(&home.join("state_5.sqlite"));
    let state_path = home.join(".codex-global-state.json");
    let original_state = json!({
        "electron-saved-workspace-roots": ["\\\\?\\C:\\workspace"],
        "project-order": ["\\\\?\\C:\\workspace"]
    })
    .to_string();
    fs::write(&state_path, &original_state).unwrap();
    fs::create_dir_all(home.join("backups_state/provider-sync/blocker")).unwrap();
    fs::write(
        home.join("backups_state/provider-sync/blocker/metadata.json"),
        json!({"managedBy": "Codex++ provider sync"}).to_string(),
    )
    .unwrap();

    let result = run_provider_sync_with_target(Some(&home), Some("bad/provider"));

    assert_eq!(result.status, ProviderSyncStatus::Skipped);
    assert_eq!(fs::read_to_string(&state_path).unwrap(), original_state);
}

#[test]
fn provider_sync_skips_when_home_missing_or_lock_exists_and_prunes_backups() {
    let tmp = tempdir().unwrap();
    let missing = tmp.path().join(".missing");
    let result = run_provider_sync(Some(&missing));
    assert_eq!(result.status, ProviderSyncStatus::Skipped);

    let home = tmp.path().join(".codex");
    fs::create_dir(&home).unwrap();
    fs::create_dir_all(home.join("tmp/provider-sync.lock")).unwrap();
    write_provider_config(&home, "apigather");
    let result = run_provider_sync(Some(&home));
    assert_eq!(result.status, ProviderSyncStatus::Skipped);
    assert!(result.message.to_lowercase().contains("lock"));

    fs::remove_dir_all(home.join("tmp/provider-sync.lock")).unwrap();
    let backup_root = home.join("backups_state/provider-sync");
    for index in 0..6 {
        let backup = backup_root.join(format!("2000010100000{index}"));
        fs::create_dir_all(&backup).unwrap();
        fs::write(
            backup.join("metadata.json"),
            json!({"managedBy": "Codex++ provider sync"}).to_string(),
        )
        .unwrap();
    }
    write_rollout(
        &home.join("sessions/rollout-new.jsonl"),
        "openai",
        "thread-1",
        "C:/workspace",
    );
    let result = run_provider_sync(Some(&home));
    assert_eq!(result.status, ProviderSyncStatus::Synced);
    let backups = fs::read_dir(&backup_root)
        .unwrap()
        .filter(|entry| entry.as_ref().unwrap().path().is_dir())
        .count();
    assert_eq!(backups, 5);
}

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
#[test]
fn provider_sync_recovers_lock_owned_by_dead_process() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join(".codex");
    let lock_dir = home.join("tmp/provider-sync.lock");
    fs::create_dir_all(&lock_dir).unwrap();
    write_provider_config(&home, "apigather");
    fs::write(
        lock_dir.join("owner.json"),
        json!({"pid": u32::MAX, "startedAt": 1234}).to_string(),
    )
    .unwrap();
    let log_path = tmp.path().join("codex-plus.log");
    codex_plus_core::diagnostic_log::set_diagnostic_log_path_for_tests(Some(log_path.clone()));

    let result = run_provider_sync(Some(&home));

    codex_plus_core::diagnostic_log::set_diagnostic_log_path_for_tests(None);
    assert_eq!(result.status, ProviderSyncStatus::Synced);
    assert!(!lock_dir.exists());
    assert!(
        fs::read_to_string(log_path)
            .unwrap()
            .contains("provider_sync.stale_lock_recovered")
    );
    assert!(home.join("tmp/provider-sync.lifecycle.lock").is_file());
}

#[test]
fn provider_sync_preserves_lock_owned_by_live_process() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join(".codex");
    let lock_dir = home.join("tmp/provider-sync.lock");
    fs::create_dir_all(&lock_dir).unwrap();
    write_provider_config(&home, "apigather");
    fs::write(
        lock_dir.join("owner.json"),
        json!({"pid": std::process::id(), "startedAt": 1234}).to_string(),
    )
    .unwrap();

    let result = run_provider_sync(Some(&home));

    assert_eq!(result.status, ProviderSyncStatus::Skipped);
    assert!(result.message.to_lowercase().contains("lock"));
    assert!(lock_dir.exists());
}

#[test]
fn provider_sync_preserves_lock_with_malformed_owner() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join(".codex");
    let lock_dir = home.join("tmp/provider-sync.lock");
    fs::create_dir_all(&lock_dir).unwrap();
    write_provider_config(&home, "apigather");
    fs::write(lock_dir.join("owner.json"), "{not-json").unwrap();

    let result = run_provider_sync(Some(&home));

    assert_eq!(result.status, ProviderSyncStatus::Skipped);
    assert!(result.message.to_lowercase().contains("lock"));
    assert!(lock_dir.exists());
}

#[test]
fn provider_sync_preserves_rollout_mtime() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join(".codex");
    fs::create_dir(&home).unwrap();
    write_provider_config(&home, "apigather");
    let rollout = home.join("sessions/2026/rollout-mtime.jsonl");
    write_rollout(&rollout, "openai", "thread-1", "C:/workspace");

    let past = SystemTime::now() - Duration::from_secs(86400);
    let file = fs::File::options().write(true).open(&rollout).unwrap();
    file.set_times(fs::FileTimes::new().set_modified(past))
        .unwrap();
    drop(file);

    let mtime_before = fs::metadata(&rollout).unwrap().modified().unwrap();

    let result = run_provider_sync(Some(&home));

    assert_eq!(result.status, ProviderSyncStatus::Synced);
    assert_eq!(result.changed_session_files, 1);

    let mtime_after = fs::metadata(&rollout).unwrap().modified().unwrap();
    let drift = mtime_after
        .duration_since(mtime_before)
        .or_else(|e| Ok::<_, std::convert::Infallible>(e.duration()))
        .unwrap();
    assert!(
        drift < Duration::from_secs(2),
        "mtime drifted by {drift:?}, expected < 2s"
    );
}

#[test]
fn provider_sync_never_prunes_unconfirmed_or_delayed_index_entries() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join(".codex");
    fs::create_dir(&home).unwrap();
    write_provider_config(&home, "custom");
    let stale_id = "019f4e36-490e-7ae0-8e78-a8b3ab33a428";
    let original_index = format!("{}\n", session_index_line(stale_id, "可能仍在云端同步"));
    fs::write(home.join("session_index.jsonl"), &original_index).unwrap();

    let result = run_provider_sync(Some(&home));

    assert_eq!(result.status, ProviderSyncStatus::Synced);
    assert_eq!(
        fs::read_to_string(home.join("session_index.jsonl")).unwrap(),
        original_index
    );
    let preview = preview_session_index_cleanup(Some(&home)).unwrap();
    assert_eq!(preview.candidates.len(), 1);
    assert_eq!(
        fs::read_to_string(home.join("session_index.jsonl")).unwrap(),
        original_index
    );
}

#[test]
fn session_index_cleanup_preserves_all_local_sources_and_unknown_records() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join(".codex");
    let sqlite_dir = home.join("sqlite");
    fs::create_dir_all(&sqlite_dir).unwrap();
    let rollout_id = "019f480d-bbc6-7b62-8a46-99597db8bde7";
    let threads_id = "019f4844-43aa-7862-b51c-e04d5686700e";
    let catalog_id = "019f52f8-7c7e-7bd3-91f0-d662451867be";
    let automation_id = "019f52f8-7c7e-7bd3-91f0-d662451867bf";
    let inbox_id = "019f52f8-7c7e-7bd3-91f0-d662451867c0";
    let stale_id = "019f4e36-490e-7ae0-8e78-a8b3ab33a428";
    let rollout = home.join(format!(
        "sessions/rollout-2026-07-12T04-57-28-{rollout_id}.jsonl"
    ));
    fs::create_dir_all(rollout.parent().unwrap()).unwrap();
    fs::write(&rollout, "{\"type\":\"event_msg\"}\n").unwrap();
    create_state_db_with_providers(&home.join("state_5.sqlite"), &[(threads_id, "custom", 0)]);
    let db = Connection::open(sqlite_dir.join("codex-dev.db")).unwrap();
    db.execute(
        "CREATE TABLE local_thread_catalog (thread_id TEXT PRIMARY KEY)",
        [],
    )
    .unwrap();
    db.execute(
        "CREATE TABLE automation_runs (thread_id TEXT PRIMARY KEY)",
        [],
    )
    .unwrap();
    db.execute(
        "CREATE TABLE inbox_items (id TEXT PRIMARY KEY, thread_id TEXT)",
        [],
    )
    .unwrap();
    db.execute("INSERT INTO local_thread_catalog VALUES (?1)", [catalog_id])
        .unwrap();
    db.execute("INSERT INTO automation_runs VALUES (?1)", [automation_id])
        .unwrap();
    db.execute("INSERT INTO inbox_items VALUES ('item-1', ?1)", [inbox_id])
        .unwrap();
    drop(db);
    let unknown = json!({"id": "future-record", "kind": "cloud_task"}).to_string();
    let malformed = "not-json";
    let original_index = format!(
        "{}\n{}\n{}\n{}\n{}\n{}\n{unknown}\n{malformed}\n",
        session_index_line(rollout_id, "rollout"),
        session_index_line(threads_id, "threads"),
        session_index_line(catalog_id, "catalog"),
        session_index_line(automation_id, "automation"),
        session_index_line(inbox_id, "inbox"),
        session_index_line(stale_id, "stale"),
    );
    fs::write(home.join("session_index.jsonl"), &original_index).unwrap();

    let preview = preview_session_index_cleanup(Some(&home)).unwrap();

    assert_eq!(preview.candidates.len(), 1);
    assert_eq!(preview.candidates[0].id, stale_id);
    let result = apply_session_index_cleanup(
        Some(&home),
        &preview.snapshot_sha256,
        &[stale_id.to_string()],
    )
    .unwrap();
    assert_eq!(result.pruned_entries, 1);
    let next_index = fs::read_to_string(home.join("session_index.jsonl")).unwrap();
    for id in [rollout_id, threads_id, catalog_id, automation_id, inbox_id] {
        assert!(next_index.contains(id));
    }
    assert!(!next_index.contains(stale_id));
    assert!(next_index.contains(&unknown));
    assert!(next_index.contains(malformed));
    let backup = result.backup_dir.expect("cleanup backup");
    assert_eq!(
        fs::read_to_string(backup.join("session_index.jsonl")).unwrap(),
        original_index
    );
}

#[test]
fn session_index_cleanup_streams_large_unknown_records() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join(".codex");
    fs::create_dir(&home).unwrap();
    let stale_id = "019f4e36-490e-7ae0-8e78-a8b3ab33a428";
    let retained_id = "019f4e36-490e-7ae0-8e78-a8b3ab33a429";
    let large_unknown = json!({
        "id": "future-record",
        "kind": "cloud_task",
        "blob": "x".repeat(2 * 1024 * 1024)
    })
    .to_string();
    let original_index = format!(
        "{large_unknown}\n{}\n{}\n",
        session_index_line(stale_id, "stale"),
        json!({
            "id": retained_id,
            "thread_name": "known but retained by a rollout filename",
            "updated_at": "2026-07-13T12:00:00.000Z"
        }),
    );
    let rollout = home.join(format!(
        "sessions/rollout-2026-07-12T04-57-28-{retained_id}.jsonl"
    ));
    fs::create_dir_all(rollout.parent().unwrap()).unwrap();
    fs::write(&rollout, "{\"type\":\"event_msg\"}\n").unwrap();
    fs::write(home.join("session_index.jsonl"), &original_index).unwrap();

    let preview = preview_session_index_cleanup(Some(&home)).unwrap();

    assert_eq!(preview.candidates.len(), 1);
    assert_eq!(preview.candidates[0].id, stale_id);
    let result = apply_session_index_cleanup(
        Some(&home),
        &preview.snapshot_sha256,
        &[stale_id.to_string()],
    )
    .unwrap();
    let next_index = fs::read_to_string(home.join("session_index.jsonl")).unwrap();
    assert!(next_index.contains(&large_unknown));
    assert!(next_index.contains(retained_id));
    assert!(!next_index.contains(stale_id));
    let backup = result.backup_dir.expect("cleanup backup");
    assert_eq!(fs::read_to_string(backup.join("session_index.jsonl")).unwrap(), original_index);
}

#[test]
fn session_index_cleanup_aborts_on_busy_sqlite_and_rechecks_live_ids_on_retry() {
    let tmp = tempdir().unwrap();
    let home = tmp.path();
    fs::create_dir(home.join("sqlite")).unwrap();
    let path = home.join("session_index.jsonl");
    let index = format!("{}\n", session_index_line("thread-1", "only title"));
    fs::write(&path, &index).unwrap();
    let preview = preview_session_index_cleanup(Some(home)).unwrap();
    assert_eq!(preview.candidates.len(), 1);
    let db_path = home.join("sqlite/codex-dev.db");
    create_state_db(&db_path);
    let db = Connection::open(&db_path).unwrap();
    db.execute_batch("PRAGMA journal_mode=DELETE; BEGIN EXCLUSIVE")
        .unwrap();
    let apply =
        || apply_session_index_cleanup(Some(home), &preview.snapshot_sha256, &["thread-1".into()]);
    assert!(preview_session_index_cleanup(Some(home)).is_err());
    assert!(apply().unwrap_err().backup_dir.is_none());
    db.execute_batch("ROLLBACK").unwrap();
    assert!(
        preview_session_index_cleanup(Some(home))
            .unwrap()
            .candidates
            .is_empty()
    );
    assert!(apply().is_err());
    assert_eq!(fs::read_to_string(path).unwrap(), index);
}

#[test]
fn session_index_cleanup_aborts_when_codex_changes_index_after_preview() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join(".codex");
    fs::create_dir(&home).unwrap();
    let stale_id = "019f4e36-490e-7ae0-8e78-a8b3ab33a428";
    fs::write(
        home.join("session_index.jsonl"),
        format!("{}\n", session_index_line(stale_id, "stale")),
    )
    .unwrap();
    let preview = preview_session_index_cleanup(Some(&home)).unwrap();
    let new_id = "019f5e36-490e-7ae0-8e78-a8b3ab33a429";
    let changed = format!(
        "{}\n{}\n",
        session_index_line(stale_id, "stale"),
        session_index_line(new_id, "Codex 新建任务"),
    );
    fs::write(home.join("session_index.jsonl"), &changed).unwrap();

    let error = apply_session_index_cleanup(
        Some(&home),
        &preview.snapshot_sha256,
        &[stale_id.to_string()],
    )
    .unwrap_err();

    assert!(error.message.contains("发生变化"));
    assert!(error.backup_dir.is_none());
    assert_eq!(
        fs::read_to_string(home.join("session_index.jsonl")).unwrap(),
        changed
    );
}

#[test]
fn session_index_preview_preserves_relation_only_sqlite_thread_references() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join(".codex");
    let sqlite_dir = home.join("sqlite");
    fs::create_dir_all(&sqlite_dir).unwrap();
    let db = Connection::open(sqlite_dir.join("codex-related.db")).unwrap();
    db.execute("CREATE TABLE sessions (id TEXT PRIMARY KEY)", [])
        .unwrap();
    db.execute("CREATE TABLE messages (session_id TEXT)", [])
        .unwrap();
    db.execute("CREATE TABLE thread_dynamic_tools (thread_id TEXT)", [])
        .unwrap();
    db.execute("CREATE TABLE thread_goals (thread_id TEXT)", [])
        .unwrap();
    db.execute(
        "CREATE TABLE thread_spawn_edges (parent_thread_id TEXT, child_thread_id TEXT)",
        [],
    )
    .unwrap();
    db.execute("CREATE TABLE stage1_outputs (thread_id TEXT)", [])
        .unwrap();
    db.execute("CREATE TABLE agent_job_items (assigned_thread_id TEXT)", [])
        .unwrap();
    let ids = [
        "019f6000-0000-7000-8000-000000000001",
        "019f6000-0000-7000-8000-000000000002",
        "019f6000-0000-7000-8000-000000000003",
        "019f6000-0000-7000-8000-000000000004",
        "019f6000-0000-7000-8000-000000000005",
        "019f6000-0000-7000-8000-000000000006",
        "019f6000-0000-7000-8000-000000000007",
        "019f6000-0000-7000-8000-000000000008",
    ];
    db.execute("INSERT INTO sessions VALUES (?1)", [ids[0]])
        .unwrap();
    db.execute("INSERT INTO messages VALUES (?1)", [ids[1]])
        .unwrap();
    db.execute("INSERT INTO thread_dynamic_tools VALUES (?1)", [ids[2]])
        .unwrap();
    db.execute("INSERT INTO thread_goals VALUES (?1)", [ids[3]])
        .unwrap();
    db.execute(
        "INSERT INTO thread_spawn_edges VALUES (?1, ?2)",
        [ids[4], ids[5]],
    )
    .unwrap();
    db.execute("INSERT INTO stage1_outputs VALUES (?1)", [ids[6]])
        .unwrap();
    db.execute("INSERT INTO agent_job_items VALUES (?1)", [ids[7]])
        .unwrap();
    drop(db);

    let relation_db = sqlite_dir.join("codex-related.db");
    assert!(
        !codex_plus_core::codex_sqlite::codex_session_db_paths_from_home(&home)
            .contains(&relation_db),
        "relation-only databases must not enter the shared local-session path list"
    );
    assert!(
        codex_plus_core::codex_sqlite::codex_thread_reference_db_paths_from_home(&home)
            .contains(&relation_db),
        "ghost-index cleanup must still discover relation-only thread references"
    );
    let index = ids
        .iter()
        .map(|id| session_index_line(id, "related"))
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    fs::write(home.join("session_index.jsonl"), index).unwrap();

    let preview = preview_session_index_cleanup(Some(&home)).unwrap();

    assert!(preview.candidates.is_empty());
}

#[test]
fn session_index_cleanup_write_failure_reports_backup_and_preserves_original() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join(".codex");
    fs::create_dir(&home).unwrap();
    let stale_id = "019f4e36-490e-7ae0-8e78-a8b3ab33a428";
    let original = format!("{}\n", session_index_line(stale_id, "stale"));
    let index = home.join("session_index.jsonl");
    #[cfg(unix)]
    {
        // 原子写遵循软链接；目标可读，添加临时后缀后无法创建。
        let target = home.join(format!("{}.jsonl", "x".repeat(249)));
        fs::write(&target, &original).unwrap();
        std::os::unix::fs::symlink(&target, &index).unwrap();
    }
    #[cfg(windows)]
    fs::write(&index, &original).unwrap();
    let preview = preview_session_index_cleanup(Some(&home)).unwrap();
    #[cfg(windows)]
    let _held_index = {
        use std::os::windows::fs::OpenOptionsExt;
        use windows::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};

        // 允许读取和备份，但不允许原子替换目标。
        fs::OpenOptions::new()
            .read(true)
            .share_mode((FILE_SHARE_READ | FILE_SHARE_WRITE).0)
            .open(&index)
            .unwrap()
    };

    let error = apply_session_index_cleanup(
        Some(&home),
        &preview.snapshot_sha256,
        &[stale_id.to_string()],
    )
    .unwrap_err();

    assert!(error.message.contains("原子写入"));
    let backup = error.backup_dir.expect("failure must expose backup");
    assert_eq!(
        fs::read_to_string(backup.join("session_index.jsonl")).unwrap(),
        original
    );
    assert_eq!(
        fs::read_to_string(home.join("session_index.jsonl")).unwrap(),
        original
    );
}

#[test]
fn sync_rebuild_uses_real_archived_file_and_ignores_other_hosts_and_independent_databases() {
    let tmp = tempdir().unwrap();
    let home = tmp.path();
    fs::create_dir(home.join("sqlite")).unwrap();
    write_provider_config(home, "target");
    let db = home.join("state_5.sqlite");
    let catalog = home.join("sqlite/codex-dev.db");
    let copy = home.join("sqlite/independent-backup.sqlite");
    let a = "019e1f2a-aaaa-7bbb-8ccc-0123456789ab";
    let b = "019e1f2a-dddd-7eee-8fff-0123456789ab";
    let own = home.join(format!("sessions/rollout-{a}.jsonl"));
    let archived = home.join("archived_sessions").join(format!("rollout-{b}.jsonl"));
    write_rollout(&own, "old", a, "/a");
    write_rollout(&archived, "old", b, "/b");
    write_rollout(
        &home.join("sessions/rollout-ssh.jsonl"),
        "old",
        "ssh-only",
        "/ssh",
    );
    create_remote_control_state_db(&db, &[(a, "old", 0, &own)]);
    create_state_db_with_providers(&copy, &[(a, "independent", 0)]);
    create_local_thread_catalog_db(&catalog, &[(b, "old"), ("ssh-only", "remote")]);
    let cat = Connection::open(&catalog).unwrap();
    cat.execute(
        "UPDATE local_thread_catalog SET source_detail=?1",
        [own.to_str().unwrap()],
    )
    .unwrap();
    cat.execute_batch(
        "INSERT INTO local_thread_catalog_hosts VALUES('ssh','ssh');
        UPDATE local_thread_catalog SET host_id='ssh' WHERE thread_id='ssh-only';",
    )
    .unwrap();
    let result = run_provider_sync(Some(home));
    assert_eq!(result.status, ProviderSyncStatus::Synced, "{result:?}");
    let state = Connection::open(&db).unwrap();
    let row = state
        .query_row(
            "SELECT rollout_path, archived FROM threads WHERE id=?1",
            [b],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
        )
        .unwrap();
    assert_eq!(row, (archived.to_string_lossy().into_owned(), 1));
    assert_eq!(
        state
            .query_row(
                "SELECT count(*) FROM threads WHERE id='ssh-only'",
                [],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
        0
    );
    assert_eq!(
        cat.query_row(
            "SELECT model_provider FROM local_thread_catalog WHERE host_id='ssh'",
            [],
            |row| row.get::<_, String>(0)
        )
        .unwrap(),
        "remote"
    );
    assert_eq!(
        Connection::open(&copy)
            .unwrap()
            .query_row("SELECT model_provider FROM threads", [], |row| row
                .get::<_, String>(0))
            .unwrap(),
        "independent"
    );
    let deleted = codex_plus_data::delete_local_from_paths(
        [db.clone()],
        codex_plus_data::BackupStore::new(home.join("backups")),
        &codex_plus_core::models::SessionRef::new(b, "B").unwrap(),
        Some(home),
    );
    assert_eq!(
        deleted.status,
        codex_plus_core::models::DeleteStatus::LocalDeleted,
        "{}",
        deleted.message
    );
    assert!(own.exists());
    assert!(!archived.exists());
}

#[test]
fn changed_file_or_database_removes_thread_from_every_bulk_update() {
    for (edit_file, edit_db) in [(true, true), (false, true), (true, false)] {
        let home = tempdir().unwrap();
        let root = home.path();
        fs::create_dir(root.join("sqlite")).unwrap();
        write_provider_config(root, "target");
        let path = root.join("sessions/rollout-t.jsonl");
        write_rollout(&path, "old", "t", "/scan");
        let db_path = root.join("state_5.sqlite");
        create_remote_control_state_db(&db_path, &[("t", "old", 0, &path)]);
        let db = Connection::open(&db_path).unwrap();
        db.execute("UPDATE threads SET cwd='/db', has_user_event=0", [])
            .unwrap();
        let catalog = root.join("sqlite/codex-dev.db");
        create_local_thread_catalog_db(&catalog, &[("t", "old")]);
        let result = run_provider_sync_with_target_and_progress(Some(root), None, |event| {
            if event.phase == ProviderSyncProgressPhase::Planning {
                if edit_file {
                    write_rollout(&path, "newer", "t", "/newer");
                }
                if edit_db {
                    db.execute(
                        "UPDATE threads SET cwd='/newer', model_provider='newer'",
                        [],
                    )
                    .unwrap();
                }
            }
        });
        assert_eq!(result.status, ProviderSyncStatus::Synced, "{result:?}");
        assert_eq!(result.skipped_locked_rollout_files, vec![path.clone()]);
        let row = db
            .query_row(
                "SELECT model_provider,cwd,has_user_event FROM threads",
                [],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                    ))
                },
            )
            .unwrap();
        let expected = if edit_db {
            ("newer", "/newer")
        } else {
            ("old", "/db")
        };
        assert_eq!(row, (expected.0.into(), expected.1.into(), 0));
        assert_eq!(
            Connection::open(catalog)
                .unwrap()
                .query_row(
                    "SELECT model_provider FROM local_thread_catalog",
                    [],
                    |row| row.get::<_, String>(0)
                )
                .unwrap(),
            "old"
        );
        assert!(fs::read_to_string(&path).unwrap().contains(if edit_file {
            "newer"
        } else {
            "old"
        }));
    }
}

#[test]
fn compressed_rollout_and_native_history_protect_index_and_bulk_sync_keeps_metadata_consistent() {
    let tmp = tempdir().unwrap();
    let home = tmp.path();
    write_provider_config(home, "target");
    let dir = home.join("sessions");
    let raw = dir.join("rollout-compressed.jsonl");
    write_rollout(&raw, "old", "compressed", "/old");
    let compressed = raw.with_extension("jsonl.zst");
    fs::write(
        &compressed,
        zstd::encode_all(&fs::read(&raw).unwrap()[..], 1).unwrap(),
    )
    .unwrap();
    fs::remove_file(raw).unwrap();
    let unusual = dir.join(format!("rollout-测{}.jsonl", "a".repeat(34)));
    write_rollout(&unusual, "target", "unusual", "/old");
    let legacy = json!({"type":"session_meta","payload":{"session_id":"local:legacy"}});
    fs::write(
        dir.join("older.jsonl.zst"),
        zstd::encode_all(legacy.to_string().as_bytes(), 1).unwrap(),
    )
    .unwrap();
    fs::write(
        dir.join("other.jsonl"),
        json!({"type":"session_meta","id":"top"}).to_string(),
    )
    .unwrap();
    let history = Connection::open(home.join("thread_history_1.sqlite")).unwrap();
    history
        .execute_batch(
            "CREATE TABLE thread_turns(thread_id TEXT); CREATE TABLE thread_items(thread_id TEXT);
        INSERT INTO thread_turns VALUES('turn'); INSERT INTO thread_items VALUES('item');",
        )
        .unwrap();
    let index = ["compressed", "turn", "item", "unusual", "legacy", "top"]
        .iter()
        .map(|id| {
            format!(
                "{}\n",
                json!({"id":id,"thread_name":"keep","updated_at":"2026-10-17T00:00:00Z"})
            )
        })
        .collect::<String>();
    fs::write(home.join("session_index.jsonl"), index).unwrap();
    assert!(
        preview_session_index_cleanup(Some(home))
            .unwrap()
            .candidates
            .is_empty()
    );
    let db = home.join("state_5.sqlite");
    create_state_db_with_providers(&db, &[("compressed", "old", 0)]);
    let result = run_provider_sync(Some(home));
    assert_eq!(result.status, ProviderSyncStatus::Synced, "{result:?}");
    assert_eq!(result.changed_session_files, 1);
    let decoded =
        String::from_utf8(zstd::decode_all(fs::File::open(&compressed).unwrap()).unwrap()).unwrap();
    assert!(decoded.contains(r#""model_provider":"target""#));
    assert_eq!(
        Connection::open(db)
            .unwrap()
            .query_row("SELECT model_provider FROM threads", [], |row| row
                .get::<_, String>(0))
            .unwrap(),
        "target"
    );
}

#[test]
fn source_already_on_target_is_rechecked_before_writing_provider_indexes() {
    let home = tempdir().unwrap();
    let root = home.path();
    write_provider_config(root, "target");
    let path = root.join("sessions/rollout-t.jsonl");
    write_rollout(&path, "target", "t", "/original");
    let db_path = root.join("state_5.sqlite");
    create_remote_control_state_db(&db_path, &[("t", "old", 0, &path)]);
    let db = Connection::open(&db_path).unwrap();
    db.execute("UPDATE threads SET cwd='/db', has_user_event=0", [])
        .unwrap();
    let result = run_provider_sync_with_target_and_progress(Some(root), None, |event| {
        if event.phase == ProviderSyncProgressPhase::UpdatingIndexes {
            write_rollout(&path, "newer", "t", "/changed-during-sync");
        }
    });
    assert_eq!(result.status, ProviderSyncStatus::Synced, "{result:?}");
    assert_eq!(result.skipped_locked_rollout_files, [path]);
    let unchanged = db
        .query_row(
            "SELECT model_provider='old' AND cwd='/db' AND has_user_event=0 FROM threads",
            [],
            |row| row.get::<_, bool>(0),
        )
        .unwrap();
    assert!(unchanged);
}

#[test]
fn compressed_rollout_sync_failure_restores_decoded_content_and_leaves_no_pending_changes() {
    let tmp = tempdir().unwrap();
    let home = tmp.path();
    write_provider_config(home, "target");
    let raw = home.join("sessions/rollout-t.jsonl");
    write_rollout(&raw, "old", "t", "/old");
    let original = fs::read(&raw).unwrap();
    let path = raw.with_extension("jsonl.zst");
    fs::write(&path, zstd::encode_all(original.as_slice(), 3).unwrap()).unwrap();
    fs::remove_file(raw).unwrap();
    let db_path = home.join("state_5.sqlite");
    create_remote_control_state_db(&db_path, &[("t", "old", 0, &path)]);
    let db = Connection::open(&db_path).unwrap();
    db.execute_batch(
        "CREATE TRIGGER reject_sync BEFORE UPDATE ON threads
        BEGIN SELECT RAISE(ABORT,'blocked'); END",
    )
    .unwrap();
    let failed = run_provider_sync(Some(home));
    assert_eq!(failed.status, ProviderSyncStatus::Failed, "{failed:?}");
    assert!(failed.recovery_errors.is_empty(), "{failed:?}");
    assert_eq!(
        zstd::decode_all(fs::File::open(&path).unwrap()).unwrap(),
        original
    );
    db.execute_batch("DROP TRIGGER reject_sync").unwrap();
    let retry = run_provider_sync(Some(home));
    assert_eq!(retry.status, ProviderSyncStatus::Synced, "{retry:?}");
    assert_eq!(retry.changed_session_files, 1);
}
