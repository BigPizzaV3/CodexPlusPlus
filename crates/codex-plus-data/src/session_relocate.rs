//! 会话目录重定位（#1085）：项目文件夹挪了位置之后，把会话记录的工作目录改到新位置。
//!
//! 两种用法共用一套流程：
//! - 目录重映射：旧目录（含子目录）下的全部会话整体搬到新目录，Codex 里的项目根路径一起改；
//! - 批量移动：选中的会话改到指定目录，目标目录是某个 Codex 项目的根时归到这个项目下。
//!
//! 一个会话的工作目录记在三处，必须一起改，否则列表上看着对了、恢复时仍用旧目录：
//! 会话库 `threads.cwd`、侧边栏目录库 `local_thread_catalog.cwd`、
//! rollout 里 `session_meta` / `turn_context` 记录中的路径（工作目录、工作区根、沙箱可写目录）。
//!
//! 用 [`plan_session_relocation`] 预览，再用 [`apply_previewed_session_relocation`] 校验清单并执行。
//! 调用方要保证 Codex 桌面端已退出：它运行时会用内存里的状态覆盖全局状态文件，
//! 正在写的 rollout 也不能被替换。

mod files;

use crate::provider_sync::{global_state_snapshot, local_catalog_host_filter, local_catalog_scope};
use crate::rollout;
use crate::storage::thread_updated_at_expression;
use anyhow::Context;
use codex_plus_core::session_retention_guard::SessionWriterLocks;
use files::{RolloutDirectory, RolloutPlan};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

const GLOBAL_STATE_FILE: &str = ".codex-global-state.json";
const GLOBAL_STATE_BACKUP_FILE: &str = ".codex-global-state.json.bak";
/// 路径不会这么长；更长的字符串（提示词正文等）直接跳过，不做路径比较。
const MAX_PATH_TEXT_BYTES: usize = 4096;
/// 记着「会话 → 路径」的全局状态表；新版 Codex 的键名带账号后缀。
pub(crate) const THREAD_PATH_MAPS: [&str; 2] = [
    "thread-workspace-root-hints",
    "thread-projectless-output-directories",
];
const THREAD_ROOT_HINTS: &str = "thread-workspace-root-hints";
/// 旧版 Codex 直接存工作区根路径的几个列表。
const WORKSPACE_ROOT_LISTS: [&str; 3] = [
    "electron-saved-workspace-roots",
    "active-workspace-roots",
    "project-order",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum SessionRelocationRequest {
    /// 旧目录及其子目录下的全部会话搬到新目录。
    #[serde(rename_all = "camelCase")]
    Remap { from: String, to: String },
    /// 选中的会话改到指定目录。
    #[serde(rename_all = "camelCase")]
    Move { thread_ids: Vec<String>, to: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionRelocationItem {
    pub thread_id: String,
    pub title: String,
    pub old_cwd: String,
    pub new_cwd: String,
    pub archived: bool,
    #[serde(skip)]
    copies: Vec<ThreadRow>,
    #[serde(skip)]
    catalog: Vec<CatalogRow>,
    /// rollout 里的路径按这个前缀映射改写。
    #[serde(skip)]
    mapping: PathMapping,
    #[serde(skip)]
    rollouts: Result<RolloutPlan, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionRelocationRoot {
    pub old_path: String,
    pub new_path: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionRelocationPlan {
    pub items: Vec<SessionRelocationItem>,
    pub snapshot_sha256: String,
    pub global_hints: usize,
    pub backup_pending: bool,
    #[serde(skip)]
    database_roots: Vec<(PathBuf, Vec<String>)>,
    /// 目录重映射时会跟着改的 Codex 项目根路径。
    pub project_roots: Vec<SessionRelocationRoot>,
    /// 批量移动时目标目录对应的 Codex 项目名：会话会归到它下面；没有对应项目时为空。
    pub target_project: Option<String>,
    /// 没有处理的会话及原因。
    pub skipped: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionRelocationReport {
    /// 会话库里已改到新目录的会话数。
    pub moved: usize,
    pub rollouts_rewritten: usize,
    /// 找不到 rollout 文件、只改了索引的会话数。
    pub rollouts_missing: usize,
    pub project_roots_updated: usize,
    pub global_hints_updated: usize,
    pub backup_updated: bool,
    pub failures: Vec<String>,
    pub skipped: Vec<String>,
    pub backup_dir: Option<String>,
}

/// 「`from` 及其下的路径换到 `to` 下」。比较时统一分隔符、忽略末尾斜杠，
/// Windows 盘符和 UNC 路径不分大小写；换出来的路径沿用 `to` 的分隔符。
#[derive(Debug, Clone, PartialEq, Eq)]
struct PathMapping {
    from_key: String,
    to_root: String,
    backslash: bool,
}

/// 目标目录写进各处时的写法：去掉首尾空白和末尾的分隔符，其余原样。
fn directory_text(path: &str) -> &str {
    path.trim().trim_end_matches(['/', '\\'])
}

impl PathMapping {
    fn new(from: &str, to: &str) -> Self {
        Self {
            from_key: comparable_path(from),
            to_root: directory_text(to).to_string(),
            backslash: to.contains('\\') && !to.contains('/'),
        }
    }

    fn apply(&self, path: &str) -> Option<String> {
        if self.from_key.is_empty() || path.len() < self.from_key.len() || path.len() > MAX_PATH_TEXT_BYTES {
            return None;
        }
        let normalized = normalized_path(path);
        // 只做 ASCII 小写，字节长度不变，下面按字节位置切原串才安全。
        let key = comparable_key(&normalized);
        let suffix = if key == self.from_key {
            ""
        } else if key.starts_with(&self.from_key) && key.as_bytes()[self.from_key.len()] == b'/' {
            &normalized[self.from_key.len()..]
        } else {
            return None;
        };
        let suffix = if self.backslash { suffix.replace('/', "\\") } else { suffix.to_string() };
        Some(format!("{}{suffix}", self.to_root))
    }
}

/// 统一成 `/`、去掉末尾斜杠和 Windows 长路径前缀（`\\?\C:\` → `C:/`，`\\?\UNC\srv\share` → `//srv/share`）。
fn normalized_path(path: &str) -> String {
    let mut path = path.trim().replace('\\', "/");
    while path.len() > 1 && path.ends_with('/') {
        path.pop();
    }
    for prefix in ["//?/", "//./"] {
        let Some(rest) = path.strip_prefix(prefix) else {
            continue;
        };
        if rest.get(..4).is_some_and(|head| head.eq_ignore_ascii_case("UNC/")) {
            return format!("//{}", &rest[4..]);
        }
        let bytes = rest.as_bytes();
        if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            return rest.to_string();
        }
    }
    path
}

fn comparable_key(normalized: &str) -> String {
    let bytes = normalized.as_bytes();
    let windows = normalized.starts_with("//")
        || (bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':');
    if windows { normalized.to_ascii_lowercase() } else { normalized.to_string() }
}

fn comparable_path(path: &str) -> String {
    comparable_key(&normalized_path(path))
}

/// 目录参数要是一个具体的目录：不能为空，也不能是根目录。
fn validated_directory(label: &str, path: &str) -> anyhow::Result<String> {
    let key = comparable_path(path);
    anyhow::ensure!(!key.is_empty(), "{label}不能为空");
    let bytes = key.as_bytes();
    let drive_root = bytes.len() == 2 && bytes[1] == b':';
    anyhow::ensure!(!key.trim_matches('/').is_empty() && !drive_root, "{label}不能是根目录");
    Ok(key)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct CatalogRow {
    db_path: PathBuf,
    cwd: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct ThreadRow {
    db_path: PathBuf,
    id: String,
    cwd: String,
    title: String,
    rollout_path: String,
    archived: bool,
    updated_at_ms: Option<i64>,
}

/// 预览只读打开，不在别人的库旁边留下自己的写痕迹；执行时才读写打开。
fn open_database(path: &Path, writable: bool) -> anyhow::Result<Connection> {
    let flags = if writable { OpenFlags::SQLITE_OPEN_READ_WRITE } else { OpenFlags::SQLITE_OPEN_READ_ONLY };
    let db = Connection::open_with_flags(path, flags | OpenFlags::SQLITE_OPEN_NOFOLLOW)
        .with_context(|| format!("打不开数据库 {}", path.display()))?;
    db.busy_timeout(Duration::from_secs(2))?;
    Ok(db)
}

fn table_columns(db: &Connection, table: &str) -> anyhow::Result<HashSet<String>> {
    table_columns_in(db, "main", table)
}

fn table_columns_in(db: &Connection, schema: &str, table: &str) -> anyhow::Result<HashSet<String>> {
    let mut statement = db.prepare(&format!("PRAGMA {schema}.table_info(\"{table}\")"))?;
    let columns = statement
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<rusqlite::Result<HashSet<_>>>()?;
    Ok(columns)
}

/// 一个会话库里的全部线程（含子会话和已归档的）；没有 `threads.cwd` 的库返回空。
fn read_threads(path: &Path) -> anyhow::Result<Vec<ThreadRow>> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let db = open_database(path, false)?;
    let columns = table_columns(&db, "threads")?;
    if !columns.contains("id") || !columns.contains("cwd") {
        return Ok(Vec::new());
    }
    let optional = |name: &str, fallback: &str| {
        if columns.contains(name) {
            format!("COALESCE({name}, {fallback})")
        } else {
            fallback.to_string()
        }
    };
    let sql = format!(
        "SELECT id, COALESCE(cwd, ''), {}, {}, {}, {} FROM threads ORDER BY id",
        optional("title", "''"),
        optional("rollout_path", "''"),
        optional("archived", "0"),
        thread_updated_at_expression(&columns),
    );
    let mut statement = db.prepare(&sql)?;
    let rows = statement
        .query_map([], |row| {
            Ok(ThreadRow {
                db_path: path.to_owned(),
                id: row.get(0)?,
                cwd: row.get(1)?,
                title: row.get(2)?,
                rollout_path: row.get(3)?,
                archived: row.get::<_, i64>(4)? != 0,
                updated_at_ms: row.get(5)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

fn session_db_paths(home: &Path) -> Vec<PathBuf> {
    codex_plus_core::codex_sqlite::writable_session_db_paths_from_home(home)
}

fn local_catalog_rows(home: &Path) -> anyhow::Result<HashMap<String, Vec<CatalogRow>>> {
    let mut result = HashMap::<String, Vec<CatalogRow>>::new();
    for path in codex_plus_core::codex_sqlite::writable_thread_reference_db_paths_from_home(home) {
        if !path.try_exists()? {
            continue;
        }
        let db = open_database(&path, false)?;
        let columns = table_columns(&db, "local_thread_catalog")?;
        if !columns.contains("thread_id") || !columns.contains("cwd") {
            continue;
        }
        let scope = local_catalog_scope(&db, &columns)?;
        let mut statement = db.prepare(&format!(
            "SELECT thread_id, COALESCE(cwd, '') FROM local_thread_catalog WHERE thread_id IS NOT NULL{scope} ORDER BY thread_id, cwd"
        ))?;
        for row in statement.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })? {
            let (id, cwd) = row?;
            result.entry(id).or_default().push(CatalogRow {
                db_path: path.clone(),
                cwd,
            });
        }
    }
    Ok(result)
}

fn recorded_cwd(
    rollouts: &anyhow::Result<RolloutPlan>,
    matches: impl Fn(&str) -> bool,
) -> anyhow::Result<Option<String>> {
    let rollouts = rollouts
        .as_ref()
        .map_err(|error| anyhow::anyhow!("{error:#}"))?;
    for file in &rollouts.files {
        if let Some(cwd) = rollout::header(&file.segment.path)?.and_then(|meta| meta.cwd)
            && matches(&cwd)
        {
            return Ok(Some(cwd));
        }
    }
    Ok(None)
}

fn stale_hint(state: &Map<String, Value>, id: &str, target: &str) -> Option<String> {
    let remote = state
        .get("thread-project-membership-host-ids")
        .and_then(|hosts| hosts.get(id))
        .is_some_and(|host| host != "local");
    for (key, values) in state {
        if is_thread_path_map(key, &[THREAD_ROOT_HINTS]) {
            for candidate in [id, &format!("local:{id}")] {
                if remote && candidate == id {
                    continue;
                }
                if let Some(path) = values[candidate].as_str()
                    && !path.is_empty()
                    && comparable_path(path) != target
                {
                    return Some(path.to_string());
                }
            }
        }
    }
    if remote {
        return None;
    }
    let assignment = state.get("thread-project-assignments")?.get(id)?;
    let (project, _) = target_project(state, target)?;
    if assignment["projectKind"] == "local" && assignment["projectId"] != project {
        // 旧版可能已写完主表和目录，剩下项目归属尚未落盘。
        let current = assignment["projectId"].as_str()?;
        return state
            .get("local-projects")?
            .get(current)?
            .get("rootPaths")?
            .as_array()?
            .iter()
            .find_map(Value::as_str)
            .map(str::to_owned);
    }
    None
}

fn load_global_state(home: &Path) -> anyhow::Result<(Vec<u8>, Map<String, Value>)> {
    global_state_snapshot(&home.join(GLOBAL_STATE_FILE))
}

/// 预览：哪些会话会改、旧新目录各是什么，以及会跟着改的项目根路径。只读。
pub fn plan_session_relocation(
    home: &Path,
    request: &SessionRelocationRequest,
) -> anyhow::Result<SessionRelocationPlan> {
    let (state_bytes, state) = load_global_state(home)?;
    build_plan(home, request, &state_bytes, &state)
}

fn build_plan(
    home: &Path,
    request: &SessionRelocationRequest,
    state_bytes: &[u8],
    state: &Map<String, Value>,
) -> anyhow::Result<SessionRelocationPlan> {
    let mut plan = SessionRelocationPlan::default();
    // 界面按逻辑线程列一次，内部保留每个物理库的原值和 rollout，供重试逐项核实。
    let mut threads = HashMap::<String, Vec<ThreadRow>>::new();
    let mut order = Vec::new();
    for path in session_db_paths(home) {
        for row in read_threads(&path)? {
            if !threads.contains_key(&row.id) {
                order.push(row.id.clone());
            }
            threads.entry(row.id.clone()).or_default().push(row);
        }
    }
    let mut catalogs = local_catalog_rows(home)?;
    // 旧版可能已写完主表但漏改归档或中间片。检查重试和生成清单时共用同一份目录索引。
    let mut directory = None;
    let mut plan_files = |id: &str, copies: &[ThreadRow]| -> anyhow::Result<RolloutPlan> {
        let directory = match &mut directory {
            Some(index) => index,
            slot => slot.insert(RolloutDirectory::load(home)?),
        };
        directory.plan(home, id, copies)
    };
    let mut check_backup = false;
    match request {
        SessionRelocationRequest::Remap { from, to } => {
            let from_key = validated_directory("旧目录", from)?;
            let to_key = validated_directory("新目录", to)?;
            anyhow::ensure!(from_key != to_key, "新旧目录相同，不需要重新定位");
            anyhow::ensure!(
                !format!("{to_key}/").starts_with(&format!("{from_key}/"))
                    && !format!("{from_key}/").starts_with(&format!("{to_key}/")),
                "新旧目录不能互相包含"
            );
            let mapping = PathMapping::new(from, to);
            let inverse = PathMapping::new(to, from);
            for id in order {
                let copies = threads.remove(&id).unwrap();
                let catalog = catalogs.remove(&id).unwrap_or_default();
                let mut old = copies
                    .iter()
                    .map(|row| &row.cwd)
                    .find(|cwd| mapping.apply(cwd).is_some())
                    .cloned();
                // 已改好的主库仍可能带有旧的目录投影或未写完的第二个分片。
                if old.is_none() && !copies.iter().any(|row| inverse.apply(&row.cwd).is_some()) {
                    continue;
                }
                let rollouts = plan_files(&id, &copies);
                if old.is_none() {
                    old = catalog
                        .iter()
                        .map(|row| &row.cwd)
                        .find(|cwd| mapping.apply(cwd).is_some())
                        .cloned();
                    if old.is_none() {
                        old = recorded_cwd(&rollouts, |cwd| mapping.apply(cwd).is_some())?;
                    }
                }
                if let Some(old_cwd) = old {
                    let new_cwd = mapping.apply(&old_cwd).unwrap();
                    plan.items.push(SessionRelocationItem {
                        thread_id: id,
                        title: copies[0].title.clone(),
                        archived: copies[0].archived,
                        old_cwd,
                        new_cwd,
                        copies,
                        catalog,
                        mapping: mapping.clone(),
                        rollouts: rollouts.map_err(|error| format!("{error:#}")),
                    });
                }
            }
            let mut roots: Vec<String> = Vec::new();
            let changes = remap_global_state(&mut state.clone(), &mapping);
            plan.global_hints = changes.total - changes.project_roots;
            check_backup =
                changes.total == 0 && remap_global_state(&mut state.clone(), &inverse).total > 0;
            collect_project_roots(state, &mut roots);
            for path in session_db_paths(home) {
                let affected = read_project_root_paths(&path)?
                    .into_iter()
                    .filter(|old| mapping.apply(old).is_some())
                    .collect::<Vec<_>>();
                if !affected.is_empty() {
                    roots.extend(affected.iter().cloned());
                    plan.database_roots.push((path, affected));
                }
            }
            let mut listed = HashSet::new();
            for old_path in roots {
                if let Some(new_path) = mapping.apply(&old_path)
                    && listed.insert(comparable_path(&old_path))
                {
                    plan.project_roots
                        .push(SessionRelocationRoot { old_path, new_path });
                }
            }
        }
        SessionRelocationRequest::Move { thread_ids, to } => {
            let to_key = validated_directory("目标目录", to)?;
            let target = directory_text(to).to_string();
            let mut requested = HashSet::new();
            for id in thread_ids {
                let id = id.trim();
                let id = id.strip_prefix("local:").unwrap_or(id);
                if id.is_empty() || !requested.insert(id) {
                    continue;
                }
                let Some(copies) = threads.remove(id) else {
                    plan.skipped.push(format!("{id}：本地会话库里没有这个会话"));
                    continue;
                };
                let row = &copies[0];
                let label = if row.title.trim().is_empty() {
                    id
                } else {
                    row.title.trim()
                };
                if copies.iter().all(|copy| copy.cwd.trim().is_empty()) {
                    plan.skipped.push(format!("{label}：没有记录工作目录"));
                    continue;
                }
                let catalog = catalogs.remove(id).unwrap_or_default();
                let rollouts = plan_files(id, &copies);
                let differs = |cwd: &str| !cwd.trim().is_empty() && comparable_path(cwd) != to_key;
                let mut old = copies
                    .iter()
                    .map(|row| &row.cwd)
                    .chain(catalog.iter().map(|row| &row.cwd))
                    .find(|cwd| differs(cwd))
                    .cloned();
                if old.is_none() {
                    old = recorded_cwd(&rollouts, differs)?
                        .or_else(|| stale_hint(state, id, &to_key));
                }
                let Some(old_cwd) = old else {
                    check_backup |=
                        state.iter().any(|(key, values)| {
                            is_thread_path_map(key, &[THREAD_ROOT_HINTS])
                                && [id, &format!("local:{id}")].iter().any(|candidate| {
                                    values[*candidate]
                                        .as_str()
                                        .is_some_and(|path| comparable_path(path) == to_key)
                                })
                        }) || target_project(state, &to_key).is_some_and(|(project, _)| {
                            state
                                .get("thread-project-assignments")
                                .is_some_and(|assignments| {
                                    assignments[id]["projectKind"] == "local"
                                        && assignments[id]["projectId"] == project
                                })
                        });
                    plan.skipped.push(format!("{label}：已经在目标目录"));
                    continue;
                };
                plan.items.push(SessionRelocationItem {
                    thread_id: row.id.clone(),
                    title: row.title.clone(),
                    mapping: PathMapping::new(&old_cwd, &target),
                    old_cwd,
                    new_cwd: target.clone(),
                    archived: row.archived,
                    copies,
                    catalog,
                    rollouts: rollouts.map_err(|error| format!("{error:#}")),
                });
            }
            plan.target_project = target_project(state, &to_key).map(|(_, name)| name);
        }
    }
    // 上次可能只成功写了主文件。只在本次目标已经出现在全局记录中时提示补写。
    if check_backup && !state_bytes.is_empty() {
        let backup = home.join(GLOBAL_STATE_BACKUP_FILE);
        plan.backup_pending =
            backup.is_symlink() || fs::read(backup).as_deref().ok() != Some(state_bytes);
    }
    let mut digest = Sha256::new();
    digest.update(serde_json::to_vec(&(request, &plan, &plan.database_roots))?);
    for item in &plan.items {
        digest.update(serde_json::to_vec(&(
            &item.copies,
            &item.catalog,
            &item.rollouts,
        ))?);
    }
    digest.update(state_bytes);
    plan.snapshot_sha256 = format!("{:x}", digest.finalize());
    Ok(plan)
}

/// 全局状态里登记的项目根路径：新版在 `local-projects.*.rootPaths`，旧版直接存路径列表。
fn collect_project_roots(state: &Map<String, Value>, roots: &mut Vec<String>) {
    if let Some(projects) = state.get("local-projects").and_then(Value::as_object) {
        for project in projects.values() {
            if let Some(paths) = project.get("rootPaths").and_then(Value::as_array) {
                roots.extend(paths.iter().filter_map(Value::as_str).map(str::to_string));
            }
        }
    }
    for key in WORKSPACE_ROOT_LISTS {
        match state.get(key) {
            Some(Value::Array(items)) => roots.extend(items.iter().filter_map(Value::as_str).map(str::to_string)),
            Some(Value::String(item)) => roots.push(item.clone()),
            _ => {}
        }
    }
}

fn read_project_root_paths(path: &Path) -> anyhow::Result<Vec<String>> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let db = open_database(path, false)?;
    if !table_columns(&db, "project_roots")?.contains("path") {
        return Ok(Vec::new());
    }
    project_root_paths(&db)
}

fn project_root_paths(db: &Connection) -> anyhow::Result<Vec<String>> {
    let mut statement = db.prepare("SELECT path FROM project_roots WHERE path IS NOT NULL ORDER BY path")?;
    let rows = statement
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// 根路径正好是目标目录的本地项目；有且只有一个时返回 (id, 名称)。
fn target_project(state: &Map<String, Value>, to_key: &str) -> Option<(String, String)> {
    let projects = state.get("local-projects")?.as_object()?;
    let mut matches = projects.iter().filter(|(_, project)| {
        project
            .get("rootPaths")
            .and_then(Value::as_array)
            .is_some_and(|paths| paths.iter().filter_map(Value::as_str).any(|path| comparable_path(path) == to_key))
    });
    let (id, project) = matches.next()?;
    if matches.next().is_some() {
        return None;
    }
    let name = project.get("name").and_then(Value::as_str).unwrap_or(id).to_string();
    Some((id.clone(), name))
}

/// 执行重定位。单个会话失败不影响其余的，原因记在报告里；同一个请求可以重复执行，已改好的不会再动。
pub fn apply_session_relocation(
    home: &Path,
    request: &SessionRelocationRequest,
    backup_root: &Path,
) -> anyhow::Result<SessionRelocationReport> {
    apply_relocation(home, request, backup_root, None)
}

/// 管理器确认的是上次预览中的会话、分片及项目根，清单改变后必须重新预览。
pub fn apply_previewed_session_relocation(
    home: &Path,
    request: &SessionRelocationRequest,
    backup_root: &Path,
    snapshot_sha256: &str,
) -> anyhow::Result<SessionRelocationReport> {
    apply_relocation(home, request, backup_root, Some(snapshot_sha256))
}

fn apply_relocation(
    home: &Path,
    request: &SessionRelocationRequest,
    backup_root: &Path,
    expected_snapshot: Option<&str>,
) -> anyhow::Result<SessionRelocationReport> {
    // 与供应商同步、会话索引修复互斥：它们也会改写 rollout 和会话库。
    let _lifecycle = crate::try_acquire_provider_sync_lifecycle_guard(Some(home))
        .context("有其它会话维护任务正在运行，请稍后再试")?;
    crate::provider_sync::ensure_no_pending_recovery(home)?;
    let mut locks = SessionWriterLocks::acquire(home)?;
    let (state_bytes, mut state) = load_global_state(home)?;
    let plan = build_plan(home, request, &state_bytes, &state)?;
    anyhow::ensure!(
        expected_snapshot.is_none_or(|expected| expected == plan.snapshot_sha256),
        "会话或项目清单已变化，请重新检查后再确认。"
    );
    let mut report = SessionRelocationReport {
        skipped: plan.skipped.clone(),
        ..Default::default()
    };
    if plan.items.is_empty()
        && plan.project_roots.is_empty()
        && plan.global_hints == 0
        && !plan.backup_pending
    {
        return Ok(report);
    }
    let owners = rollout::RegistrationIndex::load(
        codex_plus_core::codex_sqlite::session_db_paths_for_selection(home)?,
    )?;
    let backup_dir = create_backup(backup_root, request, &plan, &state_bytes)?;
    report.backup_dir = Some(backup_dir.to_string_lossy().into_owned());

    let mut moved_items = Vec::new();
    for item in &plan.items {
        let result = locks
            .lock_thread(&item.thread_id)
            .map_err(anyhow::Error::from)
            .and_then(|()| relocate_item(home, request, item, &owners, &backup_dir, &mut report));
        match result {
            Ok(()) => moved_items.push(item),
            Err(error) => report
                .failures
                .push(format!("{}：{error:#}", item_label(item))),
        }
    }
    report.moved = moved_items.len();

    let changes = match request {
        // 个别会话仍在旧项目下，保留原项目根以便重试时继续匹配。
        SessionRelocationRequest::Remap { .. } if !report.failures.is_empty() => return Ok(report),
        SessionRelocationRequest::Remap { from, to } => {
            let mapping = PathMapping::new(from, to);
            for (path, expected) in &plan.database_roots {
                match update_project_root_rows(path, &mapping, expected) {
                    Ok(count) => report.project_roots_updated += count,
                    Err(error) => report
                        .failures
                        .push(format!("{}：{error:#}", path.display())),
                }
            }
            if !report.failures.is_empty() {
                return Ok(report);
            }
            remap_global_state(&mut state, &mapping)
        }
        SessionRelocationRequest::Move { to, .. } => GlobalStateRemap {
            total: move_threads_in_global_state(&mut state, &moved_items, directory_text(to)),
            project_roots: 0,
        },
    };
    let current = if changes.total > 0 {
        match write_global_state(home, &state_bytes, &state) {
            Ok(written) => {
                report.project_roots_updated += changes.project_roots;
                report.global_hints_updated = changes.total - changes.project_roots;
                written
            }
            Err(error) => {
                report.failures.push(format!("全局状态文件：{error:#}"));
                return Ok(report);
            }
        }
    } else if plan.backup_pending {
        state_bytes
    } else {
        return Ok(report);
    };
    match sync_global_backup(home, &current) {
        Ok(()) => report.backup_updated = true,
        Err(error) => report.failures.push(format!("全局状态备份：{error:#}")),
    }
    Ok(report)
}

fn item_label(item: &SessionRelocationItem) -> &str {
    let title = item.title.trim();
    if title.is_empty() {
        &item.thread_id
    } else {
        title
    }
}

/// 备份目录：请求和清单、全局状态原文；各 rollout 改动前的原行在改写时追加进来。
fn create_backup(
    backup_root: &Path,
    request: &SessionRelocationRequest,
    plan: &SessionRelocationPlan,
    state_bytes: &[u8],
) -> anyhow::Result<PathBuf> {
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
    let directory = backup_root.join(format!(
        "session-relocate-{stamp}-{}",
        &uuid::Uuid::new_v4().simple().to_string()[..8]
    ));
    fs::create_dir_all(directory.join("rollouts"))
        .with_context(|| format!("创建备份目录失败：{}", directory.display()))?;
    let manifest = json!({
        "request": request,
        "items": plan.items,
        "copies": plan.items.iter().map(|item| json!({
            "threadId": item.thread_id, "threads": item.copies, "catalog": item.catalog,
            "rolloutBackups": item.rollouts.as_ref().ok().into_iter()
                .flat_map(|plan| &plan.files)
                .enumerate().map(|(index, file)| json!({
                    "path": file.segment.path, "backup": rollout_backup_path(&item.thread_id, index)
                })).collect::<Vec<_>>()
        })).collect::<Vec<_>>(),
        "projectRoots": plan.project_roots,
        "databaseRoots": plan.database_roots,
    });
    fs::write(
        directory.join("manifest.json"),
        serde_json::to_vec_pretty(&manifest)?,
    )?;
    if !state_bytes.is_empty() {
        fs::write(directory.join("codex-global-state.json"), state_bytes)?;
    }
    Ok(directory)
}

fn rollout_backup_path(id: &str, index: usize) -> PathBuf {
    let name: String = id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let name = if name == id && !name.is_empty() {
        name
    } else {
        format!("{}-{:x}", name, Sha256::digest(id.as_bytes()))
    };
    let mut path = PathBuf::from("rollouts");
    if index > 0 {
        path.push(format!("copy-{}", index + 1));
    }
    path.join(format!("{name}.jsonl"))
}

/// 所有分片预检、备份和生成都完成后才开始替换，库和目录投影共用一个事务。
fn relocate_item(
    home: &Path,
    request: &SessionRelocationRequest,
    item: &SessionRelocationItem,
    owners: &rollout::RegistrationIndex,
    backup_dir: &Path,
    report: &mut SessionRelocationReport,
) -> anyhow::Result<()> {
    let rollouts = item
        .rollouts
        .as_ref()
        .map_err(|reason| anyhow::anyhow!("{reason}"))?;
    let staged = rollouts.stage(home, request, item, owners, backup_dir)?;
    let paths = item
        .copies
        .iter()
        .map(|row| row.db_path.clone())
        .chain(item.catalog.iter().map(|row| row.db_path.clone()))
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    let (mut db, schemas) = codex_plus_core::codex_sqlite::open_joined_session_dbs(&paths)?;
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Exclusive)?;
    for (path, schema) in paths.iter().zip(&schemas) {
        if let Some(copy) = item.copies.iter().find(|row| row.db_path == *path) {
            let replacement_path = rollouts.path_updates.get(path);
            update_thread_row(&tx, schema, request, item, copy, replacement_path)?;
        }
        update_catalog_rows(&tx, schema, path, item)?;
    }
    rollouts.publish(staged, tx, report)?;
    report.rollouts_missing += usize::from(rollouts.missing);
    Ok(())
}

fn update_thread_row(
    db: &Connection,
    schema: &str,
    request: &SessionRelocationRequest,
    item: &SessionRelocationItem,
    copy: &ThreadRow,
    replacement_path: Option<&String>,
) -> anyhow::Result<()> {
    let columns = table_columns_in(db, schema, "threads")?;
    let rollout = if columns.contains("rollout_path") {
        "COALESCE(rollout_path,'')"
    } else {
        "''"
    };
    let updated = thread_updated_at_expression(&columns);
    let select = format!(
        "SELECT COALESCE(cwd,''), {rollout}, {updated} FROM {schema}.threads WHERE id = ?1"
    );
    let read = || {
        db.query_row(&select, [&item.thread_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<i64>>(2)?,
            ))
        })
    };
    let (cwd, path, version) = read()?;
    anyhow::ensure!(
        cwd == copy.cwd && path == copy.rollout_path && version == copy.updated_at_ms,
        "会话库里的工作目录或文件已变化"
    );
    if comparable_path(&copy.cwd) == comparable_path(&item.new_cwd) && replacement_path.is_none() {
        return Ok(());
    }
    if matches!(request, SessionRelocationRequest::Remap { .. })
        && comparable_path(&copy.cwd) != comparable_path(&item.new_cwd)
    {
        anyhow::ensure!(
            item.mapping.apply(&copy.cwd).as_deref() == Some(&item.new_cwd),
            "不同会话库中的工作目录不一致"
        );
    }
    let changed = if let Some(new_path) = replacement_path {
        db.execute(
            &format!("UPDATE {schema}.threads SET cwd = ?1, rollout_path = ?2 WHERE id = ?3"),
            (&item.new_cwd, new_path, &item.thread_id),
        )?
    } else {
        db.execute(
            &format!("UPDATE {schema}.threads SET cwd = ?1 WHERE id = ?2"),
            (&item.new_cwd, &item.thread_id),
        )?
    };
    anyhow::ensure!(changed == 1, "会话库里的工作目录未更新");
    let (cwd, path, _) = read()?;
    anyhow::ensure!(
        cwd == item.new_cwd && path == *replacement_path.unwrap_or(&copy.rollout_path),
        "会话库里的工作目录更新后校验失败"
    );
    Ok(())
}

fn split_line_ending(segment: &str) -> (&str, &str) {
    if let Some(line) = segment.strip_suffix("\r\n") {
        (line, "\r\n")
    } else if let Some(line) = segment.strip_suffix('\n') {
        (line, "\n")
    } else {
        (segment, "")
    }
}

/// `session_meta` / `turn_context` 记录里的旧路径换成新路径；别的记录（对话正文、工具输出）是历史，不动。
fn remap_rollout_record(record: &str, mapping: &PathMapping) -> Option<String> {
    if !record.contains("\"session_meta\"")
        && !record.contains("\"turn_context\"")
        && !record.contains("\\u")
    {
        return None;
    }
    remap_rollout_event(serde_json::from_str(record).ok()?, mapping)
}

fn remap_rollout_event(mut value: Value, mapping: &PathMapping) -> Option<String> {
    let kind = value.get("type")?.as_str()?;
    if kind != "session_meta" && kind != "turn_context" {
        return None;
    }
    let payload = value.get_mut("payload")?;
    // 指令和工具说明也可能以完整路径开头，只接受协议中明确是目录或路径的字段。
    let mut changed = 0;
    for pointer in [
        "/cwd",
        "/runtime_workspace_roots",
        "/workspace_roots",
        "/writable_roots",
        "/sandbox_policy/writable_roots",
    ] {
        if let Some(field) = payload.pointer_mut(pointer) {
            changed += remap_path_field(field, mapping);
        }
    }
    if let Some(entries) = payload
        .pointer_mut("/file_system_sandbox_policy/entries")
        .and_then(Value::as_array_mut)
    {
        for entry in entries {
            if let Some(path) = entry.pointer_mut("/path/path") {
                changed += remap_path_field(path, mapping);
            }
        }
    }
    if changed == 0 {
        return None;
    }
    serde_json::to_string(&value).ok()
}

fn remap_path_field(field: &mut Value, mapping: &PathMapping) -> usize {
    match field {
        Value::String(_) => remap_value(field, mapping),
        Value::Array(values) => values
            .iter_mut()
            .filter(|value| value.is_string())
            .map(|value| remap_value(value, mapping))
            .sum(),
        _ => 0,
    }
}

/// 把值里所有落在旧目录下的路径字符串换掉，返回换了几处。
fn remap_value(value: &mut Value, mapping: &PathMapping) -> usize {
    match value {
        Value::String(text) => match mapping.apply(text) {
            Some(next) if next != *text => {
                *text = next;
                1
            }
            _ => 0,
        },
        Value::Array(items) => items.iter_mut().map(|item| remap_value(item, mapping)).sum(),
        Value::Object(map) => map.values_mut().map(|item| remap_value(item, mapping)).sum(),
        _ => 0,
    }
}

fn update_catalog_rows(
    db: &Connection,
    schema: &str,
    path: &Path,
    item: &SessionRelocationItem,
) -> anyhow::Result<()> {
    let columns = table_columns_in(db, schema, "local_thread_catalog")?;
    let mut expected = item
        .catalog
        .iter()
        .filter(|copy| copy.db_path == path)
        .map(|copy| copy.cwd.clone())
        .collect::<Vec<_>>();
    if !columns.contains("thread_id") || !columns.contains("cwd") {
        anyhow::ensure!(expected.is_empty(), "侧栏目录结构已变化");
        return Ok(());
    }
    let scope = if columns.contains("host_id") {
        let hosts = table_columns_in(db, schema, "local_thread_catalog_hosts")?;
        local_catalog_host_filter(&hosts).replace(
            "local_thread_catalog_hosts",
            &format!("{schema}.local_thread_catalog_hosts"),
        )
    } else {
        String::new()
    };
    let mut statement = db.prepare(&format!(
        "SELECT COALESCE(cwd, '') FROM {schema}.local_thread_catalog WHERE thread_id = ?1{scope}"
    ))?;
    let mut current = statement
        .query_map([&item.thread_id], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    current.sort();
    expected.sort();
    anyhow::ensure!(current == expected, "侧栏目录已变化");
    let mut changed = 0usize;
    for old in expected.iter().collect::<HashSet<_>>() {
        if comparable_path(old) == comparable_path(&item.new_cwd) {
            continue;
        }
        let count = db.execute(
            &format!("UPDATE {schema}.local_thread_catalog SET cwd = ?1 WHERE thread_id = ?2 AND COALESCE(cwd, '') = ?3{scope}"),
            (&item.new_cwd, &item.thread_id, old),
        )?;
        anyhow::ensure!(
            count == expected.iter().filter(|value| *value == old).count(),
            "侧栏目录未更新"
        );
        changed += count;
    }
    if changed > 0
        && table_columns_in(db, schema, "local_thread_catalog_metadata")?
            .contains("catalog_revision")
    {
        db.execute(
            &format!("UPDATE {schema}.local_thread_catalog_metadata SET catalog_revision = catalog_revision + ?1"),
            [changed as i64],
        )?;
    }
    if changed > 0 {
        let stored = statement
            .query_map([&item.thread_id], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let target = comparable_path(&item.new_cwd);
        anyhow::ensure!(
            stored.len() == expected.len()
                && stored.iter().all(|cwd| comparable_path(cwd) == target),
            "侧栏目录更新后校验失败"
        );
    }
    Ok(())
}

/// 会话库里的项目根路径（`project_roots.path`）跟着目录重映射。
fn update_project_root_rows(
    path: &Path,
    mapping: &PathMapping,
    expected: &[String],
) -> anyhow::Result<usize> {
    let mut db = open_database(path, true)?;
    let transaction = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let mut roots = project_root_paths(&transaction)?;
    let actual = roots.iter().filter(|path| mapping.apply(path).is_some());
    anyhow::ensure!(actual.eq(expected.iter()), "项目根目录已变化");
    let mut changed = 0usize;
    for old in expected.iter().collect::<HashSet<_>>() {
        let new = mapping.apply(old).context("项目根目录已变化")?;
        let count = transaction.execute(
            "UPDATE project_roots SET path = ?1 WHERE path = ?2",
            (new, old),
        )?;
        anyhow::ensure!(
            count == expected.iter().filter(|entry| *entry == old).count(),
            "项目根目录已变化"
        );
        changed += count;
    }
    for path in &mut roots {
        if let Some(new) = mapping.apply(path) {
            *path = new;
        }
    }
    let mut stored = project_root_paths(&transaction)?;
    roots.sort();
    stored.sort();
    anyhow::ensure!(stored == roots, "项目根目录更新后校验失败");
    transaction.commit()?;
    Ok(changed)
}

struct GlobalStateRemap {
    total: usize,
    project_roots: usize,
}

pub(crate) fn is_thread_path_map(key: &str, names: &[&str]) -> bool {
    names.iter().any(|name| {
        key == *name
            || key
                .strip_prefix("electron-owner-value:")
                .and_then(|rest| rest.strip_prefix(name))
                .is_some_and(|rest| rest.starts_with(':'))
    })
}

/// 目录重映射时全局状态里要跟着改的路径：项目根、旧版的工作区根列表和标签、各会话记着的根目录。
fn remap_global_state(state: &mut Map<String, Value>, mapping: &PathMapping) -> GlobalStateRemap {
    let mut project_roots = 0usize;
    if let Some(projects) = state.get_mut("local-projects").and_then(Value::as_object_mut) {
        for project in projects.values_mut() {
            if let Some(paths) = project.get_mut("rootPaths") {
                project_roots += remap_value(paths, mapping);
            }
        }
    }
    for key in WORKSPACE_ROOT_LISTS {
        if let Some(value) = state.get_mut(key) {
            project_roots += remap_value(value, mapping);
        }
    }
    let mut total = project_roots;
    if let Some(Value::Object(labels)) = state.get_mut("electron-workspace-root-labels") {
        let renamed: Vec<(String, String)> = labels
            .keys()
            .filter_map(|key| mapping.apply(key).filter(|next| next != key).map(|next| (key.clone(), next)))
            .collect();
        for (old, new) in renamed {
            if let Some(label) = labels.remove(&old) {
                total += 1;
                labels.entry(new).or_insert(label);
            }
        }
    }
    let remote = remote_memberships(state);
    for (key, value) in state.iter_mut() {
        if is_thread_path_map(key, &THREAD_PATH_MAPS) && let Some(paths) = value.as_object_mut() {
            for (id, path) in paths {
                if id.starts_with("local:") || (!id.contains(':') && !remote.contains(id)) {
                    total += remap_value(path, mapping);
                }
            }
        }
    }
    GlobalStateRemap { total, project_roots }
}

fn remote_memberships(state: &Map<String, Value>) -> HashSet<String> {
    state
        .get("thread-project-membership-host-ids")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter(|(_, host)| *host != "local")
        .map(|(id, _)| id.clone())
        .collect()
}

/// 批量移动后全局状态里跟着改的两处：会话记着的工作区根目录改成目标目录；
/// 目标目录正好是某个本地项目的根时，把会话归到这个项目下。返回改了几处。
fn move_threads_in_global_state(
    state: &mut Map<String, Value>,
    items: &[&SessionRelocationItem],
    target: &str,
) -> usize {
    let mut changed = 0usize;
    let remote = remote_memberships(state);
    for (key, value) in state.iter_mut() {
        if !is_thread_path_map(key, &[THREAD_ROOT_HINTS]) {
            continue;
        }
        let Some(hints) = value.as_object_mut() else {
            continue;
        };
        for item in items {
            for candidate in [item.thread_id.clone(), format!("local:{}", item.thread_id)] {
                if remote.contains(&candidate) {
                    continue;
                }
                if let Some(hint) = hints.get_mut(&candidate)
                    && hint.as_str() != Some(target)
                {
                    *hint = json!(target);
                    changed += 1;
                }
            }
        }
    }
    let Some((project_id, _)) = target_project(state, &comparable_path(target)) else {
        return changed;
    };
    // 只在这一版 Codex 用「会话 → 项目」表时才写，旧版按目录归组，不需要。
    let Some(assignments) = state
        .get_mut("thread-project-assignments")
        .and_then(Value::as_object_mut)
    else {
        return changed;
    };
    let assignment = json!({ "projectKind": "local", "projectId": project_id });
    let mut assigned = Vec::new();
    for item in items {
        if remote.contains(&item.thread_id) {
            continue;
        }
        if assignments.get(&item.thread_id) != Some(&assignment) {
            assignments.insert(item.thread_id.clone(), assignment.clone());
            changed += 1;
        }
        assigned.push(item.thread_id.as_str());
    }
    if let Some(hosts) = state
        .get_mut("thread-project-membership-host-ids")
        .and_then(Value::as_object_mut)
    {
        for id in &assigned {
            if !hosts.contains_key(*id) {
                hosts.insert((*id).to_string(), json!("local"));
                changed += 1;
            }
        }
    }
    if let Some(projectless) = state
        .get_mut("projectless-thread-ids")
        .and_then(Value::as_array_mut)
    {
        let before = projectless.len();
        projectless.retain(|value| {
            !value
                .as_str()
                .is_some_and(|id| assigned.contains(&id.strip_prefix("local:").unwrap_or(id)))
        });
        changed += before - projectless.len();
    }
    changed
}

/// 分别核对主文件和备份。主文件成功、备份失败后可以单独重试备份。
fn write_global_state(
    home: &Path,
    original: &[u8],
    state: &Map<String, Value>,
) -> anyhow::Result<Vec<u8>> {
    let path = home.join(GLOBAL_STATE_FILE);
    let current = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(error) => return Err(error.into()),
    };
    anyhow::ensure!(
        current == original,
        "文件在处理期间被修改，未写入；请确认 Codex 已退出后重试"
    );
    let bytes = serde_json::to_vec_pretty(state)?;
    codex_plus_core::settings::atomic_write(&path, &bytes)?;
    Ok(bytes)
}

fn sync_global_backup(home: &Path, current: &[u8]) -> anyhow::Result<()> {
    let backup = home.join(GLOBAL_STATE_BACKUP_FILE);
    anyhow::ensure!(!backup.is_symlink(), "全局状态备份不能是符号链接");
    anyhow::ensure!(
        fs::read(home.join(GLOBAL_STATE_FILE))? == current,
        "全局状态已变化，请重新检查"
    );
    codex_plus_core::settings::atomic_write(&backup, current)?;
    Ok(())
}
