use codex_plus_core::models::{ExportStatus, SessionRef};
use codex_plus_data::MarkdownExportService;
use rusqlite::Connection;
use std::fs;
use std::path::Path;
use tempfile::tempdir;

fn session(id: &str, title: &str) -> SessionRef {
    SessionRef::new(id, title).unwrap()
}

fn create_codex_thread_db(path: &Path, rollout_path: &Path, thread_id: &str, title: &str) {
    let db = Connection::open(path).unwrap();
    db.execute(
        "CREATE TABLE threads (id TEXT PRIMARY KEY, rollout_path TEXT, title TEXT, archived INTEGER, archived_at INTEGER)",
        [],
    )
    .unwrap();
    db.execute(
        "INSERT INTO threads (id, rollout_path, title, archived, archived_at) VALUES (?1, ?2, ?3, 0, NULL)",
        (thread_id, rollout_path.to_string_lossy().to_string(), title),
    )
    .unwrap();
}

#[test]
fn markdown_exporter_exports_messages_images_and_sanitized_filename() {
    let tmp = tempdir().unwrap();
    let db_path = tmp.path().join("state_5.sqlite");
    let rollout_path = tmp.path().join("rollout.jsonl");
    fs::write(
        &rollout_path,
        concat!(
            "{\"type\":\"session_meta\",\"timestamp\":\"2026-05-10T13:00:00Z\"}\n",
            "{\"type\":\"response_item\",\"timestamp\":\"2026-05-10T13:12:06Z\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":[{\"type\":\"input_text\",\"text\":\"Hello\"},{\"type\":\"input_image\",\"image_url\":\"data:image/png;base64,AAAA\"},{\"type\":\"input_image\",\"image_url\":\"https://example.com/image.png\"}]}}\n",
            "{\"type\":\"response_item\",\"timestamp\":\"2026-05-10T13:12:07Z\",\"payload\":{\"type\":\"message\",\"role\":\"developer\",\"content\":[{\"type\":\"input_text\",\"text\":\"ignore\"}]}}\n",
            "{\"type\":\"response_item\",\"timestamp\":\"not-a-timestamp\",\"payload\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"Hi there\"}]}}\n"
        ),
    )
    .unwrap();
    create_codex_thread_db(&db_path, &rollout_path, "thread:1", "Bad<>:\"/\\|?* Title");

    let result =
        MarkdownExportService::new(Some(&db_path)).export(&session("local:thread:1", "Ignored"));

    assert_eq!(result.status, ExportStatus::Exported);
    assert_eq!(result.session_id, "thread:1");
    assert_eq!(result.filename, Some("Bad Title-thread-1.md".to_string()));
    let markdown = result.markdown.unwrap();
    assert!(markdown.starts_with("# Bad<>:\"/\\|?* Title\n\n### User\n"));
    assert!(markdown.contains("Hello"));
    assert_eq!(markdown.matches("> Image attachment").count(), 2);
    assert!(markdown.contains("[Image link](<https://example.com/image.png>)"));
    assert!(!markdown.contains("data:image/png;base64"));
    assert!(markdown.contains("### Assistant\n\nHi there\n"));
    assert!(!markdown.contains("ignore"));
}

#[test]
fn markdown_exporter_exports_automation_run_by_discovering_rollout_file() {
    let tmp = tempdir().unwrap();
    let db_path = tmp.path().join(".codex").join("db").join("codex.sqlite");
    let sessions_dir = tmp.path().join(".codex").join("sessions").join("2026");
    fs::create_dir_all(&sessions_dir).unwrap();
    let rollout_path = sessions_dir.join("rollout-thread-123.jsonl");
    fs::write(
        &rollout_path,
        concat!(
            "{\"type\":\"session_meta\",\"timestamp\":\"2026-05-10T13:00:00Z\",\"payload\":{\"id\":\"thread-123\",\"title\":\"Meta Title\"}}\n",
            "{\"type\":\"response_item\",\"timestamp\":\"2026-05-10T13:12:06Z\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":[{\"type\":\"input_text\",\"text\":\"Hello from automation\"}]}}\n",
            "{\"type\":\"response_item\",\"timestamp\":\"2026-05-10T13:12:07Z\",\"payload\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"Automation reply\"}]}}\n",
        ),
    )
    .unwrap();
    fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    let db = Connection::open(&db_path).unwrap();
    db.execute(
        "CREATE TABLE automation_runs (thread_id TEXT PRIMARY KEY, thread_title TEXT)",
        [],
    )
    .unwrap();
    db.execute(
        "INSERT INTO automation_runs (thread_id, thread_title) VALUES ('thread-123', 'Automation Title')",
        [],
    )
    .unwrap();

    let result =
        MarkdownExportService::new(Some(&db_path)).export(&session("thread-123", "Ignored"));

    assert_eq!(result.status, ExportStatus::Exported);
    assert_eq!(result.session_id, "thread-123");
    assert_eq!(
        result.filename,
        Some("Automation Title-thread-123.md".to_string())
    );
    let markdown = result.markdown.unwrap();
    assert!(markdown.starts_with("# Automation Title\n\n### User\n"));
    assert!(markdown.contains("Hello from automation"));
    assert!(markdown.contains("### Assistant\n"));
    assert!(markdown.contains("Automation reply"));
}

#[test]
fn markdown_exporter_searches_candidate_databases() {
    let tmp = tempdir().unwrap();
    let codex_home = tmp.path().join(".codex");
    let first_db_path = codex_home.join("sqlite").join("codex-dev.db");
    let second_db_path = codex_home.join("sqlite").join("state.db");
    let sessions_dir = codex_home.join("sessions").join("2026");
    fs::create_dir_all(&sessions_dir).unwrap();
    fs::create_dir_all(first_db_path.parent().unwrap()).unwrap();

    let first_db = Connection::open(&first_db_path).unwrap();
    first_db
        .execute(
            "CREATE TABLE automation_runs (thread_id TEXT PRIMARY KEY, thread_title TEXT)",
            [],
        )
        .unwrap();
    first_db
        .execute(
            "INSERT INTO automation_runs (thread_id, thread_title) VALUES ('other-thread', 'Other')",
            [],
        )
        .unwrap();

    let second_db = Connection::open(&second_db_path).unwrap();
    second_db
        .execute(
            "CREATE TABLE automation_runs (thread_id TEXT PRIMARY KEY, thread_title TEXT)",
            [],
        )
        .unwrap();
    second_db
        .execute(
            "INSERT INTO automation_runs (thread_id, thread_title) VALUES ('thread-456', 'Second DB')",
            [],
        )
        .unwrap();

    fs::write(
        sessions_dir.join("rollout-thread-456.jsonl"),
        concat!(
            "{\"type\":\"session_meta\",\"payload\":{\"id\":\"thread-456\"}}\n",
            "{\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":[{\"type\":\"input_text\",\"text\":\"From second db\"}]}}\n",
        ),
    )
    .unwrap();

    let result = codex_plus_data::export_markdown_from_paths(
        [first_db_path, second_db_path],
        &session("thread-456", "Ignored"),
    );

    assert_eq!(result.status, ExportStatus::Exported);
    assert_eq!(result.filename, Some("Second DB-thread-456.md".to_string()));
    assert!(result.markdown.unwrap().contains("From second db"));
}

#[test]
fn markdown_exporter_returns_failed_for_missing_or_empty_rollout() {
    let tmp = tempdir().unwrap();
    let missing_db = tmp.path().join("missing.sqlite");
    let missing_rollout = tmp.path().join("missing.jsonl");
    create_codex_thread_db(&missing_db, &missing_rollout, "t1", "Codex Thread");

    let result = MarkdownExportService::new(None::<&Path>).export(&session("t1", "Codex Thread"));
    assert_eq!(result.status, ExportStatus::Failed);

    let result =
        MarkdownExportService::new(Some(&missing_db)).export(&session("t1", "Codex Thread"));
    assert_eq!(result.status, ExportStatus::Failed);

    let empty_db = tmp.path().join("empty.sqlite");
    let empty_rollout = tmp.path().join("empty.jsonl");
    fs::write(
        &empty_rollout,
        "{\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"developer\",\"content\":[{\"type\":\"input_text\",\"text\":\"ignore\"}]}}\n",
    )
    .unwrap();
    create_codex_thread_db(&empty_db, &empty_rollout, "t1", "Codex Thread");

    let result = MarkdownExportService::new(Some(&empty_db)).export(&session("t1", "Codex Thread"));

    assert_eq!(result.status, ExportStatus::Failed);
}

fn write_codex_rollout(path: &Path, thread_id: &str, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(
        path,
        format!(
            concat!(
                "{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"{id}\"}}}}\n",
                "{{\"type\":\"response_item\",\"payload\":{{\"type\":\"message\",\"role\":\"user\",\"content\":[{{\"type\":\"input_text\",\"text\":\"{text}\"}}]}}}}\n",
            ),
            id = thread_id,
            text = text,
        ),
    )
    .unwrap();
}

// #167：threads 表存在但没有该会话的行，rollout 仍在 sessions/ 下时应照常导出。
#[test]
fn markdown_exporter_falls_back_to_sessions_dir_when_threads_row_missing() {
    let tmp = tempdir().unwrap();
    let codex_home = tmp.path().join(".codex");
    let db_path = codex_home.join("state_5.sqlite");
    let thread_id = "019e1f2a-aaaa-7bbb-8ccc-0123456789ab";
    fs::create_dir_all(&codex_home).unwrap();
    create_codex_thread_db(
        &db_path,
        &codex_home.join("sessions").join("other.jsonl"),
        "other-thread",
        "Other",
    );
    write_codex_rollout(
        &codex_home
            .join("sessions")
            .join("2026")
            .join("05")
            .join("19")
            .join(format!("rollout-2026-05-19T06-00-00-{thread_id}.jsonl")),
        thread_id,
        "Hello without threads row",
    );

    let result = MarkdownExportService::new(Some(&db_path))
        .export(&session(&format!("local:{thread_id}"), "Sidebar Title"));

    assert_eq!(result.status, ExportStatus::Exported, "{}", result.message);
    assert_eq!(result.session_id, thread_id);
    assert_eq!(
        result.filename,
        Some(format!("Sidebar Title-{thread_id}.md"))
    );
    assert!(
        result
            .markdown
            .unwrap()
            .contains("Hello without threads row")
    );
}

// #167：threads 行记录的 rollout_path 已失效，实际文件被移到 archived_sessions/ 时应能找到。
#[test]
fn markdown_exporter_recovers_stale_rollout_path_from_archived_sessions() {
    let tmp = tempdir().unwrap();
    let codex_home = tmp.path().join(".codex");
    let db_path = codex_home.join("state_5.sqlite");
    let thread_id = "019e1f2a-dddd-7eee-8fff-0123456789ab";
    let file_name = format!("rollout-2026-05-19T06-00-00-{thread_id}.jsonl");
    fs::create_dir_all(&codex_home).unwrap();
    create_codex_thread_db(
        &db_path,
        &codex_home
            .join("sessions")
            .join("2026")
            .join("05")
            .join("19")
            .join(&file_name),
        thread_id,
        "Archived Title",
    );
    write_codex_rollout(
        &codex_home.join("archived_sessions").join(&file_name),
        thread_id,
        "Hello from archive",
    );

    let result = MarkdownExportService::new(Some(&db_path)).export(&session(thread_id, "Ignored"));

    assert_eq!(result.status, ExportStatus::Exported, "{}", result.message);
    assert_eq!(
        result.filename,
        Some(format!("Archived Title-{thread_id}.md"))
    );
    assert!(result.markdown.unwrap().contains("Hello from archive"));
}

// 两处都找不到时仍报「未找到对应会话」；文件名含 id 但 session_meta 不符的文件不算命中。
#[test]
fn markdown_exporter_still_reports_missing_when_rollout_not_found() {
    let tmp = tempdir().unwrap();
    let codex_home = tmp.path().join(".codex");
    let db_path = codex_home.join("state_5.sqlite");
    fs::create_dir_all(&codex_home).unwrap();
    create_codex_thread_db(
        &db_path,
        &codex_home.join("sessions").join("other.jsonl"),
        "other-thread",
        "Other",
    );
    write_codex_rollout(
        &codex_home
            .join("sessions")
            .join("rollout-2026-05-19T06-00-00-missing-thread-extra.jsonl"),
        "missing-thread-extra",
        "Not this one",
    );

    let result =
        MarkdownExportService::new(Some(&db_path)).export(&session("missing-thread", "Ignored"));

    assert_eq!(result.status, ExportStatus::Failed);
    assert_eq!(result.message, "未找到对应会话");

    let result = codex_plus_data::export_markdown_from_paths(
        [db_path],
        &session("missing-thread", "Ignored"),
    );
    assert_eq!(result.status, ExportStatus::Failed);
    assert_eq!(result.message, "未找到对应会话");
}

#[test]
fn all_registered_paths_precede_old_rollouts_and_export_compressed_history_prefixes() {
    let root = tempdir().unwrap();
    let home = root.path();
    let first = home.join("first.db");
    let second = home.join("second.db");
    let id = "019e1f2a-dddd-7eee-8fff-0123456789ab";
    let fragment = "019e1f2a-dddd-7eee-8fff-0123456789ac";
    let old = home.join(format!("sessions/rollout-{id}.jsonl"));
    let current = home.join(format!("archived_sessions/rollout-{fragment}.jsonl.zst"));
    write_codex_rollout(&old, id, "previous");
    let original = fs::read_to_string(&old).unwrap();
    fs::write(
        &old,
        format!(
            "{original}{}\n",
            original
                .lines()
                .nth(1)
                .unwrap()
                .replace("previous", "past cutoff")
        ),
    )
    .unwrap();
    let meta = serde_json::json!({"type":"session_meta","payload":{"id":id, "history_base":{"thread_id":id, "end_ordinal_exclusive":2}}});
    let continuation = format!(
        "{meta}\n{}\n",
        original
            .lines()
            .nth(1)
            .unwrap()
            .replace("previous", "current")
    );
    fs::create_dir(current.parent().unwrap()).unwrap();
    fs::write(
        &current,
        zstd::encode_all(continuation.as_bytes(), 1).unwrap(),
    )
    .unwrap();
    create_codex_thread_db(&first, &old, "other", "Other");
    Connection::open(&first)
        .unwrap()
        .execute("DELETE FROM threads", [])
        .unwrap();
    create_codex_thread_db(&second, &current, id, "Latest");
    let result = codex_plus_data::markdown::export_markdown_from_paths(
        [first, second.clone()],
        &session(id, "Ignored"),
    );
    assert_eq!(result.status, ExportStatus::Exported, "{}", result.message);
    let body = result.markdown.unwrap();
    assert!(body.contains("previous") && body.contains("current"));
    assert!(!body.contains("past cutoff"));
    Connection::open(&second)
        .unwrap()
        .execute("UPDATE threads SET id='someone-else'", [])
        .unwrap();
    let result =
        MarkdownExportService::new(Some(&second)).export(&session("someone-else", "Other"));
    assert_eq!(result.status, ExportStatus::Failed);
    assert!(result.markdown.is_none());
}

#[test]
fn markdown_export_uses_the_same_newest_database_copy_as_session_paging() {
    let root = tempdir().unwrap();
    let home = root.path();
    let first = home.join("first.db");
    let second = home.join("second.db");
    let old = home.join("sessions/old.jsonl");
    let current = home.join("sessions/current.jsonl");
    write_codex_rollout(&old, "t", "old text");
    write_codex_rollout(&current, "t", "new text");
    create_codex_thread_db(&first, &old, "t", "Old");
    create_codex_thread_db(&second, &current, "t", "New");
    Connection::open(&first)
        .unwrap()
        .execute_batch("ALTER TABLE threads ADD COLUMN updated_at_ms INTEGER DEFAULT 1500")
        .unwrap();
    Connection::open(&second)
        .unwrap()
        .execute_batch("ALTER TABLE threads ADD COLUMN updated_at INTEGER DEFAULT 2")
        .unwrap();
    let result =
        codex_plus_data::export_markdown_from_paths([first, second], &session("t", "Ignored"));
    assert_eq!(result.status, ExportStatus::Exported, "{}", result.message);
    let body = result.markdown.unwrap();
    assert!(body.contains("new text"));
    assert!(!body.contains("old text"));
}

#[test]
fn markdown_export_rejects_legacy_files_claimed_by_different_threads() {
    let root = tempdir().unwrap();
    let home = root.path();
    let primary = home.join("state_5.sqlite");
    let copy = home.join("copy.sqlite");
    let path = home.join("shared.jsonl");
    fs::write(&path, r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"private"}]}}"#).unwrap();
    create_codex_thread_db(&primary, &path, "first", "First");
    create_codex_thread_db(&copy, &path, "second", "Second");
    let result =
        codex_plus_data::export_markdown_from_paths([primary, copy], &session("second", "Second"));
    assert_eq!(result.status, ExportStatus::Failed);
    assert!(result.markdown.is_none());
}

fn write_segment(path: &Path, data: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    if path.extension().unwrap() == "zst" {
        fs::write(path, zstd::encode_all(data.as_bytes(), 1).unwrap()).unwrap();
    } else {
        fs::write(path, data).unwrap();
    }
}

fn user_message(ordinal: u64, text: &str) -> serde_json::Value {
    serde_json::json!({"type": "response_item", "ordinal": ordinal, "payload": {
        "type": "message", "role": "user", "content": [{"type":"input_text", "text": text}]
    }})
}

#[test]
fn newest_archived_leaf_uses_exact_bytes_and_global_ordinals_and_reports_gaps() {
    use serde_json::json;
    let id = "019e1f2a-dddd-7eee-8fff-0123456789ab";
    let mid = "019e1f2a-dddd-7eee-8fff-0123456789ac";
    let leaf_id = "019e1f2a-dddd-7eee-8fff-0123456789ad";
    for suffix in [".jsonl", ".jsonl.zst"] {
        let root = tempdir().unwrap();
        let home = root.path();
        let old_db = home.join("old.db");
        let new_db = home.join("state_5.sqlite");
        let parent = home.join(format!("sessions/rollout-{id}{suffix}"));
        let middle = home.join(format!("sessions/rollout-{mid}{suffix}"));
        let leaf = home.join(format!("sessions/rollout-{leaf_id}.jsonl"));
        let archived = home.join(format!("archived_sessions/rollout-{leaf_id}{suffix}"));
        let first_meta = json!({"type":"session_meta","ordinal":0,"payload":{"id":id}});
        let first = format!("{first_meta}\r\n{}", user_message(1, "第一段末行"));
        write_segment(&parent, &first);
        let second_meta = json!({"type":"session_meta","ordinal":2,"payload":{"id":id,
            "history_base":{"thread_id":id,"end_byte_offset":first.len(),"end_ordinal_exclusive":2}}});
        write_segment(
            &middle,
            &format!(
                "{second_meta}\n{}\n{}\n",
                user_message(3, "保留"),
                user_message(4, "已回退")
            ),
        );
        let last_meta = json!({"type":"session_meta","ordinal":4,"payload":{"id":id,
            "history_base":{"thread_id":mid,"end_ordinal_exclusive":4}}});
        write_segment(
            &archived,
            &format!("{last_meta}\n{}\n", user_message(5, "最新")),
        );
        create_codex_thread_db(&old_db, &parent, id, "Old");
        create_codex_thread_db(&new_db, &leaf, id, "Latest");
        for (db, time) in [(&old_db, 10), (&new_db, 20)] {
            Connection::open(db)
                .unwrap()
                .execute_batch(&format!(
                    "ALTER TABLE threads ADD COLUMN updated_at_ms INTEGER DEFAULT {time}"
                ))
                .unwrap();
        }
        let export = || {
            codex_plus_data::export_markdown_from_paths(
                [old_db.clone(), new_db.clone()],
                &session(id, "Ignored"),
            )
        };
        let complete = export();
        assert_eq!(
            complete.status,
            ExportStatus::Exported,
            "{}",
            complete.message
        );
        let body = complete.markdown.unwrap();
        assert!(body.starts_with("# Latest\n"));
        assert!(body.contains("第一段末行") && body.contains("保留") && body.contains("最新"));
        assert!(!body.contains("已回退"));
        fs::remove_file(middle).unwrap();
        let partial = export();
        assert!(partial.message.contains("历史不完整") && partial.message.contains(mid));
        let body = partial.markdown.unwrap();
        assert!(body.contains("序号 4 之前") && body.contains("最新") && body.contains(mid));
        assert!(!body.contains("第一段末行"));
        fs::remove_file(archived).unwrap();
        assert_eq!(
            export().status,
            ExportStatus::Failed,
            "不能回退到旧库登记的父片"
        );
    }
}

#[test]
fn export_excludes_only_declared_parent_snapshots_before_the_fork() {
    use serde_json::json;
    for suffix in [".jsonl", ".jsonl.zst"] {
        let home = tempdir().unwrap();
        let db = home.path().join("state_5.sqlite");
        let path = home.path().join(format!("sessions/child{suffix}"));
        create_codex_thread_db(&db, &path, "child", "Child");
        let meta = json!({"type":"session_meta","ordinal":0,"payload":{"id":"child",
            "parent_thread_id":"parent","forked_from_id":"parent","subagent_history_start_ordinal":3}});
        for (owner, ordinal, valid) in [
            ("parent", 1, true),
            ("another", 1, false),
            ("parent", 3, false),
        ] {
            let inherited = json!({"type":"session_meta","ordinal":ordinal,"payload":{"id":owner}});
            write_segment(
                &path,
                &format!(
                    "{meta}\n{inherited}\n{}\n{}\n",
                    user_message(2, "private"),
                    user_message(4, "own")
                ),
            );
            let result = MarkdownExportService::new(Some(&db)).export(&session("child", ""));
            if valid {
                let body = result.markdown.unwrap();
                assert!(body.contains("own") && !body.contains("private"));
            } else {
                assert_eq!(result.status, ExportStatus::Failed);
                assert!(result.markdown.is_none());
            }
        }
    }
}
