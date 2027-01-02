use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use anyhow::{Context, ensure};
use rusqlite::{Connection, OpenFlags};

use crate::session_retention_guard::{
    canonical_local_directory, metadata_is_link, validate_local_directory,
};

/// 常规读写/探测连接的默认锁等待上限，避免 Codex 活跃写 WAL 时瞬间报 SQLITE_BUSY。
const SQLITE_BUSY_TIMEOUT: Duration = Duration::from_millis(500);

/// 读取已打开 SQLite 文件的稳定身份。
/// 采集期间源文件可能被替换或轮转，路径和创建时间不足以区分，优先使用系统文件身份。
pub fn opened_file_identity(file: &fs::File) -> std::io::Result<(u64, u64)> {
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::Foundation::HANDLE;
        use windows::Win32::Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
        };

        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        unsafe {
            GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info)
                .map_err(|_| std::io::Error::last_os_error())?;
        }
        Ok((
            u64::from(info.dwVolumeSerialNumber),
            (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
        ))
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let metadata = file.metadata()?;
        Ok((metadata.dev(), metadata.ino()))
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = file;
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "opened file identity is unavailable on this platform",
        ))
    }
}

pub fn default_codex_home_dir() -> PathBuf {
    crate::codex_home::default_codex_home_dir()
}

pub fn codex_session_db_path() -> PathBuf {
    codex_session_db_path_from_home(&default_codex_home_dir())
}

pub fn codex_session_db_path_from_home(home: &Path) -> PathBuf {
    let paths = codex_session_db_paths_from_home(home);
    paths
        .iter()
        .find(|path| sqlite_has_table(path, "threads"))
        .cloned()
        .or_else(|| paths.into_iter().next())
        .unwrap_or_else(|| legacy_state_db_path(home))
}

pub fn codex_session_db_paths_from_home(home: &Path) -> Vec<PathBuf> {
    let sqlite_home = resolve_sqlite_home_home_or_default(home);
    codex_session_db_paths_in_home(&sqlite_home)
}

/// 会话列表、正文读取和扩展查询都用毫秒比较各库中的同一条记录。
pub fn thread_updated_at_expression(columns: &std::collections::HashSet<String>) -> &'static str {
    if columns.contains("updated_at_ms") && columns.contains("updated_at") {
        "COALESCE(updated_at_ms, updated_at * 1000)"
    } else if columns.contains("updated_at_ms") {
        "updated_at_ms"
    } else if columns.contains("updated_at") {
        "updated_at * 1000"
    } else if columns.contains("created_at_ms") {
        "created_at_ms"
    } else {
        "NULL"
    }
}

/// 全量探测还包括用户副本和其他配置目录，只允许修改当前会话目录中的原生库。
pub fn retention_writable_db_paths(home: &Path) -> anyhow::Result<[PathBuf; 3]> {
    let root = fs::canonicalize(resolve_sqlite_home_home_or_default(home))?;
    Ok(native_session_db_paths(&root))
}

/// 将已经过受管路径筛选的副本挂到一个连接上，由调用方用同一事务更新和校验。
/// 返回的库名与输入路径一一对应，只有内部生成的名称会拼进 SQL。
pub fn open_joined_session_dbs(paths: &[PathBuf]) -> anyhow::Result<(Connection, Vec<String>)> {
    let first = paths.first().context("未找到会话库")?;
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW;
    let db = Connection::open_with_flags(first, flags)?;
    db.busy_timeout(SQLITE_BUSY_TIMEOUT)?;
    let mut schemas = vec![String::from("main")];
    for (index, path) in paths.iter().enumerate().skip(1) {
        ensure!(fs::symlink_metadata(path)?.is_file(), "无效的会话库路径");
        let schema = format!("session_db_{index}");
        db.execute(
            &format!("ATTACH DATABASE ?1 AS {schema}"),
            [path.to_str().context("无法识别会话库路径")?],
        )?;
        schemas.push(schema);
    }
    Ok((db, schemas))
}

fn native_session_db_paths(root: &Path) -> [PathBuf; 3] {
    [
        legacy_state_db_path(root),
        root.join("sqlite/state_5.sqlite"),
        root.join("sqlite/codex-dev.db"),
    ]
}

/// 会话列表允许发现独立副本。写入只认当前 SQLite 根目录下的原生文件，保留原有优先顺序。
pub fn writable_session_db_paths_from_home(home: &Path) -> Vec<PathBuf> {
    writable_session_db_paths_for_candidates(home, &codex_session_db_paths_from_home(home))
}

/// 已持有列表读快照时直接核对这些来源，避免重新打开目录里的全部数据库。
pub fn writable_session_db_paths_for_candidates(home: &Path, candidates: &[PathBuf]) -> Vec<PathBuf> {
    let root = resolve_sqlite_home_home_or_default(home);
    let native = native_session_db_paths(&root);
    candidates
        .iter()
        .filter(|path| native.contains(path) && !path.is_symlink())
        .filter(|path| path.parent() == Some(&root) || !root.join("sqlite").is_symlink())
        .cloned()
        .collect()
}

/// 旧版独立目录库没有 threads 表，只参与侧栏维护。
pub fn writable_thread_reference_db_paths_from_home(home: &Path) -> Vec<PathBuf> {
    let root = resolve_sqlite_home_home_or_default(home);
    let native = native_session_db_paths(&root);
    codex_thread_reference_db_paths_from_home(home)
        .into_iter()
        .filter(|path| !path.is_symlink())
        .filter(|path| path.parent() == Some(&root) || !root.join("sqlite").is_symlink())
        .filter(|path| {
            native.contains(path)
                || (path == &root.join("sqlite/codex.db") && !sqlite_has_table(path, "threads"))
        })
        .collect()
}

pub fn codex_thread_history_db_path_from_home(home: &Path) -> PathBuf {
    resolve_sqlite_home_home_or_default(home).join("thread_history_1.sqlite")
}

/// 保留原有 UI 发现逻辑；自动维护使用此完整、失败即退出的只读探测。
pub fn checked_session_db_paths_from_home(home: &Path) -> anyhow::Result<Vec<PathBuf>> {
    let home = canonical_local_directory(home)?;
    let mut homes = vec![home.clone()];
    if let Some(path) = std::env::var_os("CODEX_SQLITE_HOME") {
        let path = path.to_str().context("invalid CODEX_SQLITE_HOME")?.trim();
        if !path.is_empty() {
            homes.push(PathBuf::from(path));
        }
    }
    let config = home.join("config.toml");
    if let Some(metadata) = checked_metadata(&config)? {
        ensure!(metadata.is_file(), "Codex config.toml must be a regular file");
        let config = fs::read_to_string(config)?;
        let config = config
            .trim_start_matches('\u{feff}')
            .parse::<toml_edit::DocumentMut>()
            .map_err(|_| anyhow::anyhow!("cannot parse Codex config.toml for SQLite discovery"))?;
        if let Some(item) = config.get("sqlite_home") {
            homes.push(PathBuf::from(item.as_str().context("invalid sqlite_home")?));
        }
    }

    let mut directories = std::collections::BTreeMap::new();
    for home in homes {
        validate_local_directory(&home)?;
        let sqlite = home.join("sqlite");
        if checked_metadata(&sqlite)?.is_some() {
            validate_local_directory(&sqlite)?;
            let sqlite = fs::canonicalize(&sqlite)?;
            directories.entry(sqlite.clone()).or_insert(sqlite);
        }
        let home = fs::canonicalize(&home)?;
        directories.entry(home.clone()).or_insert(home);
    }

    let mut paths = Vec::new();
    let mut identities = std::collections::HashSet::new();
    for directory in directories.into_values() {
        for entry in fs::read_dir(&directory)
            .with_context(|| format!("cannot enumerate SQLite directory {}", directory.display()))?
        {
            let path = entry?.path();
            if !path
                .extension()
                .and_then(OsStr::to_str)
                .is_some_and(|extension| {
                    ["db", "sqlite", "sqlite3"]
                        .iter()
                        .any(|expected| extension.eq_ignore_ascii_case(expected))
                })
            {
                continue;
            }
            let metadata = checked_metadata(&path)?.context("SQLite candidate disappeared")?;
            ensure!(
                metadata.is_file() && metadata.len() > 0,
                "invalid SQLite candidate: {}",
                path.display()
            );
            for suffix in ["-wal", "-shm", "-journal"] {
                let mut name = path.file_name().expect("candidate file name").to_os_string();
                name.push(suffix);
                if let Some(metadata) = checked_metadata(&path.with_file_name(name))? {
                    ensure!(metadata.is_file(), "invalid SQLite sidecar for {}", path.display());
                }
            }
            let file = fs::File::open(&path)?;
            ensure!(
                identities.insert(opened_file_identity(&file)?),
                "ambiguous SQLite aliases: {}",
                path.display()
            );
            let has_session_table = || -> rusqlite::Result<bool> {
                let db = Connection::open_with_flags(
                    &path,
                    OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
                )?;
                db.busy_timeout(std::time::Duration::ZERO)?;
                db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' \
                     AND name IN ('threads', 'automation_runs', 'inbox_items', \
                                  'thread_spawn_edges', 'thread_turns', 'thread_items'))",
                    [],
                    |row| row.get(0),
                )
            };
            if has_session_table()
                .with_context(|| format!("cannot probe SQLite schema {}", path.display()))?
            {
                paths.push(path);
            }
        }
    }
    paths.sort_unstable();
    Ok(paths)
}

fn checked_metadata(path: &Path) -> anyhow::Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            ensure!(
                !metadata_is_link(&metadata),
                "linked SQLite path: {}",
                path.display()
            );
            Ok(Some(metadata))
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("cannot inspect {}", path.display())),
    }
}

pub(crate) fn codex_session_db_paths_in_home(home: &Path) -> Vec<PathBuf> {
    let mut paths = codex_sqlite_dir_session_dbs(home);
    let legacy = legacy_state_db_path(home);
    if !paths.iter().any(|path| path == &legacy) {
        paths.push(legacy);
    }
    paths
}

pub fn codex_thread_reference_db_paths_from_home(home: &Path) -> Vec<PathBuf> {
    let sqlite_home = resolve_sqlite_home_home_or_default(home);
    let mut paths = codex_sqlite_dir_thread_reference_dbs(&sqlite_home);
    let legacy = legacy_state_db_path(&sqlite_home);
    if !paths.iter().any(|path| path == &legacy) {
        paths.push(legacy);
    }
    paths
}

/// codex 客户端日志数据库路径（固定文件名）。
pub fn codex_logs_db_path_from_home(home: &Path) -> PathBuf {
    let sqlite_home = resolve_sqlite_home_home_or_default(home);
    sqlite_home.join("logs_2.sqlite")
}

pub fn codex_sqlite_sidecar_paths(db_path: &Path) -> [PathBuf; 3] {
    let sidecar = |suffix: &str| {
        let mut os = db_path.as_os_str().to_os_string();
        os.push(suffix);
        PathBuf::from(os)
    };
    [db_path.to_path_buf(), sidecar("-wal"), sidecar("-shm")]
}

pub fn relative_to_codex_home(home: &Path, path: &Path) -> PathBuf {
    path.strip_prefix(home).unwrap_or(path).to_path_buf()
}

fn resolve_sqlite_home_from_env() -> Option<PathBuf> {
    resolve_sqlite_home(std::env::var_os("CODEX_SQLITE_HOME"))
}

pub(crate) fn resolve_sqlite_home_home_or_default(home: &Path) -> PathBuf {
    resolve_sqlite_home_from_env().unwrap_or_else(|| home.to_path_buf())
}

fn resolve_sqlite_home(value: Option<OsString>) -> Option<PathBuf> {
    let path = PathBuf::from(value?);
    (!path.as_os_str().is_empty() && path.is_dir()).then_some(path)
}

fn legacy_state_db_path(home: &Path) -> PathBuf {
    home.join("state_5.sqlite")
}

fn sqlite_dir_candidates(home: &Path) -> anyhow::Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    match fs::read_dir(home.join("sqlite")) {
        Ok(entries) => {
            for entry in entries {
                let path = entry?.path();
                if !is_sqlite_candidate(&path) || !path.metadata()?.is_file() {
                    continue;
                }
                paths.push(path);
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    sort_sqlite_candidates(&mut paths);
    Ok(paths)
}

/// 索引清理需检查所有潜在引用表。只枚举候选文件，由读取方逐库检查并传播错误。
pub fn thread_reference_db_candidates(home: &Path) -> anyhow::Result<Vec<PathBuf>> {
    let home = resolve_sqlite_home_home_or_default(home);
    let mut paths = sqlite_dir_candidates(&home)?;
    paths.push(legacy_state_db_path(&home));
    Ok(paths)
}

/// 全选时不能把未能探测的数据库当成空库，否则会错误报告整组读取成功。
pub fn session_db_paths_for_selection(home: &Path) -> anyhow::Result<Vec<PathBuf>> {
    let home = resolve_sqlite_home_home_or_default(home);
    let mut paths = Vec::new();
    for path in sqlite_dir_candidates(&home)? {
        let has_sessions = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .and_then(|db| {
                db.busy_timeout(SQLITE_BUSY_TIMEOUT)?;
                db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table'
                     AND name IN ('threads', 'automation_runs', 'inbox_items'))",
                    [],
                    |row| row.get::<_, bool>(0),
                )
            })
            .with_context(|| format!("无法检查会话数据库 {}", path.display()))?;
        if has_sessions {
            paths.push(path);
        }
    }
    paths.push(legacy_state_db_path(&home));
    Ok(paths)
}

/// 远控收尾只有确认全部受管库后才能出队。沿用可写库范围，拒绝把探测失败当成缺表。
pub fn checked_provider_sync_db_paths(home: &Path) -> anyhow::Result<Vec<PathBuf>> {
    let root = resolve_sqlite_home_home_or_default(home);
    let sqlite = root.join("sqlite");
    if let Some(meta) = checked_metadata(&sqlite)? {
        ensure!(meta.is_dir(), "invalid SQLite directory");
    }
    let legacy_catalog = sqlite.join("codex.db");
    let mut paths = Vec::new();
    for path in native_session_db_paths(&root)
        .into_iter()
        .chain([legacy_catalog.clone()])
    {
        let Some(meta) = checked_metadata(&path)? else {
            continue;
        };
        ensure!(meta.is_file(), "invalid SQLite file");
        let db = Connection::open_with_flags(
            &path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        db.busy_timeout(SQLITE_BUSY_TIMEOUT)?;
        let (threads, catalog): (bool, bool) = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='threads'),
                    EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='local_thread_catalog')",
            [], |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        if (threads || catalog) && !(path == legacy_catalog && threads) {
            paths.push(path);
        }
    }
    Ok(paths)
}

fn codex_sqlite_dir_session_dbs(home: &Path) -> Vec<PathBuf> {
    codex_sqlite_dir_dbs_with_tables(home, &["threads", "automation_runs", "inbox_items"])
}

fn codex_sqlite_dir_thread_reference_dbs(home: &Path) -> Vec<PathBuf> {
    codex_sqlite_dir_dbs_with_tables(
        home,
        &[
            "threads",
            "local_thread_catalog",
            "automation_runs",
            "inbox_items",
            "sessions",
            "messages",
            "thread_dynamic_tools",
            "thread_goals",
            "thread_spawn_edges",
            "stage1_outputs",
            "agent_job_items",
            "thread_turns",
            "thread_items",
        ],
    )
}

fn codex_sqlite_dir_dbs_with_tables(home: &Path, tables: &[&str]) -> Vec<PathBuf> {
    let sqlite_dir = home.join("sqlite");
    let Ok(entries) = fs::read_dir(sqlite_dir) else {
        return Vec::new();
    };
    let mut candidates = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_file())
        .filter(|path| is_sqlite_candidate(path))
        .filter(|path| has_any_table(path, tables))
        .collect::<Vec<_>>();
    sort_sqlite_candidates(&mut candidates);
    candidates
}

fn sort_sqlite_candidates(candidates: &mut [PathBuf]) {
    candidates.sort_by_key(|path| {
        (
            path.file_name()
                .map(|name| name != OsStr::new("codex-dev.db"))
                .unwrap_or(true),
            path.file_name().map(|name| name.to_os_string()),
        )
    });
}

fn is_sqlite_candidate(path: &Path) -> bool {
    matches!(
        path.extension().and_then(OsStr::to_str),
        Some("db") | Some("sqlite") | Some("sqlite3")
    )
}

fn has_any_table(path: &Path, tables: &[&str]) -> bool {
    tables.iter().any(|table| sqlite_has_table(path, table))
}

fn sqlite_has_table(path: &Path, table: &str) -> bool {
    let Ok(db) = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
    else {
        return false;
    };
    let _ = db.busy_timeout(SQLITE_BUSY_TIMEOUT);
    db.query_row(
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1 LIMIT 1",
        [table],
        |_| Ok(()),
    )
    .is_ok()
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SanitizeModelSuffixResult {
    pub scanned: usize,
    pub updated: usize,
}

fn connection_has_table(db: &Connection, table: &str) -> bool {
    db.query_row(
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1 LIMIT 1",
        [table],
        |_| Ok(()),
    )
    .is_ok()
}

fn connection_has_column(db: &Connection, table: &str, column: &str) -> bool {
    db.query_row(
        &format!("SELECT 1 FROM pragma_table_info('{table}') WHERE name = ?1 LIMIT 1"),
        [column],
        |_| Ok(()),
    )
    .is_ok()
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadResumeModelMetadata {
    pub thread_id: String,
    pub model: String,
    pub reasoning_effort: Option<String>,
}

/// 一次只读查询取得原生恢复所用的模型设置；不读取或改写会话正文。
pub fn thread_resume_model_metadata(
    home: &Path,
    thread_id: &str,
) -> anyhow::Result<Option<ThreadResumeModelMetadata>> {
    use rusqlite::OptionalExtension;
    anyhow::ensure!(
        !thread_id.is_empty() && thread_id.len() <= 128 && thread_id.trim() == thread_id,
        "Invalid thread ID"
    );
    let mut snapshot = None;
    for db_path in codex_session_db_paths_from_home(home) {
        if !db_path.exists() {
            continue;
        }
        let db = Connection::open_with_flags(
            &db_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?;
        db.busy_timeout(SQLITE_BUSY_TIMEOUT)?;
        if !connection_has_table(&db, "threads") {
            continue;
        }
        if !connection_has_column(&db, "threads", "model")
            || !connection_has_column(&db, "threads", "reasoning_effort")
        {
            let contains_thread: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM threads WHERE id = ?1)", [thread_id], |row| row.get(0),
            )?;
            anyhow::ensure!(!contains_thread, "Saved thread model settings are unavailable");
            continue;
        }
        let row = db.query_row(
            "SELECT model, reasoning_effort FROM threads WHERE id = ?1",
            [thread_id],
            |row| Ok((row.get::<_, Option<String>>(0)?, row.get::<_, Option<String>>(1)?)),
        ).optional()?;
        let Some((model, reasoning_effort)) = row else {
            continue;
        };
        let model = model.filter(|value| !value.trim().is_empty())
            .ok_or_else(|| anyhow::anyhow!("Saved thread model is missing"))?;
        anyhow::ensure!(
            reasoning_effort.as_ref().is_none_or(|value| !value.trim().is_empty()),
            "Saved thread reasoning effort is invalid"
        );
        let current = ThreadResumeModelMetadata {
            thread_id: thread_id.to_string(),
            model,
            reasoning_effort,
        };
        anyhow::ensure!(
            snapshot.as_ref().is_none_or(|previous| previous == &current),
            "Conflicting saved thread model settings"
        );
        snapshot = Some(current);
    }
    Ok(snapshot)
}

/// 读出「未归档目标模式任务」对应 thread 的持久化模型（取 updated_at 最新一条）。
/// 用于重启后把 config.toml 的默认 model 对齐到长线目标任务实际使用的模型，
/// 防止恢复任务静默回落到 model_list 第一条（issue #2264）。
/// 任何 schema 不匹配 / 库不可读都返回 None，由调用端回落旧行为。
pub fn latest_unarchived_goal_thread_model(home: &Path) -> Option<String> {
    for db_path in codex_session_db_paths_from_home(home) {
        if !db_path.exists() {
            continue;
        }
        let Ok(db) =
            Connection::open_with_flags(&db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        else {
            continue;
        };
        let _ = db.busy_timeout(SQLITE_BUSY_TIMEOUT);
        if !connection_has_table(&db, "automation_runs") || !connection_has_table(&db, "threads") {
            continue;
        }
        if !connection_has_column(&db, "threads", "model") {
            continue;
        }
        let Ok(model) = db.query_row(
            "SELECT t.model FROM automation_runs a \
             JOIN threads t ON t.id = a.thread_id \
             WHERE COALESCE(a.archived_reason, '') = '' AND COALESCE(t.model, '') != '' \
             ORDER BY a.updated_at DESC LIMIT 1",
            [],
            |row| row.get::<_, String>(0),
        ) else {
            continue;
        };
        let model = model.trim();
        if !model.is_empty() {
            return Some(model.to_string());
        }
    }
    None
}

/// 扫描 codex session 数据库中的 threads 表，把 model 字段里带合法后缀的
/// 记录改写为剥离后缀的 slug，使 codex 模型选择器不再显示带后缀的历史项。
pub fn sanitize_thread_model_suffixes(home: &Path) -> anyhow::Result<SanitizeModelSuffixResult> {
    sanitize_thread_model_suffixes_at(&model_cleanup_root(home)?)
}

fn sanitize_thread_model_suffixes_at(root: &Path) -> anyhow::Result<SanitizeModelSuffixResult> {
    let mut result = SanitizeModelSuffixResult::default();
    for db_path in model_maintenance_db_paths(root)? {
        let (scanned, updated) = sanitize_thread_model_suffixes_in_db(&db_path)?;
        result.scanned += scanned;
        result.updated += updated;
    }
    Ok(result)
}

/// 把仍然停留在「上一次默认模型」的会话回填为新选中的默认模型（issue #2081）。
///
/// Codex 桌面端把每个会话的模型固化在 `threads.model`，`config.toml` 顶层的
/// `model` 只影响新会话，所以切换供应商/模型后旧对话仍用创建时的旧模型。
///
/// 判据刻意收窄：只改**仍等于 `previous_model`** 的行。用户手动改过模型的会话
/// 不会命中，因而不会被回填覆盖。
///
/// 调用方负责确认 Codex 已退出（sqlite 无 WAL 写锁），并在切换成功后调用；
/// 这里不做进程探测，避免把锁等待拖进启动链路。
pub fn backfill_thread_models_to_default(
    home: &Path,
    previous_model: &str,
    new_model: &str,
) -> anyhow::Result<usize> {
    let previous_model = previous_model.trim();
    let new_model = new_model.trim();
    if previous_model.is_empty() || new_model.is_empty() || previous_model == new_model {
        return Ok(0);
    }
    let config = crate::gateway::restore::read_optional(&home.join("config.toml"))?;
    let config = crate::gateway::restore::toml_value(config.as_deref())?;
    let pending = PendingThreadModelMigration {
        from: vec![previous_model.to_owned()],
        to: new_model.to_owned(),
    };
    Ok(migrate_thread_models(home, &config, &pending)?
        .iter()
        .map(|db| db.rows.len())
        .sum())
}

/// 待迁移记录放在 codex home 下，与受管 catalog 同级；只由 Codex++ 读写。
const PENDING_THREAD_MODEL_MIGRATION_FILE: &str = "codex-plus-pending-thread-model-migration.json";

#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
struct PendingThreadModelMigration {
    /// 依次经历过的旧默认模型；连续切换 A→B→C 时 A、B 两类会话都迁到 C。
    from: Vec<String>,
    to: String,
}

fn pending_thread_model_migration_path(home: &Path) -> PathBuf {
    home.join(PENDING_THREAD_MODEL_MIGRATION_FILE)
}

/// 切换供应商/默认模型成功后调用：只记录「旧默认 → 新默认」，不碰 sqlite。
///
/// 切换时 Codex 可能仍在运行并持有 WAL 写锁，直接回填有锁冲突和覆盖用户手选的
/// 风险（#2081 维护者结论），所以拆成延迟迁移：真正的写入留给下一次启动前
/// [`apply_pending_thread_model_migration`]。
pub fn record_pending_thread_model_migration(
    home: &Path,
    previous_model: &str,
    new_model: &str,
) -> anyhow::Result<()> {
    record_pending_thread_model_migration_change(home, previous_model, new_model).map(|_| ())
}

pub(crate) fn record_pending_thread_model_migration_change(
    home: &Path,
    previous_model: &str,
    new_model: &str,
) -> anyhow::Result<Option<crate::relay_config::RelayFileChange>> {
    let previous_model = previous_model.trim();
    let new_model = new_model.trim();
    if previous_model.is_empty() || new_model.is_empty() || previous_model == new_model {
        return Ok(None);
    }
    let _guard = crate::relay_config::native_auth_write_guard(home)?;
    let path = pending_thread_model_migration_path(&home.canonicalize()?);
    let before = match fs::read(&path) {
        Ok(bytes) => Some(bytes),
        Err(error) if error.kind() == ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    let mut pending = before
        .as_deref()
        .and_then(|bytes| serde_json::from_slice::<PendingThreadModelMigration>(bytes).ok())
        .filter(|pending| pending.to.trim() == previous_model)
        .unwrap_or_default();
    if !pending.from.iter().any(|model| model == previous_model) {
        pending.from.push(previous_model.to_string());
    }
    // 切回曾经的默认模型时，它不再是「旧默认」。
    pending.from.retain(|model| model != new_model);
    pending.to = new_model.to_string();
    let written = serde_json::to_vec_pretty(&pending)?;
    if before.as_deref() == Some(written.as_slice()) {
        return Ok(None);
    }
    crate::settings::atomic_write(&path, &written)?;
    Ok(Some(crate::relay_config::RelayFileChange {
        path,
        before,
        written: Some(written),
    }))
}

/// 只读待迁移记录的目标模型，不消费文件。启动链路在消费记录之前用它判断
/// 「live 默认模型是不是用户刚明确切换过去的」（issue #3441）：是的话不得
/// 再用目标任务模型把 live 根 model 拉回去。
pub fn peek_pending_thread_model_migration_to(home: &Path) -> Option<String> {
    let path = pending_thread_model_migration_path(home);
    let bytes = fs::read(&path).ok()?;
    let pending = serde_json::from_slice::<PendingThreadModelMigration>(&bytes).ok()?;
    let to = pending.to.trim().to_string();
    (!to.is_empty()).then_some(to)
}

// 只记录迁移命中的会话。启动阶段不能持有 SQLite 写事务，失败时按库身份、会话 ID
// 和本次写入的模型做条件恢复；不反向更新其它原本就使用新模型的会话。
struct MigratedDatabase {
    path: PathBuf,
    identity: (u64, u64),
    rows: Vec<(rusqlite::types::Value, String)>,
}

struct StagedMigration {
    pending: Vec<u8>,
    target: String,
    databases: Vec<MigratedDatabase>,
}

// 管理器在调用线程同步等待内嵌 launcher 的另一条线程。以规范化的 home 关联同一轮启动，
// 仅最外层负责提交或回滚；不跨线程持有配置锁或数据库连接。
static LAUNCH_MIGRATIONS: LazyLock<Mutex<std::collections::BTreeMap<PathBuf, Option<StagedMigration>>>> =
    LazyLock::new(Mutex::default);

#[must_use]
pub struct ThreadModelMigrationGuard {
    home: Option<PathBuf>,
}

impl ThreadModelMigrationGuard {
    pub fn begin(home: &Path) -> anyhow::Result<Self> {
        if !pending_thread_model_migration_path(home).try_exists()? {
            return Ok(Self { home: None });
        }
        let home = home.canonicalize()?;
        let mut launches = LAUNCH_MIGRATIONS.lock().unwrap_or_else(|error| error.into_inner());
        if launches.contains_key(&home) {
            return Ok(Self { home: None });
        }
        launches.insert(home.clone(), None);
        Ok(Self { home: Some(home) })
    }

    pub fn commit(mut self) -> anyhow::Result<()> {
        self.finish(true)
    }

    pub fn rollback(mut self) -> anyhow::Result<()> {
        self.finish(false)
    }

    fn finish(&mut self, success: bool) -> anyhow::Result<()> {
        let Some(home) = self.home.take() else {
            return Ok(());
        };
        let guard = crate::relay_config::native_auth_write_guard(&home);
        let staged = LAUNCH_MIGRATIONS.lock().unwrap_or_else(|error| error.into_inner())
            .remove(&home)
            .flatten();
        let Some(staged) = staged else {
            return Ok(());
        };
        let _guard = guard?;
        if success {
            consume_unchanged_pending(&pending_thread_model_migration_path(&home), &staged.pending)
        } else {
            restore_migrated_threads(&staged)
        }
    }
}

impl Drop for ThreadModelMigrationGuard {
    fn drop(&mut self) {
        if let Err(error) = self.finish(false) {
            let _ = crate::diagnostic_log::append_diagnostic_log(
                "launcher.thread_model_rollback_failed",
                serde_json::json!({ "error": error.to_string() }),
            );
        }
    }
}

fn consume_unchanged_pending(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    match fs::read(path) {
        Ok(current) if current == bytes => fs::remove_file(path)?,
        Ok(_) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

/// 启动前回填会话；由启动事务在就绪后消费记录。直接调用时保留立即消费语义。
pub fn apply_pending_thread_model_migration(home: &Path, enabled: bool) -> anyhow::Result<usize> {
    if !pending_thread_model_migration_path(home).try_exists()? {
        return Ok(0);
    }
    let _guard = crate::relay_config::native_auth_write_guard(home)?;
    let home = home.canonicalize()?;
    let path = pending_thread_model_migration_path(&home);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error.into()),
    };
    if LAUNCH_MIGRATIONS.lock().unwrap_or_else(|error| error.into_inner())
        .get(&home).is_some_and(Option::is_some)
    {
        return Ok(0);
    }
    let mut staged = StagedMigration {
        pending: bytes,
        target: String::new(),
        databases: Vec::new(),
    };
    if enabled {
        let pending = serde_json::from_slice::<PendingThreadModelMigration>(&staged.pending)
            .context("无法读取会话模型迁移记录")?;
        // 兼容旧版本回滚后遗留的记录。只有 live 仍以该目标为默认模型才迁移会话。
        let config = crate::gateway::restore::read_optional(&home.join("config.toml"))?;
        let config = crate::gateway::restore::toml_value(config.as_deref())?;
        let model = config.get("model").and_then(|value| value.as_str());
        if model.map(str::trim) == Some(pending.to.trim()) && !pending.to.trim().is_empty() {
            staged.databases = migrate_thread_models(&home, &config, &pending)?;
            staged.target = pending.to.trim().to_owned();
        }
    }
    let updated = staged.databases.iter().map(|db| db.rows.len()).sum();
    let mut launches = LAUNCH_MIGRATIONS.lock().unwrap_or_else(|error| error.into_inner());
    if let Some(slot) = launches.get_mut(&home) {
        *slot = Some(staged);
    } else {
        drop(launches);
        consume_unchanged_pending(&path, &staged.pending)?;
    }
    Ok(updated)
}

fn model_cleanup_root(home: &Path) -> anyhow::Result<PathBuf> {
    let config = crate::gateway::restore::read_optional(&home.join("config.toml"))?;
    let config = crate::gateway::restore::toml_value(config.as_deref())?;
    let (root, _) = model_maintenance_root(home, &config, std::env::var_os("CODEX_SQLITE_HOME"))?;
    Ok(root)
}

// 启动前的后缀清理、日志清理和迁移必须指向同一目录，不能回退到 CODEX_HOME 的旧库。
fn model_maintenance_root(
    home: &Path,
    config: &serde_json::Value,
    override_path: Option<OsString>,
) -> anyhow::Result<(PathBuf, bool)> {
    let explicit = match override_path.filter(|path| !path.is_empty()) {
        Some(path) => Some(PathBuf::from(path)),
        None => config
            .get("sqlite_home")
            .map(|value| {
                let path = value.as_str().context("无效的 sqlite_home")?;
                ensure!(!path.trim().is_empty(), "无效的 sqlite_home");
                Ok::<_, anyhow::Error>(home.join(path))
            })
            .transpose()?,
    };
    let root = explicit.as_deref().unwrap_or(home).canonicalize()?;
    ensure!(root.is_dir(), "无法访问会话数据库目录");
    Ok((root, explicit.is_some()))
}

fn model_maintenance_db_paths(root: &Path) -> anyhow::Result<Vec<PathBuf>> {
    if let Some(metadata) = checked_metadata(&root.join("sqlite"))? {
        ensure!(metadata.is_dir(), "无法访问会话数据库子目录");
    }
    let mut paths = Vec::new();
    for path in native_session_db_paths(root) {
        let Some(metadata) = checked_metadata(&path)? else {
            continue;
        };
        ensure!(metadata.is_file() && metadata.len() > 0, "无效的会话数据库");
        paths.push(path);
    }
    Ok(paths)
}

/// 显式目录离线、变空或不可读时保留记录，等待下次启动重试。
fn migration_db_paths(
    home: &Path,
    config: &serde_json::Value,
    override_path: Option<OsString>,
) -> anyhow::Result<Vec<PathBuf>> {
    let (root, explicit) = model_maintenance_root(home, config, override_path)?;
    let paths = model_maintenance_db_paths(&root)?;
    ensure!(!explicit || !paths.is_empty(), "指定目录下的会话数据库暂不可用");
    Ok(paths)
}

fn migration_file_identity(path: &Path) -> anyhow::Result<(u64, u64)> {
    // Unix 上在事务中打开再关闭同一路径会释放进程的 SQLite 文件锁。
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let metadata = checked_metadata(path)?.context("会话数据库已移除")?;
        Ok((metadata.dev(), metadata.ino()))
    }
    #[cfg(not(unix))]
    {
        Ok(opened_file_identity(&fs::File::open(path)?)?)
    }
}

fn migrate_thread_models(
    home: &Path,
    config: &serde_json::Value,
    pending: &PendingThreadModelMigration,
) -> anyhow::Result<Vec<MigratedDatabase>> {
    let paths = migration_db_paths(home, config, std::env::var_os("CODEX_SQLITE_HOME"))?;
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    let (mut db, schemas) = open_joined_session_dbs(&paths)?;
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let mut changed = Vec::new();
    let target = pending.to.trim();
    for (path, schema) in paths.into_iter().zip(schemas) {
        // 缺表或缺列可以跳过；忙锁、损坏、权限等错误必须传播，整个事务回滚。
        let has_model: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('threads', ?1) WHERE name='model')",
            [&schema],
            |row| row.get(0),
        )?;
        if !has_model {
            continue;
        }
        let mut rows = Vec::new();
        let mut update = tx.prepare(&format!(
            "UPDATE {schema}.threads SET model = ?1 WHERE model = ?2 RETURNING id"
        ))?;
        for source in &pending.from {
            let source = source.trim();
            if source.is_empty() || source == target {
                continue;
            }
            let ids = update.query_map([target, source], |row| row.get(0))?;
            for id in ids {
                let id = id?;
                ensure!(id != rusqlite::types::Value::Null, "缺少会话 ID，无法安全迁移");
                rows.push((id, source.to_owned()));
            }
        }
        if !rows.is_empty() {
            changed.push(MigratedDatabase {
                identity: migration_file_identity(&path)?,
                path,
                rows,
            });
        }
    }
    tx.commit()?;
    Ok(changed)
}

fn restore_migrated_threads(staged: &StagedMigration) -> anyhow::Result<()> {
    if staged.databases.is_empty() {
        return Ok(());
    }
    let paths = staged.databases.iter().map(|db| db.path.clone()).collect::<Vec<_>>();
    let (mut db, schemas) = open_joined_session_dbs(&paths)?;
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    for (saved, schema) in staged.databases.iter().zip(schemas) {
        ensure!(
            migration_file_identity(&saved.path)? == saved.identity,
            "会话数据库已被替换，无法恢复模型"
        );
        let mut update = tx.prepare(&format!(
            "UPDATE {schema}.threads SET model = ?1 WHERE id = ?2 AND model = ?3"
        ))?;
        for (id, previous) in &saved.rows {
            update.execute(rusqlite::params![previous, id, staged.target])?;
        }
    }
    tx.commit()?;
    Ok(())
}

/// 同时清理 threads.model 与 logs_2.sqlite 中残留的带后缀模型名。
/// 返回的 scanned/updated 只统计 threads 表的改动数量；日志清理仅作为副作用。
pub fn sanitize_historical_model_suffixes(
    home: &Path,
) -> anyhow::Result<SanitizeModelSuffixResult> {
    let root = model_cleanup_root(home)?;
    let result = sanitize_thread_model_suffixes_at(&root)?;
    if let Err(error) = sanitize_logs_model_suffixes(&root) {
        // 日志清理失败不应阻断启动流程，仅记录诊断日志。
        let _ = crate::diagnostic_log::append_diagnostic_log(
            "codex_sqlite.sanitize_logs_model_suffixes_failed",
            serde_json::json!({
                "error": error.to_string(),
            }),
        );
    }
    Ok(result)
}

fn sanitize_thread_model_suffixes_in_db(db_path: &Path) -> anyhow::Result<(usize, usize)> {
    let mut conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    conn.busy_timeout(SQLITE_BUSY_TIMEOUT)?;
    let tx = conn.transaction()?;
    let has_model = tx
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'threads' LIMIT 1",
            [],
            |_| Ok(()),
        )
        .is_ok()
        && tx
            .query_row(
                "SELECT 1 FROM pragma_table_info('threads') WHERE name = 'model' LIMIT 1",
                [],
                |_| Ok(()),
            )
            .is_ok();
    if !has_model {
        return Ok((0, 0));
    }

    let mut stmt = tx.prepare("SELECT id, model FROM threads WHERE model LIKE '%[%'")?;
    let rows: Vec<(String, String)> = stmt
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .filter_map(Result::ok)
        .collect();
    drop(stmt);

    let scanned = rows.len();
    let mut updated = 0;
    for (id, model) in rows {
        let (slug, suffix_window) = crate::model_suffix::parse_model_suffix(&model);
        if suffix_window.is_some() && slug != model {
            tx.execute("UPDATE threads SET model = ?1 WHERE id = ?2", [&slug, &id])?;
            updated += 1;
        }
    }
    tx.commit()?;
    Ok((scanned, updated))
}

/// 日志清理每批处理的行数。feedback_log_body 是完整请求/响应文本，命中行总量
/// 可达 GB 级，一次性 collect 会把整表读进内存（issue #2244 的冷启动卡顿）。
const LOG_SANITIZE_BATCH_SIZE: i64 = 500;

/// 清理 logs_2.sqlite 中 feedback_log_body 字段里包含模型后缀的日志。
/// 这些日志只是历史记录，不会直接影响模型选择器，但清理后可避免
/// 诊断/遥测中继续出现已废弃的带后缀模型名。
///
/// issue #2244：原实现对 logs 表跑无短路的全表 content 扫描
/// （`SELECT rowid, feedback_log_body FROM logs WHERE feedback_log_body LIKE '%[%'`），
/// 每次启动都要把命中行整段读进内存，且没有任何「上次已清理」的记忆。
/// 现在先做一次 COUNT 预检（干净机器上通常是 0，直接返回、连事务都不开），
/// 命中时再按 rowid 分批读、逐批写。
fn sanitize_logs_model_suffixes(root: &Path) -> anyhow::Result<()> {
    let db_path = root.join("logs_2.sqlite");
    let Some(metadata) = checked_metadata(&db_path)? else {
        return Ok(());
    };
    ensure!(metadata.is_file(), "无效的日志数据库");
    let mut conn = Connection::open_with_flags(
        &db_path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    conn.busy_timeout(SQLITE_BUSY_TIMEOUT)?;
    let has_table = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'logs' LIMIT 1",
            [],
            |_| Ok(()),
        )
        .is_ok();
    if !has_table {
        return Ok(());
    }
    let has_body = conn
        .query_row(
            "SELECT 1 FROM pragma_table_info('logs') WHERE name = 'feedback_log_body' LIMIT 1",
            [],
            |_| Ok(()),
        )
        .is_ok();
    if !has_body {
        return Ok(());
    }
    // 短路预检：收窄到数字+K/M+] 模式，跳过日志中大量的普通 JSON 数组，命中为 0 时直接返回。
    let candidates: i64 = conn.query_row(
        "SELECT COUNT(*) FROM logs WHERE feedback_log_body GLOB '*[0-9][KkMm]]*'",
        [],
        |row| row.get(0),
    )?;
    if candidates == 0 {
        return Ok(());
    }

    let mut cursor = i64::MIN;
    loop {
        // 分批：每轮只把这一批的 rowid 与 body 读进内存，避免整表驻留。
        let mut stmt = conn.prepare(
            "SELECT rowid, feedback_log_body FROM logs \
             WHERE rowid > ?1 AND feedback_log_body GLOB '*[0-9][KkMm]]*' \
             ORDER BY rowid LIMIT ?2",
        )?;
        let rows: Vec<(i64, String)> = stmt
            .query_map(rusqlite::params![cursor, LOG_SANITIZE_BATCH_SIZE], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(stmt);
        if rows.is_empty() {
            break;
        }
        let last_rowid = rows[rows.len() - 1].0;
        // 用保守模式匹配：包含 '[' 且以 ']%' 或包含 '[1M]' 等常见后缀。
        // 这里只替换明确符合 parse_model_suffix 规则的模型名，避免误改无关日志文本。
        let tx = conn.transaction()?;
        let mut update = tx.prepare("UPDATE logs SET feedback_log_body = ?1 WHERE rowid = ?2")?;
        for (rowid, body) in rows {
            let sanitized = sanitize_model_suffixes_in_text(&body);
            if sanitized != body {
                update.execute([&sanitized, &rowid.to_string()])?;
            }
        }
        drop(update);
        tx.commit()?;

        if last_rowid <= cursor {
            // 防御性终止：rowid 没前进说明查询语义与预期不符，继续会死循环。
            break;
        }
        cursor = last_rowid;
    }
    Ok(())
}

/// 在一段文本中把所有符合 "slug[<number>K|M]" 格式的模型窗口后缀替换为纯 slug。
/// 只处理明确看起来像窗口大小后缀的形式（如 [1M]、[200K]），避免误改普通数组下标。
pub(crate) fn sanitize_model_suffixes_in_text(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut result = String::with_capacity(text.len());
    let mut last = 0; // 上次已复制到 result 的字符索引
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '[' {
            // 向后找窗口后缀：数字 + K/M（大小写均可）
            let digits_start = i + 1;
            let mut j = digits_start;
            while j < chars.len() && chars[j].is_ascii_digit() {
                j += 1;
            }
            let has_digits = j > digits_start;
            let unit_seen = j < chars.len() && matches!(chars[j], 'K' | 'k' | 'M' | 'm');
            if unit_seen {
                j += 1;
            }
            if has_digits && unit_seen && j < chars.len() && chars[j] == ']' {
                // 向前找 slug
                let mut slug_start = i;
                while slug_start > 0 && is_model_id_char(chars[slug_start - 1]) {
                    slug_start -= 1;
                }
                if slug_start < i {
                    result.extend(chars[last..slug_start].iter());
                    result.extend(chars[slug_start..i].iter());
                    last = j + 1;
                    i = j + 1;
                    continue;
                }
            }
        }
        i += 1;
    }
    result.extend(chars[last..].iter());
    result
}

fn is_model_id_char(c: char) -> bool {
    c.is_alphanumeric() || c == '.' || c == '/' || c == '_' || c == '-' || c == ':'
}

#[cfg(test)]
mod tests {
    use super::codex_logs_db_path_from_home;
    use super::codex_session_db_paths_from_home;
    use super::codex_session_db_paths_in_home;
    use super::codex_thread_reference_db_paths_from_home;
    use super::resolve_sqlite_home;
    use super::resolve_sqlite_home_from_env;
    use super::resolve_sqlite_home_home_or_default;
    use super::sanitize_model_suffixes_in_text;
    use std::ffi::OsString;
    use std::sync::Mutex;

    static SQLITE_HOME_MUTEX: Mutex<()> = Mutex::new(());

    fn with_sqlite_home_env<T, F: FnOnce() -> T>(value: Option<&std::path::Path>, action: F) -> T {
        let _guard = SQLITE_HOME_MUTEX.lock().unwrap();
        let previous = std::env::var_os("CODEX_SQLITE_HOME");
        match value {
            Some(value) => unsafe { std::env::set_var("CODEX_SQLITE_HOME", value) },
            None => unsafe { std::env::remove_var("CODEX_SQLITE_HOME") },
        }
        let result = action();
        match previous {
            Some(value) => unsafe { std::env::set_var("CODEX_SQLITE_HOME", value) },
            None => unsafe { std::env::remove_var("CODEX_SQLITE_HOME") },
        }
        result
    }

    #[test]
    fn migration_never_falls_back_from_an_explicit_offline_environment_path() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        let external = home.join("external");
        let offline = home.join("offline");
        let config = serde_json::json!({"sqlite_home": home});
        std::fs::create_dir(&external).unwrap();
        for path in [home, &external] {
            rusqlite::Connection::open(path.join("state_5.sqlite")).unwrap()
                .execute_batch("CREATE TABLE threads (id INTEGER PRIMARY KEY, model TEXT)").unwrap();
        }
        let discover = || super::migration_db_paths(home, &config, Some(external.clone().into()));
        let expected = external.join("state_5.sqlite").canonicalize().unwrap();
        assert_eq!(discover().unwrap(), [expected.clone()]);
        std::fs::rename(&external, &offline).unwrap();
        assert!(discover().is_err());
        std::fs::rename(offline, &external).unwrap();
        assert_eq!(discover().unwrap(), [expected]);
    }

    #[test]
    fn resolves_existing_sqlite_home() {
        let temp = tempfile::tempdir().expect("create temp dir");
        assert_eq!(
            resolve_sqlite_home(Some(OsString::from(temp.path()))),
            Some(temp.path().to_path_buf())
        );
    }

    #[test]
    fn ignores_missing_sqlite_home() {
        let temp = tempfile::tempdir().expect("create temp dir");
        assert_eq!(
            resolve_sqlite_home(Some(OsString::from(temp.path().join("missing")))),
            None
        );
    }

    #[test]
    fn finds_session_databases_relative_to_sqlite_home() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let sqlite_dir = temp.path().join("sqlite");
        std::fs::create_dir(&sqlite_dir).expect("create sqlite dir");
        let database = sqlite_dir.join("codex-dev.db");
        let connection = rusqlite::Connection::open(&database).expect("create database");
        connection
            .execute("CREATE TABLE threads (id TEXT PRIMARY KEY)", [])
            .expect("create threads table");
        drop(connection);

        assert_eq!(
            codex_session_db_paths_in_home(temp.path()),
            vec![database, temp.path().join("state_5.sqlite")]
        );
    }

    #[test]
    fn resolves_sqlite_home_override_from_env_before_home() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let home = temp.path().join("home");
        let sqlite_home = temp.path().join("sqlite-override");
        std::fs::create_dir_all(&home).expect("create home");
        std::fs::create_dir_all(&sqlite_home).expect("create sqlite override home");

        with_sqlite_home_env(Some(&sqlite_home), || {
            assert_eq!(resolve_sqlite_home_from_env(), Some(sqlite_home.clone()));
            assert_eq!(resolve_sqlite_home_home_or_default(&home), sqlite_home);
        });
    }

    #[test]
    fn session_thread_reference_and_logs_paths_share_sqlite_home_override() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let home = temp.path().join("home");
        let sqlite_home = temp.path().join("sqlite-override");
        let legacy_logs = home.join("logs_2.sqlite");
        let legacy_session = home.join("state_5.sqlite");
        std::fs::create_dir_all(&home).expect("create home");
        std::fs::create_dir_all(&sqlite_home.join("sqlite")).expect("create override sqlite dir");

        let thread_reference_db = sqlite_home.join("sqlite").join("threads-reference.db");
        let connection =
            rusqlite::Connection::open(&thread_reference_db).expect("create thread reference db");
        connection
            .execute("CREATE TABLE threads (id TEXT PRIMARY KEY)", [])
            .expect("create threads table");
        connection
            .execute("CREATE TABLE messages (id TEXT PRIMARY KEY)", [])
            .expect("create messages table");
        drop(connection);

        let session_db = sqlite_home.join("state_5.sqlite");
        let connection = rusqlite::Connection::open(&session_db).expect("create session db");
        connection
            .execute("CREATE TABLE threads (id TEXT PRIMARY KEY)", [])
            .expect("create threads table");
        drop(connection);

        std::fs::write(&legacy_logs, b"legacy logs").expect("write legacy logs");
        std::fs::write(&legacy_session, b"legacy state").expect("write legacy session");

        with_sqlite_home_env(Some(&sqlite_home), || {
            let session_paths = codex_session_db_paths_from_home(&home);
            let thread_reference_paths = codex_thread_reference_db_paths_from_home(&home);
            let logs_path = codex_logs_db_path_from_home(&home);

            assert!(session_paths.contains(&session_db));
            assert!(!session_paths.iter().any(|path| path == &legacy_session));
            assert_eq!(logs_path, sqlite_home.join("logs_2.sqlite"));
            assert!(thread_reference_paths.contains(&thread_reference_db));
            assert!(
                !thread_reference_paths
                    .iter()
                    .any(|path| path == &legacy_session)
            );
        });
    }

    #[test]
    fn missing_override_falls_back_to_codex_home() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let home = temp.path().join("home");
        let missing_sqlite_home = temp.path().join("missing-sqlite-home");
        let home_sqlite = home.join("sqlite");
        let home_db = home_sqlite.join("codex-dev.db");
        std::fs::create_dir_all(&home_sqlite).expect("create home sqlite dir");
        let connection = rusqlite::Connection::open(&home_db).expect("create home db");
        connection
            .execute("CREATE TABLE threads (id TEXT PRIMARY KEY)", [])
            .expect("create threads table");
        drop(connection);

        with_sqlite_home_env(Some(&missing_sqlite_home), || {
            let session_paths = codex_session_db_paths_from_home(&home);
            assert!(session_paths.contains(&home_db));
            assert_eq!(
                codex_logs_db_path_from_home(&home),
                home.join("logs_2.sqlite")
            );
        });
    }

    #[test]
    fn strips_trailing_suffix_from_model_names() {
        assert_eq!(
            sanitize_model_suffixes_in_text("model=deepseek-v4-flash[1M]"),
            "model=deepseek-v4-flash"
        );
        assert_eq!(
            sanitize_model_suffixes_in_text("nvidia/nemotron-3-super-120b-a12b:free[1M]"),
            "nvidia/nemotron-3-super-120b-a12b:free"
        );
        assert_eq!(sanitize_model_suffixes_in_text("glm-5.2[1M]"), "glm-5.2");
    }

    #[test]
    fn leaves_non_model_brackets_unchanged() {
        assert_eq!(
            sanitize_model_suffixes_in_text("array[0] and foo[bar]"),
            "array[0] and foo[bar]"
        );
        assert_eq!(
            sanitize_model_suffixes_in_text("some [placeholder] text"),
            "some [placeholder] text"
        );
    }

    #[test]
    fn leaves_text_without_brackets_unchanged() {
        let text = "no suffix here";
        assert_eq!(sanitize_model_suffixes_in_text(text), text);
    }

    #[test]
    fn sidecar_paths_append_wal_and_shm_suffixes() {
        let db = std::path::PathBuf::from("/tmp/logs_2.sqlite");
        assert_eq!(
            super::codex_sqlite_sidecar_paths(&db),
            [
                std::path::PathBuf::from("/tmp/logs_2.sqlite"),
                std::path::PathBuf::from("/tmp/logs_2.sqlite-wal"),
                std::path::PathBuf::from("/tmp/logs_2.sqlite-shm"),
            ]
        );
    }

    #[test]
    fn sanitize_logs_glob_matches_case_insensitive_suffixes_and_skips_plain_arrays() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let logs_path = temp.path().join("logs_2.sqlite");
        let conn = rusqlite::Connection::open(&logs_path).expect("open logs db");
        conn.execute(
            "CREATE TABLE logs (id INTEGER PRIMARY KEY AUTOINCREMENT, feedback_log_body TEXT)",
            [],
        )
        .expect("create logs table");
        for body in [
            r#"model=claude-sonnet[200k]"#,
            r#"model=glm-5[1m]"#,
            r#"model=gpt-5[128K]"#,
            r#"{"items":[1,2,3],"note":"[placeholder]"}"#,
        ] {
            conn.execute("INSERT INTO logs (feedback_log_body) VALUES (?1)", [body])
                .expect("insert log");
        }
        drop(conn);

        // 日志库路径受 CODEX_SQLITE_HOME 影响，和改这个变量的用例共用一把锁。
        with_sqlite_home_env(None, || super::sanitize_logs_model_suffixes(temp.path()))
            .expect("sanitize logs");

        let conn = rusqlite::Connection::open(&logs_path).expect("reopen logs db");
        let mut stmt = conn
            .prepare("SELECT feedback_log_body FROM logs ORDER BY id")
            .unwrap();
        let bodies: Vec<String> = stmt
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            bodies,
            vec![
                r#"model=claude-sonnet"#,
                r#"model=glm-5"#,
                r#"model=gpt-5"#,
                r#"{"items":[1,2,3],"note":"[placeholder]"}"#,
            ]
        );
    }
}
