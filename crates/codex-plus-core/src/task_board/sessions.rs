//! 选择器和状态汇总共用当前实例的只读索引。只在打开选择器时扫描搜索字段。
use super::{IDLE, MAX_TITLE_CHARS, RunState, Task, TaskRun, Turn, read_run_state, task_marker_id};
use anyhow::{Context, Result, bail};
use rusqlite::{Connection, params_from_iter};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    path::Path,
    sync::{Mutex, OnceLock},
};

pub(super) fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
}

struct Index {
    db: Connection,
    columns: HashSet<String>,
}

impl Index {
    // 库迁移后旧文件可能仍能打开。取活动时间最新的一份，不合并已删除的旧记录。
    fn open(home: &Path) -> Result<Self> {
        let mut best = None;
        for path in crate::codex_sqlite::codex_session_db_paths_from_home(home) {
            if !path.is_file() {
                continue;
            }
            let Ok(db) = crate::extension_history::open_readonly(&path) else {
                continue;
            };
            let Ok(columns) = crate::extension_history::table_columns(&db) else {
                continue;
            };
            let index = Self { db, columns };
            if !index.has("id") || !index.has("rollout_path") {
                continue;
            }
            let sql = format!("SELECT MAX({}) FROM threads", index.clock(false));
            let Ok(time) = index.db.query_row(&sql, [], |row| row.get::<_, Option<i64>>(0)) else {
                continue;
            };
            if best.as_ref().is_none_or(|(previous, _)| time > *previous) {
                best = Some((time, index));
            }
        }
        best.map(|(_, index)| index).context("当前实例的会话索引不可用")
    }

    fn has(&self, field: &str) -> bool {
        self.columns.contains(field)
    }

    fn clock(&self, recent: bool) -> String {
        let mut expr = Vec::new();
        for key in [
            "recency_at_ms",
            "recency_at",
            "updated_at_ms",
            "updated_at",
            "created_at_ms",
            "created_at",
        ] {
            if (!recent && key.starts_with("recency")) || !self.has(key) {
                continue;
            }
            expr.push(if key.ends_with("_ms") {
                format!("NULLIF({key},0)")
            } else {
                format!("CASE WHEN {key} >= 100000000000 THEN {key} ELSE NULLIF({key},0)*1000 END")
            });
        }
        if expr.is_empty() {
            return "0".into();
        }
        format!("COALESCE({},0)", expr.join(","))
    }

    fn rows(&self, home: &Path, filter: &str, ids: &[&str], mut visit: impl FnMut(Thread)) -> Result<()> {
        let fields = ["name", "title", "preview", "first_user_message", "cwd", "source"]
            .map(|f| if self.has(f) { f } else { "NULL" })
            .join(",");
        let sql = format!(
            "SELECT id,rollout_path,{fields},{} FROM threads WHERE {filter}",
            self.clock(true)
        );
        let mut stmt = self.db.prepare(&sql)?;
        let mut rows = stmt.query(params_from_iter(ids))?;
        static NAMES: OnceLock<Mutex<crate::session_names::ThreadNameCache>> = OnceLock::new();
        let mut names = NAMES
            .get_or_init(Default::default)
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let sidebar = names.names(&home.join("session_index.jsonl"));
        while let Some(row) = rows.next()? {
            let text = |i: usize| row.get::<_, Option<String>>(i).ok().flatten().unwrap_or_default();
            let id = text(0);
            if !valid_id(&id) {
                continue;
            }
            let source = text(7);
            if source.trim_start().starts_with('{')
                && serde_json::from_str::<Value>(&source)
                    .ok()
                    .is_some_and(|v| v.get("subagent").is_some())
            {
                continue;
            }
            let fields = [
                text(2),
                sidebar.get(&id).cloned().unwrap_or_default(),
                text(3),
                text(4),
                text(5),
            ];
            let title = fields
                .iter()
                .map(|v| v.trim())
                .find(|v| !v.is_empty())
                .unwrap_or(&id)
                .lines()
                .next()
                .unwrap_or("")
                .chars()
                .take(MAX_TITLE_CHARS)
                .collect();
            visit(Thread {
                item: Item {
                    id,
                    title,
                    cwd: text(6),
                    updated_at: row.get(8)?,
                },
                fields,
                rollout: text(1),
            });
        }
        Ok(())
    }

    fn active(&self) -> &'static str {
        if self.has("archived") {
            "COALESCE(archived,0)=0"
        } else {
            "1"
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Item {
    id: String,
    title: String,
    cwd: String,
    updated_at: i64,
}

struct Thread {
    item: Item,
    fields: [String; 5],
    rollout: String,
}

fn fold(value: &str) -> String {
    value
        .chars()
        .map(|c| match c {
            '！'..='～' => char::from_u32(c as u32 - 0xfee0).unwrap_or(c),
            _ => c,
        })
        .flat_map(char::to_lowercase)
        .collect()
}

fn score(row: &Thread, terms: &[String]) -> Option<usize> {
    if terms.is_empty() {
        return Some(0);
    }
    let fields: Vec<_> = row
        .fields
        .iter()
        .chain([&row.item.cwd, &row.item.id])
        .map(|s| fold(s))
        .collect();
    terms
        .iter()
        .map(|term| {
            fields
                .iter()
                .enumerate()
                .filter_map(|(i, field)| {
                    let mut chars = field.chars();
                    let cost = if field == term {
                        0
                    } else if field.contains(term) {
                        1
                    } else if term.chars().all(|c| chars.any(|f| f == c)) {
                        4
                    } else {
                        return None;
                    };
                    Some(cost + if i > 2 { 2 } else { 0 })
                })
                .min()
        })
        .sum()
}

// 同一轮翻页复用排序快照，避免其他会话刚更新造成漏行 / 重复。只缓存可展示的字段。
struct Search {
    home: std::path::PathBuf,
    token: String,
    created: std::time::Instant,
    items: Vec<Item>,
}

impl Search {
    fn page(&self, args: &Value) -> Value {
        const PAGE: usize = 20;
        let total = self.items.len();
        let pages = total.div_ceil(PAGE).max(1);
        let page = args["page"].as_u64().unwrap_or(1).clamp(1, pages as u64) as usize;
        let items = &self.items[(page - 1) * PAGE..total.min(page * PAGE)];
        json!({"total":total, "pages":pages, "page":page, "items":items, "token":self.token})
    }
}

pub(super) fn search(home: &Path, args: &Value) -> Result<Value> {
    static LAST: Mutex<Option<Search>> = Mutex::new(None);
    let cache = || LAST.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(token) = args["token"].as_str()
        && let Some(last) = cache().as_ref()
        && last.home == home
        && last.token == token
        && last.created.elapsed().as_secs() < 120
    {
        return Ok(last.page(args));
    }
    let query = args["query"].as_str().unwrap_or("").trim();
    if query.chars().count() > 256 {
        bail!("搜索词过长");
    }
    let terms: Vec<_> = query.split_whitespace().map(fold).collect();
    let index = Index::open(home)?;
    let mut matches = Vec::new();
    index.rows(home, index.active(), &[], |row| {
        if let Some(cost) = score(&row, &terms) {
            matches.push((cost, row.item));
        }
    })?;
    matches.sort_unstable_by(|(a, x), (b, y)| a.cmp(b).then(y.updated_at.cmp(&x.updated_at)).then(y.id.cmp(&x.id)));
    let result = Search {
        home: home.to_owned(),
        token: uuid::Uuid::new_v4().to_string(),
        created: std::time::Instant::now(),
        items: matches.into_iter().map(|(_, item)| item).collect(),
    };
    let page = result.page(args);
    *cache() = Some(result);
    Ok(page)
}

pub(super) fn project_id(home: &Path, root: &str) -> Option<String> {
    let index = Index::open(home).ok()?;
    let mut stmt = index
        .db
        .prepare("SELECT DISTINCT project_id FROM project_roots WHERE path=?1 LIMIT 2")
        .ok()?;
    let mut rows = stmt.query([root]).ok()?;
    let id: String = rows.next().ok()??.get(0).ok()?;
    (rows.next().ok()?.is_none() && !id.is_empty()).then_some(id)
}

fn with_ids(index: &Index, home: &Path, ids: &[&str], active: bool, mut visit: impl FnMut(Thread)) -> Result<()> {
    for chunk in ids.chunks(400) {
        let filter = format!(
            "{} AND id IN ({})",
            if active { index.active() } else { "1" },
            vec!["?"; chunk.len()].join(",")
        );
        index.rows(home, &filter, chunk, &mut visit)?;
    }
    Ok(())
}

pub(super) fn check_links(home: &Path, task_id: u64, ids: &[String]) -> Result<()> {
    let index = Index::open(home)?;
    let mut found = HashSet::new();
    let keys: Vec<_> = ids.iter().map(String::as_str).collect();
    with_ids(&index, home, &keys, true, |row| {
        if task_marker_id(&row.fields[4]) != Some(task_id) {
            found.insert(row.item.id);
        }
    })?;
    if keys.iter().any(|id| !found.contains(*id)) {
        bail!("会话已关联、已归档或不可用，请刷新后重试");
    }
    Ok(())
}

fn verified_turn(home: &Path, row: &Thread, owners: &crate::rollout_history::RegistrationIndex) -> Result<Turn> {
    let Some(path) = crate::rollout_history::recorded_path(Some(home), &row.rollout)? else {
        return Ok(IDLE);
    };
    owners.verify(home, &row.item.id, &path)?;
    read_run_state(&path, Some(&row.item.id))
}

// 手动关联与 [T-N] 共用一份事件结果；同一个会话可以属于多个任务。
// 找不到的手动关联保留占位，不能让剩余会话把任务误推到待验收。
pub(super) fn runs(home: &Path, tasks: Option<&[Task]>) -> Result<Vec<TaskRun>> {
    let index = Index::open(home)?;
    let owners = crate::extension_history::registration_index(home)?;
    let mut manual: HashMap<&str, Vec<u64>> = HashMap::new();
    let mut runs = Vec::new();
    for task in tasks.unwrap_or_default() {
        for id in task.linked_threads.keys() {
            manual.entry(id).or_default().push(task.id);
        }
    }
    let mut append = |row: Thread, task_ids: Vec<u64>| {
        let (state, started_at, finished_at, last_message) = verified_turn(home, &row, &owners)
            .unwrap_or((RunState::Unverified, None, None, None));
        for task_id in task_ids {
            runs.push(TaskRun {
                task_id,
                thread_id: row.item.id.clone(),
                title: row.item.title.clone(),
                cwd: row.item.cwd.clone(),
                state,
                updated_at: row.item.updated_at,
                started_at,
                finished_at,
                last_message: last_message.clone(),
            });
        }
    };
    if index.has("first_user_message") {
        let filter = format!(
            "{} AND instr(first_user_message,'[T-')>0 ORDER BY {} DESC",
            index.active(),
            index.clock(true)
        );
        index.rows(home, &filter, &[], |row| {
            let Some(id) = task_marker_id(&row.fields[4]) else {
                return;
            };
            if tasks.is_some_and(|tasks| !tasks.iter().any(|task| task.id == id)) {
                return;
            }
            let mut ids = manual.remove(row.item.id.as_str()).unwrap_or_default();
            if !ids.contains(&id) {
                ids.push(id);
            }
            append(row, ids);
        })?;
    }
    let keys: Vec<_> = manual.keys().copied().collect();
    with_ids(&index, home, &keys, false, |row| {
        if let Some(ids) = manual.remove(row.item.id.as_str()) {
            append(row, ids);
        }
    })?;
    for (id, ids) in manual {
        for task_id in ids {
            runs.push(TaskRun {
                task_id,
                thread_id: id.into(),
                title: format!("会话不可用 · {id}"),
                cwd: String::new(),
                state: RunState::Idle,
                updated_at: 0,
                started_at: None,
                finished_at: None,
                last_message: None,
            });
        }
    }
    runs.sort_by(|a, b| b.updated_at.cmp(&a.updated_at).then(a.thread_id.cmp(&b.thread_id)));
    Ok(runs)
}
