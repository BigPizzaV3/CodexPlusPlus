use super::*;
use crate::{BackupStore, SQLiteStorageAdapter};
use codex_plus_core::session_sources::{
    SessionSourceRuleField, auto_group_key, rule_group_key, unknown_group_key,
};
use rusqlite::params;
use rusqlite::types::Value;
use tempfile::tempdir;

fn threads(path: &Path) -> Connection {
    let db = Connection::open(path).unwrap();
    db.execute_batch("CREATE TABLE threads (id TEXT PRIMARY KEY, title TEXT, rollout_path TEXT, updated_at_ms INTEGER)").unwrap();
    db
}

fn insert(db: &Connection, id: &str, title: &str, updated: Option<i64>) {
    db.execute(
        "INSERT INTO threads (id, title, rollout_path, updated_at_ms) VALUES (?1, ?2, '', ?3)",
        params![id, title, updated],
    )
    .unwrap();
}

fn ids(page: &LocalSessionPage) -> Vec<&str> {
    assert!(page.errors.is_empty(), "{:?}", page.errors);
    page.sessions
        .iter()
        .map(|session| session.id.as_str())
        .collect()
}

fn group_counts(page: &LocalSessionPage) -> Vec<(&str, usize)> {
    page.source_groups
        .iter()
        .map(|group| (group.key.as_str(), group.count))
        .collect()
}

#[test]
fn source_columns_are_optional_and_raw_values_are_not_modified() {
    let temp = tempdir().unwrap();
    let unknown = unknown_group_key();
    let mut pager = LocalSessionPager::default();
    for (has_source, has_originator) in [(true, true), (true, false), (false, true), (false, false)]
    {
        let path = temp
            .path()
            .join(format!("{has_source}-{has_originator}.db"));
        let db = threads(&path);
        if has_source {
            db.execute_batch("ALTER TABLE threads ADD COLUMN source")
                .unwrap();
        }
        if has_originator {
            db.execute_batch("ALTER TABLE threads ADD COLUMN originator")
                .unwrap();
        }
        let raw_source = r#" {"custom":"keep"} "#;
        let raw_originator = "  Extension  ";
        let values = [
            (
                Value::Text(raw_source.into()),
                Value::Text(raw_originator.into()),
            ),
            (Value::Null, Value::Null),
            (Value::Text(String::new()), Value::Text(" \t ".into())),
            (Value::Text(" \t ".into()), Value::Text(String::new())),
            (Value::Integer(42), Value::Blob(vec![0xff])),
        ];
        for (index, (source, originator)) in values.iter().enumerate() {
            let id = index.to_string();
            insert(&db, &id, "thread", Some(-(index as i64)));
            if has_source {
                db.execute(
                    "UPDATE threads SET source = ?1 WHERE id = ?2",
                    params![source, id],
                )
                .unwrap();
            }
            if has_originator {
                db.execute(
                    "UPDATE threads SET originator = ?1 WHERE id = ?2",
                    params![originator, id],
                )
                .unwrap();
            }
        }
        let source_column = if has_source { "source" } else { "NULL" };
        let originator_column = if has_originator { "originator" } else { "NULL" };
        let raw_values = || {
            db.prepare(&format!(
                "SELECT {source_column}, {originator_column} FROM threads ORDER BY updated_at_ms DESC"
            ))
            .unwrap()
            .query_map([], |row| Ok((row.get::<_, Value>(0)?, row.get::<_, Value>(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
        };
        let before = raw_values();
        let page = pager.list_page(std::slice::from_ref(&path), 0, 10);
        assert_eq!(ids(&page), ["0", "1", "2", "3", "4"]);
        let adapter =
            SQLiteStorageAdapter::new(path, BackupStore::new(temp.path().join("backups")));
        let unpaged = adapter.list_local_sessions().unwrap();
        let text = |value: &Value| match value {
            Value::Text(text) => Some(text.clone()),
            _ => None,
        };
        for ((session, unpaged), (source, originator)) in
            page.sessions.iter().zip(unpaged).zip(&before)
        {
            assert_eq!(session.source, text(source));
            assert_eq!(session.originator, text(originator));
            assert_eq!(unpaged.source_group_key, None);
            assert_eq!(unpaged.source, session.source);
            assert_eq!(unpaged.originator, session.originator);
        }
        if has_source || has_originator {
            let auto = auto_group_key(
                has_source.then_some(raw_source),
                has_originator.then_some(raw_originator),
            );
            assert_eq!(
                group_counts(&page),
                [(auto.as_str(), 1), (unknown.as_str(), 4)]
            );
            assert_eq!(
                page.sessions[0].source_group_key.as_deref(),
                Some(auto.as_str())
            );
        } else {
            assert_eq!(group_counts(&page), [(unknown.as_str(), 5)]);
        }
        assert!(
            page.sessions[1..]
                .iter()
                .all(|session| session.source_group_key.as_deref() == Some(unknown.as_str()))
        );
        assert_eq!(raw_values(), before);
    }
}

#[test]
fn legacy_session_json_defaults_missing_source_fields() {
    let mut session = serde_json::json!({
        "id": "thread", "title": "title", "cwd": "/work", "modelProvider": "openai",
        "archived": false, "updatedAtMs": 42, "rolloutPath": "", "dbPath": "state.db"
    });
    let legacy: LocalSession = serde_json::from_value(session.clone()).unwrap();
    assert_eq!(
        (legacy.source, legacy.originator, legacy.source_group_key),
        (None, None, None)
    );
    session["source"] = serde_json::json!(" exec ");
    session["originator"] = serde_json::json!("");
    session["sourceGroupKey"] = serde_json::json!("key");
    let decoded: LocalSession = serde_json::from_value(session.clone()).unwrap();
    assert_eq!(serde_json::to_value(decoded).unwrap(), session);
}

#[test]
fn source_facets_cover_three_pages_without_decoding_off_page_rows() {
    let temp = tempdir().unwrap();
    let home = temp.path();
    let paths = [home.join("state.db")];
    let db = threads_with_projects(&paths[0]);
    db.execute_batch("BEGIN; ALTER TABLE threads ADD COLUMN source TEXT;")
        .unwrap();
    let mut cli_ids = Vec::new();
    for number in 0..150 {
        let id = format!("t{number:03}");
        let other = number % 12 == 0;
        let (project, source) = if other {
            ("/other", "exec")
        } else {
            ("/main", "cli")
        };
        insert_project(&db, &id, "session", project, false, 150 - number);
        db.execute(
            "UPDATE threads SET source = ?1 WHERE id = ?2",
            params![source, id],
        )
        .unwrap();
        if !other {
            cli_ids.push(id);
        }
    }
    db.execute_batch("COMMIT").unwrap();

    let mut pager = LocalSessionPager::default();
    let cli = auto_group_key(Some("cli"), None);
    let exec = auto_group_key(Some("exec"), None);
    let facets = [(exec.as_str(), 13), (cli.as_str(), 137)];
    let filter = LocalSessionFilter {
        source_group_key: Some(cli.clone()),
        query: " \t ".into(),
        ..Default::default()
    };
    for (offset, length, has_more) in [
        (0, 50, true),
        (50, 50, true),
        (100, 37, false),
        (150, 0, false),
    ] {
        let page = pager.list_filtered_page_with_rules(home, &paths, &filter, offset, 50, &[]);
        assert_eq!(page.total_count, 137);
        assert_eq!(page.has_more, has_more);
        assert_eq!(group_counts(&page), facets);
        assert_eq!(page.projects, [("/main".to_string(), 137)]);
        let expected: Vec<_> = cli_ids
            .iter()
            .skip(offset)
            .take(length)
            .map(String::as_str)
            .collect();
        assert_eq!(ids(&page), expected);
        assert!(
            page.sessions
                .iter()
                .all(|session| session.source_group_key.as_deref() == Some(cli.as_str()))
        );
    }

    db.execute("UPDATE threads SET title = x'AB' WHERE id = 't001'", [])
        .unwrap();
    let deep_page = pager.list_filtered_page_with_rules(home, &paths, &filter, 100, 50, &[]);
    assert_eq!(ids(&deep_page).len(), 37);
    assert_eq!(deep_page.total_count, 137);
    assert_eq!(group_counts(&deep_page), facets);
    let bad_page = pager.list_filtered_page_with_rules(home, &paths, &filter, 0, 1, &[]);
    assert_eq!(bad_page.errors.len(), 1);
    assert!(bad_page.sessions.is_empty());
    assert_eq!(bad_page.total_count, 137);
    assert_eq!(group_counts(&bad_page), facets);

    for key in [unknown_group_key(), "not a group key".into()] {
        let filter = LocalSessionFilter {
            source_group_key: Some(key),
            ..Default::default()
        };
        let page = pager.list_filtered_page_with_rules(home, &paths, &filter, 0, 50, &[]);
        assert!(ids(&page).is_empty());
        assert_eq!(page.total_count, 0);
        assert!(!page.has_more);
        assert!(page.projects.is_empty());
        assert_eq!(group_counts(&page), facets);
    }
}

#[test]
fn search_source_facets_respect_query_project_and_archive_before_source_selection() {
    let temp = tempdir().unwrap();
    let home = temp.path();
    let paths = [home.join("state.db")];
    let db = threads_with_projects(&paths[0]);
    db.execute_batch("ALTER TABLE threads ADD COLUMN source TEXT; ALTER TABLE threads ADD COLUMN originator TEXT;").unwrap();
    for (id, title, cwd, archived, updated, source) in [
        ("archived", "deploy", "/work/main", true, 70, "excluded"),
        ("other-project", "deploy", "/other", false, 60, "excluded"),
        (
            "source-only-match",
            "ordinary",
            "/work/main",
            false,
            50,
            "deploy",
        ),
        (
            "other-source",
            "deploy now",
            "/work/main/",
            false,
            40,
            "exec",
        ),
        ("same-source", "deploy", "/work/main/", false, 30, "cli"),
        ("sidebar", "database title", "/work/main", false, 20, "mcp"),
    ] {
        insert_project(&db, id, title, cwd, archived, updated);
        db.execute(
            "UPDATE threads SET source = ?1 WHERE id = ?2",
            params![source, id],
        )
        .unwrap();
    }
    db.execute(
        "UPDATE threads SET originator = 'integration' WHERE id IN ('same-source', 'sidebar')",
        [],
    )
    .unwrap();
    std::fs::write(
        home.join("session_index.jsonl"),
        r#"{"id":"sidebar","thread_name":"Deploy from sidebar"}"#,
    )
    .unwrap();

    let mut pager = LocalSessionPager::default();
    let rule = SessionSourceRule {
        field: SessionSourceRuleField::Originator,
        value: "integration".into(),
        label: "My integration".into(),
    };
    let selected_key = rule_group_key(rule.field, &rule.value);
    let rules = [rule];
    let exec = auto_group_key(Some("exec"), None);
    let filter = LocalSessionFilter {
        query: "DePloY  OPENAI".into(),
        cwd: Some(r"\work\main\".into()),
        archived: Some(false),
        source_group_key: Some(selected_key.clone()),
    };
    for (offset, id, has_more) in [(0, "same-source", true), (1, "sidebar", false)] {
        let page = pager.list_filtered_page_with_rules(home, &paths, &filter, offset, 1, &rules);
        assert_eq!(ids(&page), [id]);
        assert_eq!(
            group_counts(&page),
            [(exec.as_str(), 1), (selected_key.as_str(), 2)]
        );
        assert_eq!(page.total_count, 2);
        assert_eq!(page.projects, [("/work/main".to_string(), 2)]);
        assert_eq!(page.has_more, has_more);
        assert_eq!(
            page.sessions[0].source_group_key.as_deref(),
            Some(selected_key.as_str())
        );
        assert_eq!(page.sessions[0].originator.as_deref(), Some("integration"));
        assert_eq!(page.source_groups[1].label, "My integration");
        if id == "sidebar" {
            assert_eq!(page.sessions[0].title, "Deploy from sidebar");
            assert_eq!(page.sessions[0].source.as_deref(), Some("mcp"));
        }
    }
}

#[test]
fn source_facets_refresh_on_schema_and_wal_changes_but_rules_reuse_the_index() {
    let temp = tempdir().unwrap();
    let home = temp.path();
    let paths = [home.join("state.db")];
    let writer = threads(&paths[0]);
    writer
        .execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;")
        .unwrap();
    insert(&writer, "thread", "title", Some(1));
    let mut pager = LocalSessionPager::default();
    let page = pager.list_page(&paths, 0, 1);
    assert_eq!(ids(&page), ["thread"]);
    assert_eq!(group_counts(&page), [(unknown_group_key().as_str(), 1)]);

    writer.execute_batch("ALTER TABLE threads ADD COLUMN source TEXT; ALTER TABLE threads ADD COLUMN originator TEXT; UPDATE threads SET source = 'cli', originator = 'integration';").unwrap();
    let auto = auto_group_key(Some("cli"), Some("integration"));
    let page = pager.list_page(&paths, 0, 1);
    assert_eq!(ids(&page), ["thread"]);
    assert_eq!(group_counts(&page), [(auto.as_str(), 1)]);
    let refreshed_at = pager.databases[0].1.refreshed_at;
    let rule = SessionSourceRule {
        field: SessionSourceRuleField::Source,
        value: "cli".into(),
        label: "Terminal".into(),
    };
    let key = rule_group_key(rule.field, &rule.value);
    let filter = LocalSessionFilter {
        source_group_key: Some(key.clone()),
        ..Default::default()
    };
    let page = pager.list_filtered_page_with_rules(home, &paths, &filter, 0, 1, &[]);
    assert!(ids(&page).is_empty());
    assert_eq!(group_counts(&page), [(auto.as_str(), 1)]);
    let page = pager.list_filtered_page_with_rules(
        home,
        &paths,
        &filter,
        0,
        1,
        std::slice::from_ref(&rule),
    );
    assert_eq!(ids(&page), ["thread"]);
    assert_eq!(group_counts(&page), [(key.as_str(), 1)]);
    assert_eq!(page.source_groups[0].label, "Terminal");
    assert_eq!(
        page.sessions[0].source_group_key.as_deref(),
        Some(key.as_str())
    );
    assert_eq!(pager.databases[0].1.refreshed_at, refreshed_at);

    let stamp = FileStamp::read(&paths[0], 100).unwrap().unwrap();
    writer
        .execute(
            "UPDATE threads SET source = 'exec', originator = 'new integration'",
            [],
        )
        .unwrap();
    assert!(stamp == FileStamp::read(&paths[0], 100).unwrap().unwrap());
    let new_key = auto_group_key(Some("exec"), Some("new integration"));
    let page = pager.list_filtered_page_with_rules(home, &paths, &filter, 0, 1, &[rule]);
    assert!(ids(&page).is_empty());
    assert_eq!(group_counts(&page), [(new_key.as_str(), 1)]);
    let page = pager.list_page(&paths, 0, 1);
    assert_eq!(ids(&page), ["thread"]);
    assert_eq!(page.sessions[0].source.as_deref(), Some("exec"));
    assert_eq!(
        page.sessions[0].originator.as_deref(),
        Some("new integration")
    );
    assert_eq!(
        page.sessions[0].source_group_key.as_deref(),
        Some(new_key.as_str())
    );
}

#[test]
fn deep_pages_reuse_index_and_deduplicate_before_slicing() {
    let temp = tempdir().unwrap();
    let paths = [
        temp.path().join("current.db"),
        temp.path().join("legacy.db"),
    ];
    let current = threads(&paths[0]);
    let legacy = threads(&paths[1]);
    current.execute_batch("BEGIN").unwrap();
    legacy.execute_batch("BEGIN").unwrap();
    for number in 0..1500 {
        let id = format!("t{number:04}");
        insert(&current, &id, "current", Some(number));
        if number % 2 == 0 {
            insert(&legacy, &id, "legacy", Some(number + 10000));
        }
    }
    current.execute_batch("COMMIT").unwrap();
    legacy.execute_batch("COMMIT").unwrap();
    let mut pager = LocalSessionPager::default();
    let expected = pager.list_page(&paths, 0, 2000);
    assert_eq!(expected.total_count, 1500);
    assert_eq!(expected.sessions.len(), 1500);
    assert!(!expected.has_more);
    let index_address = pager.databases[0].1.index.as_ptr();
    for offset in [0, 49, 700, 1400, 1490, 1500, usize::MAX] {
        let page = pager.list_page(&paths, offset, 50);
        assert!(page.errors.is_empty());
        assert_eq!(page.total_count, 1500);
        let wanted = expected
            .sessions
            .iter()
            .skip(offset)
            .take(50)
            .cloned()
            .collect::<Vec<_>>();
        assert_eq!(page.sessions, wanted);
        assert_eq!(page.has_more, offset.saturating_add(50) < 1500);
    }
    assert_eq!(pager.databases[0].1.index.as_ptr(), index_address);
    assert!(
        expected
            .sessions
            .iter()
            .take(750)
            .all(|row| row.title == "legacy")
    );
}

#[test]
fn stable_order_handles_null_negative_times_and_source_ties() {
    let temp = tempdir().unwrap();
    let paths = [temp.path().join("a.db"), temp.path().join("b.db")];
    let first = threads(&paths[0]);
    let second = threads(&paths[1]);
    for (id, time) in [
        ("a", Some(0)),
        ("b", Some(0)),
        ("negative", Some(-1)),
        ("unknown", None),
    ] {
        insert(
            &first,
            id,
            "first",
            if id == "negative" { Some(-2) } else { time },
        );
        insert(&second, id, "second", time);
    }
    first
        .execute_batch("ALTER TABLE threads ADD COLUMN source; UPDATE threads SET source = 'cli';")
        .unwrap();
    second
        .execute_batch("ALTER TABLE threads ADD COLUMN source; UPDATE threads SET source = 'exec';")
        .unwrap();
    let cli = auto_group_key(Some("cli"), None);
    let exec = auto_group_key(Some("exec"), None);
    let mut pager = LocalSessionPager::default();
    let page = pager.list_page(&paths, 0, 10);
    assert_eq!(ids(&page), ["b", "a", "negative", "unknown"]);
    assert_eq!(page.total_count, 4);
    assert_eq!(group_counts(&page), [(cli.as_str(), 3), (exec.as_str(), 1)]);
    assert_eq!(
        page.sessions
            .iter()
            .map(|session| session.title.as_str())
            .collect::<Vec<_>>(),
        ["first", "first", "second", "first"]
    );
    assert_eq!(ids(&pager.list_page(&paths, 2, 1)), ["negative"]);
    let reversed = [paths[1].clone(), paths[0].clone()];
    let page = pager.list_page(&reversed, 0, 10);
    assert_eq!(ids(&page), ["b", "a", "negative", "unknown"]);
    assert_eq!(group_counts(&page), [(exec.as_str(), 4)]);
    assert!(page.sessions.iter().all(|row| row.title == "second"));
}

#[test]
fn wal_commits_refresh_counts_order_and_details_without_main_file_changes() {
    let temp = tempdir().unwrap();
    let paths = [temp.path().join("state.db")];
    let writer = threads(&paths[0]);
    writer
        .execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;")
        .unwrap();
    insert(&writer, "a", "old", Some(1));
    let mut pager = LocalSessionPager::default();
    assert_eq!(ids(&pager.list_page(&paths, 0, 10)), ["a"]);
    let stamp = FileStamp::read(&paths[0], 100).unwrap().unwrap();
    insert(&writer, "b", "new", Some(2));
    assert!(stamp == FileStamp::read(&paths[0], 100).unwrap().unwrap());
    let page = pager.list_page(&paths, 0, 1);
    assert_eq!(ids(&page), ["b"]);
    assert_eq!(page.total_count, 2);
    assert!(page.has_more);
    writer
        .execute(
            "UPDATE threads SET title = 'edited', updated_at_ms = 3 WHERE id = 'a'",
            [],
        )
        .unwrap();
    let page = pager.list_page(&paths, 0, 1);
    assert_eq!(ids(&page), ["a"]);
    assert_eq!(page.sessions[0].title, "edited");
    writer
        .execute_batch("BEGIN; DELETE FROM threads; ROLLBACK;")
        .unwrap();
    assert_eq!(pager.list_page(&paths, 0, 10).total_count, 2);
    writer
        .execute("DELETE FROM threads WHERE id = 'a'", [])
        .unwrap();
    let page = pager.list_page(&paths, 0, 10);
    assert_eq!(ids(&page), ["b"]);
    assert_eq!(page.total_count, 1);
    writer
        .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
        .unwrap();
    assert_eq!(ids(&pager.list_page(&paths, 0, 10)), ["b"]);
}

#[test]
fn read_snapshot_version_does_not_skip_a_concurrent_wal_commit() {
    let temp = tempdir().unwrap();
    let path = temp.path().join("state.db");
    let writer = threads(&path);
    writer.execute_batch("PRAGMA journal_mode=WAL").unwrap();
    let reader = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let before: i64 = reader
        .query_row("PRAGMA data_version", [], |row| row.get(0))
        .unwrap();
    let snapshot = reader.unchecked_transaction().unwrap();
    snapshot
        .query_row("SELECT COUNT(*) FROM sqlite_schema", [], |_| Ok(()))
        .unwrap();
    insert(&writer, "a", "new", Some(1));
    let during: i64 = snapshot
        .query_row("PRAGMA data_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(before, during);
    let count: i64 = snapshot
        .query_row("SELECT COUNT(*) FROM threads", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, 0);
    drop(snapshot);
    let after: i64 = reader
        .query_row("PRAGMA data_version", [], |row| row.get(0))
        .unwrap();
    assert_ne!(before, after);
}

#[test]
fn automation_duplicates_do_not_starve_later_pages() {
    let temp = tempdir().unwrap();
    let paths = [temp.path().join("automation.db")];
    let writer = Connection::open(&paths[0]).unwrap();
    writer.execute_batch("CREATE TABLE automation_runs (thread_id TEXT, thread_title TEXT, source_cwd TEXT, status TEXT, updated_at INTEGER, created_at INTEGER)").unwrap();
    writer.execute_batch("BEGIN").unwrap();
    for number in 0..200 {
        writer
            .execute(
                "INSERT INTO automation_runs VALUES ('same', ?1, '/cwd', 'ARCHIVED', ?2, 1)",
                params![format!("run {number}"), number + 10],
            )
            .unwrap();
    }
    writer.execute_batch("INSERT INTO automation_runs VALUES ('old', 'old', '', '', NULL, 1), ('', 'ignored', '', '', 999, 999)").unwrap();
    writer.execute_batch("COMMIT").unwrap();
    writer.execute_batch("ALTER TABLE automation_runs ADD COLUMN source TEXT DEFAULT 'ignored'; ALTER TABLE automation_runs ADD COLUMN originator TEXT DEFAULT 'ignored';").unwrap();
    let mut pager = LocalSessionPager::default();
    let first = pager.list_page(&paths, 0, 1);
    assert_eq!(ids(&first), ["same"]);
    assert_eq!(first.total_count, 2);
    assert_eq!(first.sessions[0].title, "run 199");
    let unknown = unknown_group_key();
    assert_eq!(first.sessions[0].source, None);
    assert_eq!(first.sessions[0].originator, None);
    assert_eq!(
        first.sessions[0].source_group_key.as_deref(),
        Some(unknown.as_str())
    );
    assert_eq!(group_counts(&first), [(unknown.as_str(), 2)]);
    assert!(first.sessions[0].archived);
    assert!(first.has_more);
    let second = pager.list_page(&paths, 1, 1);
    assert_eq!(ids(&second), ["old"]);
    assert!(!second.has_more);
}

#[test]
fn schema_changes_and_child_references_invalidate_the_index() {
    let temp = tempdir().unwrap();
    let paths = [temp.path().join("state.db")];
    let writer = threads(&paths[0]);
    writer.execute_batch("PRAGMA journal_mode=WAL").unwrap();
    insert(&writer, "parent", "parent", Some(1));
    insert(&writer, "child", "child", Some(2));
    let mut pager = LocalSessionPager::default();
    assert_eq!(pager.list_page(&paths, 0, 10).total_count, 2);
    writer.execute_batch("CREATE TABLE thread_spawn_edges(child_thread_id TEXT); INSERT INTO thread_spawn_edges VALUES ('child');").unwrap();
    assert_eq!(ids(&pager.list_page(&paths, 0, 10)), ["parent"]);
    writer.execute_batch("DELETE FROM thread_spawn_edges; CREATE TABLE agent_job_items(assigned_thread_id TEXT); INSERT INTO agent_job_items VALUES ('child');").unwrap();
    assert_eq!(ids(&pager.list_page(&paths, 0, 10)), ["parent"]);
    writer.execute_batch("DROP TABLE agent_job_items").unwrap();
    assert_eq!(pager.list_page(&paths, 0, 10).total_count, 2);
}

#[test]
fn missing_corrupt_and_locked_databases_keep_healthy_results_and_recover() {
    let temp = tempdir().unwrap();
    let paths = [
        temp.path().join("good.db"),
        temp.path().join("bad.db"),
        temp.path().join("missing.db"),
    ];
    let writer = threads(&paths[0]);
    insert(&writer, "good", "good", Some(1));
    std::fs::write(&paths[1], b"not a database").unwrap();
    let mut pager = LocalSessionPager::default();
    let partial = pager.list_page(&paths, 0, 10);
    assert_eq!(partial.sessions.len(), 1);
    assert_eq!(partial.total_count, 1);
    assert_eq!(group_counts(&partial), [(unknown_group_key().as_str(), 1)]);
    assert_eq!(partial.errors.len(), 1);
    assert!(partial.errors[0].contains("bad.db"));
    // 替换不支持的库后再次查询，不缓存错误或旧的总数。
    pager.list_page(&paths[..1], 0, 10);
    std::fs::remove_file(&paths[1]).unwrap();
    let recovered = threads(&paths[1]);
    insert(&recovered, "recovered", "recovered", Some(2));
    assert_eq!(ids(&pager.list_page(&paths, 0, 10)), ["recovered", "good"]);
    let new = threads(&paths[2]);
    insert(&new, "new", "new", Some(3));
    assert_eq!(pager.list_page(&paths, 0, 10).total_count, 3);
    recovered.execute_batch("BEGIN EXCLUSIVE").unwrap();
    let partial = pager.list_page(&paths, 0, 10);
    assert_eq!(partial.errors.len(), 1);
    assert_eq!(partial.total_count, 2);
    recovered.execute_batch("ROLLBACK").unwrap();
    assert_eq!(pager.list_page(&paths, 0, 10).total_count, 3);
}

#[test]
fn detail_decoding_failure_keeps_count_and_other_database_results() {
    let temp = tempdir().unwrap();
    let paths = [temp.path().join("good.db"), temp.path().join("bad.db")];
    let good = threads(&paths[0]);
    let bad = threads(&paths[1]);
    insert(&good, "good", "good", Some(1));
    bad.execute("INSERT INTO threads VALUES ('bad', x'1234', '', 2)", [])
        .unwrap();
    let mut pager = LocalSessionPager::default();
    let partial = pager.list_page(&paths, 0, 10);
    assert_eq!(partial.sessions.len(), 1);
    assert_eq!(partial.total_count, 2);
    assert_eq!(group_counts(&partial), [(unknown_group_key().as_str(), 2)]);
    assert_eq!(partial.errors.len(), 1);
    let filter = LocalSessionFilter {
        query: "good".into(),
        ..Default::default()
    };
    let searched = pager.list_filtered_page_with_thread_names(temp.path(), &paths, &filter, 0, 10);
    assert_eq!(searched.errors.len(), 1);
    assert_eq!(searched.total_count, 1);
    assert_eq!(group_counts(&searched), [(unknown_group_key().as_str(), 1)]);
    assert_eq!(searched.sessions[0].id, "good");
    bad.execute("UPDATE threads SET title = 'fixed'", [])
        .unwrap();
    assert_eq!(ids(&pager.list_page(&paths, 0, 10)), ["bad", "good"]);
}

#[test]
fn restoring_same_size_database_is_detected_even_when_timestamps_are_preserved() {
    let temp = tempdir().unwrap();
    let paths = [temp.path().join("state.db")];
    let replacement = temp.path().join("restored.db");
    let original = threads(&paths[0]);
    insert(&original, "old", "old", Some(1));
    drop(original);
    let restored = threads(&replacement);
    insert(&restored, "new", "new", Some(2));
    drop(restored);
    let mut pager = LocalSessionPager::default();
    assert_eq!(ids(&pager.list_page(&paths, 0, 10)), ["old"]);
    let stamp = FileStamp::read(&paths[0], 100).unwrap().unwrap();
    // 备份还原可能保留长度和时间戳，也可能恰好保留 SQLite 的变更计数器。
    std::fs::copy(&replacement, &paths[0]).unwrap();
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(&paths[0])
        .unwrap();
    file.set_times(std::fs::FileTimes::new().set_modified(stamp.modified.unwrap()))
        .unwrap();
    drop(file);
    assert!(stamp == FileStamp::read(&paths[0], 100).unwrap().unwrap());
    pager.databases[0].1.refreshed_at = Some(Instant::now() - INDEX_MAX_AGE);
    let page = pager.list_page(&paths, 0, 10);
    assert_eq!(ids(&page), ["new"]);
    assert_eq!(page.total_count, 1);
}

#[test]
fn query_releases_file_handles_so_database_can_be_renamed_deleted_and_recreated() {
    let temp = tempdir().unwrap();
    let paths = [temp.path().join("state.db")];
    let writer = threads(&paths[0]);
    insert(&writer, "old", "old", Some(1));
    writer
        .execute_batch("ALTER TABLE threads ADD COLUMN source TEXT DEFAULT 'cli'")
        .unwrap();
    drop(writer);
    let mut pager = LocalSessionPager::default();
    let cli = auto_group_key(Some("cli"), None);
    let original = pager.list_page(&paths, 0, 10);
    assert_eq!(ids(&original), ["old"]);
    assert_eq!(group_counts(&original), [(cli.as_str(), 1)]);
    let backup = temp.path().join("backup.db");
    std::fs::rename(&paths[0], &backup).unwrap();
    let missing = pager.list_page(&paths, 0, 10);
    assert_eq!(missing.total_count, 0);
    assert!(missing.source_groups.is_empty());
    assert!(missing.errors.is_empty());
    let writer = threads(&paths[0]);
    insert(&writer, "new", "new", Some(2));
    drop(writer);
    let replacement = pager.list_page(&paths, 0, 10);
    assert_eq!(ids(&replacement), ["new"]);
    assert_eq!(
        group_counts(&replacement),
        [(unknown_group_key().as_str(), 1)]
    );
    std::fs::remove_file(&paths[0]).unwrap();
    std::fs::rename(&backup, &paths[0]).unwrap();
    let restored = pager.list_page(&paths, 0, 10);
    assert_eq!(ids(&restored), ["old"]);
    assert_eq!(group_counts(&restored), [(cli.as_str(), 1)]);
}

#[test]
fn commit_after_snapshot_does_not_cache_old_index_under_new_fingerprint() {
    let temp = tempdir().unwrap();
    let paths = [temp.path().join("state.db")];
    let writer = threads(&paths[0]);
    writer.execute_batch("PRAGMA journal_mode=WAL").unwrap();
    insert(&writer, "a", "old", Some(1));
    let mut pager = LocalSessionPager::default();
    assert_eq!(ids(&pager.list_page(&paths, 0, 10)), ["a"]);
    // 保持主写连接存活，避免测试提交后关闭最后一个写连接而触发 checkpoint。
    let concurrent = Connection::open(&paths[0]).unwrap();
    pager.after_snapshot = Some(Box::new(move || insert(&concurrent, "b", "new", Some(2))));
    let snapshot = pager.list_page(&paths, 0, 10);
    assert_eq!(ids(&snapshot), ["a"]);
    assert_eq!(snapshot.total_count, 1);
    assert!(pager.databases[0].1.stamp.is_none());
    let fresh = pager.list_page(&paths, 0, 10);
    assert_eq!(ids(&fresh), ["b", "a"]);
    assert_eq!(fresh.total_count, 2);
}

#[test]
fn wal_reuse_with_unchanged_size_and_timestamps_is_detected_by_index_header() {
    let temp = tempdir().unwrap();
    let paths = [temp.path().join("state.db")];
    let writer = threads(&paths[0]);
    writer
        .execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0")
        .unwrap();
    for number in 0..10 {
        insert(&writer, &format!("t{number}"), "old", Some(number));
    }
    writer
        .execute_batch("PRAGMA wal_checkpoint(RESTART)")
        .unwrap();
    insert(&writer, "a", "new", Some(11));
    let mut pager = LocalSessionPager::default();
    assert_eq!(pager.list_page(&paths, 0, 20).total_count, 11);
    let before = DatabaseStamp::read(&paths[0]).unwrap().unwrap();
    insert(&writer, "b", "new", Some(12));
    for (suffix, stamp) in [
        ("-wal", before.wal.as_ref().unwrap()),
        ("-shm", before.shm.as_ref().unwrap()),
    ] {
        let path = PathBuf::from(format!("{}{suffix}", paths[0].display()));
        let file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
        file.set_times(std::fs::FileTimes::new().set_modified(stamp.modified.unwrap()))
            .unwrap();
    }
    let after = DatabaseStamp::read(&paths[0]).unwrap().unwrap();
    assert!(before.main == after.main);
    assert!(before.wal == after.wal);
    assert!(before.shm != after.shm);
    let fresh = pager.list_page(&paths, 0, 20);
    assert!(fresh.errors.is_empty());
    assert_eq!(fresh.total_count, 12);
    assert_eq!(fresh.sessions[0].id, "b");
}

#[test]
fn thread_names_from_session_index_override_titles_with_latest_entry() {
    let temp = tempdir().unwrap();
    let home = temp.path();
    let paths = [home.join("state_5.sqlite")];
    let db = threads(&paths[0]);
    insert(&db, "renamed", "你好", Some(2));
    insert(&db, "plain", "首条消息", Some(1));
    let index = home.join("session_index.jsonl");
    // Codex 追加写：同一 ID 后写的名字生效；坏行、空名字和别的会话都不影响结果。
    std::fs::write(
        &index,
        concat!(
            r#"{"id":"renamed","thread_name":"旧名","updated_at":"2026-01-01T00:00:00Z"}"#,
            "\n",
            "not json\n",
            r#"{"id":"renamed","thread_name":"新名","updated_at":"2026-01-02T00:00:00Z"}"#,
            "\r\n",
            r#"{"id":"renamed","thread_name":"  ","updated_at":"2026-01-03T00:00:00Z"}"#,
            "\n",
            r#"{"id":"ghost","thread_name":"不存在的会话"}"#,
            "\n",
            r#"{"thread_name":"缺 ID"}"#,
            "\n",
        ),
    )
    .unwrap();

    let mut pager = LocalSessionPager::default();
    let page = pager.list_page_with_thread_names(home, &paths, 0, 10);
    assert_eq!(ids(&page), ["renamed", "plain"]);
    assert_eq!(page.sessions[0].title, "新名");
    assert_eq!(page.sessions[1].title, "首条消息");
    // 普通 list_page 不读索引，保持原有行为。
    assert_eq!(pager.list_page(&paths, 0, 10).sessions[0].title, "你好");

    // 再次改名（文件变长）后应重新读取，而不是沿用缓存。
    let mut text = std::fs::read_to_string(&index).unwrap();
    text.push_str(r#"{"id":"plain","thread_name":"后来改的名"}"#);
    std::fs::write(&index, text).unwrap();
    let page = pager.list_page_with_thread_names(home, &paths, 0, 10);
    assert_eq!(page.sessions[0].title, "新名");
    assert_eq!(page.sessions[1].title, "后来改的名");
}

#[test]
fn thread_names_fall_back_to_thread_title_without_session_index() {
    let temp = tempdir().unwrap();
    let home = temp.path();
    let paths = [home.join("state_5.sqlite")];
    let db = threads(&paths[0]);
    insert(&db, "a", "你好", Some(1));
    let mut pager = LocalSessionPager::default();
    let page = pager.list_page_with_thread_names(home, &paths, 0, 10);
    assert_eq!(ids(&page), ["a"]);
    assert_eq!(page.sessions[0].title, "你好");

    // 索引出现后生效；索引被删掉后回落 threads.title。
    let index = home.join("session_index.jsonl");
    std::fs::write(&index, r#"{"id":"a","thread_name":"改过的名"}"#).unwrap();
    let page = pager.list_page_with_thread_names(home, &paths, 0, 10);
    assert_eq!(page.sessions[0].title, "改过的名");
    std::fs::remove_file(&index).unwrap();
    let page = pager.list_page_with_thread_names(home, &paths, 0, 10);
    assert_eq!(page.sessions[0].title, "你好");
}

fn threads_with_projects(path: &Path) -> Connection {
    let db = Connection::open(path).unwrap();
    db.execute_batch("CREATE TABLE threads (id TEXT PRIMARY KEY, title TEXT, cwd TEXT, model_provider TEXT, archived INTEGER, rollout_path TEXT, updated_at_ms INTEGER)").unwrap();
    db
}

fn insert_project(db: &Connection, id: &str, title: &str, cwd: &str, archived: bool, updated: i64) {
    db.execute(
        "INSERT INTO threads (id, title, cwd, model_provider, archived, rollout_path, updated_at_ms) VALUES (?1, ?2, ?3, 'openai', ?4, '', ?5)",
        params![id, title, cwd, archived as i64, updated],
    )
    .unwrap();
}

#[test]
fn filters_by_archive_state_and_project_before_paging_and_counts_whole_projects() {
    let temp = tempdir().unwrap();
    let home = temp.path();
    let paths = [home.join("state_5.sqlite")];
    let db = threads_with_projects(&paths[0]);
    insert_project(&db, "a1", "alpha one", "/work/alpha", false, 60);
    insert_project(&db, "b1", "beta one", "/work/beta/", false, 50);
    insert_project(&db, "a2", "alpha two", "/work/alpha", true, 40);
    insert_project(&db, "a3", "alpha three", r"/Users/huangmo/Desktop/CodexPlusPlus/.temp_files_62e7951d/C/work/alpha", false, 30);
    insert_project(&db, "b2", "beta two", "/work/beta", false, 20);
    insert_project(&db, "a4", "alpha four", "/work/alpha/", false, 10);
    drop(db);
    let mut pager = LocalSessionPager::default();

    // 不筛选：项目计数覆盖全部会话，不只是这一页。
    let page = pager.list_page_with_thread_names(home, &paths, 0, 2);
    assert_eq!(ids(&page), ["a1", "b1"]);
    assert_eq!(page.total_count, 6);
    assert_eq!(
        page.projects,
        [
            ("/work/alpha".to_string(), 3),
            ("/work/beta".to_string(), 2),
            ("/Users/huangmo/Desktop/CodexPlusPlus/.temp_files_62e7951d/C/work/alpha".to_string(), 1)
        ]
    );

    let active = LocalSessionFilter {
        archived: Some(false),
        ..Default::default()
    };
    let page = pager.list_filtered_page_with_thread_names(home, &paths, &active, 2, 2);
    assert_eq!(ids(&page), ["a3", "b2"]);
    assert_eq!(page.total_count, 5);
    assert!(page.has_more);

    let archived = LocalSessionFilter {
        archived: Some(true),
        ..Default::default()
    };
    let page = pager.list_filtered_page_with_thread_names(home, &paths, &archived, 0, 10);
    assert_eq!(ids(&page), ["a2"]);
    assert!(page.sessions[0].archived);
    assert_eq!(page.projects, [("/work/alpha".to_string(), 1)]);

    let project = LocalSessionFilter {
        cwd: Some(r"\work\alpha\".to_string()),
        archived: Some(false),
        ..Default::default()
    };
    let page = pager.list_filtered_page_with_thread_names(home, &paths, &project, 0, 10);
    assert_eq!(ids(&page), ["a1", "a4"]);
    assert_eq!(page.total_count, 2);
}

#[test]
fn search_matches_every_word_across_all_pages_and_uses_sidebar_names() {
    let temp = tempdir().unwrap();
    let home = temp.path();
    let paths = [home.join("state_5.sqlite")];
    let db = threads_with_projects(&paths[0]);
    for index in 0..120 {
        insert_project(
            &db,
            &format!("s{index:03}"),
            &format!("task {index}"),
            if index % 2 == 0 { "/work/even" } else { "/work/odd" },
            false,
            1_000 - index,
        );
    }
    drop(db);
    std::fs::write(
        home.join("session_index.jsonl"),
        r#"{"id":"s110","thread_name":"Deploy Fix"}"#,
    )
    .unwrap();
    let mut pager = LocalSessionPager::default();

    // 第三页之后的会话也能搜到；侧栏线程名参与匹配，大小写不敏感，多个词都要命中。
    let filter = LocalSessionFilter {
        query: "deploy  FIX even".to_string(),
        ..Default::default()
    };
    let page = pager.list_filtered_page_with_thread_names(home, &paths, &filter, 0, 50);
    assert_eq!(ids(&page), ["s110"]);
    assert_eq!(page.sessions[0].title, "Deploy Fix");
    assert_eq!(page.total_count, 1);
    assert_eq!(page.projects, [("/work/even".to_string(), 1)]);

    let filter = LocalSessionFilter {
        query: "work/odd".to_string(),
        ..Default::default()
    };
    let page = pager.list_filtered_page_with_thread_names(home, &paths, &filter, 50, 50);
    assert_eq!(page.total_count, 60);
    assert_eq!(page.sessions.len(), 10);
    assert!(!page.has_more);
    assert_eq!(page.sessions[0].id, "s101");

    let filter = LocalSessionFilter {
        query: "no-such-session".to_string(),
        ..Default::default()
    };
    let page = pager.list_filtered_page_with_thread_names(home, &paths, &filter, 0, 50);
    assert_eq!(page.total_count, 0);
    assert!(page.sessions.is_empty());
    assert!(page.projects.is_empty());
}

#[test]
fn project_path_identity_matches_frontend_grouping() {
    assert_eq!(
        normalized_project_path(r"C:\Projects\Foo\\"),
        "C:/Projects/Foo"
    );
    assert_eq!(normalized_project_path("/Projects/Foo///"), "/Projects/Foo");
    // Windows 长路径前缀不进入项目身份（#2791）。
    assert_eq!(
        normalized_project_path(r"\\?\C:\Projects\Foo\"),
        "C:/Projects/Foo"
    );
    assert_eq!(
        normalized_project_path(r"\\?\UNC\server\share\Foo"),
        normalized_project_path(r"\\server\share\Foo")
    );
    assert_eq!(normalized_project_path(r"\\?\C:\"), "C:");
    assert_eq!(
        normalized_project_path(r"\\?\UNC\srv\share\Foo"),
        "//srv/share/Foo"
    );
    assert_eq!(
        normalized_project_path(r"\\?\Volume{abc}\Foo"),
        "//?/Volume{abc}/Foo"
    );
    // 盘符大小写是同一个目录（#2937），其余部分保留大小写和空格。
    assert_eq!(normalized_project_path(r"c:\Projects\Foo"), "C:/Projects/Foo");
    assert_ne!(
        normalized_project_path("/Projects/Foo"),
        normalized_project_path("/Projects/foo")
    );
    assert_ne!(
        normalized_project_path("/Projects/Foo"),
        normalized_project_path(" /Projects/Foo")
    );
}
