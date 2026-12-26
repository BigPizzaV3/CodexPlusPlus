use codex_plus_core::task_board::{
    apply_auto_status, auto_status, bridge_route, create_task, delete_task, dispatch, is_scratch_dir, linked_runs, list_tasks,
    new_thread_link, parse_rollout_timestamp, parse_task, read_task, recent_projects, render_task, rollout_run_state,
    set_codex_home_for_tests, set_picked_folder_for_tests, set_tasks_dir_for_tests,
    take_opened_links_for_tests, task_marker_id, task_prompt, update_task, NewTask, RunState, Task, TaskPatch, TaskRun, TaskStatus,
};
use std::path::Path;
use serde_json::{Value, json};

fn new_task(title: &str) -> NewTask {
    NewTask { title: title.to_string(), ..Default::default() }
}

#[test]
fn missing_dir_lists_nothing() {
    let temp = tempfile::tempdir().unwrap();
    assert!(list_tasks(&temp.path().join("tasks")).is_empty());
}

#[test]
fn create_numbers_tasks_and_writes_markdown_files() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("tasks");
    let first = create_task(&dir, new_task("修登录页的报错")).unwrap();
    let second = create_task(
        &dir,
        NewTask { title: "  补测试\n第二行不要  ".into(), body: "细节\n".into(), status: Some(TaskStatus::Todo), project: Some(" D:/repo ".into()) },
    )
    .unwrap();
    assert_eq!((first.id, second.id), (1, 2));
    assert_eq!(first.status, TaskStatus::Backlog, "默认进收集");
    assert_eq!(second.title, "补测试", "标题只取第一行并去空白");
    assert_eq!(second.project.as_deref(), Some("D:/repo"));

    let text = std::fs::read_to_string(dir.join("2.md")).unwrap();
    assert!(text.starts_with("---\ntitle: \"补测试\"\nstatus: \"todo\"\nproject: \"D:/repo\"\n"), "{text}");
    assert!(text.ends_with("---\n\n细节\n"), "{text}");
    assert_eq!(std::fs::read_to_string(dir.join(".tasks.json")).unwrap(), r#"{"next":3}"#);

    let ids: Vec<_> = list_tasks(&dir).into_iter().map(|task| task.id).collect();
    assert_eq!(ids, [2, 1], "新的在前");
}

#[test]
fn create_skips_ids_taken_by_hand_written_files() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    std::fs::write(dir.join("1.md"), "手动放进来的\n").unwrap();
    let task = create_task(dir, new_task("新的")).unwrap();
    assert_eq!(task.id, 2);
    assert_eq!(read_task(dir, 1).unwrap().title, "手动放进来的", "原文件不被覆盖");
}

#[test]
fn invalid_indexes_do_not_publish_tasks_or_reset_numbering() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let index = dir.join(".tasks.json");
    std::fs::create_dir(&index).unwrap();
    assert!(create_task(dir, new_task("重试")).is_err());
    assert!(list_tasks(dir).is_empty());
    std::fs::remove_dir(&index).unwrap();
    let first = create_task(dir, new_task("重试")).unwrap();
    assert_eq!(first.id, 1);
    assert_eq!(list_tasks(dir), [first]);
    delete_task(dir, 1).unwrap();
    for bad in ["{", "{}", r#"{"next":0}"#, r#"{"next":18446744073709551615}"#] {
        std::fs::write(&index, bad).unwrap();
        assert!(create_task(dir, new_task("重试")).is_err());
        assert_eq!(std::fs::read_to_string(&index).unwrap(), bad);
        assert!(list_tasks(dir).is_empty());
    }
}

#[test]
fn missing_index_recovers_after_the_highest_existing_task() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    create_task(dir, new_task("旧任务")).unwrap();
    create_task(dir, new_task("保留")).unwrap();
    delete_task(dir, 1).unwrap();
    std::fs::remove_file(dir.join(".tasks.json")).unwrap();
    assert_eq!(create_task(dir, new_task("新任务")).unwrap().id, 3);
    assert_eq!(std::fs::read_to_string(dir.join(".tasks.json")).unwrap(), r#"{"next":4}"#);
}

#[cfg(unix)]
#[test]
fn publication_failure_keeps_the_reserved_number_and_cleans_the_stage() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    std::fs::write(dir.join(".tasks.json"), r#"{"next":1}"#).unwrap();
    // 悬空链接通过 try_exists 检查，但完整文件发布时目标位置已占用。
    let occupied = dir.join("1.md");
    std::os::unix::fs::symlink(dir.join("missing"), &occupied).unwrap();
    assert!(create_task(dir, new_task("重试")).is_err());
    assert!(occupied.is_symlink());
    assert_eq!(std::fs::read_to_string(dir.join(".tasks.json")).unwrap(), r#"{"next":2}"#);
    assert!(std::fs::read_dir(dir).unwrap().all(|entry| !entry.unwrap().file_name().to_string_lossy().ends_with(".tmp")));
    let task = create_task(dir, new_task("重试")).unwrap();
    assert_eq!(task.id, 2);
    assert_eq!(list_tasks(dir), [task]);
}

#[test]
fn markdown_limit_includes_headers_and_reports_existing_oversized_paths() {
    let _lock = crate::common::global_state_lock();
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    set_tasks_dir_for_tests(Some(dir.to_owned()));
    set_codex_home_for_tests(Some(dir.join("codex-home")));
    let oversized = "甲".repeat(350_000);
    assert!(bridge_route(&json!({"action":"create","task":{"title":"过大","body":oversized}})).is_err());
    assert!(!dir.join(".tasks.json").exists());
    let task = create_task(dir, new_task("大小")).unwrap();
    let path = dir.join("1.md");
    let before = std::fs::read(&path).unwrap();
    let update = |body: &str| bridge_route(&json!({"action":"update","id":1,"patch":{"body":body}}));
    assert!(update(&oversized).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), before);
    let exact = "a".repeat(1024 * 1024 - render_task(&task).len() - 2);
    assert_eq!(update(&exact).unwrap()["tasks"][0]["id"], 1);
    assert_eq!(std::fs::metadata(&path).unwrap().len(), 1024 * 1024);
    assert!(update(&(exact + "b")).is_err(), "正文没超限，完整文件多一个字节");
    assert!(update_task(dir, 1, TaskPatch { project: Some("/demo".into()), ..Default::default() }).is_err());
    std::fs::write(&path, oversized).unwrap();
    for action in ["taskFiles", "list"] {
        let data = bridge_route(&json!({"action":action})).unwrap();
        assert!(data["tasks"].as_array().unwrap().is_empty());
        assert_eq!(data["oversizedFiles"], json!([path]));
    }
    assert!(read_task(dir, 1).is_err());
    std::fs::write(&path, before).unwrap();
    assert_eq!(bridge_route(&json!({"action":"list"})).unwrap()["oversizedFiles"], json!([]));
    set_tasks_dir_for_tests(None);
    set_codex_home_for_tests(None);
}

#[test]
fn stale_task_field_cannot_overwrite_a_concurrent_edit() {
    let _lock = crate::common::global_state_lock();
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    set_tasks_dir_for_tests(Some(dir.to_owned()));
    set_codex_home_for_tests(Some(dir.join("codex-home")));
    let task = create_task(dir, new_task("原标题")).unwrap();
    let update = |patch| bridge_route(&json!({"action":"update","id":task.id,"patch":patch}));
    update(json!({"body":"外部正文"})).unwrap();
    let ack = update(json!({"title":" 新标题 ","expectedTitle":"原标题"})).unwrap();
    assert_eq!(ack["savedFields"], json!({"title":"新标题"}));
    assert!(update(json!({"body":"我的草稿","expectedBody":""})).is_err());
    assert!(update(json!({"title":"标题草稿","expectedTitle":"原标题"})).is_err());
    update(json!({"title":"新标题","expectedTitle":"原标题"})).unwrap();
    let saved = read_task(dir, task.id).unwrap();
    assert_eq!(saved.body, "外部正文");
    assert_eq!(saved.title, "新标题");
    let ack = update(json!({"body":"\n新正文\n","expectedBody":"外部正文"})).unwrap();
    assert_eq!(ack["savedFields"], json!({"body":"新正文"}));
    assert_eq!(ack["savedFields"]["body"], ack["tasks"][0]["body"]);
    set_tasks_dir_for_tests(None);
    set_codex_home_for_tests(None);
}

#[test]
fn create_requires_title_or_body() {
    let temp = tempfile::tempdir().unwrap();
    assert!(create_task(temp.path(), new_task("   ")).is_err());
    let from_body = create_task(temp.path(), NewTask { body: "# 从正文取标题\n更多".into(), ..Default::default() }).unwrap();
    assert_eq!(from_body.title, "从正文取标题");
}

#[test]
fn update_changes_only_given_fields_and_tracks_status_time() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let task = create_task(dir, NewTask { title: "原标题".into(), body: "原正文".into(), project: Some("D:/a".into()), ..Default::default() }).unwrap();

    std::thread::sleep(std::time::Duration::from_millis(5));
    let moved = update_task(dir, task.id, TaskPatch { status: Some(TaskStatus::InReview), ..Default::default() }).unwrap();
    assert_eq!(moved.status, TaskStatus::InReview);
    assert_eq!((moved.title.as_str(), moved.body.as_str()), ("原标题", "原正文"));
    assert!(moved.status_at > task.status_at && moved.updated_at > task.updated_at);
    assert_eq!(moved.created_at, task.created_at);

    let renamed = update_task(dir, task.id, TaskPatch { title: Some("新标题".into()), project: Some("".into()), ..Default::default() }).unwrap();
    assert_eq!(renamed.status_at, moved.status_at, "没改状态不动状态时间");
    assert_eq!(renamed.project, None, "空字符串清除项目");
    assert_eq!(read_task(dir, task.id).unwrap(), renamed, "落盘后读回一致");

    assert!(update_task(dir, task.id, TaskPatch { title: Some(" ".into()), ..Default::default() }).is_err());
    assert!(update_task(dir, 99, TaskPatch::default()).is_err());
}

#[test]
fn parse_tolerates_hand_edited_files_and_keeps_unknown_keys() {
    let text = "---\r\ntitle: 裸字符串标题\r\nstatus: \"whatever\"\r\nowner: {\"agent\":\"codex\"}\r\n---\r\n\r\n正文\r\n";
    let task = parse_task(7, text, 123);
    assert_eq!(task.title, "裸字符串标题");
    assert_eq!(task.status, TaskStatus::Backlog, "不认识的状态归到收集");
    assert_eq!(task.body, "正文");
    assert_eq!((task.created_at, task.status_at), (123, 123), "缺时间字段时用文件时间");
    let rendered = render_task(&task);
    assert!(rendered.contains("owner: {\"agent\":\"codex\"}\n"), "不认识的键原样写回：{rendered}");
    assert_eq!(parse_task(7, &rendered, 0), task);

    let plain = parse_task(8, "没有 frontmatter 的一行\n第二行", 5);
    assert_eq!(plain.title, "没有 frontmatter 的一行");
    assert_eq!(plain.body, "没有 frontmatter 的一行\n第二行");

    let unclosed = parse_task(9, "---\ntitle: \"x\"\n正文", 5);
    assert_eq!(unclosed.title, "---", "frontmatter 没闭合时整段当正文");
}

#[test]
fn list_ignores_non_task_files() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    create_task(dir, new_task("留下")).unwrap();
    std::fs::write(dir.join("notes.md"), "x").unwrap();
    std::fs::write(dir.join("01.md"), "x").unwrap();
    std::fs::write(dir.join("3.md.tmp"), "x").unwrap();
    std::fs::create_dir_all(dir.join("5.md")).unwrap();
    let ids: Vec<_> = list_tasks(dir).into_iter().map(|task| task.id).collect();
    assert_eq!(ids, [1]);
}

#[test]
fn delete_removes_one_file_and_never_reuses_the_id() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let task = create_task(dir, new_task("删掉")).unwrap();
    delete_task(dir, task.id).unwrap();
    assert!(!dir.join("1.md").exists());
    assert!(delete_task(dir, task.id).is_err());
    assert_eq!(create_task(dir, new_task("下一个")).unwrap().id, 2, "编号不回收");
}

#[test]
fn dispatch_round_trips_through_the_frontend_actions() {
    let _lock = crate::common::global_state_lock();
    let temp = tempfile::tempdir().unwrap();
    set_tasks_dir_for_tests(Some(temp.path().join("tasks")));
    // 不读真机的 Codex 会话：真机里可能正好有带 [T-1] 的对话，会把状态推走。
    set_codex_home_for_tests(Some(temp.path().join("codex-home")));

    let created = dispatch("create", &json!({ "task": { "title": "从界面建的", "status": "todo" } })).unwrap();
    assert_eq!(created["created"], 1);
    assert_eq!(created["tasks"][0]["status"], "todo");
    assert_eq!(created["tasks"][0]["statusAt"], created["tasks"][0]["createdAt"]);

    let updated = dispatch("update", &json!({ "id": 1, "patch": { "status": "in_progress", "body": "正文" } })).unwrap();
    assert_eq!(updated["tasks"][0]["status"], "in_progress");
    assert_eq!(updated["tasks"][0]["body"], "正文");

    assert!(dispatch("update", &json!({ "id": 1, "patch": { "status": "nope" } })).is_err());
    assert!(dispatch("delete", &json!({})).is_err(), "缺编号");
    assert!(dispatch("explode", &json!({})).is_err());

    let listed = dispatch("list", &json!(null)).unwrap();
    assert_eq!(listed["tasks"].as_array().unwrap().len(), 1);
    let deleted = dispatch("delete", &json!({ "id": 1 })).unwrap();
    assert!(deleted["tasks"].as_array().unwrap().is_empty());

    // Codex 页面经 bridge 路由 `/task-board` 传 `{ action, ...args }`，成功时带 status: ok。
    let via_bridge = bridge_route(&json!({ "action": "create", "task": { "title": "从 Codex 建的" } })).unwrap();
    assert_eq!(via_bridge["status"], "ok");
    assert_eq!(via_bridge["tasks"][0]["title"], "从 Codex 建的");
    assert_eq!(bridge_route(&json!({})).unwrap()["tasks"].as_array().unwrap().len(), 1, "缺 action 时按 list");
    assert!(bridge_route(&json!({ "action": "update", "id": 99, "patch": {} })).is_err());

    set_tasks_dir_for_tests(None);
    set_codex_home_for_tests(None);
}

// ---------- 交给 Codex ----------

fn sample_task(id: u64, status: TaskStatus, status_at: i64) -> Task {
    let mut task = parse_task(id, &format!("---\ntitle: \"任务 {id}\"\nstatus: \"{}\"\n---\n", status.as_str()), 0);
    task.status_at = status_at;
    task
}

fn run(task_id: u64, state: RunState, started_at: Option<i64>, finished_at: Option<i64>) -> TaskRun {
    TaskRun {
        task_id,
        thread_id: format!("thread-{task_id}"),
        title: String::new(),
        cwd: String::new(),
        state,
        updated_at: 0,
        started_at,
        finished_at,
        last_message: None,
    }
}

#[test]
fn prompt_and_link_carry_the_task_marker_and_project() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().display().to_string();
    let mut task = parse_task(12, "---\ntitle: \"修登录 & 报错\"\n---\n\n要求：\n- 不能 100% 失败\n", 0);
    assert_eq!(task_prompt(&task), "[T-12] 修登录 & 报错\n\n要求：\n- 不能 100% 失败");

    let link = new_thread_link(&task);
    assert!(link.starts_with("codex://threads/new?prompt=%5BT-12%5D%20%E4%BF%AE"), "{link}");
    assert!(link.contains("%20%26%20") && link.contains("100%25"), "& 和 % 要转义：{link}");
    assert!(!link.contains("&path="), "没有项目时不带 path");

    task.project = Some(project.clone());
    let link = new_thread_link(&task);
    let path = link.split("&path=").nth(1).expect("目录存在时带 path");
    assert!(!path.contains('/'), "路径里的斜杠要转义：{path}");
    assert!(path.contains("%2F") || path.contains("%5C"));

    task.project = Some(temp.path().join("不存在").display().to_string());
    assert!(!new_thread_link(&task).contains("&path="), "目录不存在时不带 path，免得 Codex 建出空项目");
}

#[test]
fn marker_is_the_first_well_formed_task_key() {
    assert_eq!(task_marker_id("[T-12] 修登录"), Some(12));
    assert_eq!(task_marker_id("# Files mentioned by the user:\n\n## a.txt\n\n[T-3] 接着做"), Some(3), "前面有附件说明也认");
    assert_eq!(task_marker_id("[T-] [T-01] [T-x] [T-7]"), Some(7), "跳过写坏的");
    assert_eq!(task_marker_id("T-12 没有方括号"), None);
    assert_eq!(task_marker_id(&format!("{}[T-5]", "字".repeat(5000))), None, "只看开头");
}

#[test]
fn rollout_timestamps_parse_as_utc_millis() {
    assert_eq!(parse_rollout_timestamp("2026-11-02T10:08:57.450Z"), Some(1_793_614_137_450));
    assert_eq!(parse_rollout_timestamp("2000-02-29T00:00:00Z"), Some(951_782_400_000));
    assert_eq!(parse_rollout_timestamp("2026-11-02T10:08:57.4Z"), Some(1_793_614_137_400));
    assert_eq!(parse_rollout_timestamp("2026-11-02 10:08:57"), None);
    assert_eq!(parse_rollout_timestamp("2026-13-02T10:08:57Z"), None);
}

fn event(timestamp: &str, payload: serde_json::Value) -> String {
    json!({ "timestamp": timestamp, "type": "event_msg", "payload": payload }).to_string()
}

#[test]
fn rollout_state_comes_from_the_last_turn_event() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("rollout.jsonl");
    let started = event("2026-11-02T10:00:00.000Z", json!({ "type": "task_started", "turn_id": "a" }));
    let complete = event("2026-11-02T10:05:00.000Z", json!({ "type": "task_complete", "turn_id": "a", "last_agent_message": "  改好了，已提交。 " }));
    let message = json!({ "timestamp": "2026-11-02T10:05:01.000Z", "type": "response_item", "payload": { "type": "message", "text": "task_started" } }).to_string();

    assert_eq!(rollout_run_state(&temp.path().join("missing.jsonl")).0, RunState::Idle);
    std::fs::write(&path, format!("{started}\n")).unwrap();
    let (state, started_at, finished_at, _) = rollout_run_state(&path);
    assert_eq!((state, started_at, finished_at), (RunState::Running, parse_rollout_timestamp("2026-11-02T10:00:00.000Z"), None));

    std::fs::write(&path, format!("{started}\n{complete}\n{message}\n")).unwrap();
    let (state, started_at, finished_at, last) = rollout_run_state(&path);
    assert_eq!(state, RunState::Finished, "不是 event_msg 的行里出现 task_started 也不算");
    assert_eq!(started_at, parse_rollout_timestamp("2026-11-02T10:00:00.000Z"));
    assert_eq!(finished_at, parse_rollout_timestamp("2026-11-02T10:05:00.000Z"));
    assert_eq!(last.as_deref(), Some("改好了，已提交。"));

    let aborted = event("2026-11-02T10:07:00.000Z", json!({ "type": "turn_aborted", "reason": "interrupted" }));
    let again = event("2026-11-02T10:06:00.000Z", json!({ "type": "task_started", "turn_id": "b" }));
    std::fs::write(&path, format!("{started}\n{complete}\n{again}\n{aborted}\n")).unwrap();
    assert_eq!(rollout_run_state(&path).0, RunState::Aborted);

    // 只读末尾：很长的 rollout 前面截断的半行不影响。
    let padding = format!("{{\"timestamp\":\"x\",\"type\":\"response_item\",\"payload\":{{\"text\":\"{}\"}}}}", "x".repeat(300 * 1024));
    std::fs::write(&path, format!("{padding}\n{started}\n")).unwrap();
    assert_eq!(rollout_run_state(&path).0, RunState::Running);
}

fn write_threads(home: &Path, rows: &[(&str, &str, i64, &Path, bool)]) {
    std::fs::create_dir_all(home).unwrap();
    let connection = rusqlite::Connection::open(home.join("state_5.sqlite")).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE threads (id TEXT PRIMARY KEY, rollout_path TEXT, title TEXT, cwd TEXT, updated_at INTEGER, archived INTEGER, first_user_message TEXT);",
        )
        .unwrap();
    for (id, message, updated_at, rollout, archived) in rows {
        connection
            .execute(
                "INSERT INTO threads VALUES (?1, ?2, '', '/repo', ?3, ?4, ?5)",
                rusqlite::params![id, rollout.display().to_string(), updated_at, *archived as i64, message],
            )
            .unwrap();
    }
}

#[test]
fn linked_runs_reads_marked_threads_from_the_codex_database() {
    let _lock = crate::common::global_state_lock();
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("codex-home");
    assert!(linked_runs(&home).is_empty(), "没有数据库时为空");

    let rollout = temp.path().join("a.jsonl");
    std::fs::write(&rollout, format!("{}\n", event("2026-11-02T10:00:00.000Z", json!({ "type": "task_started" })))).unwrap();
    let missing = temp.path().join("missing.jsonl");
    write_threads(
        &home,
        &[
            ("a", "[T-2] 修登录\n\n细节", 1_793_614_137, &rollout, false),
            ("b", "随便聊聊", 1_793_614_138, &missing, false),
            ("c", "[T-2] 旧的那次", 1_793_614_000, &missing, true),
            ("d", "[T-5] 另一个", 1_793_614_100, &missing, false),
        ],
    );
    let runs = linked_runs(&home);
    let ids: Vec<_> = runs.iter().map(|run| (run.thread_id.as_str(), run.task_id)).collect();
    assert_eq!(ids, [("a", 2), ("d", 5)], "不带编号的、已归档的不算；新的在前");
    assert_eq!(runs[0].state, RunState::Running);
    assert_eq!(runs[0].title, "[T-2] 修登录", "没有标题时用首行");
    assert_eq!(runs[0].updated_at, 1_793_614_137_000, "秒转毫秒");
    assert_eq!(runs[1].state, RunState::Idle, "rollout 读不到时当作还没开始");
}

#[test]
fn scratch_dirs_are_not_offered_as_projects() {
    for path in [
        "/tmp",
        "/tmp/jj-exp",
        "/private/var/folders/x/T/abc",
        "/Users/me/Documents/Codex/2026-11-16/new-chat",
        "C:\\Users\\me\\Documents\\Codex\\2026-11-16\\1",
        "/Users/me/.codex/worktrees/ab12/repo",
    ] {
        assert!(is_scratch_dir(path), "{path}");
    }
    for path in ["/Users/me/code/CodexPlusPlus", "/Users/me/Codex/notes", "/Users/me/tmpfiles", "D:\\work\\repo"] {
        assert!(!is_scratch_dir(path), "{path}");
    }
}

#[test]
fn recent_projects_come_from_thread_working_dirs() {
    let _lock = crate::common::global_state_lock();
    // 不放系统临时目录：那里的目录会被当成临时目录过滤掉。编译目录本身在 /tmp 下（CARGO_TARGET_DIR=/tmp/...）时
    // CARGO_TARGET_TMPDIR 也是临时目录，改放仓库的 target/（已忽略）。
    let base = std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
    let base = if is_scratch_dir(&base.to_string_lossy()) || is_scratch_dir(&base.canonicalize().unwrap_or(base.clone()).to_string_lossy()) {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-tmp")
    } else {
        base
    };
    std::fs::create_dir_all(&base).unwrap();
    let temp = tempfile::tempdir_in(base.canonicalize().unwrap()).unwrap();
    let home = temp.path().join("codex-home");
    assert!(recent_projects(&home).is_empty(), "没有数据库时为空");

    let repo_a = temp.path().join("repo-a");
    let repo_b = temp.path().join("repo-b");
    let archived_only = temp.path().join("archived-only");
    for dir in [&repo_a, &repo_b, &archived_only] {
        std::fs::create_dir_all(dir).unwrap();
    }
    std::fs::create_dir_all(&home).unwrap();
    let connection = rusqlite::Connection::open(home.join("state_5.sqlite")).unwrap();
    connection
        .execute_batch("CREATE TABLE threads (id TEXT PRIMARY KEY, rollout_path TEXT, cwd TEXT, updated_at INTEGER, archived INTEGER);")
        .unwrap();
    let gone = temp.path().join("deleted-repo");
    let rows: [(&str, String, i64, i64); 7] = [
        ("1", format!("{}/", repo_b.display()), 50, 0),
        ("2", repo_a.display().to_string(), 40, 0),
        ("3", repo_b.display().to_string(), 30, 0),
        ("4", gone.display().to_string(), 60, 0),
        ("5", "/tmp".into(), 70, 0),
        ("6", archived_only.display().to_string(), 80, 1),
        ("7", String::new(), 90, 0),
    ];
    for (id, cwd, updated_at, archived) in rows {
        connection.execute("INSERT INTO threads VALUES (?1, '', ?2, ?3, ?4)", rusqlite::params![id, cwd, updated_at, archived]).unwrap();
    }
    assert_eq!(
        recent_projects(&home),
        [repo_b.display().to_string(), repo_a.display().to_string()],
        "最近的在前、去重（末尾斜杠不算不同）；不存在的、临时目录、已归档、空的都不算"
    );

    connection.execute_batch(
        "ALTER TABLE threads RENAME COLUMN updated_at TO updated_at_ms;
         UPDATE threads SET updated_at_ms = CASE WHEN id = '2' THEN 50001 ELSE updated_at_ms * 1000 END;",
    ).unwrap();
    drop(connection);
    assert_eq!(
        recent_projects(&home),
        [repo_a.display().to_string(), repo_b.display().to_string()],
        "仅有毫秒时间列时，同一秒内最近更新的项目也排在前面"
    );
}

#[test]
fn local_project_picker_never_reads_or_updates_the_task_board() {
    let _lock = crate::common::global_state_lock();
    let temp = tempfile::tempdir().unwrap();
    let tasks = temp.path().join("unused");
    set_tasks_dir_for_tests(Some(tasks.clone()));
    for picked in [None, Some(r"D:\工作目录\示例".to_string())] {
        set_picked_folder_for_tests(Some(picked.clone()));
        let result = bridge_route(&json!({
            "action":"pickLocalFolder", "id":1, "initial":"not-used", "picked":"not-used"
        })).unwrap();
        assert_eq!(result, json!({"status":"ok", "picked":picked}));
        assert!(!tasks.exists());
    }
    set_picked_folder_for_tests(None);
    set_tasks_dir_for_tests(None);
}

#[test]
fn pick_project_writes_the_chosen_folder_and_cancel_changes_nothing() {
    let _lock = crate::common::global_state_lock();
    let temp = tempfile::tempdir().unwrap();
    set_tasks_dir_for_tests(Some(temp.path().join("tasks")));
    set_codex_home_for_tests(Some(temp.path().join("codex-home")));
    dispatch("create", &json!({ "task": { "title": "选项目" } })).unwrap();

    set_picked_folder_for_tests(Some(None));
    let cancelled = dispatch("pickProject", &json!({ "id": 1 })).unwrap();
    assert!(cancelled["picked"].is_null());
    assert!(cancelled["tasks"][0].get("project").is_none_or(|value| value.is_null()), "取消时不改");

    set_picked_folder_for_tests(Some(Some("/Users/me/code/repo".into())));
    let picked = dispatch("pickProject", &json!({ "id": 1 })).unwrap();
    assert_eq!(picked["picked"], "/Users/me/code/repo");
    assert_eq!(picked["tasks"][0]["project"], "/Users/me/code/repo");
    assert!(picked["projects"].is_array(), "面板数据里带最近项目");
    assert!(dispatch("pickProject", &json!({ "id": 9 })).is_err(), "任务不存在");

    set_picked_folder_for_tests(None);
    set_tasks_dir_for_tests(None);
    set_codex_home_for_tests(None);
}

#[test]
fn auto_status_only_follows_events_after_the_last_manual_move() {
    let todo = sample_task(1, TaskStatus::Todo, 1_000);
    assert_eq!(auto_status(&todo, &[]), None);
    assert_eq!(auto_status(&todo, &[run(1, RunState::Running, Some(2_000), None)]), Some(TaskStatus::InProgress));
    assert_eq!(auto_status(&todo, &[run(1, RunState::Running, Some(500), None)]), None, "进入待办之前就在跑的不算");
    assert_eq!(auto_status(&todo, &[run(2, RunState::Running, Some(2_000), None)]), None, "别的任务的对话");
    assert_eq!(auto_status(&todo, &[run(1, RunState::Finished, Some(1_500), Some(2_000))]), Some(TaskStatus::InReview), "面板没开时已经跑完");

    let doing = sample_task(1, TaskStatus::InProgress, 1_000);
    assert_eq!(auto_status(&doing, &[run(1, RunState::Finished, Some(1_500), Some(2_000))]), Some(TaskStatus::InReview));
    assert_eq!(
        auto_status(&doing, &[run(1, RunState::Finished, Some(1_500), Some(2_000)), run(1, RunState::Running, Some(2_500), None)]),
        None,
        "还有对话在跑就不进待验收"
    );
    assert_eq!(auto_status(&doing, &[run(1, RunState::Finished, Some(100), Some(500))]), None, "手动挪回进行中之后不被旧结果拽走");
    assert_eq!(auto_status(&doing, &[run(1, RunState::Aborted, Some(1_500), Some(2_000))]), None, "中断不算做完");

    let review = sample_task(1, TaskStatus::InReview, 1_000);
    assert_eq!(auto_status(&review, &[run(1, RunState::Running, Some(2_000), None)]), Some(TaskStatus::InProgress), "验收时又接着让它改");
    for status in [TaskStatus::Blocked, TaskStatus::Done, TaskStatus::Cancelled] {
        let task = sample_task(1, status, 1_000);
        assert_eq!(auto_status(&task, &[run(1, RunState::Running, Some(2_000), None)]), None, "{status:?} 不自动动");
        assert_eq!(auto_status(&task, &[run(1, RunState::Finished, Some(1_500), Some(2_000))]), None, "{status:?} 不自动动");
    }
}

#[test]
fn apply_auto_status_writes_the_new_status_once() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let task = create_task(dir, NewTask { title: "交给 Codex".into(), status: Some(TaskStatus::Todo), ..Default::default() }).unwrap();
    let runs = [run(task.id, RunState::Running, Some(task.status_at + 1), None)];
    assert_eq!(apply_auto_status(dir, &list_tasks(dir), &runs), 1);
    let moved = read_task(dir, task.id).unwrap();
    assert_eq!(moved.status, TaskStatus::InProgress);
    assert_eq!(apply_auto_status(dir, &list_tasks(dir), &runs), 0, "状态时间更新了，同一个事件不会再推一次");
}

#[test]
fn local_project_thread_selects_codex_mode_and_only_encodes_the_chosen_directory() {
    use codex_plus_core::task_board::open_local_project_thread;

    let _lock = crate::common::global_state_lock();
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().join("本地 项目&prompt=other#1");
    std::fs::create_dir(&project).unwrap();
    let file = project.join("file.txt");
    std::fs::write(&file, "fixture").unwrap();
    set_codex_home_for_tests(Some(temp.path().join("codex-home")));
    let opened = open_local_project_thread(project.to_str().unwrap());
    let rejected =
        [".", "codex://threads/new", file.to_str().unwrap()].map(open_local_project_thread);
    let links = take_opened_links_for_tests();
    set_codex_home_for_tests(None);
    opened.unwrap();
    assert!(rejected.iter().all(Result::is_err));
    assert_eq!(links.len(), 1);
    let url = reqwest::Url::parse(&links[0]).unwrap();
    assert_eq!(url.scheme(), "codex");
    assert_eq!(url.host_str(), Some("threads"));
    assert_eq!(url.path(), "/new");
    assert_eq!(url.fragment(), None);
    assert_eq!(
        url.query_pairs().collect::<Vec<_>>(),
        vec![
            ("mode".into(), "codex".into()),
            ("path".into(), project.to_str().unwrap().into()),
        ]
    );
}

#[test]
fn start_opens_a_new_thread_link_and_the_board_reports_linked_runs() {
    let _lock = crate::common::global_state_lock();
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("codex-home");
    set_tasks_dir_for_tests(Some(temp.path().join("tasks")));
    set_codex_home_for_tests(Some(home.clone()));

    dispatch("create", &json!({ "task": { "title": "交给 Codex", "status": "todo" } })).unwrap();
    let started = dispatch("start", &json!({ "id": 1 })).unwrap();
    assert_eq!(started["tasks"][0]["status"], "todo", "只是打开新对话，用户发出去之前不改状态");
    let links = take_opened_links_for_tests();
    assert_eq!(links.len(), 1);
    assert!(links[0].starts_with("codex://threads/new?prompt=%5BT-1%5D%20"), "{}", links[0]);
    assert!(dispatch("start", &json!({ "id": 9 })).is_err());
    assert!(take_opened_links_for_tests().is_empty(), "任务不存在时不打开");

    // 用户在 Codex 里发出去了：对话开始跑，下次刷新任务进「进行中」，并带回这条对话。
    let rollout = temp.path().join("a.jsonl");
    std::fs::write(&rollout, format!("{}\n", event("2099-01-01T00:00:00.000Z", json!({ "type": "task_started" })))).unwrap();
    let missing = temp.path().join("missing.jsonl");
    write_threads(&home, &[("thread-a", "[T-1] 交给 Codex", 1_793_614_137, &rollout, false), ("thread-x", "[T-42] 别的", 1, &missing, false)]);
    let board = dispatch("list", &json!({})).unwrap();
    assert_eq!(board["tasks"][0]["status"], "in_progress");
    let runs = board["runs"].as_array().unwrap();
    assert_eq!(runs.len(), 1, "认不出任务的对话不回传");
    assert_eq!(runs[0]["threadId"], "thread-a");
    assert_eq!(runs[0]["taskId"], 1);
    assert_eq!(runs[0]["state"], "running");

    set_tasks_dir_for_tests(None);
    set_codex_home_for_tests(None);
}

#[test]
fn board_uses_verified_relative_rollouts_and_never_commits_foreign_completions() -> anyhow::Result<()> {
    let _lock = crate::common::global_state_lock();
    let temp = tempfile::tempdir()?;
    let home = temp.path().join("home");
    let dir = temp.path().join("tasks");
    let task = create_task(&dir, NewTask {
        status: Some(TaskStatus::InProgress),
        ..new_task("检查归属")
    })?;
    let first = Path::new("sessions/own.jsonl");
    let other = Path::new("sessions/other.jsonl.zst");
    std::fs::create_dir_all(home.join("sessions"))?;
    let body = |id: &str, text: &str| {
        let header = json!({"type":"session_meta", "payload":{"id":id}});
        let done = event("2099-01-01T00:00:00Z", json!({"type":"task_complete", "last_agent_message":text}));
        format!("{header}\n{done}\n")
    };
    let write = |path: &Path, data: String| -> anyhow::Result<()> {
        std::fs::write(home.join(path), zstd::encode_all(data.as_bytes(), 1)?)?;
        Ok(())
    };
    write(other, body("other", "foreign"))?;
    write(&first.with_extension("jsonl.zst"), body("own", "own answer"))?;
    write_threads(&home, &[
        ("own", "[T-1] 检查归属", 2, other, false),
        ("other", "其他任务", 1, other, false),
    ]);
    set_tasks_dir_for_tests(Some(dir.clone()));
    set_codex_home_for_tests(Some(home.clone()));
    let list = || bridge_route(&json!({"action":"list"}));
    let db = rusqlite::Connection::open(home.join("state_5.sqlite"))?;
    let rejected = || -> anyhow::Result<()> {
        let result = list()?;
        assert_eq!(result["runs"][0]["state"], "unverified");
        assert!(result["runs"][0]["lastMessage"].is_null());
        assert!(!result.to_string().contains("foreign"));
        assert_eq!(read_task(&dir, 1)?, task);
        Ok(())
    };
    rejected()?;
    db.execute("DELETE FROM threads WHERE id='other'", [])?;
    rejected()?; // 只有一条登记时也要核对文件头
    db.execute("UPDATE threads SET rollout_path=?1 WHERE id='own'", [first.to_str().unwrap()])?;
    db.execute("INSERT INTO threads VALUES ('dup',?1,'','',1,1,'')", [home.join(first.with_extension("jsonl.zst")).to_str().unwrap()])?;
    rejected()?; // 指向同一文件的相对旧名和绝对压缩名
    db.execute("DELETE FROM threads WHERE id='dup'", [])?;
    let result = list()?;
    assert_eq!(result["runs"][0]["lastMessage"], "own answer");
    assert_eq!(read_task(&dir, 1)?.status, TaskStatus::InReview);
    set_tasks_dir_for_tests(None);
    set_codex_home_for_tests(None);
    Ok(())
}

#[test]
fn mixed_links_require_fresh_completion_and_preserve_manual_changes() {
    let _lock = crate::common::global_state_lock();
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    let dir = temp.path().join("tasks");
    set_tasks_dir_for_tests(Some(dir.clone()));
    set_codex_home_for_tests(Some(home.clone()));
    let manual = temp.path().join("manual.jsonl.zst");
    let native = temp.path().join("native.jsonl");
    let write = |time, kind| {
        let data = event(time, json!({"type":kind}));
        std::fs::write(&manual, zstd::stream::encode_all(data.as_bytes(), 1).unwrap()).unwrap();
    };
    write("2020-01-01T00:00:00Z", "task_complete");
    write_threads(
        &home,
        &[
            ("manual", "检查之前的工作", 2, &manual, false),
            ("native", "[T-1] 测试", 1, &native, false),
            ("hidden", "已归档", 3, &temp.path().join("hidden.jsonl"), true),
        ],
    );
    let create = || dispatch("create", &json!({"task":{"title":"测试","status":"todo","project":"/repo"}})).unwrap();
    create();
    create();
    let list = || dispatch("list", &json!({})).unwrap();
    for bad in ["hidden", "../escape", "native", "unknown"] {
        assert!(dispatch("linkThreads", &json!({"id":1,"threadIds":[bad]})).is_err());
    }
    let link = |id| dispatch("linkThreads", &json!({"id":id,"threadIds":["manual","manual"]})).unwrap();
    link(1);
    let board = link(2);
    assert_eq!(board["runs"].as_array().unwrap().len(), 3);
    assert_eq!(board["tasks"][0]["status"], "todo", "关联已结束的旧会话不改状态");
    assert_eq!(board["runs"][0]["state"], "finished");
    assert!(dispatch("prepareDraft", &json!({"id":1})).unwrap()["projectId"].is_null());
    assert!(read_task(&dir, 1).unwrap().linked_threads.contains_key("manual"));
    std::fs::write(&native, event("2099-01-01T00:00:00Z", json!({"type":"task_complete"}))).unwrap();
    write("2099-01-01T00:01:00Z", "task_started");
    assert_eq!(list()["tasks"][1]["status"], "in_progress");
    write("2099-01-01T00:02:00Z", "turn_aborted");
    assert_eq!(list()["tasks"][1]["status"], "in_progress");
    std::fs::write(&manual, b"invalid").unwrap();
    assert_eq!(list()["tasks"][1]["status"], "in_progress");
    write("2099-01-01T00:03:00Z", "task_complete");
    assert_eq!(list()["tasks"][1]["status"], "in_review");
    let board = dispatch("unlinkThreads", &json!({"id":1,"threadIds":["manual"]})).unwrap();
    assert!(board["tasks"][1]["linkedThreads"].as_object().unwrap().is_empty());
    assert!(board["tasks"][0]["linkedThreads"]["manual"].is_number());
    assert!(manual.exists());
    set_tasks_dir_for_tests(None);
    set_codex_home_for_tests(None);
}

#[test]
fn old_completions_and_stale_snapshots_never_undo_an_edit() {
    let dir = tempfile::tempdir().unwrap();
    let task = create_task(dir.path(), new_task("原始标题")).unwrap();
    let stale = vec![run(task.id, RunState::Finished, None, Some(task.status_at + 10_000))];
    let patch = TaskPatch {
        title: Some("新标题".into()),
        body: Some("新说明".into()),
        status: Some(TaskStatus::Todo),
        ..Default::default()
    };
    let edited = update_task(dir.path(), task.id, patch).unwrap();
    assert_eq!(apply_auto_status(dir.path(), &[task], &stale), 0);
    assert_eq!(read_task(dir.path(), edited.id).unwrap(), edited);
    for status in [TaskStatus::Todo, TaskStatus::InProgress] {
        let mut task = sample_task(1, status, 100);
        task.linked_threads.insert("thread-1".into(), 200);
        for at in [90, 100, 150, 200] {
            assert_eq!(auto_status(&task, &[run(1, RunState::Finished, None, Some(at))]), None);
        }
        assert_eq!(auto_status(&task, &[run(1, RunState::Finished, None, Some(201))]), Some(TaskStatus::InReview));
    }
}

#[test]
fn picker_uses_recent_index_sidebar_names_and_cross_page_search() {
    let _lock = crate::common::global_state_lock();
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    set_codex_home_for_tests(Some(home.to_owned()));
    let missing = home.join("missing");
    write_threads(&home.join("sqlite"), &[("stale", "旧库", 1, &missing, false)]);
    write_threads(home, &[("recent", "首条消息", 50, &missing, false), ("archive", "已归档", 60, &missing, true)]);
    let db = rusqlite::Connection::open(home.join("state_5.sqlite")).unwrap();
    for i in 0..25 {
        db.execute("INSERT INTO threads VALUES (?1,'','历史会话','/demo',?2,0,'')", rusqlite::params![format!("h{i}"), i])
            .unwrap();
    }
    std::fs::write(home.join("session_index.jsonl"), "{\"id\":\"recent\",\"thread_name\":\"演示文稿 PPT\"}\n").unwrap();
    let search = |q, page| bridge_route(&json!({"action":"searchThreads","query":q,"page":page})).unwrap();
    assert_eq!(search("", 1)["items"][0]["id"], "recent");
    let token = search("", 1)["token"].clone();
    db.execute("UPDATE threads SET updated_at=100 WHERE id='h0'", []).unwrap();
    let next = bridge_route(&json!({"action":"searchThreads","page":2,"token":token})).unwrap();
    assert_eq!(next["items"].as_array().unwrap().len(), 6);
    assert_eq!(next["items"][5]["id"], "h0");
    assert_eq!(search("", 1)["items"][0]["id"], "h0");
    assert_eq!(search("演文ｐｐｔ 消息 repo", 1)["items"][0]["title"], "演示文稿 PPT");
    assert_eq!(search("旧库", 1)["total"], 0);
    set_codex_home_for_tests(None);
}

#[test]
fn draft_confirmation_requires_the_prepared_project_and_revision() -> anyhow::Result<()> {
    let _lock = crate::common::global_state_lock();
    let temp = tempfile::tempdir()?;
    let home = temp.path().join("home");
    let dir = temp.path().join("tasks");
    write_threads(&home, &[]);
    let db = rusqlite::Connection::open(home.join("state_5.sqlite"))?;
    db.execute_batch(
        "CREATE TABLE project_roots (project_id TEXT, path TEXT);
         INSERT INTO project_roots VALUES ('a','/work/a'), ('b','/work/b');",
    )?;
    set_tasks_dir_for_tests(Some(dir.clone()));
    set_codex_home_for_tests(Some(home));
    dispatch("create", &json!({"task":{"title":"核对工作目录","project":"/work/a","status":"in_review"}}))?;
    let first = dispatch("prepareDraft", &json!({"id":1}))?;
    assert_eq!(first["projectId"], "a");
    dispatch("update", &json!({"id":1,"patch":{"project":"/work/b"}}))?;
    let second = dispatch("prepareDraft", &json!({"id":1}))?;
    assert_eq!(second["projectId"], "b");
    let ready = |project: &Value, updated: &Value| dispatch("draftReady", &json!({
        "id":1, "statusAt":second["statusAt"], "before":[], "project":project, "updatedAt":updated,
    }));
    let before = std::fs::read(dir.join("1.md"))?;
    assert!(ready(&first["project"], &second["updatedAt"]).is_err());
    assert!(ready(&second["project"], &json!(0)).is_err());
    assert_eq!(std::fs::read(dir.join("1.md"))?, before);
    ready(&second["project"], &second["updatedAt"])?;
    let saved = read_task(&dir, 1)?;
    assert_eq!(saved.project.as_deref(), Some("/work/b"));
    assert_eq!(saved.status, TaskStatus::InProgress);
    assert!(saved.pending_draft.is_some());
    set_tasks_dir_for_tests(None);
    set_codex_home_for_tests(None);
    Ok(())
}

#[test]
fn confirmed_draft_waits_for_new_marker_and_can_be_cancelled() {
    let _lock = crate::common::global_state_lock();
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    let dir = temp.path().join("tasks");
    set_tasks_dir_for_tests(Some(dir.clone()));
    set_codex_home_for_tests(Some(home.clone()));
    let file = temp.path().join("old.jsonl");
    std::fs::write(&file, event("2099-01-01T00:00:00Z", json!({"type":"task_complete"}))).unwrap();
    write_threads(&home, &[("old", "[T-1] 先前", 1, &file, false)]);
    dispatch("create", &json!({"task":{"title":"测试","status":"in_review"}})).unwrap();
    let ready = || {
        let draft = dispatch("prepareDraft", &json!({"id":1})).unwrap();
        dispatch("draftReady", &json!({"id":1,"statusAt":draft["statusAt"],"before":["old"]})).unwrap()
    };
    let board = ready();
    assert_eq!(board["tasks"][0]["status"], "in_progress");
    let cancelled = dispatch("cancelDraft", &json!({"id":1,"statusAt":board["tasks"][0]["statusAt"]})).unwrap();
    assert_eq!(cancelled["tasks"][0]["status"], "in_review");
    ready();
    let db = rusqlite::Connection::open(home.join("state_5.sqlite")).unwrap();
    let new_file = temp.path().join("new.jsonl");
    std::fs::copy(&file, &new_file).unwrap();
    db.execute("INSERT INTO threads VALUES ('new',?1,'','',2,0,'[T-1] 再做一次')", [new_file.to_str().unwrap()]).unwrap();
    let refreshed = dispatch("list", &json!({})).unwrap();
    assert_eq!(refreshed["tasks"][0]["status"], "in_review");
    assert!(refreshed["tasks"][0]["pendingDraft"].is_null());
    set_tasks_dir_for_tests(None);
    set_codex_home_for_tests(None);
}

/// 按编号认回的会话中断后重开一个做完，任务照样送验；手动关联的会话中断则要先处理。
#[test]
fn aborted_marker_run_does_not_hold_back_a_later_completion() {
    let mut task = sample_task(1, TaskStatus::InProgress, 100);
    let with_id = |id: &str, mut run: TaskRun| {
        run.thread_id = id.into();
        run
    };
    let aborted = |at| with_id("first", run(1, RunState::Aborted, None, Some(at)));
    let done = with_id("second", run(1, RunState::Finished, None, Some(300)));
    let unknown = with_id("lost", run(1, RunState::Idle, None, None));
    let conflict = with_id("conflict", run(1, RunState::Unverified, None, None));
    assert_eq!(auto_status(&task, &[conflict, done.clone()]), None, "关联会话存在归属冲突时暂停推进");
    assert_eq!(auto_status(&task, &[aborted(200), done.clone(), unknown]), Some(TaskStatus::InReview));
    assert_eq!(auto_status(&task, &[aborted(400), done.clone()]), None, "最后一次是中断，不算做完");
    task.linked_threads.insert("second".into(), 400);
    assert_eq!(auto_status(&task, &[aborted(200), done.clone()]), None, "中断和关联前完成不能合成新完成事件");
    task.linked_threads.clear();
    task.linked_threads.insert("first".into(), 100);
    assert_eq!(auto_status(&task, &[aborted(200), done]), None, "手动关联的会话要正常结束");
}

#[test]
fn failed_turns_end_running_and_block_review_until_recovered() {
    let temp = tempfile::tempdir().unwrap();
    let mut task = sample_task(1, TaskStatus::Todo, 100);
    let started = event("1970-01-01T00:00:00.150Z", json!({"type":"task_started"}));
    let mut done = run(1, RunState::Finished, None, Some(300));
    done.thread_id = "other".into();
    for kind in ["task_failed", "task_complete"] {
        let path = temp.path().join(kind);
        let error = (kind == "task_complete").then(|| json!({"message":"failed"}));
        let failed = event("1970-01-01T00:00:00.200Z", json!({"type":kind, "error":error}));
        std::fs::write(&path, format!("{started}\n{failed}\n")).unwrap();
        let (state, start, end, _) = rollout_run_state(&path);
        assert_eq!((state, start, end), (RunState::Failed, Some(150), Some(200)));
        let failed = run(1, state, start, end);
        assert_eq!(auto_status(&task, &[failed.clone(), done.clone()]), None);
        task.linked_threads.insert(failed.thread_id.clone(), 120);
        assert_eq!(auto_status(&task, &[failed, done.clone()]), None);
        task.linked_threads.clear();
    }
}

#[test]
fn oversized_content_events_preserve_running_even_on_cold_or_compressed_reads() {
    let temp = tempfile::tempdir().unwrap();
    let started = event("1970-01-01T00:00:00.150Z", json!({"type":"task_started"}));
    let image = "A".repeat(4 * 1024 * 1024);
    let content = format!("{started}\n{{\"type\":\"event_msg\",\"payload\":{{\"type\":\"user_message\",\"images\":[\"{image}\"]}}}}\n");
    let plain = temp.path().join("image.jsonl");
    let compressed = temp.path().join("image.jsonl.zst");
    std::fs::write(&plain, &content).unwrap();
    std::fs::write(&compressed, zstd::encode_all(content.as_bytes(), 1).unwrap()).unwrap();
    for path in [plain, compressed] {
        let (state, start, end, _) = rollout_run_state(&path);
        assert_eq!((state, start, end), (RunState::Running, Some(150), None));
        let runs = [run(1, state, start, end), run(1, RunState::Finished, None, Some(300))];
        assert_eq!(auto_status(&sample_task(1, TaskStatus::Todo, 100), &runs), Some(TaskStatus::InProgress));
    }
}

/// 对话跑着时输出很长，开始事件被挤出尾部，也要一直显示进行中；做完后要能看到。
#[test]
fn long_running_rollout_keeps_its_state_between_reads() {
    use std::io::Write;
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("long.jsonl");
    std::fs::write(&path, event("2026-01-01T00:00:00Z", json!({"type":"task_started"})) + "\n").unwrap();
    let append = |text: String| std::fs::OpenOptions::new().append(true).open(&path).unwrap().write_all(text.as_bytes()).unwrap();
    let filler = |count: usize| "{\"type\":\"response_item\",\"payload\":\"xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx\"}\n".repeat(count);
    for count in [10_000, 500, 10_000] {
        append(filler(count));
        assert_eq!(rollout_run_state(&path).0, RunState::Running, "追加 {count} 行后");
    }
    append(event("2026-01-01T01:00:00Z", json!({"type":"task_complete"})) + "\n");
    append(filler(10_000));
    assert_eq!(rollout_run_state(&path).0, RunState::Finished);
}
