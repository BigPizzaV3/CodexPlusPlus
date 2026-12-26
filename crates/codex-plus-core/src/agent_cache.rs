//! AI 应用缓存白名单。清理只接受后端扫描快照，逐文件删除，不递归删除目录。

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, Metadata};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, ensure};
use serde::Serialize;

use crate::paths;

const MIN_AGE: Duration = Duration::from_secs(24 * 60 * 60);
const PLAN_TTL: Duration = Duration::from_secs(10 * 60);
const MAX_ENTRIES: usize = 100_000;
const CACHE_NAMES: &[&str] = &[
    "Cache",
    "Code Cache",
    "GPUCache",
    "DawnGraphiteCache",
    "DawnWebGPUCache",
    "GraphiteDawnCache",
    "ShaderCache",
    "GrShaderCache",
];

#[derive(Debug, Clone)]
struct CacheRoot {
    app: String,
    kind: &'static str,
    path: PathBuf,
    cleanable: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CacheGroup {
    pub id: String,
    pub app: String,
    pub kind: String,
    pub path: String,
    pub total_bytes: u64,
    pub eligible_bytes: u64,
    pub eligible_files: usize,
    pub skipped_files: usize,
    pub cleanable: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CacheReport {
    pub scan_id: String,
    pub groups: Vec<CacheGroup>,
    pub warnings: Vec<String>,
}

#[derive(Debug)]
struct CacheFile {
    group: String,
    path: PathBuf,
    size: u64,
    modified: SystemTime,
    identity: FileIdentity,
}

#[derive(Debug, PartialEq)]
struct FileIdentity {
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
    created: Option<SystemTime>,
}

impl FileIdentity {
    fn of(metadata: &Metadata) -> Self {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Self {
            #[cfg(unix)]
            device: metadata.dev(),
            #[cfg(unix)]
            inode: metadata.ino(),
            created: metadata.created().ok(),
        }
    }
}

/// data 层在备份写锁和恢复状态锁内逐份提供超过保留期限的清单及正文。
pub type BackupInventory = fn(&Path, &mut dyn FnMut(&[PathBuf])) -> Result<()>;

pub struct CachePlan {
    pub report: CacheReport,
    home: PathBuf,
    roots: Vec<CacheRoot>,
    files: Vec<CacheFile>,
    backup_inventory: Option<BackupInventory>,
    backups: BTreeMap<PathBuf, Vec<CacheFile>>,
    locations: Option<CacheLocations>,
    created: SystemTime,
}

#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CacheCleanResult {
    pub removed_files: usize,
    // 按扫描的文件长度累计，不把逻辑大小宣传成实际磁盘释放量。
    pub removed_bytes: u64,
    pub skipped_files: usize,
    pub failures: Vec<String>,
}

pub fn scan_default() -> Result<CachePlan> {
    scan_current(None)
}

pub fn scan_default_with_backups(inventory: BackupInventory) -> Result<CachePlan> {
    scan_current(Some(inventory))
}

#[derive(PartialEq)]
struct CacheLocations {
    home: PathBuf,
    codex: PathBuf,
    state: PathBuf,
}

impl CacheLocations {
    fn current() -> Result<Self> {
        Ok(Self {
            home: crate::user_dirs::BaseDirs::new()
                .context("无法识别用户目录")?
                .home_dir()
                .canonicalize()?,
            codex: crate::codex_home::default_codex_home_dir(),
            state: paths::default_app_state_dir(),
        })
    }

    fn roots(&self) -> Result<Vec<CacheRoot>> {
        discover_roots_in(&self.home, &self.codex, &self.state)
    }
}

fn scan_current(inventory: Option<BackupInventory>) -> Result<CachePlan> {
    let locations = CacheLocations::current()?;
    let mut plan = scan_with_inventory(&locations.home, locations.roots()?, SystemTime::now(), inventory)?;
    plan.locations = Some(locations);
    Ok(plan)
}

pub fn in_managed_cache(path: &Path) -> bool {
    let Ok(roots) = CacheLocations::current().and_then(|locations| locations.roots()) else {
        return false;
    };
    let target = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    roots.iter().any(|root| {
        let directory = root.path.canonicalize().unwrap_or_else(|_| root.path.clone());
        relative_cache_path(&directory, &target).is_some()
    })
}

#[cfg(test)]
fn discover_roots(home: &Path, codex: &Path) -> Result<Vec<CacheRoot>> {
    discover_roots_in(home, codex, &home.join(".codex-session-delete"))
}

fn discover_roots_in(home: &Path, codex: &Path, state: &Path) -> Result<Vec<CacheRoot>> {
    let mut roots = Vec::new();
    let mut add = |app: &str, kind, path: PathBuf, cleanable| {
        roots.push(CacheRoot {
            app: app.into(),
            kind,
            path,
            cleanable,
        });
    };
    // CODEX_HOME 在用户目录外或通过符号链接配置时，只忽略这部分。
    add("Codex", "cache", codex.join("cache"), true);
    add("Codex", "temporary", codex.join(".tmp"), false);
    // 未接入备份保留策略时只能统计，绝不按普通缓存逐文件删除。
    add("Codex++", "backup", state.join("backups"), false);
    add("Codex++", "update", state.join("updates"), true);
    add("Claude", "cache", home.join(".claude/cache"), true);

    #[cfg(target_os = "macos")]
    {
        for (app, name) in [
            ("Codex", "Codex"),
            ("Codex", "com.openai.codex"),
            ("Codex++", "com.bigpizzav3.codexplusplus.current-build"),
            ("Claude", "com.anthropic.claudefordesktop"),
            ("Claude", "local.claudecodecn.claude"),
            ("Claude", "claude-cli-nodejs"),
        ] {
            add(app, "cache", home.join("Library/Caches").join(name), true);
        }
        for name in [
            "com.anthropic.claudefordesktop.ShipIt",
            "local.claudecodecn.claude.ShipIt",
        ] {
            add(
                "Claude",
                "update",
                home.join("Library/Caches").join(name),
                true,
            );
        }
        for (app, name) in [
            ("Codex", "com.openai.codex"),
            ("Claude", "Claude"),
            ("Claude", "Claude-3p"),
        ] {
            add(app, "logs", home.join("Library/Logs").join(name), true);
        }
    }

    let mut app_data = Vec::new();
    #[cfg(target_os = "macos")]
    for (app, name) in [
        ("Codex", "Codex"),
        ("Claude", "Claude"),
        ("Claude", "Claude-3p"),
    ] {
        app_data.push((app, home.join("Library/Application Support").join(name)));
    }
    #[cfg(target_os = "windows")]
    {
        let roaming = std::env::var_os("APPDATA").map(PathBuf::from);
        let local = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
        app_data.extend(windows_app_data(roaming.as_deref(), local.as_deref()));
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    for app in ["Codex", "Claude"] {
        app_data.push((app, home.join(".config").join(app)));
    }
    for (app, base) in app_data {
        add_app_cache_roots(&mut roots, app, &base, home)?;
    }
    // 独立实例可以位于白名单目录内，不能因去重把撤销备份交给外层缓存处理。
    roots.retain(|root| {
        is_state_group(&root.app, root.kind)
            || !inside_state(&root.path, state)
    });
    roots.sort_by(|a, b| {
        a.path
            .components()
            .count()
            .cmp(&b.path.components().count())
            .then_with(|| a.path.cmp(&b.path))
    });
    roots.dedup_by(|a, b| a.path == b.path);
    // 自定义 CODEX_HOME 可能落在另一白名单目录内，避免重复统计或重复清理。
    let mut distinct: Vec<CacheRoot> = Vec::new();
    for root in roots {
        if is_state_group(&root.app, root.kind) || !distinct
            .iter()
            .any(|parent| relative_cache_path(&parent.path, &root.path).is_some())
        {
            distinct.push(root);
        }
    }
    Ok(distinct)
}

fn is_state_group(app: &str, kind: &str) -> bool {
    app == "Codex++" && matches!(kind, "backup" | "update")
}

fn inside_state(path: &Path, state: &Path) -> bool {
    relative_cache_path(state, path).is_some()
        || relative_cache_path(&paths::default_state_base_dir(), path).is_some()
}

#[cfg(windows)]
fn windows_app_data(roaming: Option<&Path>, local: Option<&Path>) -> Vec<(&'static str, PathBuf)> {
    let mut paths = Vec::new();
    if let Some(roaming) = roaming {
        for app in ["Codex", "Claude"] {
            paths.push((app, roaming.join(app)));
        }
    }
    if let Some(local) = local {
        // 复用启动器支持的官方包身份；不递归搜索 Packages，也不扫描整个 LocalCache。
        for family in crate::app_paths::OPENAI_PACKAGE_FAMILY_NAMES {
            paths.push((
                "Codex",
                local
                    .join("Packages")
                    .join(family)
                    .join("LocalCache/Roaming/Codex"),
            ));
        }
    }
    paths
}

// 只统一 Windows 盘符/UNC 的普通与 verbatim 前缀，不 canonicalize 候选目录：
// 提前解析链接会掩盖中间目录的 junction/symlink，绕过后面的逐级安全检查。
fn relative_cache_path(home: &Path, path: &Path) -> Option<PathBuf> {
    #[cfg(not(windows))]
    {
        path.strip_prefix(home).ok().map(Path::to_path_buf)
    }
    #[cfg(windows)]
    {
        use std::path::{Component, Prefix};
        let mut parts = path.components();
        for expected in home.components() {
            let actual = parts.next()?;
            let equal = match (expected, actual) {
                (Component::Prefix(left), Component::Prefix(right)) => {
                    match (left.kind(), right.kind()) {
                        (
                            Prefix::Disk(a) | Prefix::VerbatimDisk(a),
                            Prefix::Disk(b) | Prefix::VerbatimDisk(b),
                        ) => a.eq_ignore_ascii_case(&b),
                        (
                            Prefix::UNC(a, b) | Prefix::VerbatimUNC(a, b),
                            Prefix::UNC(c, d) | Prefix::VerbatimUNC(c, d),
                        ) => a == c && b == d,
                        _ => left == right,
                    }
                }
                _ => expected == actual,
            };
            if !equal {
                return None;
            }
        }
        Some(parts.as_path().to_path_buf())
    }
}

fn protected_path(home: &Path, path: &Path) -> bool {
    relative_cache_path(home, path).is_some_and(|relative| {
        relative.components().any(|part| {
            let name = part.as_os_str().to_string_lossy().to_lowercase();
            if name == ".env" || name.starts_with(".env.") {
                return true;
            }
            matches!(
                name.as_str(),
                "plugins"
                    | "skills"
                    | "sessions"
                    | "archived_sessions"
                    | "worktrees"
                    | "vm_bundles"
                    | ".tmp"
                    | "auth.json"
                    | "config.toml"
                    | "settings.json"
                    | "settings.path"
                    | "settings.json.lock"
                    | "settings.json.publish.lock"
                    | "session-retention.lock"
                    | ".session-backups.lock"
            )
        })
    })
}

struct ProtectedPaths {
    settings: BTreeSet<PathBuf>,
    states: Vec<PathBuf>,
}

impl ProtectedPaths {
    fn current() -> Self {
        let mut settings = BTreeSet::new();
        let mut protect = |path: &Path| {
            settings.insert(paths::strip_verbatim_prefix(path));
            if let Ok(target) = path.canonicalize() {
                settings.insert(paths::strip_verbatim_prefix(&target));
            }
        };
        protect(&paths::settings_path_pointer_path());
        // 多开实例也能看到主实例放在公共缓存目录中的自定义配置。
        for path in [Some(paths::default_settings_path()), paths::read_settings_path_pointer()]
            .into_iter()
            .flatten()
        {
            for target in [Some(path.clone()), crate::settings::resolve_symlink_target(&path)]
                .into_iter()
                .flatten()
            {
                protect(&target);
                protect(&target.with_extension("json.lock"));
                protect(&target.with_extension("json.publish.lock"));
            }
        }
        let mut states = vec![paths::default_app_state_dir(), paths::default_state_base_dir()];
        states.extend(states.clone().iter().filter_map(|path| path.canonicalize().ok()));
        states.sort();
        states.dedup();
        Self { settings, states }
    }

    fn contains(&self, home: &Path, path: &Path, state_group: bool) -> bool {
        protected_path(home, path)
            || self.settings.contains(&paths::strip_verbatim_prefix(path))
            || (!state_group && self.states.iter().any(|state| relative_cache_path(state, path).is_some()))
    }
}

fn add_app_cache_roots(
    roots: &mut Vec<CacheRoot>,
    app: &str,
    base: &Path,
    home: &Path,
) -> Result<()> {
    add_electron_roots(roots, app, base, home, 0)?;
    // 新版 Codex 将浏览器 profile 放在 web/Codex 下；单独作为 profile 根，
    // 不消耗 Default/Partitions 的递归深度，也不把整个 web 目录加入清理。
    if app == "Codex" {
        add_electron_roots(roots, app, &base.join("web/Codex"), home, 0)?;
    }
    Ok(())
}

fn add_electron_roots(
    roots: &mut Vec<CacheRoot>,
    app: &str,
    base: &Path,
    home: &Path,
    depth: usize,
) -> Result<()> {
    if depth > 3 || !safe_path(home, base) {
        return Ok(());
    }
    for name in CACHE_NAMES
        .iter()
        .copied()
        .chain(["Shared Dictionary/cache"])
    {
        roots.push(CacheRoot {
            app: app.into(),
            kind: "cache",
            path: base.join(name),
            cleanable: true,
        });
    }
    // 仅进入已知浏览器 profile/partition 层级，不搜索整个应用数据目录。
    for name in ["Default", "codex-browser-app", "Partitions"] {
        let path = base.join(name);
        if name != "Partitions" {
            add_electron_roots(roots, app, &path, home, depth + 1)?;
        } else if safe_path(home, &path) {
            if let Ok(entries) = fs::read_dir(&path) {
                for entry in entries.take(256).flatten() {
                    if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                        add_electron_roots(roots, app, &entry.path(), home, depth + 1)?;
                    }
                }
            }
        }
    }
    Ok(())
}

// 所有祖先都检查，避免缓存路径或中间目录被链接到会话、凭据或仓库。
fn safe_path(home: &Path, path: &Path) -> bool {
    let Some(relative) = relative_cache_path(home, path) else {
        return false;
    };
    if relative.as_os_str().is_empty() {
        return false;
    }
    let mut current = home.to_path_buf();
    for part in relative.components() {
        let std::path::Component::Normal(part) = part else {
            return false;
        };
        current.push(part);
        let Ok(metadata) = fs::symlink_metadata(&current) else {
            return false;
        };
        if is_link(&metadata) {
            return false;
        }
    }
    true
}

fn is_link(metadata: &Metadata) -> bool {
    if metadata.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if metadata.file_attributes() & 0x400 != 0 {
            return true;
        }
    }
    false
}

fn eligible(metadata: &Metadata, now: SystemTime) -> bool {
    if !metadata.is_file() || is_link(metadata) {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.nlink() != 1 {
            return false;
        }
    }
    metadata
        .modified()
        .ok()
        .and_then(|time| now.duration_since(time).ok())
        .is_some_and(|age| age >= MIN_AGE)
}

/// 给用户看的路径：家目录经过 canonicalize，Windows 上会带 `\\?\` 前缀（#2937），显示时去掉。
fn shown(path: &Path) -> String {
    crate::paths::strip_verbatim_prefix(path)
        .display()
        .to_string()
}

#[cfg(test)]
fn scan(home: &Path, roots: Vec<CacheRoot>, now: SystemTime) -> Result<CachePlan> {
    scan_with_inventory(home, roots, now, None)
}

fn scan_with_inventory(
    home: &Path,
    roots: Vec<CacheRoot>,
    now: SystemTime,
    backup_inventory: Option<BackupInventory>,
) -> Result<CachePlan> {
    let scan_id = uuid::Uuid::new_v4().to_string();
    let mut plan = CachePlan {
        report: CacheReport {
            scan_id,
            groups: Vec::new(),
            warnings: Vec::new(),
        },
        home: home.into(),
        roots: Vec::new(),
        files: Vec::new(),
        backup_inventory,
        backups: BTreeMap::new(),
        locations: None,
        created: now,
    };
    let protected = ProtectedPaths::current();
    let mut visited = 0;
    for root in roots {
        if !root.path.exists() {
            continue;
        }
        if !safe_path(home, &root.path) {
            plan.report
                .warnings
                .push(format!("已跳过不安全的目录：{}", shown(&root.path)));
            continue;
        }
        if (root.cleanable || root.kind == "backup")
            && protected.contains(home, &root.path, is_state_group(&root.app, root.kind))
        {
            plan.report
                .warnings
                .push(format!("已跳过受保护的目录：{}", shown(&root.path)));
            continue;
        }
        let id = plan.roots.len().to_string();
        let mut group = CacheGroup {
            id,
            app: root.app.clone(),
            kind: root.kind.into(),
            path: shown(&root.path),
            total_bytes: 0,
            eligible_bytes: 0,
            eligible_files: 0,
            skipped_files: 0,
            cleanable: root.cleanable,
        };
        walk(
            home,
            &protected,
            &root.path,
            &mut group,
            &mut plan.files,
            &mut plan.report.warnings,
            now,
            &mut visited,
            0,
        );
        if root.kind == "backup" && visited < MAX_ENTRIES
            && let Some(inventory) = backup_inventory
        {
            let collect = &mut |paths: &[PathBuf]| {
                let Some(manifest) = paths.first() else { return };
                let files: Option<Vec<_>> = paths.iter().map(|path| {
                    if !path.starts_with(&root.path) || !safe_path(home, path)
                        || protected.contains(home, path, true)
                    {
                        return None;
                    }
                    let metadata = fs::symlink_metadata(path).ok()?;
                    CacheFile::snapshot(path, &group.id, &metadata, now)
                }).collect();
                if let Some(files) = files {
                    plan.backups.insert(manifest.clone(), files);
                }
            };
            match inventory(&root.path, collect) {
                Ok(()) => {
                    group.cleanable = true;
                    for file in plan.backups.values().flatten() {
                        group.eligible_files += 1;
                        group.eligible_bytes = group.eligible_bytes.saturating_add(file.size);
                    }
                    group.skipped_files = group.skipped_files.saturating_sub(group.eligible_files);
                }
                Err(error) => {
                    plan.backups.clear();
                    plan.report.warnings.push(format!("无法核对会话撤销备份，已跳过：{error}"));
                }
            }
        }
        plan.report.groups.push(group);
        plan.roots.push(root);
        if visited >= MAX_ENTRIES {
            plan.report
                .warnings
                .push("已达到扫描上限，统计结果不完整。".into());
            break;
        }
    }
    Ok(plan)
}

fn walk(
    home: &Path,
    protected: &ProtectedPaths,
    path: &Path,
    group: &mut CacheGroup,
    files: &mut Vec<CacheFile>,
    warnings: &mut Vec<String>,
    now: SystemTime,
    visited: &mut usize,
    depth: usize,
) {
    if group.cleanable && protected.contains(home, path, is_state_group(&group.app, &group.kind)) {
        group.skipped_files += 1;
        return;
    }
    if *visited >= MAX_ENTRIES || depth > 32 {
        if depth > 32 {
            warnings.push(format!("目录层级过深，已跳过：{}", shown(path)));
        }
        return;
    }
    *visited += 1;
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) => {
            warnings.push(format!("读取失败：{}：{error}", shown(path)));
            return;
        }
    };
    if is_link(&metadata) {
        group.skipped_files += 1;
        return;
    }
    if metadata.is_dir() {
        match fs::read_dir(path) {
            Ok(entries) => {
                for entry in entries {
                    match entry {
                        Ok(entry) => walk(
                            home,
                            protected,
                            &entry.path(),
                            group,
                            files,
                            warnings,
                            now,
                            visited,
                            depth + 1,
                        ),
                        Err(error) => {
                            warnings.push(format!("目录读取失败：{}：{error}", shown(path)))
                        }
                    }
                    if *visited >= MAX_ENTRIES {
                        break;
                    }
                }
            }
            Err(error) => warnings.push(format!("目录读取失败：{}：{error}", shown(path))),
        }
    } else if metadata.is_file() {
        group.total_bytes = group.total_bytes.saturating_add(metadata.len());
        if group.cleanable && let Some(file) = CacheFile::snapshot(path, &group.id, &metadata, now) {
            group.eligible_bytes = group.eligible_bytes.saturating_add(metadata.len());
            group.eligible_files += 1;
            files.push(file);
        } else {
            group.skipped_files += 1;
        }
    }
}

impl CacheFile {
    fn snapshot(path: &Path, group: &str, metadata: &Metadata, now: SystemTime) -> Option<Self> {
        if !eligible(metadata, now) {
            return None;
        }
        Some(Self {
            group: group.into(),
            path: path.into(),
            size: metadata.len(),
            modified: metadata.modified().ok()?,
            identity: FileIdentity::of(metadata),
        })
    }

    fn unchanged(&self, home: &Path, protected: &ProtectedPaths, state_group: bool, now: SystemTime) -> bool {
        safe_path(home, &self.path)
            && !protected.contains(home, &self.path, state_group)
            && fs::symlink_metadata(&self.path).is_ok_and(|metadata| {
                eligible(&metadata, now)
                    && metadata.len() == self.size
                    && metadata.modified().ok() == Some(self.modified)
                    && FileIdentity::of(&metadata) == self.identity
            })
    }

    fn remove(&self, result: &mut CacheCleanResult) -> bool {
        match fs::remove_file(&self.path) {
            Ok(()) => {
                result.removed_files += 1;
                result.removed_bytes = result.removed_bytes.saturating_add(self.size);
                true
            }
            Err(error) => {
                result.failures.push(format!("{}：{error}", shown(&self.path)));
                false
            }
        }
    }
}

impl CachePlan {
    pub fn validate_selection(
        &self,
        scan_id: &str,
        selected: &[String],
        now: SystemTime,
    ) -> Result<BTreeSet<String>> {
        ensure!(self.report.scan_id == scan_id, "扫描已失效，请重新扫描。");
        ensure!(
            now.duration_since(self.created)
                .is_ok_and(|age| age < PLAN_TTL),
            "扫描已过期，请重新扫描。"
        );
        ensure!(!selected.is_empty(), "请选择缓存项目。");
        let ids: BTreeSet<_> = selected.iter().cloned().collect();
        ensure!(ids.len() == selected.len(), "选择包含重复项目。");
        for id in &ids {
            ensure!(
                self.report
                    .groups
                    .iter()
                    .any(|group| &group.id == id && group.cleanable && group.eligible_files > 0),
                "选择包含不可清理项目。"
            );
        }
        Ok(ids)
    }

    /// 一次性消费快照。UI 必须确认后调用，传来的值只有扫描 ID 和组 ID。
    pub fn clean(
        self,
        scan_id: &str,
        selected: &[String],
        confirmed: bool,
    ) -> Result<CacheCleanResult> {
        self.clean_with_processes(
            scan_id,
            selected,
            confirmed,
            SystemTime::now(),
            running_apps()?,
        )
    }

    fn clean_with_processes(
        self,
        scan_id: &str,
        selected: &[String],
        confirmed: bool,
        now: SystemTime,
        running: BTreeSet<String>,
    ) -> Result<CacheCleanResult> {
        ensure!(confirmed, "尚未确认清理。");
        let ids = self.validate_selection(scan_id, selected, now)?;
        for group in self
            .report
            .groups
            .iter()
            .filter(|group| ids.contains(&group.id))
        {
            // Codex++ 的备份、更新包和自身缓存不被 Codex 客户端占用；
            // 管理器自己就是 Codex++，无法先退出，只靠 24 小时与快照校验兜底。
            if group.app == "Codex++" {
                continue;
            }
            let app = &group.app;
            ensure!(
                !running.contains(app),
                "请先退出 {app} 应用及其 CLI，再重新扫描清理。"
            );
        }
        if let Some(locations) = &self.locations {
            ensure!(locations == &CacheLocations::current()?, "缓存目录已更改，请重新扫描。");
        }
        let mut result = CacheCleanResult::default();
        // 与迁移共用配置写锁。先释放再取得备份写锁，避免与会话清理反向取锁。
        if self.files.iter().any(|file| ids.contains(&file.group)) {
            let settings = crate::settings::SettingsStore::default();
            let _write = self.locations.as_ref().map(|_| settings.write_lock()).transpose()?;
            let protected = ProtectedPaths::current();
            let state_groups: BTreeSet<_> = self.report.groups.iter()
                .filter(|group| is_state_group(&group.app, &group.kind))
                .map(|group| &group.id)
                .collect();
            for file in self.files.iter().filter(|file| ids.contains(&file.group)) {
                if file.unchanged(&self.home, &protected, state_groups.contains(&file.group), now) {
                    file.remove(&mut result);
                } else {
                    result.skipped_files += 1;
                }
            }
        }
        if let Some(inventory) = self.backup_inventory
            && let Some((root, group)) = self.roots.iter().zip(&self.report.groups)
                .find(|(root, group)| root.kind == "backup" && ids.contains(&group.id))
        {
            let mut remaining = group.eligible_files;
            if safe_path(&self.home, &root.path) {
                let visit = &mut |paths: &[PathBuf]| {
                    let Some(files) = paths.first().and_then(|key| self.backups.get(key)) else {
                        return;
                    };
                    let protected = ProtectedPaths::current();
                    if !files.iter().map(|file| &file.path).eq(paths)
                        || !files.iter().all(|file| file.unchanged(&self.home, &protected, true, now))
                    {
                        return;
                    }
                    // 状态改变或任一正文被替换时，整份跳过。清单仍在时绝不移除正文。
                    remaining -= 1;
                    if files[0].remove(&mut result) {
                        for blob in &files[1..] {
                            remaining -= 1;
                            blob.remove(&mut result);
                        }
                        if let Some(dir) = files.get(1).and_then(|blob| blob.path.parent()) {
                            let _ = fs::remove_dir(dir);
                        }
                    }
                };
                if let Err(error) = inventory(&root.path, visit) {
                    result.failures.push(format!("无法核对会话撤销备份，已跳过：{error}"));
                }
            }
            result.skipped_files += remaining;
        }
        Ok(result)
    }
}

fn running_apps() -> Result<BTreeSet<String>> {
    #[cfg(unix)]
    let names = {
        let output = std::process::Command::new("ps")
            .args(["-axo", "comm="])
            .output()
            .context("无法检查应用进程，已取消清理")?;
        ensure!(output.status.success(), "无法检查应用进程，已取消清理");
        String::from_utf8(output.stdout).context("无法读取进程名称，已取消清理")?
    };
    #[cfg(windows)]
    let names = {
        let processes = crate::windows_enumerate_processes();
        ensure!(!processes.is_empty(), "无法检查应用进程，已取消清理");
        processes
            .iter()
            .map(|process| process.exe_file.clone())
            .collect::<Vec<_>>()
            .join("\n")
    };
    #[cfg(not(any(unix, windows)))]
    anyhow::bail!("此平台暂不支持安全清理");
    #[cfg(any(unix, windows))]
    Ok(apps_from_process_names(&names))
}

fn apps_from_process_names(names: &str) -> BTreeSet<String> {
    let mut running = BTreeSet::new();
    for name in names.lines() {
        let name = name.trim().to_lowercase().replace('\\', "/");
        let executable = name
            .rsplit('/')
            .next()
            .unwrap_or("")
            .trim_end_matches(".exe");
        // Codex++ 已合并为单一应用（管理器 + 启动运行时），正在执行清理的就是它，
        // 不能算作 Codex 在运行，否则任何清理都会被自己拦下。
        if executable.contains("manager")
            || executable == "ps"
            || name.contains("codex++.app/")
            || ["codex++", "codexplusplus", "codex-plus-launcher", "codex-plus-plus"]
                .contains(&executable)
        {
            continue;
        }
        if name.contains("codex.app/")
            || executable == "codex"
            || executable.starts_with("codex helper")
            || (cfg!(windows) && ["chatgpt", "chatgpt (beta)"].contains(&executable))
        {
            running.insert("Codex".into());
        }
        if name.contains("claude.app/")
            || name.contains("claude cn.app/")
            || ["claude", "claude-3p", "claude cn"].contains(&executable)
            || executable.starts_with("claude helper")
        {
            running.insert("Claude".into());
        }
    }
    running
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::FileTimes;

    fn old_file(path: &Path, value: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, value).unwrap();
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_times(FileTimes::new().set_modified(SystemTime::now() - MIN_AGE * 2))
            .unwrap();
    }

    fn fixture() -> (tempfile::TempDir, CachePlan) {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().canonicalize().unwrap();
        old_file(&home.join(".codex/cache/old"), "cache");
        old_file(&home.join(".codex/cache/auth.json"), "credential");
        old_file(&home.join(".codex/.tmp/git/work"), "temp");
        old_file(&home.join(".codex/sessions/keep"), "history");
        old_file(&home.join(".codex/auth.json"), "credential");
        old_file(&home.join(".codex/plugins/cache/keep"), "plugin");
        fs::write(home.join(".codex/cache/recent"), "recent").unwrap();
        let roots = discover_roots(&home, &home.join(".codex")).unwrap();
        let plan = scan(&home, roots, SystemTime::now()).unwrap();
        (temp, plan)
    }

    #[test]
    fn displayed_paths_drop_windows_verbatim_prefix() {
        // #2937：家目录 canonicalize 后在 Windows 上是 `\\?\C:\…`，界面不该露出这个前缀。
        assert_eq!(
            shown(Path::new(r"\\?\C:\Users\me\.codex\cache")),
            r"C:\Users\me\.codex\cache"
        );
        assert_eq!(
            shown(Path::new(r"\\?\UNC\server\share\cache")),
            r"\\server\share\cache"
        );
        assert_eq!(
            shown(Path::new("/Users/me/.codex/cache")),
            "/Users/me/.codex/cache"
        );
        let (_temp, plan) = fixture();
        assert!(
            plan.report
                .groups
                .iter()
                .all(|group| !group.path.starts_with(r"\\?\"))
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_plain_codex_home_is_scanned_under_canonical_user_home() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().canonicalize().unwrap();
        let codex = crate::paths::strip_verbatim_prefix(&home).join(".codex");
        old_file(&codex.join("cache/old"), "cache");
        old_file(&codex.join("cache/auth.json"), "credential");
        old_file(&codex.join(".tmp/work"), "temp");
        fs::write(codex.join("cache/recent"), "recent").unwrap();
        let plan = scan(
            &home,
            discover_roots(&home, &codex).unwrap(),
            SystemTime::now(),
        )
        .unwrap();
        assert!(
            plan.report.warnings.is_empty(),
            "{:?}",
            plan.report.warnings
        );
        let cache = plan
            .report
            .groups
            .iter()
            .find(|group| group.kind == "cache")
            .unwrap();
        assert_eq!(cache.total_bytes, 11);
        assert_eq!(cache.eligible_bytes, 5);
        assert!(
            plan.report
                .groups
                .iter()
                .any(|group| group.kind == "temporary" && !group.cleanable)
        );
        let ids = selected(&plan);
        let scan_id = plan.report.scan_id.clone();
        let result = plan
            .clean_with_processes(&scan_id, &ids, true, SystemTime::now(), BTreeSet::new())
            .unwrap();
        assert_eq!(result.removed_files, 1);
        assert!(codex.join("cache/auth.json").exists());
        assert!(codex.join("cache/recent").exists());
        assert!(codex.join(".tmp/work").exists());
    }

    #[cfg(windows)]
    #[test]
    fn windows_prefix_comparison_preserves_path_boundaries() {
        assert_eq!(
            relative_cache_path(
                Path::new(r"\\?\C:\Users\me"),
                Path::new(r"C:\Users\me\.codex\cache")
            ),
            Some(PathBuf::from(r".codex\cache"))
        );
        assert_eq!(
            relative_cache_path(
                Path::new(r"\\server\share\me"),
                Path::new(r"\\?\UNC\server\share\me\cache")
            ),
            Some(PathBuf::from("cache"))
        );
        assert!(
            relative_cache_path(
                Path::new(r"\\?\C:\Users\me"),
                Path::new(r"C:\Users\me-other\cache")
            )
            .is_none()
        );
        assert!(
            relative_cache_path(
                Path::new(r"\\server\share\me"),
                Path::new(r"\\?\UNC\server\other\me\cache")
            )
            .is_none()
        );
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().canonicalize().unwrap();
        let plain = crate::paths::strip_verbatim_prefix(&home);
        fs::create_dir(plain.join("cache")).unwrap();
        assert!(!safe_path(&home, &plain));
        assert!(!safe_path(&home, &plain.join("cache/../cache")));
        assert!(protected_path(&home, &plain.join("plugins/cache")));
    }

    #[cfg(windows)]
    #[test]
    fn windows_store_host_blocks_cleanup_without_a_cli_process() {
        for process in ["ChatGPT.exe", "ChatGPT (Beta).exe"] {
            let (_temp, plan) = fixture();
            let ids = selected(&plan);
            let scan_id = plan.report.scan_id.clone();
            assert!(
                plan.clean_with_processes(
                    &scan_id,
                    &ids,
                    true,
                    SystemTime::now(),
                    apps_from_process_names(process)
                )
                .is_err()
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_store_and_standalone_profiles_only_include_cache_allowlist() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().canonicalize().unwrap();
        let plain = crate::paths::strip_verbatim_prefix(&home);
        let roaming = plain.join("AppData/Roaming");
        let local = plain.join("AppData/Local");
        let store = local.join("Packages/OpenAI.Codex_2p2nqsd0c76g0/LocalCache/Roaming/Codex");
        let cached = [
            roaming.join("Codex/Cache/data"),
            roaming.join("Codex/web/Codex/Default/Cache/data"),
            store.join("Cache/data"),
            store.join("web/Codex/Default/Cache/data"),
            store.join("web/Codex/Default/Partitions/preview/Code Cache/data"),
        ];
        let preserved = [
            store.join("web/Codex/Default/Cookies"),
            store.join("web/Codex/Default/Local Storage/leveldb/data"),
            store.join("web/Codex/sessions/history"),
            store.join("web/Codex/plugins/cache/data"),
            store.join("web/Codex/vm_bundles/resource"),
            local.join("Packages/Unrelated.App_abc/LocalCache/Roaming/Codex/Cache/data"),
            local.join("Packages/OpenAI.Codex_2p2nqsd0c76g0/LocalCache/unrelated/data"),
        ];
        for path in &cached {
            old_file(path, "cache");
        }
        for path in &preserved {
            old_file(path, "keep");
        }
        let mut roots = Vec::new();
        for (app, base) in windows_app_data(Some(&roaming), Some(&local)) {
            add_app_cache_roots(&mut roots, app, &base, &home).unwrap();
        }
        let plan = scan(&home, roots, SystemTime::now()).unwrap();
        assert!(plan.report.warnings.is_empty());
        assert_eq!(plan.files.len(), cached.len());
        let ids = selected(&plan);
        let scan_id = plan.report.scan_id.clone();
        let result = plan
            .clean_with_processes(&scan_id, &ids, true, SystemTime::now(), BTreeSet::new())
            .unwrap();
        assert_eq!(result.removed_files, cached.len());
        for path in &preserved {
            assert!(path.exists(), "{}", path.display());
        }
        assert!(
            windows_app_data(None, Some(&local))
                .iter()
                .any(|(_, base)| base == &store)
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_mixed_prefix_nested_roots_are_not_counted_twice() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().canonicalize().unwrap();
        let codex =
            crate::paths::strip_verbatim_prefix(&home).join(".codex-session-delete/updates");
        old_file(&codex.join("cache/data"), "cache");
        let plan = scan(
            &home,
            discover_roots(&home, &codex).unwrap(),
            SystemTime::now(),
        )
        .unwrap();
        assert_eq!(plan.report.groups.len(), 1);
        assert_eq!(plan.files.len(), 1);
        assert_eq!(plan.report.groups[0].total_bytes, 5);
    }

    #[cfg(windows)]
    #[test]
    fn windows_junctions_are_rejected_during_scan_and_before_cleanup() {
        fn junction(link: &Path, target: &Path) {
            let result = std::process::Command::new("cmd")
                .args(["/c", "mklink", "/J"])
                .arg(
                    crate::paths::strip_verbatim_prefix(link)
                        .components()
                        .collect::<PathBuf>(),
                )
                .arg(
                    crate::paths::strip_verbatim_prefix(target)
                        .components()
                        .collect::<PathBuf>(),
                )
                .output()
                .unwrap();
            assert!(
                result.status.success(),
                "{}",
                String::from_utf8_lossy(&result.stderr)
            );
        }
        let (temp, _) = fixture();
        let home = temp.path().canonicalize().unwrap();
        let codex = crate::paths::strip_verbatim_prefix(&home).join(".codex");
        let target = home.join("target");
        old_file(&target.join("old"), "cache");
        junction(&codex.join("cache/linked"), &target);
        let plan = scan(
            &home,
            discover_roots(&home, &codex).unwrap(),
            SystemTime::now(),
        )
        .unwrap();
        assert_eq!(plan.files.len(), 1);
        fs::rename(codex.join("cache"), codex.join("original-cache")).unwrap();
        junction(&codex.join("cache"), &target);
        assert!(!safe_path(&home, &codex.join("cache/old")));
        let ids = selected(&plan);
        let scan_id = plan.report.scan_id.clone();
        let result = plan
            .clean_with_processes(&scan_id, &ids, true, SystemTime::now(), BTreeSet::new())
            .unwrap();
        assert_eq!(result.removed_files, 0);
        assert_eq!(result.skipped_files, 1);
        let rescanned = scan(
            &home,
            discover_roots(&home, &codex).unwrap(),
            SystemTime::now(),
        )
        .unwrap();
        assert!(rescanned.files.is_empty());
        assert!(!rescanned.report.warnings.is_empty());
        assert_eq!(fs::read(target.join("old")).unwrap(), b"cache");
    }

    #[test]
    fn backups_require_a_retention_inventory_but_updates_are_cleanable() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().canonicalize().unwrap();
        old_file(
            &home.join(".codex-session-delete/backups/old-backup.json"),
            "backup",
        );
        old_file(
            &home.join(".codex-session-delete/updates/old-installer.exe"),
            "update",
        );
        let roots = discover_roots(&home, &home.join(".codex")).unwrap();
        let plan = scan(&home, roots, SystemTime::now()).unwrap();
        let groups = plan
            .report
            .groups
            .iter()
            .filter(|group| group.app == "Codex++")
            .collect::<Vec<_>>();
        assert!(groups.iter().any(|group| group.kind == "backup" && !group.cleanable && group.eligible_files == 0));
        assert!(groups.iter().any(|group| group.kind == "update" && group.eligible_files == 1));
    }

    #[test]
    fn custom_settings_and_locks_are_protected_even_if_selected_after_scan() {
        let _guard = paths::settings_path_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().canonicalize().unwrap();
        let codex = home.join(".codex");
        let path = codex.join("cache/my-profile.json");
        let lock = path.with_extension("json.lock");
        let publication = path.with_extension("json.publish.lock");
        for file in [&path, &lock, &publication] {
            old_file(file, "protected");
        }
        old_file(&codex.join("cache/removable"), "old");
        let make_plan = || scan(&home, discover_roots(&home, &codex).unwrap(), SystemTime::now()).unwrap();
        let plan = make_plan();
        let id = plan.report.scan_id.clone();
        let ids = selected(&plan);
        let previous = paths::set_settings_path_for_tests(Some(path.clone()));
        let after = make_plan();
        let result = plan.clean_with_processes(&id, &ids, true, SystemTime::now(), BTreeSet::new());
        paths::set_settings_path_for_tests(previous);
        assert_eq!(after.files.len(), 1);
        assert_eq!(result.unwrap().removed_files, 1);
        assert!(path.is_file() && lock.is_file() && publication.is_file());
    }

    #[test]
    fn undo_backups_are_rechecked_as_a_unit_before_cleanup() {
        fn inventory(root: &Path, visit: &mut dyn FnMut(&[PathBuf])) -> Result<()> {
            for name in ["expired", "changed", "pending"] {
                if !root.join(format!("{name}.protected")).exists() {
                    visit(&[root.join(format!("{name}.json")), root.join(format!("{name}.files/part.blob"))]);
                }
            }
            Ok(())
        }
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().canonicalize().unwrap();
        let state = home.join("separate");
        let root = state.join("backups");
        for name in ["expired", "changed", "pending"] {
            old_file(&root.join(format!("{name}.json")), "manifest");
            old_file(&root.join(format!("{name}.files/part.blob")), "data");
        }
        old_file(&root.join("session-retention.json"), "protected");
        old_file(&root.join("expired.files/unlisted"), "user file");
        let roots = discover_roots_in(&home, &home.join(".codex"), &state).unwrap();
        let plan = scan_with_inventory(&home, roots, SystemTime::now(), Some(inventory)).unwrap();
        let id = plan.report.scan_id.clone();
        let ids = selected(&plan);
        assert_eq!(plan.report.groups[0].eligible_files, 6);
        fs::write(root.join("pending.protected"), "new record").unwrap();
        fs::write(root.join("changed.files/part.blob"), "new data").unwrap();
        let result = plan.clean_with_processes(&id, &ids, true, SystemTime::now(), BTreeSet::new()).unwrap();
        assert_eq!((result.removed_files, result.skipped_files), (2, 4));
        assert!(!root.join("expired.json").exists());
        assert!(!root.join("expired.files/part.blob").exists());
        for file in ["expired.files/unlisted", "session-retention.json", "changed.json", "pending.json",
            "changed.files/part.blob", "pending.files/part.blob"] {
            assert!(root.join(file).is_file(), "{file}");
        }
    }

    #[test]
    fn codex_plus_plus_groups_clean_while_codex_runs() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().canonicalize().unwrap();
        let update = home.join(".codex-session-delete/updates/old-installer.dmg");
        old_file(&update, "update");
        let roots = discover_roots(&home, &home.join(".codex")).unwrap();
        let plan = scan(&home, roots, SystemTime::now()).unwrap();
        let ids = plan
            .report
            .groups
            .iter()
            .filter(|group| group.app == "Codex++" && group.eligible_files > 0)
            .map(|group| group.id.clone())
            .collect::<Vec<_>>();
        let id = plan.report.scan_id.clone();
        let running = apps_from_process_names("/Applications/Codex.app/Contents/MacOS/Codex");
        let result = plan
            .clean_with_processes(&id, &ids, true, SystemTime::now(), running)
            .unwrap();
        assert_eq!(result.removed_files, 1);
        assert!(!update.exists());
    }

    fn selected(plan: &CachePlan) -> Vec<String> {
        plan.report
            .groups
            .iter()
            .filter(|group| group.cleanable && group.eligible_files > 0)
            .map(|group| group.id.clone())
            .collect()
    }

    #[test]
    fn removes_only_confirmed_old_cache_and_keeps_protected_data() {
        let (temp, plan) = fixture();
        let ids = selected(&plan);
        let scan_id = plan.report.scan_id.clone();
        assert_eq!(ids.len(), 1);
        let report = plan
            .clean_with_processes(&scan_id, &ids, true, SystemTime::now(), BTreeSet::new())
            .unwrap();
        assert_eq!(report.removed_files, 1);
        assert_eq!(report.removed_bytes, 5);
        assert!(!temp.path().join(".codex/cache/old").exists());
        for name in [
            "cache/recent",
            "cache/auth.json",
            ".tmp/git/work",
            "sessions/keep",
            "auth.json",
            "plugins/cache/keep",
        ] {
            assert!(temp.path().join(".codex").join(name).exists(), "{name}");
        }
    }

    #[test]
    fn requires_confirmation_and_valid_unexpired_selection() {
        let (temp, plan) = fixture();
        let now = SystemTime::now();
        assert!(
            plan.validate_selection("forged", &selected(&plan), now)
                .is_err()
        );
        assert!(
            plan.validate_selection(&plan.report.scan_id, &["../sessions".into()], now)
                .is_err()
        );
        assert!(
            plan.validate_selection(&plan.report.scan_id, &selected(&plan), now + PLAN_TTL)
                .is_err()
        );
        let temp_id = plan
            .report
            .groups
            .iter()
            .find(|group| group.kind == "temporary")
            .unwrap()
            .id
            .clone();
        assert!(
            plan.validate_selection(&plan.report.scan_id, &[temp_id], now)
                .is_err()
        );
        let ids = selected(&plan);
        let id = plan.report.scan_id.clone();
        assert!(
            plan.clean_with_processes(&id, &ids, false, now, BTreeSet::new())
                .is_err()
        );
        assert!(temp.path().join(".codex/cache/old").exists());
    }

    #[test]
    fn running_app_blocks_cleanup() {
        let (temp, plan) = fixture();
        let ids = selected(&plan);
        let id = plan.report.scan_id.clone();
        let running = apps_from_process_names(
            "/Applications/Codex.app/Contents/MacOS/Codex\nclaude\nCodexPlusPlusManager",
        );
        assert_eq!(running.len(), 2);
        // 管理器自身（Codex++.app / codex-plus-plus.exe）不算 Codex 在运行。
        assert!(apps_from_process_names(
            "/Applications/Codex++.app/Contents/MacOS/CodexPlusPlus\nC:\\Program Files\\Codex++\\codex-plus-plus.exe\ncodex-plus-launcher",
        )
        .is_empty());
        assert!(
            plan.clean_with_processes(&id, &ids, true, SystemTime::now(), running)
                .is_err()
        );
        assert!(temp.path().join(".codex/cache/old").exists());
    }

    #[test]
    fn custom_codex_home_cannot_turn_plugins_into_cleanable_cache() {
        let (temp, _) = fixture();
        let home = temp.path().canonicalize().unwrap();
        let roots = discover_roots(&home, &home.join(".codex/plugins")).unwrap();
        let plan = scan(&home, roots, SystemTime::now()).unwrap();
        assert!(plan.files.is_empty());
        assert!(!plan.report.warnings.is_empty());
    }

    #[test]
    fn electron_profiles_include_only_known_cache_subdirectories() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().canonicalize().unwrap();
        let app = home.join("app");
        for path in [
            "Cache/data",
            "Default/Code Cache/data",
            "Default/Partitions/sandbox/GPUCache/data",
            "Partitions/preview/Shared Dictionary/cache/data",
        ] {
            old_file(&app.join(path), "cache");
        }
        for path in [
            "Local Storage/leveldb/data",
            "Default/Cookies",
            "vm_bundles/resource",
            "claude-code/runtime",
        ] {
            old_file(&app.join(path), "keep");
        }
        let mut roots = Vec::new();
        add_electron_roots(&mut roots, "Codex", &app, &home, 0).unwrap();
        let plan = scan(&home, roots, SystemTime::now()).unwrap();
        assert_eq!(plan.files.len(), 4);
        let ids = selected(&plan);
        let scan_id = plan.report.scan_id.clone();
        let report = plan
            .clean_with_processes(&scan_id, &ids, true, SystemTime::now(), BTreeSet::new())
            .unwrap();
        assert_eq!(report.removed_files, 4);
        assert!(app.join("Default/Cookies").exists());
        assert!(app.join("Local Storage/leveldb/data").exists());
        assert!(app.join("vm_bundles/resource").exists());
        assert!(app.join("claude-code/runtime").exists());
    }

    #[test]
    fn changed_or_new_files_are_not_removed() {
        let (temp, plan) = fixture();
        let ids = selected(&plan);
        let id = plan.report.scan_id.clone();
        fs::write(temp.path().join(".codex/cache/old"), "new contents").unwrap();
        old_file(&temp.path().join(".codex/cache/added"), "new");
        let report = plan
            .clean_with_processes(&id, &ids, true, SystemTime::now(), BTreeSet::new())
            .unwrap();
        assert_eq!(report.removed_files, 0);
        assert_eq!(report.skipped_files, 1);
        assert!(temp.path().join(".codex/cache/added").exists());
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_and_hard_links_never_become_candidates() {
        use std::os::unix::fs::symlink;
        let (temp, _) = fixture();
        let home = temp.path().canonicalize().unwrap();
        symlink(
            home.join(".codex/sessions"),
            home.join(".codex/cache/linked"),
        )
        .unwrap();
        fs::hard_link(
            home.join(".codex/auth.json"),
            home.join(".codex/cache/hardlink"),
        )
        .unwrap();
        let plan = scan(
            &home,
            discover_roots(&home, &home.join(".codex")).unwrap(),
            SystemTime::now(),
        )
        .unwrap();
        assert_eq!(plan.files.len(), 1);
        fs::rename(home.join(".codex/cache"), home.join("original-cache")).unwrap();
        symlink(home.join(".codex/sessions"), home.join(".codex/cache")).unwrap();
        let ids = selected(&plan);
        let id = plan.report.scan_id.clone();
        let report = plan
            .clean_with_processes(&id, &ids, true, SystemTime::now(), BTreeSet::new())
            .unwrap();
        assert_eq!(report.removed_files, 0);
        assert_eq!(report.skipped_files, 1);
        assert!(home.join(".codex/sessions/keep").exists());
    }
}
