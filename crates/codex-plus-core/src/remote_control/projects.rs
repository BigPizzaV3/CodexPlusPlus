//! 会话所属的 Codex 项目。Codex 侧栏按项目列会话，项目有自己的名字（`project/list`）；
//! 会话归哪个项目记在桌面端的状态库里（`thread-project-assignments`），没记的按工作目录落在哪个项目目录下算。
//! 无项目的会话各有一个工作目录（如 `<根>/<日期>/new-chat`），被挪进项目后工作目录不变，
//! 所以只看目录既对不上名字，也归不进项目。
//!
//! 桌面端的状态库是它的内部数据：这里只读两个键，读不到或格式变了就当没有归属，会话照旧按工作目录分组。

use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde_json::{Value, json};

const GLOBAL_STATE_FILE: &str = ".codex-global-state.sqlite";
/// 桌面端把会话归到项目时记在这里：会话 ID → `{ projectKind, projectId }`，项目 ID 是桌面端自己的那一套。
const ASSIGNMENTS_KEY: &str = "thread-project-assignments";
/// 桌面端的项目表：项目 ID → `{ name, rootPaths, … }`。归属里的项目 ID 靠它找到项目目录。
const LOCAL_PROJECTS_KEY: &str = "local-projects";

pub(super) struct Project {
    id: String,
    name: String,
    /// 项目目录，原样保留；第一个用来在该项目里新建会话。
    roots: Vec<String>,
    /// 与 `roots` 一一对应，[`normalize`] 过，用来比较。
    keys: Vec<String>,
}

/// 路径统一成正斜杠、去掉结尾分隔符；Windows 不分大小写。
fn normalize(path: &str) -> String {
    let path = path.replace('\\', "/").trim_end_matches('/').to_owned();
    if cfg!(windows) {
        path.to_lowercase()
    } else {
        path
    }
}

/// `inner` 是否在 `root` 目录之下（含就是它本身）。两边都要先 [`normalize`]。
fn within(root: &str, inner: &str) -> bool {
    !root.is_empty()
        && (inner == root || inner.strip_prefix(root).is_some_and(|rest| rest.starts_with('/')))
}

/// Codex 本机的项目目录（`project/list`）。
#[derive(Default)]
pub(super) struct Catalog {
    projects: Vec<Project>,
}

impl Catalog {
    pub(super) fn new(list: Vec<Value>) -> Self {
        let projects = list
            .into_iter()
            .filter_map(|item| {
                let id = item["id"].as_str()?.trim();
                let roots: Vec<String> = item["roots"]
                    .as_array()?
                    .iter()
                    .filter_map(|root| root["path"].as_str())
                    .filter(|path| !path.trim().is_empty())
                    .map(str::to_owned)
                    .collect();
                if id.is_empty() || roots.is_empty() {
                    return None;
                }
                let keys = roots.iter().map(|root| normalize(root)).collect();
                Some(Project {
                    id: id.to_owned(),
                    name: item["name"].as_str().unwrap_or_default().trim().to_owned(),
                    roots,
                    keys,
                })
            })
            .collect();
        Self { projects }
    }

    /// 会话所属的项目。Codex 自己记了归属（`project_id`）的最准，其次是桌面端记的归属
    /// （`assigned_roots` 是那个项目的目录），都没有就看工作目录在哪个项目目录下。对不上返回 `None`。
    pub(super) fn assigned_to<'a>(
        &'a self,
        project_id: Option<&str>,
        cwd: Option<&str>,
        assigned_roots: Option<&[String]>,
    ) -> Option<&'a Project> {
        project_id
            .and_then(|id| self.projects.iter().find(|project| project.id == id))
            .or_else(|| {
                let roots = assigned_roots?;
                self.projects
                    .iter()
                    .find(|project| roots.iter().any(|root| project.keys.contains(&normalize(root))))
            })
            .or_else(|| {
                let cwd = normalize(cwd?);
                // 项目目录可以互相嵌套：归到最里层的那个，和列表顺序无关。
                self.projects
                    .iter()
                    .flat_map(|project| project.keys.iter().map(move |root| (root, project)))
                    .filter(|(root, _)| within(root, &cwd))
                    .max_by_key(|(root, _)| root.len())
                    .map(|(_, project)| project)
            })
    }
}

impl Project {
    /// 给网页看的项目：ID、名字和新建会话用的目录。
    pub(super) fn describe(&self) -> Value {
        json!({ "id": self.id, "name": self.name, "cwd": self.roots[0] })
    }
}

/// 桌面端状态库 `settings` 表里全局作用域的一个键，按 JSON 读出来。
fn setting(db: &Connection, key: &str) -> Option<Value> {
    let text: Option<String> = db
        .query_row(
            "SELECT value FROM settings WHERE scope = 'global' AND key = ?1",
            [key],
            |row| row.get(0),
        )
        .optional()
        .ok()?;
    serde_json::from_str(&text?).ok()
}

/// 桌面端记下的会话归属，换成项目目录：会话 ID → 项目目录。
/// 桌面端的项目 ID 和 `project/list` 的不是一套，靠目录对上。
pub(super) fn assigned_roots(home: &Path) -> HashMap<String, Vec<String>> {
    let Ok(db) = Connection::open_with_flags(home.join(GLOBAL_STATE_FILE), OpenFlags::SQLITE_OPEN_READ_ONLY) else {
        return HashMap::new();
    };
    // 桌面端正写着时稍等一下；等不到就当没有归属，不耽误列会话。
    let _ = db.busy_timeout(Duration::from_millis(200));
    let (Some(assignments), Some(projects)) = (setting(&db, ASSIGNMENTS_KEY), setting(&db, LOCAL_PROJECTS_KEY)) else {
        return HashMap::new();
    };
    let mut roots = HashMap::new();
    for (thread_id, assignment) in assignments.as_object().into_iter().flatten() {
        if assignment["projectKind"] != "local" {
            continue;
        }
        let Some(project) = assignment["projectId"].as_str().and_then(|id| projects.get(id)) else {
            continue;
        };
        let paths: Vec<String> = project["rootPaths"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|path| path.as_str())
            .map(str::to_owned)
            .collect();
        if !paths.is_empty() {
            roots.insert(thread_id.clone(), paths);
        }
    }
    roots
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `project/list` 的一页。
    fn catalog() -> Catalog {
        Catalog::new(vec![
            json!({"id":"p-ielts","name":"雅思学习项目文档","roots":[{"path":"E:\\data\\文档\\项目\\雅思"}]}),
            json!({"id":"p-lxq","name":"lxq云门户","roots":[{"path":"E:\\code\\java\\lxq\\personal-microservices"}]}),
            json!({"id":"","name":"没有 ID","roots":[{"path":"E:\\nowhere"}]}),
            json!({"id":"p-orphan","name":"没有目录"}),
        ])
    }

    #[test]
    fn normalize_unifies_separators_and_case_on_windows() {
        assert_eq!(normalize("E:\\code\\demo\\"), if cfg!(windows) { "e:/code/demo" } else { "E:/code/demo" });
        assert_eq!(normalize("/home/me/demo/"), "/home/me/demo");
        assert_eq!(normalize("C:\\"), if cfg!(windows) { "c:" } else { "C:" });
    }

    #[test]
    fn within_follows_directory_boundaries() {
        assert!(within("/home/me/demo", "/home/me/demo"));
        assert!(within("/home/me/demo", "/home/me/demo/src/main.rs"));
        assert!(!within("/home/me/demo", "/home/me/demo-v2/src"), "同名前缀的另一个目录不算");
        assert!(!within("", "/home/me/demo"), "空目录不包含任何路径");
        assert!(within("c:", "c:/users/me"), "盘符根目录");
    }

    #[test]
    fn catalog_keeps_only_locatable_projects() {
        let catalog = catalog();
        let ids: Vec<&str> = catalog.projects.iter().map(|project| project.id.as_str()).collect();
        assert_eq!(ids, ["p-ielts", "p-lxq"], "没有 ID 或没有目录的项目用不上");
        assert_eq!(catalog.projects[0].keys, [if cfg!(windows) { "e:/data/文档/项目/雅思" } else { "E:/data/文档/项目/雅思" }]);
    }

    #[test]
    fn assignment_beats_working_directory_and_native_project_id_beats_both() {
        let catalog = catalog();
        let describe = |project_id: Option<&str>, cwd: Option<&str>, assigned: Option<&[String]>| {
            catalog.assigned_to(project_id, cwd, assigned).map(Project::describe)
        };
        let ielts = json!({"id":"p-ielts","name":"雅思学习项目文档","cwd":"E:\\data\\文档\\项目\\雅思"});
        let lxq = json!({"id":"p-lxq","name":"lxq云门户","cwd":"E:\\code\\java\\lxq\\personal-microservices"});

        // 工作目录在项目目录下：分隔符、结尾分隔符不同的写法也要对上。
        assert_eq!(describe(None, Some("E:/data/文档/项目/雅思/"), None).unwrap(), ielts);
        assert_eq!(describe(None, Some("E:\\code\\java\\lxq\\personal-microservices\\apps\\web"), None).unwrap(), lxq);
        assert_eq!(describe(None, Some("E:\\data\\ai\\codex\\2026-12-25\\new-chat"), None), None, "不在任何项目目录下");
        assert_eq!(describe(None, None, None), None);
        if cfg!(windows) {
            assert_eq!(describe(None, Some("e:\\DATA\\文档\\项目\\雅思"), None).unwrap(), ielts, "Windows 不分大小写");
        }

        // 被挪进项目的无项目会话：工作目录不在项目目录下，靠桌面端记的归属。
        let moved: Vec<String> = vec!["E:\\data\\文档\\项目\\雅思".to_owned()];
        assert_eq!(describe(None, Some("E:\\data\\ai\\codex\\2026-12-25\\new-chat"), Some(&moved)).unwrap(), ielts);
        // 归属对不上项目目录时，仍按工作目录算。
        let unknown: Vec<String> = vec!["E:\\gone".to_owned()];
        assert_eq!(describe(None, Some("E:\\code\\java\\lxq\\personal-microservices"), Some(&unknown)).unwrap(), lxq);
        assert_eq!(describe(None, Some("E:\\data\\ai\\codex\\2026-12-25\\new-chat"), Some(&unknown)), None);

        // Codex 自己记了归属的最准，压过另外两条。
        assert_eq!(describe(Some("p-lxq"), Some("E:\\data\\文档\\项目\\雅思"), Some(&moved)).unwrap(), lxq);
        assert_eq!(
            describe(Some("p-missing"), Some("E:\\data\\文档\\项目\\雅思"), None).unwrap(),
            ielts,
            "对不上的归属不挡住按工作目录匹配"
        );
    }

    #[test]
    fn nested_projects_use_the_innermost_one_in_any_order() {
        let outer = json!({"id":"outer","name":"外层","roots":[{"path":"/home/me/mono"}]});
        let inner = json!({"id":"inner","name":"里层","roots":[{"path":"/home/me/mono/apps/web"}]});
        for list in [vec![outer.clone(), inner.clone()], vec![inner, outer]] {
            let catalog = Catalog::new(list);
            let id = |cwd: &str| catalog.assigned_to(None, Some(cwd), None).map(|project| project.id.clone());
            assert_eq!(id("/home/me/mono/apps/web/src").as_deref(), Some("inner"));
            assert_eq!(id("/home/me/mono/apps/api").as_deref(), Some("outer"));
            assert_eq!(id("/home/me/other"), None);
        }
    }

    #[test]
    fn assigned_roots_reads_desktop_assignments_and_tolerates_a_missing_or_foreign_state() {
        let home = tempfile::tempdir().unwrap();
        assert!(assigned_roots(home.path()).is_empty(), "全新安装没有状态库");

        let db = Connection::open(home.path().join(GLOBAL_STATE_FILE)).unwrap();
        db.execute_batch(
            "CREATE TABLE settings (scope TEXT NOT NULL, key TEXT NOT NULL, value TEXT NOT NULL, PRIMARY KEY (scope, key)) WITHOUT ROWID",
        )
        .unwrap();
        let put = |key: &str, value: &str| {
            db.execute("INSERT INTO settings (scope, key, value) VALUES ('global', ?1, ?2)", [key, value]).unwrap();
        };
        put(
            LOCAL_PROJECTS_KEY,
            r#"{"legacy-ielts":{"id":"legacy-ielts","name":"雅思学习项目文档","rootPaths":["E:\\data\\文档\\项目\\雅思"]},
                "legacy-empty":{"id":"legacy-empty","name":"没有目录","rootPaths":[]}}"#,
        );
        put(
            ASSIGNMENTS_KEY,
            r#"{"t-in-root":{"projectKind":"local","projectId":"legacy-ielts"},
                "t-moved":{"projectKind":"local","projectId":"legacy-ielts"},
                "t-no-roots":{"projectKind":"local","projectId":"legacy-empty"},
                "t-unknown":{"projectKind":"local","projectId":"legacy-gone"},
                "t-remote":{"projectKind":"remote","projectId":"legacy-ielts"}}"#,
        );
        put("unrelated", "not json");
        let roots = assigned_roots(home.path());
        assert_eq!(roots.len(), 2);
        assert_eq!(roots["t-moved"], ["E:\\data\\文档\\项目\\雅思"], "会话 ID → 项目的根目录");
        assert!(roots.contains_key("t-in-root"));
        assert!(!roots.contains_key("t-remote"), "只认本机项目");
        assert!(!roots.contains_key("t-unknown"), "项目已不在项目表里");

        // 只有归属、没有项目表（旧版桌面端）：对不出目录，当没有归属。
        db.execute("DELETE FROM settings WHERE key = ?1", [LOCAL_PROJECTS_KEY]).unwrap();
        assert!(assigned_roots(home.path()).is_empty());
    }
}
