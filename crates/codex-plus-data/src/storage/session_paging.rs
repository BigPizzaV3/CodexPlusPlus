use super::{
    LocalSession, SchemaKind, codex_thread_filter, optional_column_expression, schema_kind,
    table_columns,
};
use codex_plus_core::session_names::ThreadNameCache;
use codex_plus_core::session_sources::{
    SessionSourceGroupSummary, SessionSourceRule, resolve_session_source_group,
};
use rusqlite::{Connection, OpenFlags, Row, params_from_iter};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

#[cfg(test)]
mod tests;

// 文件还原可能保留时间戳及 SQLite 计数器，任何指纹命中最多复用 30 秒。
const INDEX_MAX_AGE: Duration = Duration::from_secs(30);

#[derive(Default)]
pub struct LocalSessionPage {
    pub sessions: Vec<LocalSession>,
    /// 筛选后的会话总数（不筛选时就是全部会话数）。
    pub total_count: usize,
    pub has_more: bool,
    pub errors: Vec<String>,
    /// 筛选结果里每个项目（`normalized_project_path`）的会话数，按最近使用排序；
    /// 分页只截会话，不截这里，界面按项目分组时用它显示整个项目的数量。
    pub projects: Vec<(String, usize)>,
    /// 应用项目、归档和搜索筛选后，选定来源组之前的全量计数。
    pub source_groups: Vec<SessionSourceGroupSummary>,
}

/// 会话列表的筛选条件，全部留空就是不筛选。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LocalSessionFilter {
    /// 按空白切成多个词，标题（侧栏线程名优先）、目录、ID、供应商里每个词都出现才算命中，不区分大小写。
    pub query: String,
    /// 只要这个项目目录下的会话，按 `normalized_project_path` 比较。
    pub cwd: Option<String>,
    /// `Some(true)` 只要已归档的，`Some(false)` 只要未归档的。
    pub archived: Option<bool>,
    /// 来源组的精确 key；无匹配时返回空页。
    pub source_group_key: Option<String>,
}

impl LocalSessionFilter {
    fn terms(&self) -> Vec<String> {
        self.query
            .split_whitespace()
            .map(str::to_lowercase)
            .collect()
    }

    fn keeps_entry(&self, entry: &IndexEntry, cwd: Option<&str>) -> bool {
        self.archived.is_none_or(|archived| entry.archived == archived)
            && cwd.is_none_or(|cwd| entry.project == cwd)
    }
}

/// 项目目录的分组身份：统一分隔符、去掉末尾斜杠，保留大小写和空格；
/// 去掉 Windows 长路径前缀（`\\?\C:\` → `C:/`，`\\?\UNC\srv\share` → `//srv/share`，#2791），
/// 盘符统一大写（VS Code 里起的 Agent 会记成 `c:\…`，#2937）。和前端 `normalizeProjectPath` 一致。
pub fn normalized_project_path(path: &str) -> String {
    let path = path.replace('\\', "/");
    let path = path.trim_end_matches('/');
    let mut plain = path;
    for prefix in ["//?/", "//./"] {
        let Some(rest) = path.strip_prefix(prefix) else {
            continue;
        };
        if rest
            .get(..4)
            .is_some_and(|head| head.eq_ignore_ascii_case("UNC/"))
        {
            return format!("//{}", &rest[4..]);
        }
        let bytes = rest.as_bytes();
        if bytes.len() >= 2
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && (bytes.len() == 2 || bytes[2] == b'/')
        {
            plain = rest;
        }
        break;
    }
    let bytes = plain.as_bytes();
    if bytes.len() >= 2
        && bytes[0].is_ascii_lowercase()
        && bytes[1] == b':'
        && (bytes.len() == 2 || bytes[2] == b'/')
    {
        let mut upper = plain.to_string();
        upper[..1].make_ascii_uppercase();
        return upper;
    }
    plain.to_string()
}

fn session_matches(session: &LocalSession, terms: &[String]) -> bool {
    let text = [
        session.title.as_str(),
        session.cwd.as_str(),
        session.id.as_str(),
        session.model_provider.as_str(),
    ]
    .join(" ")
    .to_lowercase();
    terms.iter().all(|term| text.contains(term.as_str()))
}

/// 按出现顺序（列表已按最近使用排序）累计每个项目的会话数。
fn count_projects<'a>(projects: impl Iterator<Item = &'a str>) -> Vec<(String, usize)> {
    let mut counts: Vec<(String, usize)> = Vec::new();
    let mut positions: HashMap<&str, usize> = HashMap::new();
    for project in projects {
        match positions.get(project) {
            Some(&index) => counts[index].1 += 1,
            None => {
                positions.insert(project, counts.len());
                counts.push((project.to_string(), 1));
            }
        }
    }
    counts
}

#[derive(Default)]
pub struct LocalSessionPager {
    databases: Vec<(PathBuf, CachedDatabase)>,
    // 只缓存 ID、排序键、来源和筛选用的项目目录、归档状态，不缓存可能很长的标题，也不常驻数据库连接。
    order: Vec<(usize, usize)>,
    // Codex 侧栏线程名（session_index.jsonl）的缓存，文件不变就不重读（#1976）。
    thread_names: ThreadNameCache,
    #[cfg(test)]
    after_snapshot: Option<Box<dyn FnOnce() + Send>>,
}

#[derive(Default)]
struct CachedDatabase {
    refreshed_at: Option<Instant>,
    stamp: Option<DatabaseStamp>,
    query: String,
    index: Vec<IndexEntry>,
}

struct IndexEntry {
    id: String,
    updated_at_ms: Option<i64>,
    /// `normalized_project_path(cwd)`，按项目筛选、计数时不用再读详情。
    project: String,
    archived: bool,
    source: Option<String>,
    originator: Option<String>,
}

#[derive(PartialEq, Eq)]
struct FileStamp {
    len: u64,
    modified: Option<SystemTime>,
    created: Option<SystemTime>,
    header: Vec<u8>,
}

impl FileStamp {
    fn read(path: &Path, header_len: u64) -> std::io::Result<Option<Self>> {
        use std::io::Read;
        let file = match std::fs::File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let metadata = file.metadata()?;
        let mut header = Vec::new();
        file.take(header_len).read_to_end(&mut header)?;
        Ok(Some(Self {
            len: metadata.len(),
            modified: metadata.modified().ok(),
            created: metadata.created().ok(),
            header,
        }))
    }
}

#[derive(PartialEq, Eq)]
struct DatabaseStamp {
    main: FileStamp,
    wal: Option<FileStamp>,
    shm: Option<FileStamp>,
}

impl DatabaseStamp {
    fn read(path: &Path) -> std::io::Result<Option<Self>> {
        let Some(main) = FileStamp::read(path, 100)? else {
            return Ok(None);
        };
        let sidecar = |suffix| {
            let mut name = path.as_os_str().to_os_string();
            name.push(suffix);
            PathBuf::from(name)
        };
        Ok(Some(Self {
            main,
            // WAL 头包含重用盐值；SHM 的两份 48 字节索引头包含提交帧和变更计数。
            // 只比较原始字节，不解析平台字节序；同时保留 30 秒期限作为兜底。
            wal: FileStamp::read(&sidecar("-wal"), 32)?,
            shm: FileStamp::read(&sidecar("-shm"), 96)?,
        }))
    }
}

impl LocalSessionPager {
    /// 与 `list_page` 相同，但标题优先取 Codex 侧栏使用的线程名（`CODEX_HOME/session_index.jsonl`），
    /// 没有对应条目时保留 threads.title。只改显示标题，ID、排序和删除流程不受影响（#1976）。
    pub fn list_page_with_thread_names(
        &mut self,
        codex_home: &Path,
        paths: &[PathBuf],
        offset: usize,
        limit: usize,
    ) -> LocalSessionPage {
        self.list_filtered_page_with_thread_names(
            codex_home,
            paths,
            &LocalSessionFilter::default(),
            offset,
            limit,
        )
    }

    /// 按 `filter` 筛选后分页。项目目录、归档状态直接在缓存的索引上筛，只读当前页详情；
    /// 有搜索词时要匹配标题，才读出筛选范围内全部会话的详情再搜索、分页。
    pub fn list_filtered_page_with_thread_names(
        &mut self,
        codex_home: &Path,
        paths: &[PathBuf],
        filter: &LocalSessionFilter,
        offset: usize,
        limit: usize,
    ) -> LocalSessionPage {
        self.list_filtered_page_with_rules(codex_home, paths, filter, offset, limit, &[])
    }

    pub fn list_filtered_page_with_rules(
        &mut self,
        codex_home: &Path,
        paths: &[PathBuf],
        filter: &LocalSessionFilter,
        offset: usize,
        limit: usize,
        rules: &[SessionSourceRule],
    ) -> LocalSessionPage {
        self.list_index_filtered(Some(codex_home), paths, filter, offset, limit, rules)
    }

    pub fn list_page(
        &mut self,
        paths: &[PathBuf],
        offset: usize,
        limit: usize,
    ) -> LocalSessionPage {
        self.list_index_filtered(
            None,
            paths,
            &LocalSessionFilter::default(),
            offset,
            limit,
            &[],
        )
    }

    /// 每个库在短读事务内校验索引并读取详情，确保同一库的总数和页面一致。
    /// 独立数据库之间没有全局事务；同一 ID 按最新时间取值，时间相同时保留输入路径顺序。
    fn list_index_filtered(
        &mut self,
        codex_home: Option<&Path>,
        paths: &[PathBuf],
        filter: &LocalSessionFilter,
        offset: usize,
        limit: usize,
        rules: &[SessionSourceRule],
    ) -> LocalSessionPage {
        let mut page = LocalSessionPage::default();
        let mut changed = false;
        if !self.databases.iter().map(|(path, _)| path).eq(paths) {
            self.databases = paths
                .iter()
                .cloned()
                .map(|path| (path, CachedDatabase::default()))
                .collect();
            changed = true;
        }

        // 每次请求只短暂打开连接。Windows 上即使只读连接也会阻止数据库重命名或删除。
        let mut connections = Vec::with_capacity(paths.len());
        for (path, cached) in &mut self.databases {
            let result = (|| -> anyhow::Result<_> {
                if !path.try_exists()? {
                    return Ok(None);
                }
                let connection =
                    Connection::open_with_flags(path.as_path(), OpenFlags::SQLITE_OPEN_READ_ONLY)?;
                connection.busy_timeout(Duration::from_millis(250))?;
                let stamp = DatabaseStamp::read(path)?;
                Ok(Some((connection, stamp)))
            })();
            match result {
                Ok(Some(connection)) => connections.push(Some(connection)),
                result => {
                    changed |= cached.stamp.take().is_some() || !cached.index.is_empty();
                    cached.index.clear();
                    if let Err(error) = result {
                        page.errors.push(format!("{}: {error}", path.display()));
                    }
                    connections.push(None);
                }
            }
        }

        let mut snapshots = Vec::with_capacity(self.databases.len());
        let mut versions = Vec::with_capacity(self.databases.len());
        for ((path, cached), connection) in self.databases.iter_mut().zip(&connections) {
            let Some((connection, before)) = connection else {
                snapshots.push(None);
                versions.push(None);
                continue;
            };
            let result = (|| -> anyhow::Result<_> {
                let transaction = connection.unchecked_transaction()?;
                // 先固定读快照；事务后的同连接 data_version 用来防止缓存绑定到较新的文件指纹。
                transaction.query_row("SELECT COUNT(*) FROM sqlite_schema", [], |_| Ok(()))?;
                let version: i64 =
                    transaction.query_row("PRAGMA data_version", [], |row| row.get(0))?;
                #[cfg(test)]
                if let Some(after_snapshot) = self.after_snapshot.take() {
                    after_snapshot();
                }
                let stamp = DatabaseStamp::read(path)?;
                let reusable = stamp.is_some()
                    && &stamp == before
                    && stamp == cached.stamp
                    && cached
                        .refreshed_at
                        .is_some_and(|time| time.elapsed() < INDEX_MAX_AGE);
                if !reusable {
                    changed = true;
                    let query = session_query(&transaction)?;
                    let mut statement = transaction.prepare(&format!(
                        "SELECT id, updated_at_ms, cwd, archived, source, originator FROM ({query})"
                    ))?;
                    let index = statement
                        .query_map([], |row| {
                            Ok(IndexEntry {
                                id: row.get(0)?,
                                updated_at_ms: row.get(1)?,
                                project: normalized_project_path(
                                    &row.get::<_, Option<String>>(2)?.unwrap_or_default(),
                                ),
                                archived: row.get::<_, Option<i64>>(3)?.unwrap_or_default() != 0,
                                source: row.get(4).ok(),
                                originator: row.get(5).ok(),
                            })
                        })?
                        .collect::<rusqlite::Result<Vec<_>>>()?;
                    cached.index = index;
                    cached.query = query;
                    cached.refreshed_at = Some(Instant::now());
                    cached.stamp = stamp;
                }
                Ok((transaction, version))
            })();
            match result {
                Ok((transaction, version)) => {
                    snapshots.push(Some((path, transaction, &cached.index, &cached.query)));
                    versions.push(Some(version));
                }
                Err(error) => {
                    changed = true;
                    cached.stamp = None;
                    cached.index.clear();
                    page.errors.push(format!("{}: {error}", path.display()));
                    snapshots.push(None);
                    versions.push(None);
                }
            }
        }

        if changed {
            self.order.clear();
            for (source, snapshot) in snapshots.iter().enumerate() {
                if let Some((_, _, index, _)) = snapshot {
                    self.order
                        .extend((0..index.len()).map(|entry| (source, entry)));
                }
            }
            let entry = |&(source, index): &(usize, usize)| {
                &snapshots[source]
                    .as_ref()
                    .expect("索引仅来自成功的读快照")
                    .2[index]
            };
            self.order.sort_by(|left, right| {
                let (left, right) = (entry(left), entry(right));
                right
                    .updated_at_ms
                    .cmp(&left.updated_at_ms)
                    .then_with(|| right.id.cmp(&left.id))
            });
            let mut seen = HashSet::new();
            self.order
                .retain(|item| seen.insert(entry(item).id.as_str()));
        }

        let entry = |&(source, index): &(usize, usize)| {
            &snapshots[source]
                .as_ref()
                .expect("索引仅来自成功的读快照")
                .2[index]
        };
        let cwd = filter.cwd.as_deref().map(normalized_project_path);
        let names =
            codex_home.map(|home| self.thread_names.names(&home.join("session_index.jsonl")));
        let load_details = |ids_by_db: Vec<Vec<&str>>, errors: &mut Vec<String>| {
            let mut details = HashMap::new();
            for (snapshot, ids) in snapshots.iter().zip(ids_by_db) {
                let Some((path, transaction, _, query)) = snapshot else {
                    continue;
                };
                // 限制参数数量；这个数据层入口也可能被页大小更大的调用者使用。
                for chunk in ids.chunks(100) {
                    let result = (|| -> anyhow::Result<Vec<LocalSession>> {
                        let placeholders = vec!["?"; chunk.len()].join(",");
                        // automation_runs 可能为同一会话保存多次运行，只解码最新的一条。
                        let sql = format!(
                            "SELECT * FROM (
                                SELECT *, ROW_NUMBER() OVER (PARTITION BY id ORDER BY updated_at_ms DESC) AS session_rank
                                FROM ({query}) WHERE id IN ({placeholders})
                             ) WHERE session_rank = 1"
                        );
                        let mut statement = transaction.prepare(&sql)?;
                        let rows = statement.query_map(params_from_iter(chunk), |row| {
                            let mut session = read_session(row, path)?;
                            if let Some(name) = names.and_then(|names| names.get(&session.id)) {
                                session.title.clone_from(name);
                            }
                            Ok(session)
                        })?;
                        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
                    })();
                    match result {
                        Ok(rows) => {
                            details.extend(rows.into_iter().map(|row| (row.id.clone(), row)))
                        }
                        Err(error) => errors.push(format!("{}: {error}", path.display())),
                    }
                }
            }
            details
        };

        let mut candidates = self.order.iter().copied().filter_map(|item| {
            let row = entry(&item);
            let group = resolve_session_source_group(
                row.source.as_deref(),
                row.originator.as_deref(),
                rules,
            );
            filter
                .keeps_entry(row, cwd.as_deref())
                .then_some((item, group))
        });
        let terms = filter.terms();
        let mut search_candidates = Vec::new();
        let details = if terms.is_empty() {
            None
        } else {
            search_candidates.extend(candidates.by_ref());
            let mut ids_by_db = vec![Vec::new(); snapshots.len()];
            for (item, _) in &search_candidates {
                ids_by_db[item.0].push(entry(item).id.as_str());
            }
            let mut details = load_details(ids_by_db, &mut page.errors);
            details.retain(|_, session| session_matches(session, &terms));
            Some(details)
        };

        let range = offset..offset.saturating_add(limit);
        let mut group_positions: HashMap<String, usize> = HashMap::new();
        let mut projects = Vec::new();
        let mut selected = Vec::new();
        for (item, group) in candidates.chain(search_candidates) {
            let row = entry(&item);
            let id = row.id.as_str();
            if details
                .as_ref()
                .is_some_and(|details| !details.contains_key(id))
            {
                continue;
            }
            let group_index = if let Some(&index) = group_positions.get(&group.key) {
                page.source_groups[index].count += 1;
                index
            } else {
                let index = page.source_groups.len();
                group_positions.insert(group.key.clone(), index);
                page.source_groups
                    .push(SessionSourceGroupSummary::from_resolved(group, 1));
                index
            };
            if filter
                .source_group_key
                .as_ref()
                .is_some_and(|key| key != &page.source_groups[group_index].key)
            {
                continue;
            }
            if range.contains(&page.total_count) {
                selected.push((item.0, id, group_index));
            }
            projects.push(row.project.as_str());
            page.total_count += 1;
        }
        page.projects = count_projects(projects.into_iter());
        page.has_more = range.end < page.total_count;

        let mut details = details.unwrap_or_else(|| {
            let mut ids_by_db = vec![Vec::new(); snapshots.len()];
            for &(database, id, _) in &selected {
                ids_by_db[database].push(id);
            }
            load_details(ids_by_db, &mut page.errors)
        });
        let writable = codex_home.map(|home| {
            codex_plus_core::codex_sqlite::writable_session_db_paths_for_candidates(home, paths)
        });
        for (source, id, group_index) in selected {
            if let Some(mut session) = details.remove(id) {
                session.read_only = writable
                    .as_ref()
                    .is_some_and(|dbs| !dbs.contains(&paths[source]));
                session.source_group_key = Some(page.source_groups[group_index].key.clone());
                page.sessions.push(session);
            }
        }
        drop(snapshots);
        for (((path, cached), connection), version) in
            self.databases.iter_mut().zip(&connections).zip(versions)
        {
            if let Some((connection, _)) = connection {
                let after = connection
                    .query_row("PRAGMA data_version", [], |row| row.get::<_, i64>(0))
                    .ok();
                if after != version || DatabaseStamp::read(path).ok().flatten() != cached.stamp {
                    // 页面仍属于刚才的读快照，但下次请求必须重新建索引。
                    cached.stamp = None;
                }
            }
        }
        // 读事务和文件句柄都在返回前释放，不需要后台轮询清理闲置连接。
        drop(connections);
        page
    }
}

pub(super) fn read_session(row: &Row<'_>, path: &Path) -> rusqlite::Result<LocalSession> {
    Ok(LocalSession {
        id: row.get(0)?,
        title: row.get::<_, Option<String>>(1)?.unwrap_or_default(),
        cwd: row.get::<_, Option<String>>(2)?.unwrap_or_default(),
        model_provider: row.get::<_, Option<String>>(3)?.unwrap_or_default(),
        archived: row.get::<_, Option<i64>>(4)?.unwrap_or_default() != 0,
        updated_at_ms: row.get(5)?,
        rollout_path: row.get::<_, Option<String>>(6)?.unwrap_or_default(),
        db_path: path.to_string_lossy().into_owned(),
        read_only: false,
        source: row.get(7).ok(),
        originator: row.get(8).ok(),
        source_group_key: None,
    })
}

// 列表、轻量索引和当前页详情共用字段映射及子会话过滤，避免三个入口逐渐偏离。
pub(super) fn session_query(db: &Connection) -> anyhow::Result<String> {
    match schema_kind(db)? {
        Some(SchemaKind::CodexThreads) => {
            let columns = table_columns(db, "threads")?
                .into_iter()
                .collect::<HashSet<_>>();
            let column = |name, fallback| optional_column_expression(&columns, name, fallback);
            let title = column("title", "''");
            let cwd = column("cwd", "''");
            let provider = column("model_provider", "''");
            let archived = column("archived", "0");
            let rollout = column("rollout_path", "''");
            let source = column("source", "NULL");
            let originator = column("originator", "NULL");
            let updated = super::thread_updated_at_expression(&columns);
            let filter = codex_thread_filter(db)?;
            Ok(format!(
                "SELECT id, {title} AS title, {cwd} AS cwd, {provider} AS model_provider, {archived} AS archived, {updated} AS updated_at_ms, {rollout} AS rollout_path, {source} AS source, {originator} AS originator FROM threads {filter}"
            ))
        }
        Some(SchemaKind::CodexAutomationRuns) => {
            let columns = table_columns(db, "automation_runs")?
                .into_iter()
                .collect::<HashSet<_>>();
            let column = |name, fallback| optional_column_expression(&columns, name, fallback);
            let title = column("thread_title", "''");
            let cwd = column("source_cwd", "''");
            let status = column("status", "''");
            let updated = column("updated_at", "NULL");
            let created = column("created_at", "NULL");
            Ok(format!(
                "SELECT thread_id AS id, {title} AS title, {cwd} AS cwd, '' AS model_provider, LOWER({status}) = 'archived' AS archived, COALESCE({updated}, {created}) AS updated_at_ms, '' AS rollout_path, NULL AS source, NULL AS originator FROM automation_runs WHERE COALESCE(thread_id, '') <> ''"
            ))
        }
        _ => anyhow::bail!("Unsupported local storage schema"),
    }
}
