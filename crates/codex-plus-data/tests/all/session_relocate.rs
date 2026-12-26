//! 会话目录重定位（#1085）：目录重映射和批量移动要把会话库、侧边栏目录库、rollout、全局状态一起改到新目录。

use codex_plus_data::{SessionRelocationRequest, apply_session_relocation, plan_session_relocation};
use codex_plus_data::session_relocate::apply_previewed_session_relocation;
use rusqlite::Connection;
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};
use tempfile::{TempDir, tempdir};

struct Fixture {
    temp: TempDir,
}

impl Fixture {
    /// 一个最小的 Codex 目录：会话库（含项目根表）、侧边栏目录库。
    fn new() -> Self {
        let temp = tempdir().unwrap();
        let fixture = Self { temp };
        fs::create_dir_all(fixture.home().join("sqlite")).unwrap();
        let state = Connection::open(fixture.state_db()).unwrap();
        state
            .execute_batch(
                "CREATE TABLE threads (id TEXT PRIMARY KEY, rollout_path TEXT NOT NULL, title TEXT NOT NULL, cwd TEXT NOT NULL, archived INTEGER NOT NULL DEFAULT 0);
                 CREATE TABLE project_roots (project_id TEXT NOT NULL, position INTEGER NOT NULL, path TEXT NOT NULL, PRIMARY KEY (project_id, position));",
            )
            .unwrap();
        let catalog = Connection::open(fixture.catalog_db()).unwrap();
        catalog
            .execute_batch(
                "CREATE TABLE local_thread_catalog (host_id TEXT NOT NULL, thread_id TEXT NOT NULL, cwd TEXT, PRIMARY KEY (host_id, thread_id));
                 CREATE TABLE local_thread_catalog_metadata (id INTEGER PRIMARY KEY CHECK (id = 1), catalog_revision INTEGER NOT NULL DEFAULT 0);
                 INSERT INTO local_thread_catalog_metadata (id, catalog_revision) VALUES (1, 7);",
            )
            .unwrap();
        fixture
    }

    fn home(&self) -> &Path {
        self.temp.path()
    }

    fn state_db(&self) -> PathBuf {
        self.home().join("state_5.sqlite")
    }

    fn catalog_db(&self) -> PathBuf {
        self.home().join("sqlite").join("codex.db")
    }

    fn backups(&self) -> PathBuf {
        self.home().join("backups")
    }

    fn rollout(&self, id: &str) -> PathBuf {
        self.home().join("sessions").join(format!("rollout-{id}.jsonl"))
    }

    /// 登记一个会话：会话库一行、目录库一行，`rollout` 为 Some 时写 rollout 文件。
    fn thread(&self, id: &str, cwd: &str, archived: bool, rollout: Option<&[Value]>) {
        let path = self.rollout(id);
        if let Some(records) = rollout {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            let text: String = records.iter().cloned().map(|mut record| {
                if record["type"] == "session_meta" {
                    record["payload"]["id"] = json!(id);
                }
                format!("{record}\n")
            }).collect();
            fs::write(&path, text).unwrap();
        }
        Connection::open(self.state_db())
            .unwrap()
            .execute(
                "INSERT INTO threads (id, rollout_path, title, cwd, archived) VALUES (?1, ?2, ?3, ?4, ?5)",
                (id, path.to_string_lossy().as_ref(), format!("Thread {id}"), cwd, archived as i64),
            )
            .unwrap();
        Connection::open(self.catalog_db())
            .unwrap()
            .execute(
                "INSERT INTO local_thread_catalog (host_id, thread_id, cwd) VALUES ('local', ?1, ?2)",
                (id, cwd),
            )
            .unwrap();
    }

    fn cwd(&self, id: &str) -> String {
        Connection::open(self.state_db())
            .unwrap()
            .query_row("SELECT cwd FROM threads WHERE id = ?1", [id], |row| row.get(0))
            .unwrap()
    }

    fn catalog_cwd(&self, id: &str) -> String {
        Connection::open(self.catalog_db())
            .unwrap()
            .query_row("SELECT cwd FROM local_thread_catalog WHERE thread_id = ?1", [id], |row| row.get(0))
            .unwrap()
    }

    fn catalog_revision(&self) -> i64 {
        Connection::open(self.catalog_db())
            .unwrap()
            .query_row("SELECT catalog_revision FROM local_thread_catalog_metadata", [], |row| row.get(0))
            .unwrap()
    }

    fn write_state(&self, state: Value) {
        fs::write(self.home().join(".codex-global-state.json"), serde_json::to_vec_pretty(&state).unwrap()).unwrap();
    }

    fn state(&self) -> Value {
        serde_json::from_slice(&fs::read(self.home().join(".codex-global-state.json")).unwrap()).unwrap()
    }

    fn rollout_records(&self, id: &str) -> Vec<Value> {
        fs::read_to_string(self.rollout(id))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }
}

/// 一份 rollout：会话元数据、一轮的上下文（带沙箱可写目录）、一条提到旧目录的对话正文。
fn rollout_records(cwd: &str, turn_cwd: &str) -> Vec<Value> {
    vec![
        json!({ "timestamp": "2026-01-01T00:00:00Z", "type": "session_meta", "payload": {
            "id": "t", "cwd": cwd, "runtime_workspace_roots": [cwd], "model_provider": "openai",
            "base_instructions": { "text": format!("{cwd} is mentioned inside a sentence") },
        } }),
        json!({ "timestamp": "2026-01-01T00:00:01Z", "type": "turn_context", "payload": {
            "cwd": turn_cwd, "model": "gpt",
            "file_system_sandbox_policy": { "entries": [
                { "path": { "type": "path", "path": cwd }, "access": "write" },
                { "path": { "type": "path", "path": "/unrelated/cache" }, "access": "write" },
            ] },
        } }),
        json!({ "timestamp": "2026-01-01T00:00:02Z", "type": "response_item", "payload": {
            "type": "message", "content": format!("ran ls in {cwd}"), "note": "\"session_meta\" \"turn_context\"", "cwd": cwd,
        } }),
    ]
}

fn remap(from: &str, to: &str) -> SessionRelocationRequest {
    SessionRelocationRequest::Remap { from: from.into(), to: to.into() }
}

fn move_to(ids: &[&str], to: &str) -> SessionRelocationRequest {
    SessionRelocationRequest::Move { thread_ids: ids.iter().map(|id| id.to_string()).collect(), to: to.into() }
}

#[test]
fn remap_updates_index_catalog_rollout_and_project_roots_together() {
    let fixture = Fixture::new();
    fixture.thread("t1", "/old/proj", false, Some(&rollout_records("/old/proj", "/old/proj/pkg")));
    fixture.thread("t2", "/old/proj/sub", true, Some(&rollout_records("/old/proj/sub", "/old/proj/sub")));
    fixture.thread("t3", "/old/project-other", false, Some(&rollout_records("/old/project-other", "/old/project-other")));
    fixture.thread("t4", "/elsewhere", false, None);
    Connection::open(fixture.state_db())
        .unwrap()
        .execute_batch("INSERT INTO project_roots VALUES ('p1', 0, '/old/proj'), ('p2', 0, '/elsewhere');")
        .unwrap();
    fixture.write_state(json!({
        "local-projects": {
            "p1": { "id": "p1", "name": "Proj", "rootPaths": ["/old/proj"] },
            "p2": { "id": "p2", "name": "Else", "rootPaths": ["/elsewhere"] },
        },
        "electron-saved-workspace-roots": ["/old/proj", "/elsewhere"],
        "active-workspace-roots": "/old/proj",
        "project-order": ["p2", "p1"],
        "electron-workspace-root-labels": { "/old/proj": "My project", "/elsewhere": "Else" },
        "electron-owner-value:thread-workspace-root-hints:signed-out": { "t1": "/old/proj", "t4": "/elsewhere" },
        "thread-project-assignments": { "t1": { "projectKind": "local", "projectId": "p1" } },
        "unrelated": { "path": "/old/proj" },
    }));
    let modified = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    fs::File::options()
        .write(true)
        .open(fixture.rollout("t1"))
        .unwrap()
        .set_times(fs::FileTimes::new().set_modified(modified))
        .unwrap();
    let untouched_line = fs::read_to_string(fixture.rollout("t1")).unwrap().lines().nth(2).unwrap().to_string();

    let request = remap("/old/proj/", "/new/place");
    let plan = plan_session_relocation(fixture.home(), &request).unwrap();
    let mut planned: Vec<_> = plan.items.iter().map(|item| (item.thread_id.as_str(), item.old_cwd.as_str(), item.new_cwd.as_str(), item.archived)).collect();
    planned.sort();
    assert_eq!(planned, vec![("t1", "/old/proj", "/new/place", false), ("t2", "/old/proj/sub", "/new/place/sub", true)]);
    assert_eq!(plan.project_roots.len(), 1, "同一个根在全局状态和会话库里各有一份，预览只列一次");
    assert_eq!((plan.project_roots[0].old_path.as_str(), plan.project_roots[0].new_path.as_str()), ("/old/proj", "/new/place"));
    assert_eq!(fixture.cwd("t1"), "/old/proj", "预览不改任何东西");

    let report = apply_session_relocation(fixture.home(), &request, &fixture.backups()).unwrap();
    assert!(report.failures.is_empty(), "{:?}", report.failures);
    assert_eq!((report.moved, report.rollouts_rewritten, report.rollouts_missing), (2, 2, 0));

    // 会话库、目录库。
    assert_eq!(fixture.cwd("t1"), "/new/place");
    assert_eq!(fixture.cwd("t2"), "/new/place/sub");
    assert_eq!(fixture.cwd("t3"), "/old/project-other", "只是名字前缀相同的目录不动");
    assert_eq!(fixture.cwd("t4"), "/elsewhere");
    assert_eq!(fixture.catalog_cwd("t1"), "/new/place");
    assert_eq!(fixture.catalog_cwd("t2"), "/new/place/sub");
    assert_eq!(fixture.catalog_cwd("t3"), "/old/project-other");
    assert_eq!(fixture.catalog_revision(), 9, "目录版本号按改动行数推进");

    // rollout：元数据和每轮上下文里的路径都换了，对话正文原样保留，修改时间不变。
    let records = fixture.rollout_records("t1");
    assert_eq!(records[0]["payload"]["cwd"], "/new/place");
    assert_eq!(records[0]["payload"]["runtime_workspace_roots"], json!(["/new/place"]));
    assert_eq!(records[0]["payload"]["base_instructions"]["text"], "/old/proj is mentioned inside a sentence");
    assert_eq!(records[0]["payload"]["model_provider"], "openai");
    assert_eq!(records[1]["payload"]["cwd"], "/new/place/pkg");
    assert_eq!(records[1]["payload"]["file_system_sandbox_policy"]["entries"][0]["path"]["path"], "/new/place");
    assert_eq!(records[1]["payload"]["file_system_sandbox_policy"]["entries"][1]["path"]["path"], "/unrelated/cache");
    let text = fs::read_to_string(fixture.rollout("t1")).unwrap();
    assert_eq!(text.lines().nth(2).unwrap(), untouched_line);
    assert!(text.ends_with('\n'));
    assert_eq!(fs::metadata(fixture.rollout("t1")).unwrap().modified().unwrap(), modified);
    assert_eq!(fixture.rollout_records("t3")[0]["payload"]["cwd"], "/old/project-other");

    // 项目根：会话库的表和全局状态里的各种写法。
    let roots: Vec<String> = Connection::open(fixture.state_db())
        .unwrap()
        .prepare("SELECT path FROM project_roots ORDER BY project_id")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(roots, vec!["/new/place", "/elsewhere"]);
    let state = fixture.state();
    assert_eq!(state["local-projects"]["p1"]["rootPaths"], json!(["/new/place"]));
    assert_eq!(state["local-projects"]["p2"]["rootPaths"], json!(["/elsewhere"]));
    assert_eq!(state["electron-saved-workspace-roots"], json!(["/new/place", "/elsewhere"]));
    assert_eq!(state["active-workspace-roots"], "/new/place");
    assert_eq!(state["project-order"], json!(["p2", "p1"]));
    assert_eq!(state["electron-workspace-root-labels"], json!({ "/elsewhere": "Else", "/new/place": "My project" }));
    assert_eq!(state["electron-owner-value:thread-workspace-root-hints:signed-out"], json!({ "t1": "/new/place", "t4": "/elsewhere" }));
    assert_eq!(state["thread-project-assignments"]["t1"]["projectId"], "p1", "项目归属按 id，不用动");
    assert_eq!(state["unrelated"]["path"], "/old/proj", "不认识的键不碰");
    assert_eq!(
        fs::read(fixture.home().join(".codex-global-state.json.bak")).unwrap(),
        fs::read(fixture.home().join(".codex-global-state.json")).unwrap()
    );

    // 备份：清单、全局状态原文、每个 rollout 改动前的原行。
    let backup = PathBuf::from(report.backup_dir.clone().unwrap());
    let manifest: Value = serde_json::from_slice(&fs::read(backup.join("manifest.json")).unwrap()).unwrap();
    assert_eq!(manifest["request"], json!({ "kind": "remap", "from": "/old/proj/", "to": "/new/place" }));
    assert_eq!(manifest["items"].as_array().unwrap().len(), 2);
    let saved_state: Value = serde_json::from_slice(&fs::read(backup.join("codex-global-state.json")).unwrap()).unwrap();
    assert_eq!(saved_state["local-projects"]["p1"]["rootPaths"], json!(["/old/proj"]));
    let originals: Vec<Value> = fs::read_to_string(backup.join("rollouts").join("t1.jsonl"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(originals.iter().map(|entry| entry["line"].as_u64().unwrap()).collect::<Vec<_>>(), vec![1, 2]);
    let original: Value = serde_json::from_str(originals[0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(original["payload"]["cwd"], "/old/proj");

    // 同一个请求再跑一次：已经搬完，什么都不改，也不再建备份。
    let again = apply_session_relocation(fixture.home(), &request, &fixture.backups()).unwrap();
    assert_eq!((again.moved, again.rollouts_rewritten, again.project_roots_updated), (0, 0, 0));
    assert!(again.backup_dir.is_none() && again.failures.is_empty());
}

#[test]
fn moving_selected_sessions_reassigns_them_to_the_project_at_the_target() {
    let fixture = Fixture::new();
    fixture.thread("t1", "/old/proj", false, Some(&rollout_records("/old/proj", "/old/proj/pkg")));
    fixture.thread("t2", "/old/proj", false, Some(&rollout_records("/old/proj", "/old/proj")));
    fixture.thread("t3", "/chats/2026/hello", false, None);
    fixture.thread("t4", "/new/place", false, None);
    Connection::open(fixture.state_db())
        .unwrap()
        .execute("INSERT INTO threads (id, rollout_path, title, cwd) VALUES ('t5', '', '', '')", [])
        .unwrap();
    fixture.write_state(json!({
        "local-projects": {
            "old": { "id": "old", "name": "Old", "rootPaths": ["/old/proj"] },
            "new": { "id": "new", "name": "New home", "rootPaths": ["/new/place/"] },
        },
        "thread-project-assignments": {
            "t1": { "projectKind": "local", "projectId": "old" },
            "t2": { "projectKind": "local", "projectId": "old" },
        },
        "thread-project-membership-host-ids": { "t1": "local", "t2": "local" },
        "projectless-thread-ids": ["t3", "t9"],
        "electron-owner-value:thread-workspace-root-hints:signed-out": { "t3": "/chats", "t2": "/old/proj" },
    }));

    // 目标目录带着末尾斜杠传进来，写进各处时去掉。
    let request = move_to(&["t1", "local:t3", "t4", "t5", "missing", "t1"], "/new/place/");
    let plan = plan_session_relocation(fixture.home(), &request).unwrap();
    assert_eq!(plan.items.iter().map(|item| item.thread_id.as_str()).collect::<Vec<_>>(), vec!["t1", "t3"]);
    assert!(plan.items.iter().all(|item| item.new_cwd == "/new/place"));
    assert_eq!(plan.target_project.as_deref(), Some("New home"));
    assert_eq!(plan.skipped.len(), 3, "{:?}", plan.skipped);
    assert!(plan.skipped.iter().any(|reason| reason.contains("已经在目标目录")));
    assert!(plan.skipped.iter().any(|reason| reason.contains("没有记录工作目录")));
    assert!(plan.skipped.iter().any(|reason| reason.starts_with("missing：")));
    assert!(plan.project_roots.is_empty());

    let report = apply_session_relocation(fixture.home(), &request, &fixture.backups()).unwrap();
    assert!(report.failures.is_empty(), "{:?}", report.failures);
    assert_eq!((report.moved, report.rollouts_rewritten, report.rollouts_missing), (2, 1, 1));
    assert_eq!(report.skipped.len(), 3);
    assert_eq!(fixture.cwd("t1"), "/new/place");
    assert_eq!(fixture.cwd("t2"), "/old/proj", "没选中的会话留在原目录");
    assert_eq!(fixture.cwd("t3"), "/new/place");
    assert_eq!(fixture.catalog_cwd("t3"), "/new/place");
    let records = fixture.rollout_records("t1");
    assert_eq!(records[0]["payload"]["cwd"], "/new/place");
    assert_eq!(records[1]["payload"]["cwd"], "/new/place/pkg", "会话里切过的子目录跟着换");
    assert_eq!(fixture.rollout_records("t2")[0]["payload"]["cwd"], "/old/proj");

    let state = fixture.state();
    let assignment = json!({ "projectKind": "local", "projectId": "new" });
    assert_eq!(state["thread-project-assignments"]["t1"], assignment);
    assert_eq!(state["thread-project-assignments"]["t3"], assignment);
    assert_eq!(state["thread-project-assignments"]["t2"]["projectId"], "old");
    assert_eq!(state["thread-project-membership-host-ids"]["t3"], "local");
    assert_eq!(state["projectless-thread-ids"], json!(["t9"]));
    assert_eq!(
        state["electron-owner-value:thread-workspace-root-hints:signed-out"],
        json!({ "t3": "/new/place", "t2": "/old/proj" })
    );
    assert_eq!(state["local-projects"]["old"]["rootPaths"], json!(["/old/proj"]), "批量移动不改项目根");
}

#[test]
fn moving_to_a_folder_without_a_project_only_changes_the_working_directory() {
    let fixture = Fixture::new();
    fixture.thread("t1", "/old/proj", false, None);
    let original = json!({
        "local-projects": { "old": { "id": "old", "name": "Old", "rootPaths": ["/old/proj"] } },
        "thread-project-assignments": { "t1": { "projectKind": "local", "projectId": "old" } },
    });
    fixture.write_state(original.clone());
    let request = move_to(&["t1"], "/somewhere/else");
    assert_eq!(plan_session_relocation(fixture.home(), &request).unwrap().target_project, None);
    let report = apply_session_relocation(fixture.home(), &request, &fixture.backups()).unwrap();
    assert!(report.failures.is_empty(), "{:?}", report.failures);
    assert_eq!(fixture.cwd("t1"), "/somewhere/else");
    assert_eq!(fixture.state(), original, "没有对应项目时全局状态不动");
}

#[test]
fn works_without_global_state_or_catalog_and_reports_nothing_to_do() {
    let fixture = Fixture::new();
    fs::remove_file(fixture.catalog_db()).unwrap();
    fixture.thread_without_catalog("t1", "/old/proj");
    let report = apply_session_relocation(fixture.home(), &remap("/old/proj", "/new/place"), &fixture.backups()).unwrap();
    assert!(report.failures.is_empty(), "{:?}", report.failures);
    assert_eq!((report.moved, report.rollouts_missing), (1, 1));
    assert_eq!(fixture.cwd("t1"), "/new/place");
    assert!(!fixture.home().join(".codex-global-state.json").exists(), "原来没有全局状态文件就不新建");

    let nothing = apply_session_relocation(fixture.home(), &remap("/absent", "/new/other"), &fixture.backups()).unwrap();
    assert_eq!(nothing.moved, 0);
    assert!(nothing.backup_dir.is_none());
}

impl Fixture {
    fn thread_without_catalog(&self, id: &str, cwd: &str) {
        Connection::open(self.state_db())
            .unwrap()
            .execute(
                "INSERT INTO threads (id, rollout_path, title, cwd) VALUES (?1, ?2, ?3, ?4)",
                (id, self.rollout(id).to_string_lossy().as_ref(), format!("Thread {id}"), cwd),
            )
            .unwrap();
    }
}

#[test]
fn rejects_directories_that_cannot_be_relocated() {
    let fixture = Fixture::new();
    fixture.thread("t1", "/old/proj", false, None);
    for (from, to) in [
        ("/old/proj", "/old/proj/"),
        ("/old/proj", "/old/proj/inner"),
        ("/old/proj/inner", "/old/proj"),
        ("", "/new/place"),
        ("/old/proj", "  "),
        ("/", "/new/place"),
        ("/old/proj", "/"),
        ("C:\\", "D:\\new"),
    ] {
        assert!(plan_session_relocation(fixture.home(), &remap(from, to)).is_err(), "{from} -> {to}");
        assert!(apply_session_relocation(fixture.home(), &remap(from, to), &fixture.backups()).is_err());
    }
    assert!(plan_session_relocation(fixture.home(), &move_to(&["t1"], "")).is_err());
    assert_eq!(fixture.cwd("t1"), "/old/proj");
    assert!(!fixture.backups().exists(), "参数不对时什么都不写");
}

#[test]
fn windows_paths_match_ignoring_case_separators_and_long_path_prefix() {
    let fixture = Fixture::new();
    fixture.thread("t1", r"c:\Old\Proj", false, None);
    fixture.thread("t2", r"\\?\C:\old\proj\Sub Dir", false, None);
    fixture.thread("t3", r"C:\Old\Project2", false, None);
    fixture.thread("t4", "C:/old/proj/web", false, None);
    let plan = plan_session_relocation(fixture.home(), &remap(r"C:\Old\Proj", r"D:\Work\Proj\")).unwrap();
    let mut planned: Vec<_> = plan.items.iter().map(|item| (item.thread_id.as_str(), item.new_cwd.as_str())).collect();
    planned.sort();
    assert_eq!(planned, vec![("t1", r"D:\Work\Proj"), ("t2", r"D:\Work\Proj\Sub Dir"), ("t4", r"D:\Work\Proj\web")]);

    // Unix 路径区分大小写。
    let unix = Fixture::new();
    unix.thread("t1", "/Old/Proj", false, None);
    assert!(plan_session_relocation(unix.home(), &remap("/old/proj", "/new")).unwrap().items.is_empty());
}

#[test]
fn a_rollout_that_cannot_be_rewritten_leaves_that_session_untouched() {
    let fixture = Fixture::new();
    fixture.thread("t1", "/old/proj", false, Some(&rollout_records("/old/proj", "/old/proj")));
    fixture.thread("t2", "/old/proj", false, Some(&rollout_records("/old/proj", "/old/proj")));
    // t1 的 rollout 不是合法的 UTF-8，读不了。
    fs::write(fixture.rollout("t1"), [0xff, 0xfe, b'\n']).unwrap();
    let report = apply_session_relocation(fixture.home(), &remap("/old/proj", "/new/place"), &fixture.backups()).unwrap();
    assert_eq!(report.moved, 1);
    assert_eq!(report.failures.len(), 1, "{:?}", report.failures);
    assert!(report.failures[0].starts_with("Thread t1："));
    assert_eq!(fixture.cwd("t1"), "/old/proj", "rollout 没改成，索引也不改，两边保持一致");
    assert_eq!(fixture.catalog_cwd("t1"), "/old/proj");
    assert_eq!(fixture.cwd("t2"), "/new/place");
}

#[test]
fn relocation_updates_two_files_and_retries_stale_local_catalog_without_touching_ssh() {
    for request in [move_to(&["t1"], "/new"), remap("/old", "/new")] {
        let f = Fixture::new();
        f.thread(
            "t1",
            "/old",
            false,
            Some(&rollout_records("/old", "/old/pkg")),
        );
        let other_file = f.rollout("second").with_extension("jsonl.zst");
        let compressed = zstd::encode_all(fs::File::open(f.rollout("t1")).unwrap(), 1).unwrap();
        fs::write(&other_file, compressed).unwrap();
        let other = f.home().join("sqlite/state_5.sqlite");
        fs::copy(f.state_db(), &other).unwrap();
        let other_db = Connection::open(&other).unwrap();
        other_db
            .execute(
                "UPDATE threads SET rollout_path=?1",
                [other_file.to_str().unwrap()],
            )
            .unwrap();
        let catalog = Connection::open(f.catalog_db()).unwrap();
        catalog
            .execute_batch(
                "INSERT INTO local_thread_catalog VALUES('ssh','t1','/old');
            CREATE TRIGGER reject_move BEFORE UPDATE ON local_thread_catalog
            BEGIN SELECT RAISE(ABORT,'catalog blocked'); END;",
            )
            .unwrap();
        let preview = plan_session_relocation(f.home(), &request).unwrap();
        assert_eq!(preview.items.len(), 1);
        let first = apply_session_relocation(f.home(), &request, &f.backups()).unwrap();
        assert_eq!(first.moved, 0);
        assert_eq!(first.failures.len(), 1);
        assert_eq!(f.cwd("t1"), "/old");
        catalog.execute_batch("DROP TRIGGER reject_move").unwrap();
        catalog
            .execute_batch(
                "CREATE TRIGGER revert_move AFTER UPDATE ON local_thread_catalog
             WHEN NEW.cwd != OLD.cwd AND NEW.cwd = '/new'
             BEGIN UPDATE local_thread_catalog SET cwd=OLD.cwd
               WHERE thread_id=OLD.thread_id AND host_id=OLD.host_id; END;",
            )
            .unwrap();
        let reverted = apply_session_relocation(f.home(), &request, &f.backups()).unwrap();
        assert_eq!((reverted.moved, reverted.failures.len()), (0, 1));
        assert_eq!(f.cwd("t1"), "/old");
        catalog.execute_batch("DROP TRIGGER revert_move").unwrap();
        let next = apply_session_relocation(f.home(), &request, &f.backups()).unwrap();
        assert!(next.failures.is_empty(), "{next:?}");
        assert_eq!((next.moved, next.rollouts_rewritten), (1, 2));
        assert_eq!(f.cwd("t1"), "/new");
        assert_eq!(
            other_db
                .query_row("SELECT cwd FROM threads", [], |row| row.get::<_, String>(0))
                .unwrap(),
            "/new"
        );
        for raw in [
            fs::read_to_string(f.rollout("t1")).unwrap(),
            String::from_utf8(zstd::decode_all(fs::File::open(&other_file).unwrap()).unwrap())
                .unwrap(),
        ] {
            let meta: Value = serde_json::from_str(raw.lines().next().unwrap()).unwrap();
            assert_eq!(meta["payload"]["cwd"], "/new");
        }
        // 模拟旧版程序中主库已改、仅目录投影提交失败。
        catalog
            .execute(
                "UPDATE local_thread_catalog SET cwd='/old' WHERE host_id='local'",
                [],
            )
            .unwrap();
        let repaired = apply_session_relocation(f.home(), &request, &f.backups()).unwrap();
        assert_eq!((repaired.moved, repaired.rollouts_rewritten), (1, 0));
        for (host, expected) in [("local", "/new"), ("ssh", "/old")] {
            assert_eq!(
                catalog
                    .query_row(
                        "SELECT cwd FROM local_thread_catalog WHERE host_id=?1",
                        [host],
                        |row| row.get::<_, String>(0)
                    )
                    .unwrap(),
                expected
            );
        }
        assert!(
            apply_session_relocation(f.home(), &request, &f.backups())
                .unwrap()
                .backup_dir
                .is_none()
        );
    }
}

#[test]
fn retry_fixes_only_stale_local_project_membership_and_keeps_remote_hints() {
    let fixture = Fixture::new();
    fixture.thread("t1", "/new", false, Some(&rollout_records("/new", "/new")));
    fixture.write_state(json!({
        "local-projects": {
            "old":{"rootPaths":["/old"]}, "new":{"rootPaths":["/new"]}
        },
        "thread-project-assignments":{"t1":{"projectKind":"local","projectId":"old"}},
        "thread-project-membership-host-ids":{"t1":"local","remote":"ssh"},
        "thread-workspace-root-hints":{"ssh:t1":"/old", "remote":"/old"}
    }));
    let request = move_to(&["t1"], "/new");
    let result = apply_session_relocation(fixture.home(), &request, &fixture.backups()).unwrap();
    assert_eq!((result.moved, result.rollouts_rewritten), (1, 0));
    assert_eq!(
        fixture.state()["thread-project-assignments"]["t1"]["projectId"],
        "new"
    );
    assert!(
        plan_session_relocation(fixture.home(), &request)
            .unwrap()
            .items
            .is_empty()
    );
    let report =
        apply_session_relocation(fixture.home(), &remap("/old", "/other"), &fixture.backups())
            .unwrap();
    assert!(report.failures.is_empty());
    assert_eq!(
        fixture.state()["thread-workspace-root-hints"],
        json!({"ssh:t1":"/old", "remote":"/old"})
    );
}

const FIRST: &str = "11111111-1111-4111-8111-111111111111";
const MIDDLE: &str = "22222222-2222-4222-8222-222222222222";
const LEAF: &str = "33333333-3333-4333-8333-333333333333";

#[test]
fn relocation_rechecks_the_confirmed_rows_and_files_before_any_writes() {
    let f = Fixture::new();
    f.thread("t1", "/old", false, Some(&rollout_records("/old", "/old")));
    let request = remap("/old", "/new");
    let preview = plan_session_relocation(f.home(), &request).unwrap();
    assert_eq!(preview.items.len(), 1);
    let confirm =
        |token| apply_previewed_session_relocation(f.home(), &request, &f.backups(), token);
    f.thread(
        "t2",
        "/old/sub",
        false,
        Some(&rollout_records("/old/sub", "/old/sub")),
    );
    assert!(
        confirm(&preview.snapshot_sha256)
            .unwrap_err()
            .to_string()
            .contains("重新检查")
    );
    let renewed = plan_session_relocation(f.home(), &request).unwrap();
    assert_eq!(renewed.items.len(), 2);
    let path = f.rollout("t1");
    let original = fs::read_to_string(&path).unwrap();
    let modified = fs::metadata(&path).unwrap().modified().unwrap();
    // 等长覆盖后还原 mtime，单靠文件身份、长度和时间会漏掉这次变化。
    fs::write(&path, original.replace("openai", "custom")).unwrap();
    fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(modified)
        .unwrap();
    assert!(confirm(&renewed.snapshot_sha256).is_err());
    let renewed = plan_session_relocation(f.home(), &request).unwrap();
    fs::write(&path, format!("{original}\n")).unwrap();
    assert!(confirm(&renewed.snapshot_sha256).is_err());
    assert_eq!(f.cwd("t1"), "/old");
    assert_eq!(f.cwd("t2"), "/old/sub");
    assert_eq!(f.rollout_records("t2")[0]["payload"]["cwd"], "/old/sub");
    assert!(!f.backups().exists());
    let plan = plan_session_relocation(f.home(), &request).unwrap();
    assert_eq!(confirm(&plan.snapshot_sha256).unwrap().moved, 2);
}

#[test]
fn relocation_retries_only_the_remaining_global_hints_and_backup() {
    let f = Fixture::new();
    f.thread("t1", "/new", false, Some(&rollout_records("/new", "/new")));
    f.write_state(json!({"thread-workspace-root-hints": {"t1": "/old"}}));
    let backup = f.home().join(".codex-global-state.json.bak");
    fs::create_dir(&backup).unwrap();
    let request = remap("/old", "/new");
    let plan = plan_session_relocation(f.home(), &request).unwrap();
    assert!(plan.items.is_empty() && plan.project_roots.is_empty());
    assert_eq!(plan.global_hints, 1);
    let report =
        apply_previewed_session_relocation(f.home(), &request, &f.backups(), &plan.snapshot_sha256)
            .unwrap();
    assert_eq!(report.global_hints_updated, 1);
    assert_eq!(report.failures.len(), 1);
    assert!(!report.backup_updated);
    assert_eq!(f.state()["thread-workspace-root-hints"]["t1"], "/new");
    let main = fs::read(f.home().join(".codex-global-state.json")).unwrap();
    fs::remove_dir(&backup).unwrap();
    for stale in [false, true] {
        if stale {
            fs::write(&backup, b"{}").unwrap();
        }
        let plan = plan_session_relocation(f.home(), &request).unwrap();
        assert!(plan.backup_pending);
        assert_eq!(plan.global_hints, 0);
        let report = apply_previewed_session_relocation(
            f.home(),
            &request,
            &f.backups(),
            &plan.snapshot_sha256,
        )
        .unwrap();
        assert!(report.backup_updated && report.failures.is_empty());
        assert_eq!(fs::read(&backup).unwrap(), main);
        assert!(
            !plan_session_relocation(f.home(), &request)
                .unwrap()
                .backup_pending
        );
    }
}

#[test]
fn relocation_resolves_stale_archived_files_and_only_changes_structured_paths() {
    for request in [move_to(&[FIRST], "/new"), remap("/old", "/new")] {
        for stale_index in [true, false] {
            let f = Fixture::new();
            let mut records = rollout_records("/old", "/old/sub");
            let instruction = r"/old/src/demo.rs 里保留 \n 和 C:\example";
            records[0]["payload"]["base_instructions"]["text"] = json!(instruction);
            records[1]["payload"]["user_instructions"] = json!(instruction);
            records[1]["payload"]["sandbox_policy"] =
                json!({"writable_roots":["/old/cache"], "note":instruction});
            f.thread(
                FIRST,
                if stale_index { "/old" } else { "/new" },
                true,
                Some(&records),
            );
            let path = f
                .home()
                .join("archived_sessions")
                .join(format!("rollout-{FIRST}.jsonl.zst"));
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(
                &path,
                zstd::encode_all(fs::File::open(f.rollout(FIRST)).unwrap(), 1).unwrap(),
            )
            .unwrap();
            fs::remove_file(f.rollout(FIRST)).unwrap();
            let report = apply_session_relocation(f.home(), &request, &f.backups()).unwrap();
            assert!(report.failures.is_empty(), "{report:?}");
            assert_eq!(
                (
                    report.moved,
                    report.rollouts_missing,
                    report.rollouts_rewritten
                ),
                (1, 0, 1)
            );
            assert_eq!(f.cwd(FIRST), "/new");
            let stored: String = Connection::open(f.state_db())
                .unwrap()
                .query_row("SELECT rollout_path FROM threads", [], |row| row.get(0))
                .unwrap();
            assert_eq!(Path::new(&stored), path);
            let text = String::from_utf8(zstd::decode_all(fs::File::open(&path).unwrap()).unwrap())
                .unwrap();
            let rows = text
                .lines()
                .map(|line| serde_json::from_str::<Value>(line).unwrap())
                .collect::<Vec<_>>();
            assert_eq!(rows[0]["payload"]["cwd"], "/new");
            assert_eq!(
                rows[0]["payload"]["runtime_workspace_roots"],
                json!(["/new"])
            );
            assert_eq!(rows[0]["payload"]["base_instructions"]["text"], instruction);
            assert_eq!(rows[1]["payload"]["cwd"], "/new/sub");
            assert_eq!(rows[1]["payload"]["user_instructions"], instruction);
            assert_eq!(
                rows[1]["payload"]["sandbox_policy"]["writable_roots"],
                json!(["/new/cache"])
            );
            assert_eq!(rows[1]["payload"]["sandbox_policy"]["note"], instruction);
            assert!(
                plan_session_relocation(f.home(), &request)
                    .unwrap()
                    .items
                    .is_empty()
            );
        }
    }
}

#[test]
fn relocation_keeps_the_three_segment_history_and_rebases_each_inherited_prefix() {
    let meta = |ordinal, base| {
        let mut payload = json!({"id":FIRST,"cwd":"/old","history_mode":"paginated"});
        if let Some((id, end)) = base {
            payload["history_base"] =
                json!({"thread_id":id,"end_ordinal_exclusive":ordinal,"end_byte_offset":end});
        }
        format!(
            "{}\r\n",
            json!({"type":"session_meta","ordinal":ordinal,"payload":payload})
        )
    };
    let message = |ordinal, body| {
        format!(
            "{}\r\n",
            json!({
                "type":"response_item","ordinal":ordinal,
                "payload":{"type":"message","role":"user","content":[{"type":"input_text","text":body}]}
            })
        )
    };
    let target = "/a-longer-destination-for-rebased-history";
    for request in [move_to(&[FIRST], target), remap("/old", target)] {
        for compressed in [true, false] {
            let f = Fixture::new();
            f.thread(FIRST, "/old", false, None);
            fs::create_dir_all(f.home().join("sessions")).unwrap();
            let save = |id, data: &str| {
                let mut path = f.rollout(id);
                if compressed {
                    path.set_extension("jsonl.zst");
                    fs::write(&path, zstd::encode_all(data.as_bytes(), 1).unwrap()).unwrap();
                } else {
                    fs::write(&path, data).unwrap();
                }
                path
            };
            let first = meta(0, None) + &message(1, "FIRST");
            let middle = meta(2, Some((FIRST, first.len()))) + &message(3, "SECOND");
            let leaf = meta(4, Some((MIDDLE, middle.len()))) + &message(5, "CURRENT");
            let first_path = save(FIRST, &first);
            let middle_path = save(MIDDLE, &(middle + &message(4, "SUPERSEDED")));
            let leaf_path = save(LEAF, &leaf);
            let other = f.home().join("sqlite/codex-dev.db");
            fs::copy(f.state_db(), &other).unwrap();
            for (path, file, at) in [(&other, &first_path, 10), (&f.state_db(), &leaf_path, 20)] {
                let db = Connection::open(path).unwrap();
                db.execute("ALTER TABLE threads ADD COLUMN updated_at_ms INTEGER", [])
                    .unwrap();
                db.execute(
                    "UPDATE threads SET rollout_path=?1, updated_at_ms=?2",
                    (file.to_str().unwrap(), at),
                )
                .unwrap();
            }
            let report = apply_session_relocation(f.home(), &request, &f.backups()).unwrap();
            assert!(report.failures.is_empty(), "{report:?}");
            assert_eq!((report.moved, report.rollouts_rewritten), (1, 3));
            for path in [&first_path, &middle_path, &leaf_path] {
                let header = codex_plus_core::rollout_history::header(path)
                    .unwrap()
                    .unwrap();
                assert_eq!(header.cwd.as_deref(), Some(target));
            }
            let session = codex_plus_core::models::SessionRef::new(FIRST, "test").unwrap();
            let result = codex_plus_data::markdown::export_markdown_in_home(
                [other, f.state_db()],
                &session,
                Some(f.home()),
            );
            let output = result
                .markdown
                .unwrap_or_else(|| panic!("{}", result.message));
            assert!(
                output.contains("FIRST") && output.contains("SECOND") && output.contains("CURRENT"),
                "{output}"
            );
            assert!(!output.contains("SUPERSEDED"));
        }
    }
}

#[test]
fn relocation_rejects_a_bad_second_copy_before_replacing_any_file() {
    for request in [move_to(&[FIRST], "/new"), remap("/old", "/new")] {
        for foreign in [true, false] {
            let f = Fixture::new();
            f.thread(FIRST, "/old", false, Some(&rollout_records("/old", "/old")));
            let original = fs::read(f.rollout(FIRST)).unwrap();
            let other = f.home().join("sqlite/codex-dev.db");
            fs::copy(f.state_db(), &other).unwrap();
            let path = f.rollout(MIDDLE).with_extension("jsonl.zst");
            let mut data = String::from_utf8(original.clone()).unwrap();
            if foreign {
                data = data.replace(FIRST, MIDDLE);
            }
            let mut encoded = zstd::encode_all(data.as_bytes(), 1).unwrap();
            if !foreign {
                encoded.pop();
            }
            fs::write(&path, &encoded).unwrap();
            Connection::open(f.state_db())
                .unwrap()
                .execute(
                    "UPDATE threads SET rollout_path=?1",
                    [path.to_str().unwrap()],
                )
                .unwrap();
            let plan = plan_session_relocation(f.home(), &request).unwrap();
            assert_eq!(plan.items.len(), 1);
            let report = apply_previewed_session_relocation(
                f.home(),
                &request,
                &f.backups(),
                &plan.snapshot_sha256,
            )
            .unwrap();
            assert_eq!(
                (
                    report.moved,
                    report.rollouts_rewritten,
                    report.failures.len()
                ),
                (0, 0, 1),
                "{report:?}"
            );
            assert_eq!(fs::read(f.rollout(FIRST)).unwrap(), original);
            assert_eq!(fs::read(&path).unwrap(), encoded);
            assert_eq!(f.cwd(FIRST), "/old");
            assert_eq!(f.catalog_cwd(FIRST), "/old");
            let cwd: String = Connection::open(other)
                .unwrap()
                .query_row("SELECT cwd FROM threads", [], |row| row.get(0))
                .unwrap();
            assert_eq!(cwd, "/old");
        }
    }
}

#[test]
fn relocation_keeps_the_source_when_a_writer_is_active_or_history_fields_are_invalid() {
    for fault in ["writer", "foreign", "late", "invalid"] {
        let f = Fixture::new();
        f.thread(FIRST, "/old", false, Some(&rollout_records("/old", "/old")));
        let path = f.rollout(FIRST);
        let writer = if fault == "writer" {
            let locks = f.home().join("thread-writer-locks");
            fs::create_dir(&locks).unwrap();
            fs::File::create(locks.join(".coordination.lock")).unwrap();
            let busy = fs::File::create(locks.join(format!("{FIRST}.lock"))).unwrap();
            busy.try_lock().unwrap();
            Some(busy)
        } else {
            let mut rows = f.rollout_records(FIRST);
            match fault {
                "foreign" => {
                    rows.push(json!({"type":"session_meta","payload":{"id":MIDDLE,"cwd":"/old"}}))
                }
                "late" => rows.push(json!({"type":"session_meta","payload":{"id":FIRST,
                    "history_base":{"thread_id":MIDDLE,"end_byte_offset":42}}})),
                _ => {
                    rows[0]["payload"]["history_base"] = json!({"thread_id":MIDDLE,
                    "end_ordinal_exclusive":2,"end_byte_offset":"invalid"})
                }
            }
            fs::write(
                &path,
                rows.iter()
                    .map(|row| format!("{row}\n"))
                    .collect::<String>(),
            )
            .unwrap();
            None
        };
        let original = fs::read(&path).unwrap();
        let request = remap("/old", "/new");
        let report = apply_session_relocation(f.home(), &request, &f.backups()).unwrap();
        assert_eq!(
            (
                report.moved,
                report.rollouts_rewritten,
                report.failures.len()
            ),
            (0, 0, 1),
            "{fault}: {report:?}"
        );
        assert_eq!(fs::read(&path).unwrap(), original);
        assert_eq!(f.cwd(FIRST), "/old");
        assert_eq!(f.catalog_cwd(FIRST), "/old");
        if let Some(writer) = writer {
            drop(writer);
            assert_eq!(
                apply_session_relocation(f.home(), &request, &f.backups())
                    .unwrap()
                    .moved,
                1
            );
        }
    }
}

#[test]
fn project_relocation_leaves_the_original_project_available_for_a_root_only_retry() {
    let f = Fixture::new();
    f.thread("t1", "/old", false, Some(&rollout_records("/old", "/old")));
    f.write_state(json!({"local-projects":{"p":{"rootPaths":["/old"]}}}));
    let db = Connection::open(f.state_db()).unwrap();
    db.execute_batch(
        "INSERT INTO project_roots VALUES('p', 0, '/old');
         CREATE TRIGGER restore_root AFTER UPDATE OF path ON project_roots
         WHEN NEW.path='/new' BEGIN UPDATE project_roots SET path=OLD.path; END;",
    )
    .unwrap();
    let request = remap("/old", "/new");
    let report = apply_session_relocation(f.home(), &request, &f.backups()).unwrap();
    assert_eq!((report.moved, report.failures.len()), (1, 1), "{report:?}");
    assert_eq!(
        f.state()["local-projects"]["p"]["rootPaths"],
        json!(["/old"])
    );
    db.execute_batch("DROP TRIGGER restore_root").unwrap();
    let plan = plan_session_relocation(f.home(), &request).unwrap();
    assert!(plan.items.is_empty());
    assert_eq!(plan.project_roots.len(), 1);
    let retry =
        apply_previewed_session_relocation(f.home(), &request, &f.backups(), &plan.snapshot_sha256)
            .unwrap();
    assert!(retry.failures.is_empty(), "{retry:?}");
    assert_eq!(retry.project_roots_updated, 2);
    assert_eq!(
        f.state()["local-projects"]["p"]["rootPaths"],
        json!(["/new"])
    );
}
