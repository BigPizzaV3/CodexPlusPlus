use std::ffi::OsStr;
use std::path::{Path, PathBuf};

#[cfg(windows)]
use anyhow::{Context, bail};

#[derive(Debug, Clone, Copy)]
struct AppPackageSpec {
    identity: &'static str,
    app_id: &'static str,
    executable_names: &'static [&'static str],
    priority: u8,
}

const CODEX_PACKAGE_EXECUTABLES: &[&str] = &[
    "ChatGPT.exe",
    "Codex.exe",
    "codex.exe",
    "ChatGPT (Beta).exe",
];

#[cfg(not(target_os = "linux"))]
const STANDALONE_CODEX_EXECUTABLES: &[&str] = CODEX_PACKAGE_EXECUTABLES;

/// Linux 可执行文件名（原生优先，兼容便携包）
#[cfg(target_os = "linux")]
const LINUX_CODEX_EXECUTABLES: &[&str] = &[
    "ChatGPT",
    "chatgpt",
    "Codex",
    "codex",
    "ChatGPT.exe",
    "Codex.exe",
    "codex.exe",
    "ChatGPT (Beta).exe",
];

/// Linux bin 目录（Nix profile / $PATH）里只探测已知的原生入口名，避免扫描无关文件。
const LINUX_BIN_ENTRY_NAMES: &[&str] = &["ChatGPT", "chatgpt", "Codex", "codex"];


#[cfg(windows)]
pub(crate) const OPENAI_PACKAGE_FAMILY_NAMES: &[&str] = &[
    "OpenAI.Codex_2p2nqsd0c76g0",
    "OpenAI.CodexBeta_2p2nqsd0c76g0",
    "OpenAI.ChatGPT-Desktop_2p2nqsd0c76g0",
];

#[cfg(any(windows, test))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RegisteredWindowsPackage {
    pub full_name: String,
    pub install_location: PathBuf,
}

/// ChatGPT Classic 主可执行文件名（不包含 Codex 工作区）。
const CHATGPT_CLASSIC_EXECUTABLE: &str = "ChatGPT Classic.exe";

const APP_PACKAGE_SPECS: &[AppPackageSpec] = &[
    AppPackageSpec {
        identity: "OpenAI.Codex",
        app_id: "App",
        executable_names: CODEX_PACKAGE_EXECUTABLES,
        // Windows 微软商店中 OpenAI.Codex 才是包含 Codex 与 Skydive 的新版合体 ChatGPT 宿主。
        priority: 2,
    },
    AppPackageSpec {
        identity: "OpenAI.CodexBeta",
        app_id: "App",
        executable_names: CODEX_PACKAGE_EXECUTABLES,
        priority: 2,
    },
    AppPackageSpec {
        identity: "OpenAI.ChatGPT-Desktop",
        app_id: "App",
        executable_names: CODEX_PACKAGE_EXECUTABLES,
        // Windows 微软商店中 OpenAI.ChatGPT-Desktop 实为 ChatGPT Classic（app\ChatGPT Classic.exe）；
        // 仅保留较低优先级以兼容非 Classic 历史/特殊包，同机并存或 ACL 不可读时绝不压过 OpenAI.Codex。
        priority: 1,
    },
];

pub fn find_latest_codex_app_dir(root: &Path) -> Option<PathBuf> {
    let mut matches = std::fs::read_dir(root)
        .ok()?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .filter_map(|path| {
            let spec = package_spec_from_path(&path)?;
            if is_chatgpt_classic_package(&path) {
                return None;
            }
            let version = version_tuple(&path)?;
            let app_dir = package_entry_dir(&path, spec)?;
            Some((spec.priority, version, app_dir))
        })
        .collect::<Vec<_>>();
    matches.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(&right.1)));
    let (_, _, latest) = matches.pop()?;
    Some(latest)
}

pub fn find_latest_codex_app_dir_from_roots(roots: &[PathBuf]) -> Option<PathBuf> {
    roots
        .iter()
        .filter_map(|root| find_latest_codex_app_dir(root))
        .max_by(compare_app_dir_candidates)
}

pub fn find_latest_codex_app_dir_default() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        windows_codex_app_dirs().into_iter().next()
    }

    #[cfg(target_os = "macos")]
    {
        find_macos_codex_app_default()
    }

    #[cfg(target_os = "linux")]
    {
        find_linux_codex_app_default()
    }

    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    {
        None
    }


}
/// 按常规启动顺序枚举当前用户注册的桌面端，允许组件探测检查其他并存版本。
#[cfg(windows)]
pub fn windows_codex_app_dirs() -> Vec<PathBuf> {
    if let Ok(packages) = registered_windows_packages() {
        let registered = ordered_appx_dirs(packages);
        if !registered.is_empty() {
            return registered;
        }
    }
    // 查询失败或没有可用的注册包时，保持原有的目录扫描回退。
    windows_app_package_roots()
        .iter()
        .filter_map(|root| find_latest_codex_app_dir(root))
        .max_by(compare_app_dir_candidates)
        .into_iter()
        .collect()
}

#[cfg(any(windows, test))]
fn ordered_appx_dirs(packages: Vec<RegisteredWindowsPackage>) -> Vec<PathBuf> {
    let mut paths: Vec<_> = packages
        .into_iter()
        .filter(|package| is_supported_windows_app_package_name(&package.full_name))
        .filter_map(|package| {
            normalize_codex_app_path(&package.install_location).or_else(|| {
                // WindowsApps 目录受 ACL 保护导致 stat 返回 PermissionDenied 时，
                // 仍保留已注册官方包路径，交由上层进入 Unverified 确认流程而非误报未安装。
                let denied = std::fs::metadata(&package.install_location)
                    .err()
                    .is_some_and(|error| error.kind() == std::io::ErrorKind::PermissionDenied);
                (denied && is_codex_store_package_dir(&package.install_location))
                    .then_some(package.install_location)
            })
        })
        .collect();
    paths.sort_by(compare_app_dir_candidates);
    paths.reverse(); // 同一优先级和版本时仍取原先 max_by 最后遇到的项。
    paths.dedup();
    paths
}

#[cfg(windows)]
pub(crate) fn registered_windows_packages() -> anyhow::Result<Vec<RegisteredWindowsPackage>> {
    // AppX 包在 Codex 更新后会改变 full name 和安装目录，不能跨启动周期缓存。
    query_registered_windows_packages()
}

#[cfg(any(windows, test))]
fn collect_registered_windows_packages(
    family_names: &[&str],
    mut full_names_for_family: impl FnMut(&str) -> anyhow::Result<Vec<String>>,
    mut path_by_full_name: impl FnMut(&str) -> anyhow::Result<PathBuf>,
) -> anyhow::Result<Vec<RegisteredWindowsPackage>> {
    let mut packages = Vec::new();
    for family_name in family_names {
        for full_name in full_names_for_family(family_name)? {
            // 单个包路径解析失败（如残留/卸载中的包）时跳过，不能中断其他已注册包的枚举（#3869）。
            let Ok(install_location) = path_by_full_name(&full_name) else {
                continue;
            };
            packages.push(RegisteredWindowsPackage {
                full_name,
                install_location,
            });
        }
    }
    Ok(packages)
}

#[cfg(windows)]
fn query_registered_windows_packages() -> anyhow::Result<Vec<RegisteredWindowsPackage>> {
    collect_registered_windows_packages(
        OPENAI_PACKAGE_FAMILY_NAMES,
        package_full_names_for_family,
        package_path_by_full_name,
    )
}

#[cfg(windows)]
fn package_full_names_for_family(family_name: &str) -> anyhow::Result<Vec<String>> {
    use windows::Win32::Foundation::{
        APPMODEL_ERROR_NO_PACKAGE, ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS,
    };
    use windows::Win32::Storage::Packaging::Appx::GetPackagesByPackageFamily;
    use windows::core::{PCWSTR, PWSTR};

    let family = family_name
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect::<Vec<_>>();
    let mut count = 0u32;
    let mut buffer_length = 0u32;
    let first = unsafe {
        GetPackagesByPackageFamily(
            PCWSTR(family.as_ptr()),
            &mut count,
            None,
            &mut buffer_length,
            PWSTR(std::ptr::null_mut()),
        )
    };
    if first == APPMODEL_ERROR_NO_PACKAGE || (first == ERROR_SUCCESS && count == 0) {
        return Ok(Vec::new());
    }
    if first != ERROR_INSUFFICIENT_BUFFER {
        bail!("GetPackagesByPackageFamily failed with {}", first.0);
    }

    let mut pointers = vec![PWSTR(std::ptr::null_mut()); count as usize];
    let mut buffer = vec![0u16; buffer_length as usize];
    let status = unsafe {
        GetPackagesByPackageFamily(
            PCWSTR(family.as_ptr()),
            &mut count,
            Some(pointers.as_mut_ptr()),
            &mut buffer_length,
            PWSTR(buffer.as_mut_ptr()),
        )
    };
    if status != ERROR_SUCCESS {
        bail!("GetPackagesByPackageFamily failed with {}", status.0);
    }
    buffer.truncate(buffer_length as usize);
    buffer
        .split(|value| *value == 0)
        .filter(|value| !value.is_empty())
        .map(|value| String::from_utf16(value).context("invalid package full name"))
        .collect()
}

#[cfg(windows)]
fn package_path_by_full_name(full_name: &str) -> anyhow::Result<PathBuf> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use windows::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS};
    use windows::Win32::Storage::Packaging::Appx::GetPackagePathByFullName;
    use windows::core::{PCWSTR, PWSTR};

    let full_name = full_name
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect::<Vec<_>>();
    let mut path_length = 0u32;
    let first = unsafe {
        GetPackagePathByFullName(
            PCWSTR(full_name.as_ptr()),
            &mut path_length,
            PWSTR(std::ptr::null_mut()),
        )
    };
    if first != ERROR_INSUFFICIENT_BUFFER {
        bail!("GetPackagePathByFullName failed with {}", first.0);
    }
    let mut path = vec![0u16; path_length as usize];
    let status = unsafe {
        GetPackagePathByFullName(
            PCWSTR(full_name.as_ptr()),
            &mut path_length,
            PWSTR(path.as_mut_ptr()),
        )
    };
    if status != ERROR_SUCCESS {
        bail!("GetPackagePathByFullName failed with {}", status.0);
    }
    let end = path
        .iter()
        .position(|value| *value == 0)
        .unwrap_or(path.len());
    Ok(PathBuf::from(OsString::from_wide(&path[..end])))
}

#[cfg(windows)]
fn windows_app_package_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(program_files) = std::env::var_os("ProgramFiles") {
        roots.push(PathBuf::from(program_files).join("WindowsApps"));
    }
    if let Some(program_files) = std::env::var_os("ProgramW6432") {
        roots.push(PathBuf::from(program_files).join("WindowsApps"));
    }
    roots.push(PathBuf::from(r"C:\Program Files\WindowsApps"));
    roots.sort();
    roots.dedup();
    roots
}

pub fn user_data_candidates() -> Vec<PathBuf> {
    user_data_candidates_from(
        std::env::var_os("LOCALAPPDATA").as_deref().map(Path::new),
        std::env::var_os("APPDATA").as_deref().map(Path::new),
    )
}

pub fn user_data_candidates_from(local: Option<&Path>, roaming: Option<&Path>) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(local) = local {
        append_user_data_variants(&mut candidates, local);
    }
    if let Some(roaming) = roaming {
        append_user_data_variants(&mut candidates, roaming);
    }
    candidates
}

pub fn find_macos_codex_app(search_roots: &[PathBuf]) -> Option<PathBuf> {
    for root in search_roots {
        for candidate in macos_app_candidates(root) {
            if candidate.is_dir() {
                return Some(candidate);
            }
        }
    }
    // 固定名字都没命中时按 bundle id 兜底：应用被改名（`Codex 2.app`）或
    // 装在子目录（`/Applications/OpenAI/Codex.app`）时名字判据失效，但
    // Info.plist 里的 CFBundleIdentifier 仍然是权威身份（issue #2204）。
    #[cfg(not(windows))]
    for root in search_roots {
        if let Some(app) = find_macos_codex_app_by_bundle_id(root, 0) {
            return Some(app);
        }
    }
    None
}

/// 枚举所有匹配的 macOS 官方桌面应用（含固定名称、一级子目录与按 CFBundleIdentifier 匹配的改名包）。
///
/// 先复用 `macos_app_candidates` 收录已知名称及一级子目录，再按 `CFBundleIdentifier`
/// 扫描改名（如 `ChatGPT 2.app`）或分组安装的 `.app`，全部经 `normalize_codex_app_path`
/// 校验并去重（#3869）。
pub fn find_macos_codex_apps(search_roots: &[PathBuf]) -> Vec<PathBuf> {
    let mut apps = Vec::new();
    for root in search_roots {
        for candidate in macos_app_candidates(root) {
            if candidate.is_dir()
                && let Some(normalized) = normalize_codex_app_path(&candidate)
                && !apps.contains(&normalized)
            {
                apps.push(normalized);
            }
        }
    }
    for root in search_roots {
        collect_macos_codex_apps_by_bundle_id(root, 0, &mut apps);
    }
    apps
}

/// 递归深度上限：一层子目录足够覆盖 `/Applications/OpenAI/Codex.app` 这类
/// 分组安装，又不会在大目录树上耗时。
const MACOS_BUNDLE_SEARCH_MAX_DEPTH: usize = 1;

fn collect_macos_codex_apps_by_bundle_id(root: &Path, depth: usize, apps: &mut Vec<PathBuf>) {
    if root.extension() == Some(OsStr::new("app")) {
        if root.is_dir()
            && is_codex_bundle_identifier(root)
            && let Some(normalized) = normalize_codex_app_path(root)
            && !apps.contains(&normalized)
        {
            apps.push(normalized);
        }
        return;
    }
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    let mut directories: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .collect();
    // 目录顺序由文件系统给出，不保证稳定；排序让同一棵树上的结果可复现。
    directories.sort();
    for path in &directories {
        if path.extension() == Some(OsStr::new("app"))
            && is_codex_bundle_identifier(path)
            && let Some(normalized) = normalize_codex_app_path(path)
            && !apps.contains(&normalized)
        {
            apps.push(normalized);
        }
    }
    if depth >= MACOS_BUNDLE_SEARCH_MAX_DEPTH {
        return;
    }
    for path in &directories {
        if path.extension() == Some(OsStr::new("app")) {
            continue;
        }
        collect_macos_codex_apps_by_bundle_id(path, depth + 1, apps);
    }
}

#[cfg(not(windows))]
fn find_macos_codex_app_by_bundle_id(root: &Path, depth: usize) -> Option<PathBuf> {
    let entries = std::fs::read_dir(root).ok()?;
    let mut directories: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .collect();
    // 目录顺序由文件系统给出，不保证稳定；排序让同一棵树上的结果可复现。
    directories.sort();
    for path in &directories {
        if path.extension() == Some(OsStr::new("app")) && is_codex_bundle_identifier(path) {
            return Some(path.clone());
        }
    }
    if depth >= MACOS_BUNDLE_SEARCH_MAX_DEPTH {
        return None;
    }
    for path in &directories {
        if path.extension() == Some(OsStr::new("app")) {
            continue;
        }
        if let Some(app) = find_macos_codex_app_by_bundle_id(path, depth + 1) {
            return Some(app);
        }
    }
    None
}

/// 官方桌面应用的 bundle id。Codex 已并入 ChatGPT Desktop，两个都认
/// （与 APP_PACKAGE_SPECS 里的 identity 列表保持一致）。
const MACOS_CODEX_BUNDLE_IDENTIFIERS: &[&str] =
    &["com.openai.codex", "com.openai.chat", "com.openai.chatgpt"];

fn is_codex_bundle_identifier(app_dir: &Path) -> bool {
    let Some(bundle_id) = macos_app_plist_value(app_dir, "CFBundleIdentifier") else {
        return false;
    };
    MACOS_CODEX_BUNDLE_IDENTIFIERS
        .iter()
        .any(|known| bundle_id.trim().eq_ignore_ascii_case(known))
}

pub fn find_macos_codex_app_default() -> Option<PathBuf> {
    find_macos_codex_app(&macos_default_search_roots())
}

/// 默认探测根，也用于失败文案里「都找过哪些地方」的自述。
pub fn macos_default_search_roots() -> Vec<PathBuf> {
    let mut roots = vec![PathBuf::from("/Applications")];
    if let Some(home) = crate::user_dirs::BaseDirs::new().map(|dirs| dirs.home_dir().to_path_buf()) {
        roots.push(home.join("Applications"));
    }
    roots
}


pub fn find_linux_codex_app(search_roots: &[PathBuf]) -> Option<PathBuf> {
    for root in search_roots {
        for candidate in linux_app_candidates(root) {
            if let Some(app_dir) = normalize_codex_app_path(&candidate) {
                return Some(app_dir);
            }
        }
    }
    None
}

fn linux_app_candidates(root: &Path) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    // 直接匹配应用目录（仅在目录实际存在时推入）
    for name in &["ChatGPT", "chatgpt", "Codex", "codex"] {
        let app_dir = root.join(name);
        if app_dir.is_dir() {
            candidates.push(app_dir.clone());
            let app_sub = app_dir.join("app");
            if app_sub.is_dir() {
                candidates.push(app_sub);
            }
        }
    }
    // 扫描根目录下的一级子目录，查找包含可执行文件的 app 目录
    // 例如：/usr/lib/chatgpt/ChatGPT（可执行文件直接在子目录中）
    #[cfg(target_os = "linux")]
    {
        if root.is_dir() {
            if let Ok(entries) = std::fs::read_dir(root) {
                for entry in entries.filter_map(|e| e.ok()) {
                    let path = entry.path();
                    if !path.is_dir() {
                        continue;
                    }
                    let name = path.file_name().and_then(OsStr::to_str);
                    if let Some(name) = name {
                        let lower = name.to_ascii_lowercase();
                        if lower == "chatgpt" || lower == "codex" || lower == "codex-beta" {
                            candidates.push(path.clone());
                            // 也检查该子目录的 app 子目录（AppDir 结构）
                            let app_sub = path.join("app");
                            if app_sub.is_dir() {
                                candidates.push(app_sub);
                            }
                        }
                    }
                }
            }
        }
    }
    candidates
}

pub fn find_linux_codex_app_default() -> Option<PathBuf> {
    let home = crate::user_dirs::BaseDirs::new();
    let mut roots = Vec::new();
    // 系统级（官方 deb 默认安装在 /usr/lib/chatgpt）
    roots.push(PathBuf::from("/usr/lib"));
    roots.push(PathBuf::from("/opt"));
    // 用户级
    if let Some(ref h) = home {
        roots.push(h.home_dir().join("Applications"));
        roots.push(h.home_dir().join(".local").join("share"));
    }
    if let Some(app_dir) = find_linux_codex_app(&roots) {
        return Some(app_dir);
    }
    let bin_dirs = linux_default_bin_dirs(
        home.as_ref().map(|dirs| dirs.home_dir()),
        std::env::var_os("USER").as_deref(),
        std::env::var_os("PATH").as_deref(),
    );
    find_linux_codex_app_in_bin_dirs(&bin_dirs)
}

/// 收集 Linux 下 Nix profile 与 `$PATH` 中的常见 bin 入口目录（去重并保持顺序，#3557）。
fn linux_default_bin_dirs(
    home_dir: Option<&Path>,
    user: Option<&OsStr>,
    path_env: Option<&OsStr>,
) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut push_unique = |candidate: PathBuf| {
        if !candidate.as_os_str().is_empty() && !dirs.iter().any(|existing| existing == &candidate) {
            dirs.push(candidate);
        }
    };
    if let Some(home) = home_dir {
        push_unique(home.join(".nix-profile").join("bin"));
        push_unique(
            home.join(".local")
                .join("state")
                .join("nix")
                .join("profiles")
                .join("profile")
                .join("bin"),
        );
    }
    if let Some(user_name) = user.and_then(OsStr::to_str).filter(|name| !name.is_empty()) {
        push_unique(
            PathBuf::from("/etc/profiles/per-user")
                .join(user_name)
                .join("bin"),
        );
    }
    push_unique(PathBuf::from("/run/current-system/sw/bin"));
    if let Some(path_value) = path_env {
        for dir in std::env::split_paths(path_value) {
            push_unique(dir);
        }
    }
    dirs
}

/// 在 Nix profile / `$PATH` 的 bin 目录里探测桌面应用入口。
/// 每个命中项都会经过 `normalize_codex_app_path` 校验 Electron 资源，不会将 Codex CLI 误识别为桌面应用。
pub(crate) fn find_linux_codex_app_in_bin_dirs(bin_dirs: &[PathBuf]) -> Option<PathBuf> {
    for dir in bin_dirs {
        if !dir.is_dir() {
            continue;
        }
        for name in LINUX_BIN_ENTRY_NAMES {
            let entry = dir.join(name);
            if entry.is_file()
                && let Some(app_dir) = normalize_codex_app_path(&entry)
            {
                return Some(app_dir);
            }
        }
    }
    None
}

pub fn resolve_codex_app_dir(app_dir: Option<&Path>) -> Option<PathBuf> {
    if let Some(app_dir) = app_dir {
        return normalize_codex_app_path(app_dir);
    }
    #[cfg(target_os = "macos")]
    {
        find_macos_codex_app_default()
    }
    #[cfg(target_os = "linux")]
    {
        find_linux_codex_app_default()
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        // Windows: try MS Store version first, then standalone install
        find_latest_codex_app_dir_default().or_else(|| find_standalone_codex_app_dir())
    }
}

/// Search for standalone Codex / ChatGPT Desktop installations (non-MS Store).
///
/// Common paths:
/// - %LOCALAPPDATA%\OpenAI\Codex\bin\  (standalone installer)
/// - %LOCALAPPDATA%\OpenAI\Codex\      (user data root)
/// - %LOCALAPPDATA%\Programs\OpenAI\Codex\ (alternative)
/// - %LOCALAPPDATA%\Programs\ChatGPT\ / %ProgramFiles%\ChatGPT\ / %ProgramFiles%\OpenAI\ChatGPT\
pub fn find_standalone_codex_app_dir() -> Option<PathBuf> {
    if let Some(local_appdata) = std::env::var_os("LOCALAPPDATA") {
        let local = PathBuf::from(local_appdata);
        let candidates = [
            local.join("OpenAI").join("Codex").join("bin"),
            local.join("OpenAI").join("Codex"),
            local.join("Programs").join("OpenAI").join("Codex"),
        ];

        for candidate in &candidates {
            if let Some(path) = normalize_codex_app_path(candidate) {
                if build_codex_executable(&path).exists() {
                    return Some(path);
                }
            }
        }
    }

    windows_standalone_chatgpt_app_dirs()
        .into_iter()
        .find(|path| build_codex_executable(path).exists())
}

/// 枚举 Windows 独立安装的 ChatGPT 桌面端候选目录（非 Microsoft Store，#3869）。
pub fn windows_standalone_chatgpt_app_dirs() -> Vec<PathBuf> {
    let env_abs = |name: &str| {
        std::env::var_os(name)
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
    };
    let local_appdata = env_abs("LOCALAPPDATA");
    let program_files = env_abs("ProgramFiles");
    let program_w6432 = env_abs("ProgramW6432");
    windows_standalone_chatgpt_app_dirs_from(
        local_appdata.as_deref(),
        program_files.as_deref(),
        program_w6432.as_deref(),
    )
}

/// 纯路径版本的 Windows 独立 ChatGPT 桌面端候选目录探测，便于跨平台单测。
pub fn windows_standalone_chatgpt_app_dirs_from(
    local_appdata: Option<&Path>,
    program_files: Option<&Path>,
    program_w6432: Option<&Path>,
) -> Vec<PathBuf> {
    let mut raw = Vec::new();
    if let Some(root) = local_appdata.filter(|path| path.is_absolute()) {
        raw.push(root.join("OpenAI").join("ChatGPT").join("bin"));
        raw.push(root.join("OpenAI").join("ChatGPT"));
        raw.push(root.join("Programs").join("OpenAI").join("ChatGPT"));
        raw.push(root.join("Programs").join("ChatGPT"));
    }
    for root in [program_files, program_w6432]
        .into_iter()
        .flatten()
        .filter(|path| path.is_absolute())
    {
        raw.push(root.join("ChatGPT"));
        raw.push(root.join("OpenAI").join("ChatGPT"));
    }
    let mut found = Vec::new();
    for candidate in raw {
        if let Some(normalized) = normalize_codex_app_path(&candidate)
            && !found.contains(&normalized)
        {
            found.push(normalized);
        }
    }
    found
}

/// Finds the CLI shipped by the standalone Codex installer.
pub fn find_standalone_codex_cli() -> Option<PathBuf> {
    let local_appdata = std::env::var_os("LOCALAPPDATA")?;
    find_standalone_codex_cli_in(
        &PathBuf::from(local_appdata)
            .join("OpenAI")
            .join("Codex")
            .join("bin"),
    )
}

fn find_standalone_codex_cli_in(bin_dir: &Path) -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(path) = standalone_cli_in_dir(bin_dir) { candidates.push(path); }
    if let Ok(entries) = std::fs::read_dir(bin_dir) {
        for entry in entries.flatten() {
            if entry.path().is_dir() {
                if let Some(path) = standalone_cli_in_dir(&entry.path()) { candidates.push(path); }
            }
        }
    }
    candidates.sort_by_key(|path| {
        std::fs::metadata(path)
            .and_then(|metadata| metadata.modified())
            .ok()
    });
    candidates.pop()
}

fn standalone_cli_in_dir(dir: &Path) -> Option<PathBuf> {
    ["codex.exe", "codex", "Codex.exe", "Codex"].iter().map(|name| dir.join(name)).find(|path| path.is_file())
}

/// `normalize_codex_app_path` 拒绝一个已存在路径时，说明具体卡在哪一条判据。
///
/// issue #2204：失败时四个平台四种原因共用一句「Codex App directory not found」，
/// 用户与维护者都无法判断是「路径不存在」「误选了 Codex++」还是「目录里没有可执行
/// 文件」。这里只做归因，不改变接受/拒绝结果。
pub fn describe_codex_app_dir_rejection(path: &Path) -> String {
    if path.as_os_str().is_empty() {
        return "路径为空".to_string();
    }
    if is_codex_plus_plus_path(path) {
        return "该路径是 Codex++ 自己的安装目录，不是 Codex 桌面应用".to_string();
    }
    if !path.exists() {
        return "路径不存在".to_string();
    }
    if path.is_file() {
        return "这是一个文件；请选择 Codex 应用目录或目录内的可执行文件".to_string();
    }
    if is_chatgpt_classic_package(path) {
        return "该路径是 ChatGPT Classic（不包含 Codex），请选择新版 ChatGPT（OpenAI.Codex）"
            .to_string();
    }
    #[cfg(target_os = "linux")]
    let expected_executables = "ChatGPT / chatgpt / Codex / codex";
    #[cfg(not(target_os = "linux"))]
    let expected_executables = "Codex.exe / ChatGPT.exe / ChatGPT (Beta).exe";
    if path.join("app").is_dir() {
        return format!(
            "目录中没有找到 Codex 可执行文件（{expected_executables}），且目录名也不像 MSIX 包"
        );
    }
    format!("目录中没有找到 Codex 可执行文件（{expected_executables}）")
}

/// 自动探测全部落空时的失败文案，按「显式传入 / 已保存 / 纯自动」三种来源分别给出
/// 可操作提示，并列出实际搜索过的根目录（issue #2204）。
pub fn describe_codex_app_dir_not_found(
    explicit_app_dir: Option<&Path>,
    saved_app_path: Option<&str>,
) -> String {
    if let Some(app_dir) = explicit_app_dir {
        return format!(
            "Codex App directory not found: 传入的 --app-path {} 不可用（{}），\
             且显式路径无效时不会回退自动探测。",
            app_dir.display(),
            describe_codex_app_dir_rejection(app_dir)
        );
    }
    let saved = saved_app_path
        .map(str::trim)
        .filter(|saved| !saved.is_empty());
    if let Some(saved) = saved {
        let path = Path::new(saved);
        return format!(
            "Codex App directory not found: 已保存的路径 {} 不可用（{}），\
             自动探测也未找到 Codex 桌面应用（{}）。\
             请在管理工具的「Codex 应用路径」里重新选择。",
            path.display(),
            describe_codex_app_dir_rejection(path),
            describe_default_search_roots()
        );
    }
    format!(
        "Codex App directory not found: 没有配置应用路径，自动探测也未找到 Codex 桌面应用\
         （已搜索：{}）。请在管理工具里手动选择 Codex 应用目录。",
        describe_default_search_roots()
    )
}

/// 各平台默认探测面，用于失败文案自述「找过哪里」。
fn describe_default_search_roots() -> String {
    #[cfg(target_os = "macos")]
    {
        return macos_default_search_roots()
            .iter()
            .map(|root| root.display().to_string())
            .collect::<Vec<_>>()
            .join(", ");
    }
    #[cfg(target_os = "linux")]
    {
        return [
            "/usr/lib",
            "/opt",
            "~/Applications",
            "~/.local/share",
            "~/.nix-profile/bin",
            "/run/current-system/sw/bin",
            "$PATH",
        ]
        .join(", ");
    }
    #[cfg(windows)]
    {
        let mut roots: Vec<String> = windows_app_package_roots()
            .iter()
            .map(|root| root.display().to_string())
            .collect();
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            roots.push(
                PathBuf::from(local)
                    .join("OpenAI")
                    .join("Codex")
                    .display()
                    .to_string(),
            );
        }
        return roots.join(", ");
    }
    #[allow(unreachable_code)]
    String::new()
}

#[cfg(test)]
mod standalone_cli_tests {
    use super::find_standalone_codex_cli_in;

    #[test]
    fn standalone_cli_finds_latest_versioned_binary() {
        let temp = tempfile::tempdir().unwrap();
        let old = temp.path().join("old");
        let new = temp.path().join("new");
        std::fs::create_dir_all(&old).unwrap();
        std::fs::create_dir_all(&new).unwrap();
        std::fs::write(old.join("codex.exe"), "old").unwrap();
        std::fs::write(new.join("codex.exe"), "new").unwrap();
        std::fs::File::options()
            .write(true)
            .open(old.join("codex.exe"))
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(
                std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000),
            ))
            .unwrap();
        assert_eq!(
            find_standalone_codex_cli_in(temp.path()),
            Some(new.join("codex.exe"))
        );
    }

    #[test]
    fn standalone_cli_returns_none_without_binary() {
        let temp = tempfile::tempdir().unwrap();
        assert_eq!(find_standalone_codex_cli_in(temp.path()), None);
    }

    #[test]
    fn standalone_cli_finds_unversioned_binary() {
        let temp = tempfile::tempdir().unwrap();
        let binary = temp.path().join("codex.exe");
        std::fs::write(&binary, "cli").unwrap();
        assert_eq!(find_standalone_codex_cli_in(temp.path()), Some(binary));
    }
}

pub fn resolve_codex_app_dir_with_saved(
    app_dir: Option<&Path>,
    saved_app_path: Option<&str>,
) -> Option<PathBuf> {
    if let Some(app_dir) = app_dir {
        // 显式 --app-path 仅接受有效 Codex 应用；无效时不回退，避免静默启动错误目录
        return normalize_codex_app_path(app_dir);
    }
    if let Some(saved) = saved_app_path
        .map(str::trim)
        .filter(|saved| !saved.is_empty())
    {
        // 用户显式保存的路径优先（issue #2394）。此前 Store 包目录会被注册表查询
        // 结果无条件覆盖，表现为「保存了但重启后没用」——用户特意选中的目录又被
        // 换回自动探测到的那个。
        //
        // 这里仍然只在保存路径**有效**时优先：normalize_codex_app_path 对已不存在的
        // 目录返回 None（Store 更新会删掉旧版本目录），此时自然落到下面的自动探测，
        // 由注册表给出当前版本，不会把用户卡在失效路径上。
        if let Some(path) = normalize_codex_app_path(Path::new(saved)) {
            return Some(path);
        }
    }
    resolve_codex_app_dir(None)
}

pub fn normalize_codex_app_path(path: &Path) -> Option<PathBuf> {
    normalize_codex_app_path_inner(path, true)
}

fn normalize_codex_app_path_inner(path: &Path, allow_canonicalize: bool) -> Option<PathBuf> {
    if path.as_os_str().is_empty() {
        return None;
    }

    // 拒绝把 Codex++ 管理工具安装目录误当成 Codex 桌面应用
    if is_codex_plus_plus_path(path) {
        return None;
    }

    if !path.exists() {
        return None;
    }

    if path.extension() == Some(OsStr::new("app")) {
        return path.is_dir().then(|| path.to_path_buf());
    }

    if path.is_file() {
        // 任意普通文件或可执行文件自身不再视为应用根；先看直接父目录是否为合法宿主
        if let Some(parent) = path.parent()
            && let Some(normalized) = normalize_codex_app_path_inner(parent, false)
        {
            return Some(normalized);
        }
        // Nix / Homebrew 等通过 profile 符号链接暴露可执行入口（如 ~/.nix-profile/bin/chatgpt ->
        // /nix/store/<hash>-chatgpt-<ver>/bin/chatgpt）：解析符号链接后再归位真实应用目录（#3557）。
        if allow_canonicalize
            && let Ok(canonical) = std::fs::canonicalize(path)
            && canonical != path
        {
            return normalize_codex_app_path_inner(&canonical, false);
        }
        return None;
    }

    if is_chatgpt_classic_package(path) {
        return None;
    }

    if is_desktop_host_directory(path) {
        return Some(path.to_path_buf());
    }

    let nested_app = path.join("app");
    if nested_app.is_dir() {
        if is_desktop_host_directory(&nested_app) {
            return Some(nested_app);
        }
        // WindowsApps 常因 ACL 无法枚举 exe；只要包名像 OpenAI.Codex_* 仍接受 app\
        if is_codex_store_package_dir(path) {
            return Some(nested_app);
        }
    }

    // Nix 包根（如 /nix/store/<hash>-chatgpt-<ver>）：入口在 bin/，Electron 资源在 lib/ 或 share/。
    let nested_bin = path.join("bin");
    if nested_bin.is_dir() && is_desktop_host_directory(&nested_bin) {
        return Some(nested_bin);
    }

    // 用户直接选中 Nix profile 的 bin 目录（如 ~/.nix-profile/bin）时，追踪其中指向桌面宿主的符号链接。
    if allow_canonicalize
        && path.is_dir()
        && let Some(executable) = executable_in_dir(path)
        && std::fs::symlink_metadata(&executable).is_ok_and(|meta| meta.file_type().is_symlink())
        && let Ok(canonical) = std::fs::canonicalize(&executable)
        && canonical != executable
        && let Some(resolved) = normalize_codex_app_path_inner(&canonical, false)
    {
        return Some(resolved);
    }

    // 接受 Store 包目录本身（含 …\OpenAI.Codex_*\app）
    if path.is_dir() && is_codex_store_package_dir(path) {
        return Some(path.to_path_buf());
    }

    None
}

/// 桌面宿主必须有包身份或 Electron 资源；只有 codex.exe / codex 的 CLI 安装不算宿主。
fn is_desktop_host_directory(path: &Path) -> bool {
    let Some(executable) = executable_in_dir(path) else {
        return false;
    };
    // MSIX 的清单解析已经校验过包名与入口边界，保留 Store ACL 受限的兼容路径。
    if packaged_manifest_application(path).is_some() || is_codex_store_package_dir(path) {
        return true;
    }
    if has_electron_resources(path) {
        return true;
    }
    nix_or_wrapper_electron_resources_dir(path, &executable).is_some()
}

/// 目录本身是否直接包含 Electron 应用资源（`resources/app.asar`、`Resources/app.asar`、`app.asar` 或 `app/package.json`）。
fn has_electron_resources(dir: &Path) -> bool {
    if dir.join("app.asar").is_file() {
        return true;
    }
    ["resources", "Resources"].iter().any(|name| {
        let resources = dir.join(name);
        resources.join("app.asar").is_file() || resources.join("app/package.json").is_file()
    })
}

/// 兼容 Nix 等将可执行 wrapper 放在 `bin/`、Electron 资源放在同包 `lib/`、`share/`、`opt/`、`libexec/`
/// 或由 wrapper 脚本 `exec` 引用的分离式布局（#3557）。
///
/// 必须找到真实的 Electron 资源（`app.asar` 或 `app/package.json`）才返回 `Some`，
/// 因此纯 CLI 二进制（如 `codex` CLI）永远不会被误识别为桌面应用。
fn nix_or_wrapper_electron_resources_dir(bin_dir: &Path, executable: &Path) -> Option<PathBuf> {
    if let Some(dir) = sibling_package_electron_dir(bin_dir) {
        return Some(dir);
    }
    wrapper_referenced_electron_dir(executable)
}

/// 检查 `<prefix>/bin` 同级包目录下的 `lib` / `share` / `opt` / `libexec`（及其一级子目录）是否含 Electron 资源。
fn sibling_package_electron_dir(bin_dir: &Path) -> Option<PathBuf> {
    let is_bin_dir = bin_dir
        .file_name()
        .and_then(OsStr::to_str)
        .is_some_and(|name| name.eq_ignore_ascii_case("bin"));
    if !is_bin_dir {
        return None;
    }
    let prefix = bin_dir.parent()?;
    for container in ["lib", "share", "opt", "libexec"] {
        let base = prefix.join(container);
        if !base.is_dir() {
            continue;
        }
        if has_electron_resources(&base) {
            return Some(base);
        }
        // 优先匹配常见目录名，再扫描一层子目录（如 lib/chatgpt、share/codex）。
        for preferred in ["chatgpt", "ChatGPT", "codex", "Codex"] {
            let candidate = base.join(preferred);
            if candidate.is_dir() && has_electron_resources(&candidate) {
                return Some(candidate);
            }
        }
        if let Ok(entries) = std::fs::read_dir(&base) {
            for entry in entries.flatten() {
                let candidate = entry.path();
                if candidate.is_dir() && has_electron_resources(&candidate) {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

/// 解析小型 shell wrapper 脚本（如 Nix `makeWrapper` 生成的启动脚本）里引用的 Electron 资源目录。
fn wrapper_referenced_electron_dir(executable: &Path) -> Option<PathBuf> {
    const MAX_WRAPPER_BYTES: u64 = 64 * 1024;
    let meta = std::fs::metadata(executable).ok()?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_WRAPPER_BYTES {
        return None;
    }
    let bytes = std::fs::read(executable).ok()?;
    if !bytes.starts_with(b"#!") {
        return None;
    }
    let script = String::from_utf8_lossy(&bytes);
    for token in script.split(|ch: char| ch.is_whitespace() || matches!(ch, '"' | '\'' | '=' | ';')) {
        if !token.starts_with('/') || token.len() < 4 {
            continue;
        }
        let target = Path::new(token);
        if target.file_name() == Some(OsStr::new("app.asar")) && target.is_file() {
            let dir = target.parent()?;
            return Some(
                if dir
                    .file_name()
                    .and_then(OsStr::to_str)
                    .is_some_and(|name| name.eq_ignore_ascii_case("resources"))
                {
                    dir.parent().unwrap_or(dir).to_path_buf()
                } else {
                    dir.to_path_buf()
                },
            );
        }
        if target.is_dir() && has_electron_resources(target) {
            return Some(target.to_path_buf());
        }
        if target.is_file()
            && let Some(parent) = target.parent()
        {
            if has_electron_resources(parent) {
                return Some(parent.to_path_buf());
            }
            if let Some(sibling) = sibling_package_electron_dir(parent) {
                return Some(sibling);
            }
        }
    }
    None
}

/// Codex++ 管理控制台/安装根，绝不能当作 OpenAI Codex 桌面应用。
///
/// 目录名只是线索，不能单独作为判据：用户完全可能把真正的 Codex 放在
/// `C:\codex++` 这类目录下（issue #1036），此时按名字一刀切会连真 Codex 一起拒掉，
/// 表现为「能找到 codex_app 但版本为 null、启动报 failed to launch」。
/// 因此只有目录里确实带着本产品自身的文件（管理工具可执行文件 / 卸载器）时才排除。
fn is_codex_plus_plus_path(path: &Path) -> bool {
    if !codex_plus_plus_name_path(path) {
        return false;
    }
    has_codex_plus_plus_marker(path)
}

/// 路径中是否存在「像 Codex++ 安装目录」的目录名。
fn codex_plus_plus_name_path(path: &Path) -> bool {
    for component in path.components() {
        let std::path::Component::Normal(name) = component else {
            continue;
        };
        let Some(name) = name.to_str() else {
            continue;
        };
        // macOS 下安装根是 `Codex++.app`，去掉 bundle 扩展名再比对，
        // 否则 `codex++` 这一档永远命不中。
        let lower = name
            .strip_suffix(".app")
            .unwrap_or(name)
            .to_ascii_lowercase();
        if lower == "codex++"
            || lower == "codexplusplus"
            || lower == "codex-plus-plus"
            || lower == "codex++ manager"
            || lower.contains("codex-plus-manager")
        {
            return true;
        }
    }
    let normalized = path
        .to_string_lossy()
        .replace('/', "\\")
        .to_ascii_lowercase();
    normalized.contains("\\programs\\codex++")
        || normalized.contains("\\codex++\\")
        || normalized.ends_with("\\codex++")
}

/// 目录里是否存在本产品自己铺设的文件。用于确认「这个名字像 Codex++ 的目录」
/// 确实是 Codex++ 的安装位置，而不是用户恰好这样命名的普通 Codex 目录。
fn has_codex_plus_plus_marker(path: &Path) -> bool {
    // 沿祖先链向上看：调用方可能传入安装根，也可能传入根里的可执行文件，还可能
    // 传入 .app 包内的 Contents/MacOS/<exe>。安装器把 MANAGER_BINARY /
    // uninstall.exe 放在安装根，macOS 则把 bundle 可执行文件放在 Contents/MacOS。
    let mut roots: Vec<&Path> = Vec::new();
    let mut cursor = Some(path);
    while let Some(current) = cursor {
        roots.push(current);
        cursor = current.parent();
    }
    // macOS 的 .app 包把可执行文件放在 Contents/MacOS 下，名字取自 bundle 的
    // CFBundleExecutable（CodexPlusPlus / CodexPlusPlusManager），与安装根里的
    // 二进制名不同，因此两条都列。
    const MARKERS: &[&str] = &[
        "codex-plus-plus.exe",
        "codex-plus-plus-manager.exe",
        "uninstall.exe",
        "codex-plus-plus-manager",
        "codex-plus-plus",
        "CodexPlusPlusManager",
        "CodexPlusPlus",
    ];
    for root in roots {
        for marker in MARKERS {
            if root.join(marker).is_file() {
                return true;
            }
        }
        let macos_dir = root.join("Contents").join("MacOS");
        if macos_dir.is_dir()
            && MARKERS
                .iter()
                .any(|marker| macos_dir.join(marker).is_file())
        {
            return true;
        }
    }
    false
}

pub(crate) fn is_codex_store_package_dir(path: &Path) -> bool {
    package_spec_from_path(path).is_some()
}

pub fn build_codex_executable(app_dir: &Path) -> PathBuf {
    if app_dir.extension() == Some(OsStr::new("app")) {
        let macos_dir = app_dir.join("Contents").join("MacOS");
        if let Some(executable) = macos_app_plist_value(app_dir, "CFBundleExecutable").filter(
            |value| {
                !value.is_empty()
                    && !matches!(value.as_str(), "." | "..")
                    && !value.contains('/')
                    && !value.contains('\\')
            },
        ) {
            return macos_dir.join(executable);
        }
        return macos_dir.join("Codex");
    }
    if let Some(executable) = executable_in_dir(app_dir) {
        return executable;
    }
    if let Some(spec) = package_spec_from_path(app_dir) {
        return app_dir.join(spec.executable_names[0]);
    }
    #[cfg(target_os = "linux")]
    {
        app_dir.join("ChatGPT")
    }
    #[cfg(not(target_os = "linux"))]
    {
        app_dir.join("Codex.exe")
    }
}

pub fn find_bundled_codex_cli(app_dir: &Path) -> Option<PathBuf> {
    let mut candidates = if app_dir.extension() == Some(OsStr::new("app")) {
        let resources = app_dir.join("Contents/Resources");
        vec![
            resources.join("codex-cli/bin/codex"),
            resources.join("codex-cli/CodexCLI.app/Contents/MacOS/codex"),
            resources.join("codex"),
        ]
    } else {
        vec![
            app_dir.join("resources").join("codex.exe"),
            app_dir.join("resources").join("codex-cli").join("bin").join("codex.exe"),
            app_dir.join("Resources").join("codex.exe"),
            app_dir.join("resources").join("codex"),
            app_dir.join("Resources").join("codex"),
        ]
    };
    if let Some(executable) = executable_in_dir(app_dir)
        && let Some(res_root) = nix_or_wrapper_electron_resources_dir(app_dir, &executable)
    {
        candidates.push(res_root.join("resources").join("codex"));
        candidates.push(res_root.join("Resources").join("codex"));
        candidates.push(res_root.join("codex"));
    }
    candidates.into_iter().find(|candidate| candidate.is_file())
}

/// 是否指向 Store 版安装目录（WindowsApps）里的可执行文件。
///
/// MSIX 包目录受系统保护，第三方进程不能直接执行其中的 exe，
/// 改文件夹权限也不会生效（#2028：微信连接填「桌面版内置 CLI」必然 os error 5）。
/// macOS 的 .app/Contents/Resources/codex 是普通可执行文件，不受此限制。
pub fn is_windows_store_cli_path(executable: &str) -> bool {
    executable
        .replace('/', "\\")
        .to_ascii_lowercase()
        .contains("\\windowsapps\\")
}

/// 桌面版在用户目录维护的 Codex CLI——Windows 上的标准路径。
///
/// Store 版桌面应用会把可独立执行的 CLI 放在
/// `%LOCALAPPDATA%\OpenAI\Codex\bin\<哈希>\codex.exe` 并随桌面版一起更新；
/// 该目录在系统保护目录之外，第三方进程可以直接运行。目录名是内容哈希，
/// 每次更新都会变，所以不能缓存、只按「含 codex.exe 的最新子目录」解析；
/// 兼容旧的平铺布局 `bin\codex.exe`（#2028/#1879 的根治路径）。
pub fn find_desktop_managed_codex_cli() -> Option<PathBuf> {
    find_desktop_managed_codex_cli_from_var(
        std::env::var_os("LOCALAPPDATA").as_deref().map(Path::new),
    )
}

pub(crate) fn find_desktop_managed_codex_cli_from_var(
    local_appdata: Option<&Path>,
) -> Option<PathBuf> {
    let bin = local_appdata?.join("OpenAI").join("Codex").join("bin");
    let mut candidates = vec![bin.join("codex.exe")];
    if let Ok(entries) = std::fs::read_dir(&bin) {
        for entry in entries.filter_map(Result::ok) {
            candidates.push(entry.path().join("codex.exe"));
        }
    }
    candidates
        .into_iter()
        .filter(|exe| exe.is_file())
        .filter_map(|exe| {
            let modified = std::fs::metadata(&exe)
                .and_then(|metadata| metadata.modified())
                .ok()?;
            Some((modified, exe))
        })
        .max_by(|left, right| left.0.cmp(&right.0))
        .map(|(_, exe)| exe)
}

/// 保存的路径是否指向桌面版托管目录下的 CLI（`bin\codex.exe` 或 `bin\<哈希>\codex.exe`）。
///
/// 桌面版更新会删掉旧哈希目录，之前保存的路径随之失效（#2751）。只认这两种布局，
/// 用户自定义的其他路径不在此列；分隔符和大小写按 Windows 规则归一后比较。
pub fn is_desktop_managed_codex_cli_path(configured: &str, local_appdata: &Path) -> bool {
    let normalize = |value: &str| value.replace('\\', "/").to_ascii_lowercase();
    let bin = local_appdata.join("OpenAI").join("Codex").join("bin");
    let prefix = format!(
        "{}/",
        normalize(&bin.to_string_lossy()).trim_end_matches('/')
    );
    normalize(configured.trim())
        .strip_prefix(&prefix)
        .is_some_and(|suffix| {
            let parts: Vec<_> = suffix.split('/').collect();
            parts == ["codex.exe"]
                || (parts.len() == 2
                    && !parts[0].is_empty()
                    && parts[0].bytes().all(|byte| byte.is_ascii_hexdigit())
                    && parts[1] == "codex.exe")
        })
}

pub fn codex_app_version(app_dir: &Path) -> Option<String> {
    if app_dir.extension() == Some(OsStr::new("app")) {
        return macos_app_version(app_dir);
    }
    let package_dir = if app_dir
        .file_name()
        .and_then(OsStr::to_str)
        .is_some_and(|name| name.eq_ignore_ascii_case("app") || name.eq_ignore_ascii_case("bin"))
    {
        app_dir.parent()?
    } else {
        app_dir
    };
    let wrapper_res_dir = executable_in_dir(app_dir)
        .and_then(|exe| nix_or_wrapper_electron_resources_dir(app_dir, &exe));
    codex_package_version(package_dir)
        .or_else(|| codex_directory_version(package_dir))
        .or_else(|| codex_directory_version(app_dir))
        .or_else(|| nix_store_package_version(package_dir))
        .or_else(|| codex_version_file(package_dir))
        .or_else(|| codex_version_file(app_dir))
        .or_else(|| wrapper_res_dir.as_deref().and_then(codex_version_file))
        // 免安装/自解包布局（如 …\Codex\app）既没有 MSIX 包目录名，也没有 version
        // 文件，只在目录里留一个以版本号命名的清单，如 `149.0.7827.115.manifest`。
        // 少了这一档，版本解析为空 → 健康检查显示「未检测到」、插件解锁策略退化成
        // unknown（issue #1160）。
        .or_else(|| codex_manifest_version(package_dir))
        .or_else(|| codex_manifest_version(app_dir))
}

/// 从 Nix store 包目录名（如 `<hash>-chatgpt-26.1120.50957`）末段提取版本号。
fn nix_store_package_version(package_dir: &Path) -> Option<String> {
    let name = package_dir.file_name()?.to_str()?;
    let (_, tail) = name.rsplit_once('-')?;
    is_version_like(tail).then(|| tail.to_string())
}

/// 从解包目录里形如 `149.0.7827.115.manifest` 的清单文件名取版本号。
///
/// 按 is_version_like 校验文件名主干，避免把无关的 `*.manifest` 误当成版本；
/// 同时命中多个时取版本最高的一个。
fn codex_manifest_version(app_dir: &Path) -> Option<String> {
    let entries = std::fs::read_dir(app_dir).ok()?;
    entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name();
            let name = name.to_str()?;
            let stem = name.strip_suffix(".manifest")?;
            is_version_like(stem).then(|| stem.to_string())
        })
        .max_by(|left, right| compare_version_strings(left, right))
}

/// 按点分数字段逐个比较版本号；字段数不同时先比公共前缀，
/// 完全相同再按字段数多者为大（`149.0` < `149.0.0`）。
///
/// 逐字段按数值比较，不能按字符串比较：`"115"` 在字典序上小于 `"20"`，
/// 会把 `…7827.115` 判成低于 `…7827.20`。
pub(crate) fn compare_version_strings(left: &str, right: &str) -> std::cmp::Ordering {
    let parts = |version: &str| {
        version
            .split('.')
            .map(|part| part.parse::<u64>().ok())
            .collect::<Vec<_>>()
    };
    let (left, right) = (parts(left), parts(right));
    for (left_part, right_part) in left.iter().zip(right.iter()) {
        let ordering = left_part.cmp(right_part);
        if ordering != std::cmp::Ordering::Equal {
            return ordering;
        }
    }
    left.len().cmp(&right.len())
}

pub fn packaged_app_user_model_id(app_dir: &Path) -> Option<String> {
    packaged_app_user_model_id_when_registered(app_dir, app_dir_is_registered_package)
}

/// 严格校验该目录确实在当前用户的 Windows 已注册包列表中，才返回 AUMID（#3869）。
///
/// 与 [`packaged_app_user_model_id`] 的区别：查询系统注册包失败时返回 `None` 而非保守放行，
/// 供 Skydive 在 WindowsApps ACL 不可读（`Unverified`）时确认目标确实是已注册的官方包。
pub fn verified_registered_packaged_aumid(app_dir: &Path) -> Option<String> {
    #[cfg(windows)]
    {
        let Ok(packages) = registered_windows_packages() else {
            return None;
        };
        packaged_app_user_model_id_when_registered(app_dir, |package_dir| {
            packages
                .iter()
                .any(|package| same_windows_path(&package.install_location, package_dir))
        })
    }
    #[cfg(not(windows))]
    {
        let _ = app_dir;
        None
    }
}

/// 只做推导：从目录名与 manifest 得出 AUMID，**不校验**包是否已在系统注册。
///
/// 生产路径请用 [`packaged_app_user_model_id`]，它会先确认包确实已注册。目录名长得
/// 像 MSIX 包不等于该包已注册（用户把 Store 包目录整体搬走后路径形状依旧成立），拿
/// 未注册包的 AUMID 去激活会报 0x80073CF1（issue #2140）。
///
/// 之所以公开：注册校验依赖真实的 Store 注册表状态（测试机上无处构造，且非 Windows
/// 平台恒真），而推导规则本身——目录名到包身份、manifest 到 Application Id、缺
/// manifest 时回落历史默认值——与平台无关，值得独立验证。
pub fn derive_packaged_app_user_model_id(app_dir: &Path) -> Option<String> {
    packaged_app_user_model_id_when_registered(app_dir, |_| true)
}

/// `packaged_app_user_model_id` 的核心，注册判定以闭包注入，便于测试。
///
/// 目录名像 MSIX 包（`OpenAI.Codex_<版本>_x64__<publisher>`）不等于该包已注册：
/// 用户把 Store 包目录整体复制/搬移到 `D:\aitool\...` 后，路径形状依旧成立，于是
/// 反推出的 AUMID 指向一个未注册的包，`ActivateApplication` 报 0x80073CF1
/// （issue #2140）。未注册时返回 None，调用方回落到按路径启动。
fn packaged_app_user_model_id_when_registered(
    app_dir: &Path,
    mut is_registered: impl FnMut(&Path) -> bool,
) -> Option<String> {
    let package_name = package_name_from_app_dir(app_dir)?;
    let (spec, _, publisher_id) = codex_package_parts(&package_name)?;
    if publisher_id.is_empty() {
        return None;
    }
    // 注册判定针对包目录本身（`…\OpenAI.Codex_<版本>_x64__<publisher>`），
    // 而不是它下面的 `app` 子目录——MSIX 注册记录的是安装位置。
    let package_dir = packaged_package_dir(app_dir)?;
    if !is_registered(package_dir) || is_chatgpt_classic_package(package_dir) {
        return None;
    }
    // 新版 ChatGPT-Desktop 可能改变包内 Application Id（参见 #2148 的 0x80270254 报错），
    // 这里优先读取真实 manifest，读取失败再回退到历史硬编码值。
    //
    // 注意：这段逻辑曾被 #2202 的 799ef0c9（一个纯 Linux 修复）基于旧基线静默回退掉，
    // 导致 #2308/#2310 的「该进程没有程序包标识符」。恢复时连同下面的测试一起。
    let app_id = packaged_manifest_app_id(app_dir).unwrap_or_else(|| spec.app_id.to_string());
    Some(format!("{}_{publisher_id}!{app_id}", spec.identity))
}

/// 包目录（`…/OpenAI.Codex_<版本>_x64__<publisher>`，可含 `app` 尾段）。
fn packaged_package_dir(app_dir: &Path) -> Option<&Path> {
    if app_dir
        .file_name()
        .is_some_and(|name| name.eq_ignore_ascii_case("app"))
    {
        app_dir.parent()
    } else {
        Some(app_dir)
    }
}

/// 非 Windows 平台没有 MSIX 注册概念，包身份判定交给平台自身的启动方式。
#[cfg(not(windows))]
fn app_dir_is_registered_package(_package_dir: &Path) -> bool {
    true
}

/// 该包目录是否确实是当前用户下已注册的 Store 包安装位置。
///
/// 判据取 `GetPackagesByPackageFamily` 返回的 install location（系统权威来源），
/// 而不是路径末段的名字：搬移过的同名目录必须被判为未注册。
/// 查询本身失败时保守返回 true——离线/受限环境下不能因为探测失败就
/// 让正常的 Store 安装丢掉 AUMID 激活（#2308/#2310）。
#[cfg(windows)]
fn app_dir_is_registered_package(package_dir: &Path) -> bool {
    let Ok(packages) = registered_windows_packages() else {
        return true;
    };
    packages
        .iter()
        .any(|package| same_windows_path(&package.install_location, package_dir))
}

#[cfg(windows)]
fn same_windows_path(left: &Path, right: &Path) -> bool {
    fn normalize(path: &Path) -> String {
        // 先用 canonicalize 归一化 `..`、短名与符号链接；失败（WindowsApps 的 ACL
        // 常让第三方进程读不到）时退回字符串比较，统一剥离 `\\?\` verbatim 前缀、分隔符差异与尾部分隔符。
        let path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        let path = crate::paths::strip_verbatim_prefix(&path);
        path.to_string_lossy()
            .replace('/', "\\")
            .trim_end_matches('\\')
            .to_ascii_lowercase()
    }
    normalize(left) == normalize(right)
}

fn packaged_manifest_app_id(app_dir: &Path) -> Option<String> {
    if let Some((app_id, _)) = packaged_manifest_application(app_dir) {
        return Some(app_id);
    }
    if is_chatgpt_classic_package(app_dir) {
        return None;
    }
    let package_dir = packaged_package_dir(app_dir)?;
    let manifest = std::fs::read_to_string(package_dir.join("AppxManifest.xml")).ok()?;
    manifest_first_application_id(&manifest)
}

/// 判断给定目录（包根目录或其 `app` 子目录）是否为不含 Codex 的 ChatGPT Classic 包。
///
/// 判据保持保守，避免在 WindowsApps ACL 受限时误伤：
/// - 优先读 `AppxManifest.xml`：只要清单里存在受支持的 Codex 桌面入口就返回 `false`，
///   否则若声明了 `ChatGPT Classic.exe` 入口则返回 `true`；
/// - 清单缺失或不可读时，仅当入口目录可读且确含 `ChatGPT Classic.exe`、同时不含任何
///   受支持的 Codex 可执行文件时返回 `true`。
pub(crate) fn is_chatgpt_classic_package(path: &Path) -> bool {
    let Some(package_dir) = packaged_package_dir(path) else {
        return false;
    };
    if let Ok(manifest) = std::fs::read_to_string(package_dir.join("AppxManifest.xml")) {
        if manifest_supported_application(package_dir, &manifest).is_some() {
            return false;
        }
        if manifest_declares_classic_executable(&manifest) {
            return true;
        }
    }
    let app_dir = package_dir.join("app");
    let exe_dir = if app_dir.is_dir() {
        app_dir.as_path()
    } else {
        package_dir
    };
    exe_dir.join(CHATGPT_CLASSIC_EXECUTABLE).is_file()
        && !CODEX_PACKAGE_EXECUTABLES
            .iter()
            .any(|name| exe_dir.join(name).is_file())
}

fn manifest_declares_classic_executable(manifest: &str) -> bool {
    manifest_application_tags(manifest).into_iter().any(|tag| {
        xml_attribute_value(tag, "Executable").is_some_and(|executable| {
            executable
                .rsplit(['/', '\\'])
                .next()
                .is_some_and(|name| name.eq_ignore_ascii_case(CHATGPT_CLASSIC_EXECUTABLE))
        })
    })
}

fn manifest_supported_application(package_dir: &Path, manifest: &str) -> Option<(String, PathBuf)> {
    manifest_application_tags(manifest)
        .into_iter()
        .find_map(|tag| {
            let app_id = xml_attribute_value(tag, "Id").filter(|id| !id.is_empty())?;
            let executable = xml_attribute_value(tag, "Executable")?;
            Some((app_id, manifest_executable_path(package_dir, &executable)?))
        })
}

/// 启动路径与 AUMID 必须取自同一个桌面 Application，不能误选包内辅助程序。
fn packaged_manifest_application(app_dir: &Path) -> Option<(String, PathBuf)> {
    package_spec_from_path(app_dir)?;
    let package_dir = packaged_package_dir(app_dir)?;
    let manifest = std::fs::read_to_string(package_dir.join("AppxManifest.xml")).ok()?;
    manifest_supported_application(package_dir, &manifest)
}

fn manifest_executable_path(package_dir: &Path, executable: &str) -> Option<PathBuf> {
    // 使用 Windows 规则跨平台校验，拒绝盘符、UNC、父目录、ADS 及尾点/尾空格别名。
    let components = executable.split(['/', '\\']).collect::<Vec<_>>();
    if components.iter().any(|component| {
        component.is_empty()
            || matches!(*component, "." | "..")
            || component.contains(':')
            || component.chars().any(char::is_control)
            || component.ends_with([' ', '.'])
            || component.eq_ignore_ascii_case("resources")
    }) || !components
        .last()
        .is_some_and(|name| is_supported_app_executable_name(name))
    {
        return None;
    }
    let executable = components
        .iter()
        .fold(package_dir.to_path_buf(), |path, part| path.join(part));
    // 已存在的符号链接也不能把包内路径重定向到包外；WindowsApps ACL 不可读时仍
    // 可使用清单里的合法相对路径，避免重新退回硬编码 ChatGPT.exe。
    if !executable_stays_in_package(package_dir, &executable) {
        return None;
    }
    Some(executable)
}

fn executable_stays_in_package(package_dir: &Path, executable: &Path) -> bool {
    match (package_dir.canonicalize(), executable.canonicalize()) {
        (Ok(package), Ok(target)) => target.starts_with(package),
        _ => true,
    }
}

// AppxManifest.xml 中第一个 <Application> 节点的 Id，即 AUMID 感叹号后的部分。
fn manifest_first_application_id(manifest: &str) -> Option<String> {
    manifest_application_tags(manifest)
        .into_iter()
        .find_map(|tag| xml_attribute_value(tag, "Id"))
}

fn manifest_application_tags(manifest: &str) -> Vec<&str> {
    let mut tags = Vec::new();
    let mut rest = manifest;
    while let Some(pos) = rest.find('<') {
        rest = &rest[pos + 1..];
        if let Some(comment) = rest.strip_prefix("!--") {
            let Some(end) = comment.find("-->") else {
                break;
            };
            rest = &comment[end + 3..];
            continue;
        }
        let mut quote = None;
        let end = rest.char_indices().find_map(|(index, character)| {
            if quote == Some(character) {
                quote = None;
            } else if quote.is_none() {
                if matches!(character, '\'' | '"') {
                    quote = Some(character);
                } else if character == '>' {
                    return Some(index);
                }
            }
            None
        });
        let Some(end) = end else {
            break;
        };
        if let Some(attributes) = rest[..end].strip_prefix("Application")
            && attributes.chars().next().is_some_and(char::is_whitespace)
        {
            tags.push(attributes);
        }
        rest = &rest[end + 1..];
    }
    tags
}

fn xml_attribute_value(tag: &str, name: &str) -> Option<String> {
    let mut rest = tag.trim_start();
    while !rest.is_empty() && !rest.starts_with('/') {
        let end = rest.find(|character: char| character.is_whitespace() || character == '=')?;
        let attribute = &rest[..end];
        rest = rest[end..].trim_start().strip_prefix('=')?.trim_start();
        let quote = rest
            .chars()
            .next()
            .filter(|character| matches!(character, '\'' | '"'))?;
        rest = &rest[quote.len_utf8()..];
        let end = rest.find(quote)?;
        let value = &rest[..end];
        if attribute == name {
            return xml_attribute_text(value);
        }
        rest = rest[end + quote.len_utf8()..].trim_start();
    }
    None
}

fn xml_attribute_text(value: &str) -> Option<String> {
    let mut decoded = String::new();
    let mut rest = value;
    while let Some(start) = rest.find('&') {
        decoded.push_str(&rest[..start]);
        rest = &rest[start + 1..];
        let end = rest.find(';')?;
        let entity = &rest[..end];
        let character = match entity {
            "amp" => '&',
            "lt" => '<',
            "gt" => '>',
            "quot" => '"',
            "apos" => '\'',
            _ => {
                let number = if let Some(hex) = entity.strip_prefix("#x") {
                    u32::from_str_radix(hex, 16).ok()?
                } else {
                    entity.strip_prefix('#')?.parse().ok()?
                };
                char::from_u32(number)?
            }
        };
        decoded.push(character);
        rest = &rest[end + 1..];
    }
    decoded.push_str(rest);
    Some(decoded)
}

fn package_name_from_app_dir(app_dir: &Path) -> Option<String> {
    let path = app_dir.to_string_lossy().replace('\\', "/");
    let mut parts = path.split('/').filter(|part| !part.is_empty());
    let mut package_name = parts.next_back()?;
    if package_name.eq_ignore_ascii_case("app") {
        package_name = parts.next_back()?;
    }
    Some(package_name.to_string())
}

fn codex_package_version(package_dir: &Path) -> Option<String> {
    let path = package_dir.to_string_lossy().replace('\\', "/");
    let name = path
        .split('/')
        .rev()
        .find(|part| codex_package_parts(part).is_some())?;
    let (_, version, _) = codex_package_parts(name)?;
    if version.is_empty() {
        None
    } else {
        Some(version.to_string())
    }
}

fn codex_directory_version(app_dir: &Path) -> Option<String> {
    directory_version(app_dir).or_else(|| {
        app_dir
            .canonicalize()
            .ok()
            .and_then(|path| directory_version(&path))
    })
}

fn directory_version(path: &Path) -> Option<String> {
    let version = path.file_name()?.to_str()?;
    if is_version_like(version) {
        Some(version.to_string())
    } else {
        None
    }
}

fn is_version_like(version: &str) -> bool {
    let mut parts = version.split('.');
    let Some(first) = parts.next() else {
        return false;
    };
    if first.is_empty() || !first.chars().all(|ch| ch.is_ascii_digit()) {
        return false;
    }
    let mut count = 1;
    for part in parts {
        if part.is_empty() || !part.chars().all(|ch| ch.is_ascii_digit()) {
            return false;
        }
        count += 1;
    }
    count >= 2
}

fn codex_version_file(app_dir: &Path) -> Option<String> {
    let version = std::fs::read_to_string(app_dir.join("version")).ok()?;
    let version = version.trim();
    if version.is_empty() {
        None
    } else {
        Some(version.to_string())
    }
}

fn macos_app_version(app_dir: &Path) -> Option<String> {
    macos_app_plist_value(app_dir, "CFBundleShortVersionString")
        .or_else(|| macos_app_plist_value(app_dir, "CFBundleVersion"))
}

fn macos_app_plist_value(app_dir: &Path, key: &str) -> Option<String> {
    let plist = std::fs::read_to_string(app_dir.join("Contents").join("Info.plist")).ok()?;
    plist_string_value(&plist, key)
}

fn plist_string_value(plist: &str, key: &str) -> Option<String> {
    let (_, mut rest) = plist.split_once(&format!("<key>{key}</key>"))?;
    loop {
        rest = rest.trim_start();
        if let Some(comment) = rest.strip_prefix("<!--") {
            let (_, after_comment) = comment.split_once("-->")?;
            rest = after_comment;
            continue;
        }
        break;
    }
    let after_string_open = rest.strip_prefix("<string>")?;
    let (value, _) = after_string_open.split_once("</string>")?;
    let trimmed = value.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn append_user_data_variants(candidates: &mut Vec<PathBuf>, base: &Path) {
    candidates.push(base.join("OpenAI").join("ChatGPT"));
    candidates.push(base.join("OpenAI.ChatGPT-Desktop"));
    candidates.push(base.join("ChatGPT"));
    candidates.push(base.join("OpenAI").join("Codex"));
    candidates.push(base.join("OpenAI.Codex"));
    candidates.push(base.join("Codex"));
}

pub fn macos_app_candidates(root: &Path) -> Vec<PathBuf> {
    if root.extension() == Some(OsStr::new("app")) {
        return vec![root.to_path_buf()];
    }
    const NAMES: &[&str] = &[
        "Codex.app",
        "OpenAI Codex.app",
        "OpenAI.Codex.app",
        "ChatGPT.app",
    ];
    let mut candidates: Vec<PathBuf> = NAMES.iter().map(|name| root.join(name)).collect();
    // 一级子目录：用户常把应用归到 `/Applications/OpenAI/Codex.app` 这类分组目录下，
    // 只拼四个固定文件名会漏掉（issue #2204）。
    if let Ok(entries) = std::fs::read_dir(root) {
        let mut subdirs: Vec<PathBuf> = entries
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| path.is_dir())
            .collect();
        subdirs.sort();
        for subdir in subdirs {
            for name in NAMES {
                candidates.push(subdir.join(name));
            }
        }
    }
    candidates
}

fn version_tuple(path: &Path) -> Option<Vec<u32>> {
    let name = path.file_name()?.to_str()?;
    let (_, version, _) = codex_package_parts(name)?;
    let parts = version
        .split('.')
        .map(str::parse::<u32>)
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    if parts.is_empty() { None } else { Some(parts) }
}

pub(crate) fn is_supported_windows_app_package_name(package_name: &str) -> bool {
    codex_package_parts(package_name).is_some()
}

pub(crate) fn is_supported_app_executable_name(name: &str) -> bool {
    // Windows
    if CODEX_PACKAGE_EXECUTABLES
        .iter()
        .any(|candidate| name.eq_ignore_ascii_case(candidate))
    {
        return true;
    }
    // Linux（无扩展名）
    #[cfg(target_os = "linux")]
    {
        if name.eq_ignore_ascii_case("Codex") || name.eq_ignore_ascii_case("ChatGPT") {
            return true;
        }
    }
    false
}

#[cfg(any(windows, test))]
pub(crate) fn is_windows_desktop_app_executable_name(name: &str) -> bool {
    // 小写 codex.exe 通常是独立 CLI，不据此阻塞清理或接管桌面应用。
    name == "Codex.exe"
        || name.eq_ignore_ascii_case("ChatGPT.exe")
        || name.eq_ignore_ascii_case("ChatGPT (Beta).exe")
}

fn package_spec_from_path(path: &Path) -> Option<AppPackageSpec> {
    let package_name = package_name_from_app_dir(path)?;
    let (spec, _, _) = codex_package_parts(&package_name)?;
    Some(spec)
}

fn compare_app_dir_candidates(left: &PathBuf, right: &PathBuf) -> std::cmp::Ordering {
    app_dir_sort_key(left).cmp(&app_dir_sort_key(right))
}

fn app_dir_sort_key(app_dir: &Path) -> Option<(u8, Vec<u32>)> {
    let spec = package_spec_from_path(app_dir)?;
    let package_dir = if app_dir
        .file_name()
        .and_then(OsStr::to_str)
        .is_some_and(|name| name.eq_ignore_ascii_case("app"))
    {
        app_dir.parent().unwrap_or(app_dir)
    } else {
        app_dir
    };
    Some((spec.priority, version_tuple(package_dir)?))
}

fn package_entry_dir(package_dir: &Path, spec: AppPackageSpec) -> Option<PathBuf> {
    let app = package_dir.join("app");
    if app.is_dir() {
        return Some(app);
    }
    if packaged_manifest_application(package_dir).is_some() {
        return Some(package_dir.to_path_buf());
    }
    for name in spec.executable_names {
        if package_dir.join(name).is_file() {
            return Some(package_dir.to_path_buf());
        }
    }
    None
}

fn executable_in_dir(dir: &Path) -> Option<PathBuf> {
    if let Some((_, executable)) = packaged_manifest_application(dir) {
        return Some(executable);
    }
    let names: &[&str] = if let Some(spec) = package_spec_from_path(dir) {
        spec.executable_names
    } else {
        #[cfg(target_os = "linux")]
        { LINUX_CODEX_EXECUTABLES }
        #[cfg(not(target_os = "linux"))]
        { STANDALONE_CODEX_EXECUTABLES }
    };
    for name in names {
        let candidate = dir.join(name);
        let inside_package = package_spec_from_path(dir).is_none()
            || packaged_package_dir(dir)
                .is_some_and(|package| executable_stays_in_package(package, &candidate));
        if candidate.is_file() && inside_package {
            return Some(candidate);
        }
    }
    None
}

fn codex_package_parts(package_name: &str) -> Option<(AppPackageSpec, &str, &str)> {
    for spec in APP_PACKAGE_SPECS {
        let Some(rest) = strip_prefix_ignore_ascii_case(package_name, spec.identity) else {
            continue;
        };
        let Some(rest) = rest.strip_prefix('_') else {
            continue;
        };
        let Some((version, rest)) = rest.split_once('_') else {
            continue;
        };
        // MSIX full name 的 resource id 可能为 `~`，例如
        // `Name_1.2.3.0_neutral_~_publisher`; 也兼容无 resource id 时的 `x64__publisher`。
        let Some((_, publisher_id)) = rest.rsplit_once('_') else {
            continue;
        };
        if publisher_id.is_empty() {
            continue;
        }
        return Some((*spec, version, publisher_id));
    }
    None
}

fn strip_prefix_ignore_ascii_case<'a>(value: &'a str, prefix: &str) -> Option<&'a str> {
    if value.len() < prefix.len() {
        return None;
    }
    let (head, rest) = value.split_at(prefix.len());
    head.eq_ignore_ascii_case(prefix).then_some(rest)
}

#[cfg(test)]
mod beta_executable_tests {
    use super::*;

    #[test]
    fn registered_packages_keep_alternatives_in_launch_order() {
        let temp = tempfile::tempdir().unwrap();
        let package = |name: &str| {
            let install_location = temp.path().join(name);
            std::fs::create_dir_all(install_location.join("app")).unwrap();
            RegisteredWindowsPackage { full_name: name.to_owned(), install_location }
        };
        let desktop = package("OpenAI.ChatGPT-Desktop_1.0.0.0_x64__abc");
        let recent = package("OpenAI.Codex_5.0.0.0_x64__abc");
        let older = package("OpenAI.CodexBeta_4.0.0.0_x64__abc");
        let other = package("Other.Desktop_6.0.0.0_x64__abc");
        let expected = [&recent, &older, &desktop].map(|p| p.install_location.join("app"));
        assert_eq!(
            ordered_appx_dirs(vec![desktop, recent.clone(), other, older, recent]),
            expected,
        );
    }

    #[test]
    fn chatgpt_classic_package_is_excluded_even_when_registered_alongside_codex() {
        let temp = tempfile::tempdir().unwrap();

        let classic_pkg = temp
            .path()
            .join("OpenAI.ChatGPT-Desktop_1.2026.190.0_x64__2p2nqsd0c76g0");
        let classic_app = classic_pkg.join("app");
        std::fs::create_dir_all(&classic_app).unwrap();
        std::fs::write(classic_app.join("ChatGPT Classic.exe"), "classic").unwrap();
        std::fs::write(
            classic_pkg.join("AppxManifest.xml"),
            concat!(
                r#"<Package><Properties><DisplayName>ChatGPT Classic</DisplayName></Properties>"#,
                r#"<Applications><Application Id="ChatGPT" Executable="app\ChatGPT Classic.exe" "#,
                r#"EntryPoint="Windows.FullTrustApplication"/></Applications></Package>"#,
            ),
        )
        .unwrap();

        let codex_pkg = temp
            .path()
            .join("OpenAI.Codex_26.1218.5643.0_x64__2p2nqsd0c76g0");
        let codex_app = codex_pkg.join("app");
        std::fs::create_dir_all(&codex_app).unwrap();
        std::fs::write(codex_app.join("ChatGPT.exe"), "codex").unwrap();
        std::fs::write(
            codex_pkg.join("AppxManifest.xml"),
            concat!(
                r#"<Package><Properties><DisplayName>ChatGPT</DisplayName></Properties>"#,
                r#"<Applications><Application Id="App" Executable="app/ChatGPT.exe" "#,
                r#"EntryPoint="Windows.FullTrustApplication"/>"#,
                r#"<Application Id="Skydive" Executable="app/ChatGPT.exe"/></Applications></Package>"#,
            ),
        )
        .unwrap();

        assert!(is_chatgpt_classic_package(&classic_pkg));
        assert!(is_chatgpt_classic_package(&classic_app));
        assert!(!is_chatgpt_classic_package(&codex_pkg));
        assert!(!is_chatgpt_classic_package(&codex_app));

        assert_eq!(normalize_codex_app_path(&classic_pkg), None);
        assert_eq!(normalize_codex_app_path(&classic_app), None);
        assert_eq!(
            normalize_codex_app_path(&classic_app.join("ChatGPT Classic.exe")),
            None
        );
        assert_eq!(derive_packaged_app_user_model_id(&classic_app), None);
        assert_eq!(
            packaged_manifest_app_id(&classic_app),
            None,
            "ChatGPT Classic manifest must not fall back to its Id"
        );
        assert!(describe_codex_app_dir_rejection(&classic_app).contains("ChatGPT Classic"));

        assert_eq!(find_latest_codex_app_dir(temp.path()), Some(codex_app.clone()));
        let ordered = ordered_appx_dirs(vec![
            RegisteredWindowsPackage {
                full_name: "OpenAI.ChatGPT-Desktop_1.2026.190.0_x64__2p2nqsd0c76g0".to_string(),
                install_location: classic_pkg,
            },
            RegisteredWindowsPackage {
                full_name: "OpenAI.Codex_26.1218.5643.0_x64__2p2nqsd0c76g0".to_string(),
                install_location: codex_pkg.clone(),
            },
        ]);
        assert_eq!(ordered, vec![codex_pkg]);
        assert_eq!(
            build_codex_executable(&ordered[0]),
            codex_app.join("ChatGPT.exe")
        );
        assert_eq!(
            derive_packaged_app_user_model_id(&ordered[0]).as_deref(),
            Some("OpenAI.Codex_2p2nqsd0c76g0!App")
        );
    }

    #[test]
    fn chatgpt_classic_without_manifest_is_still_excluded() {
        let temp = tempfile::tempdir().unwrap();
        let classic_pkg = temp
            .path()
            .join("OpenAI.ChatGPT-Desktop_1.2026.190.0_x64__2p2nqsd0c76g0");
        let classic_app = classic_pkg.join("app");
        std::fs::create_dir_all(&classic_app).unwrap();
        std::fs::write(classic_app.join("ChatGPT Classic.exe"), "classic").unwrap();

        assert!(is_chatgpt_classic_package(&classic_pkg));
        assert_eq!(normalize_codex_app_path(&classic_pkg), None);
        assert_eq!(find_latest_codex_app_dir(temp.path()), None);
        assert_eq!(derive_packaged_app_user_model_id(&classic_app), None);
    }

    #[test]
    fn collect_registered_windows_packages_skips_failed_package_path() {
        let packages = collect_registered_windows_packages(
            &[
                "OpenAI.Codex_2p2nqsd0c76g0",
                "OpenAI.ChatGPT-Desktop_2p2nqsd0c76g0",
            ],
            |family| match family {
                "OpenAI.Codex_2p2nqsd0c76g0" => Ok(vec![
                    "OpenAI.Codex_1.0.0.0_x64__2p2nqsd0c76g0".to_string(),
                ]),
                "OpenAI.ChatGPT-Desktop_2p2nqsd0c76g0" => Ok(vec![
                    "OpenAI.ChatGPT-Desktop_1.2.3.0_x64__2p2nqsd0c76g0".to_string(),
                ]),
                _ => Ok(Vec::new()),
            },
            |full_name| {
                if full_name.starts_with("OpenAI.Codex_") {
                    Err(anyhow::anyhow!("stale package path"))
                } else {
                    Ok(PathBuf::from(format!(r"C:\Program Files\WindowsApps\{full_name}")))
                }
            },
        )
        .unwrap();

        assert_eq!(
            packages,
            vec![RegisteredWindowsPackage {
                full_name: "OpenAI.ChatGPT-Desktop_1.2.3.0_x64__2p2nqsd0c76g0".to_string(),
                install_location: PathBuf::from(
                    r"C:\Program Files\WindowsApps\OpenAI.ChatGPT-Desktop_1.2.3.0_x64__2p2nqsd0c76g0"
                ),
            }]
        );
    }

    #[test]
    fn windows_standalone_chatgpt_app_dirs_finds_programs_and_program_files_installs() {
        let temp = tempfile::tempdir().unwrap();
        let local = temp.path().join("LocalAppData");
        let pf = temp.path().join("ProgramFiles");

        let make_host = |dir: &Path| {
            std::fs::create_dir_all(dir.join("resources")).unwrap();
            std::fs::write(dir.join("ChatGPT.exe"), "app").unwrap();
            std::fs::write(dir.join("resources").join("app.asar"), "electron").unwrap();
        };

        let local_programs = local.join("Programs").join("ChatGPT");
        let pf_chatgpt = pf.join("ChatGPT");
        let pf_openai = pf.join("OpenAI").join("ChatGPT");
        let empty_dir = local.join("OpenAI").join("ChatGPT");
        make_host(&local_programs);
        make_host(&pf_chatgpt);
        make_host(&pf_openai);
        std::fs::create_dir_all(&empty_dir).unwrap();

        let found = windows_standalone_chatgpt_app_dirs_from(
            Some(&local),
            Some(&pf),
            Some(&pf),
        );
        assert_eq!(found, vec![local_programs, pf_chatgpt, pf_openai]);
    }

    #[test]
    fn find_macos_codex_apps_finds_named_subdirectory_and_renamed_bundles() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("Applications");
        let write_bundle = |app: &Path, bundle_id: &str| {
            let contents = app.join("Contents");
            std::fs::create_dir_all(&contents).unwrap();
            std::fs::write(
                contents.join("Info.plist"),
                format!(
                    "<plist><dict><key>CFBundleIdentifier</key><string>{bundle_id}</string></dict></plist>"
                ),
            )
            .unwrap();
        };

        let renamed = root.join("ChatGPT 2.app");
        let subdir = root.join("Tools").join("ChatGPT Beta.app");
        let unrelated = root.join("Other.app");
        write_bundle(&renamed, "com.openai.chat");
        write_bundle(&subdir, "com.openai.chatgpt");
        write_bundle(&unrelated, "com.example.other");

        let found = find_macos_codex_apps(&[root]);
        assert_eq!(found, vec![renamed, subdir]);
    }

    #[test]
    fn manifest_attributes_preserve_quoted_spaces_and_ignore_embedded_attribute_names() {
        assert_eq!(
            xml_attribute_value(
                r#" Id = 'BetaApp' Executable = "app\ChatGPT (Beta).exe" "#,
                "Executable"
            )
            .as_deref(),
            Some(r"app\ChatGPT (Beta).exe")
        );
        assert_eq!(
            xml_attribute_value(r#" Description="Id='Wrong'" Id="BetaApp" "#, "Id").as_deref(),
            Some("BetaApp")
        );
    }

    #[test]
    fn desktop_cleanup_name_guard_blocks_beta_but_not_lowercase_cli() {
        assert!(is_windows_desktop_app_executable_name("ChatGPT (Beta).exe"));
        assert!(is_windows_desktop_app_executable_name("ChatGPT.exe"));
        assert!(is_windows_desktop_app_executable_name("Codex.exe"));
        assert!(!is_windows_desktop_app_executable_name("codex.exe"));
        assert!(!is_windows_desktop_app_executable_name(
            "ChatGPT (Beta) Helper.exe"
        ));
    }

    fn beta_package(root: &Path, executable: &str) -> PathBuf {
        let package = root.join("OpenAI.CodexBeta_26.727.4816.0_x64__2p2nqsd0c76g0");
        let app = package.join("app");
        std::fs::create_dir_all(&app).unwrap();
        std::fs::write(
            package.join("AppxManifest.xml"),
            format!(
                r#"<Package><Applications><Application Id = 'BetaApp' Executable = '{executable}' /></Applications></Package>"#
            ),
        )
        .unwrap();
        app
    }

    #[test]
    fn manifest_executable_with_spaces_wins_over_stable_fallback() {
        let temp = tempfile::tempdir().unwrap();
        let app = beta_package(temp.path(), r"app\ChatGPT (Beta).exe");
        let beta = app.join("ChatGPT (Beta).exe");
        std::fs::write(&beta, "beta").unwrap();
        std::fs::write(app.join("ChatGPT.exe"), "stable").unwrap();

        assert_eq!(build_codex_executable(&app), beta);
        assert_eq!(
            normalize_codex_app_path(&app.join("ChatGPT (Beta).exe")),
            Some(app.clone())
        );
        assert_eq!(
            derive_packaged_app_user_model_id(&app).as_deref(),
            Some("OpenAI.CodexBeta_2p2nqsd0c76g0!BetaApp")
        );
    }

    #[test]
    fn beta_executable_without_manifest_is_detected() {
        let temp = tempfile::tempdir().unwrap();
        let app = temp.path().join("portable");
        std::fs::create_dir(&app).unwrap();
        let beta = app.join("ChatGPT (Beta).exe");
        std::fs::write(&beta, "beta").unwrap();
        std::fs::create_dir(app.join("resources")).unwrap();
        std::fs::write(app.join("resources/app.asar"), "electron").unwrap();
        assert_eq!(normalize_codex_app_path(&app), Some(app.clone()));
        assert_eq!(build_codex_executable(&app), beta);
        assert!(is_supported_app_executable_name("ChatGPT (Beta).exe"));
    }

    #[test]
    fn standalone_cli_is_not_a_desktop_host() {
        let temp = tempfile::tempdir().unwrap();
        for (index, name) in ["codex.exe", "Codex.exe"].into_iter().enumerate() {
            let directory = temp.path().join(format!("{index}-{}", name.replace('.', "-")));
            std::fs::create_dir(&directory).unwrap();
            let executable = directory.join(name);
            std::fs::write(&executable, "cli").unwrap();
            assert_eq!(normalize_codex_app_path(&directory), None);
            assert_eq!(normalize_codex_app_path(&executable), None);
        }
    }

    #[test]
    fn manifest_cannot_redirect_launch_outside_package() {
        let temp = tempfile::tempdir().unwrap();
        for value in [
            r"..\ChatGPT (Beta).exe",
            r"app\..\ChatGPT (Beta).exe",
            r"C:\outside\ChatGPT (Beta).exe",
            r"\outside\ChatGPT (Beta).exe",
            r"\\server\share\ChatGPT (Beta).exe",
            "/outside/ChatGPT (Beta).exe",
            r"app\ChatGPT (Beta).exe:payload",
        ] {
            let app = beta_package(temp.path(), value);
            let fallback = app.join("ChatGPT.exe");
            std::fs::write(&fallback, "stable").unwrap();
            assert_eq!(build_codex_executable(&app), fallback, "{value}");
        }
    }

    #[test]
    fn manifest_skips_helper_application_when_selecting_entrypoint_and_aumid() {
        let temp = tempfile::tempdir().unwrap();
        let app = beta_package(temp.path(), r"app\ChatGPT (Beta).exe");
        let beta = app.join("ChatGPT (Beta).exe");
        std::fs::write(&beta, "beta").unwrap();
        std::fs::write(
            app.parent().unwrap().join("AppxManifest.xml"),
            r#"<Package><Applications>
                <Application Id="Helper" Executable="app\resources\codex.exe" />
                <Application Id="BetaApp" Executable="app\ChatGPT (Beta).exe" />
            </Applications></Package>"#,
        )
        .unwrap();
        assert_eq!(build_codex_executable(&app), beta);
        assert!(
            derive_packaged_app_user_model_id(&app)
                .unwrap()
                .ends_with("!BetaApp")
        );
    }

    #[cfg(unix)]
    #[test]
    fn manifest_cannot_follow_an_executable_symlink_outside_package() {
        let temp = tempfile::tempdir().unwrap();
        let app = beta_package(temp.path(), r"app\ChatGPT (Beta).exe");
        let outside = temp.path().join("outside.exe");
        std::fs::write(&outside, "outside").unwrap();
        std::os::unix::fs::symlink(outside, app.join("ChatGPT (Beta).exe")).unwrap();
        let fallback = app.join("ChatGPT.exe");
        std::fs::write(&fallback, "stable").unwrap();
        assert_eq!(build_codex_executable(&app), fallback);
    }

    #[cfg(unix)]
    #[test]
    fn beta_fallback_cannot_reuse_a_rejected_manifest_symlink() {
        let temp = tempfile::tempdir().unwrap();
        let app = beta_package(temp.path(), r"app\ChatGPT (Beta).exe");
        let outside = temp.path().join("outside.exe");
        std::fs::write(&outside, "outside").unwrap();
        std::os::unix::fs::symlink(outside, app.join("ChatGPT (Beta).exe")).unwrap();
        assert_eq!(build_codex_executable(&app), app.join("ChatGPT.exe"));
    }

    #[test]
    fn manifest_comments_do_not_override_the_real_beta_entrypoint() {
        let temp = tempfile::tempdir().unwrap();
        let app = beta_package(temp.path(), r"app\ChatGPT (Beta).exe");
        std::fs::write(
            app.parent().unwrap().join("AppxManifest.xml"),
            r#"<Package><Applications>
                <!-- <Application Id="Old" Executable="app\ChatGPT.exe" /> -->
                <Application Id="BetaApp" Description="Beta > Stable" Executable="app\ChatGPT&#32;(Beta).exe" />
            </Applications></Package>"#,
        ).unwrap();
        assert_eq!(build_codex_executable(&app), app.join("ChatGPT (Beta).exe"));
        assert!(
            derive_packaged_app_user_model_id(&app)
                .unwrap()
                .ends_with("!BetaApp")
        );
    }
}

#[cfg(test)]
mod registered_package_tests {
    use super::packaged_app_user_model_id_when_registered;
    use std::path::{Path, PathBuf};

    fn store_package_app_dir(root: &Path) -> PathBuf {
        root.join("OpenAI.Codex_26.901.6511.0_x64__2p2nqsd0c76g0")
            .join("app")
    }

    /// issue #2140：目录名像 MSIX 包但系统未注册时必须返回 None，
    /// 否则 launcher 会拿这个 AUMID 去激活一个不存在的包（0x80073CF1）。
    #[test]
    fn unregistered_package_dir_yields_no_aumid() {
        let temp = tempfile::tempdir().unwrap();
        let app = store_package_app_dir(&temp.path().join("aitool"));
        std::fs::create_dir_all(&app).unwrap();

        assert_eq!(
            packaged_app_user_model_id_when_registered(&app, |_| false),
            None
        );
    }

    /// 已注册时仍按 manifest / 硬编码给出 AUMID，守住 #2308/#2310 的修复。
    #[test]
    fn registered_package_dir_keeps_manifest_application_id() {
        let temp = tempfile::tempdir().unwrap();
        let app = store_package_app_dir(temp.path());
        std::fs::create_dir_all(&app).unwrap();
        std::fs::write(
            app.parent().unwrap().join("AppxManifest.xml"),
            r#"<Package><Applications><Application Id="AppX" Executable="ChatGPT.exe"/></Applications></Package>"#,
        )
        .unwrap();

        assert_eq!(
            packaged_app_user_model_id_when_registered(&app, |_| true).as_deref(),
            Some("OpenAI.Codex_2p2nqsd0c76g0!AppX")
        );
    }

    /// 注册判定收到的是包目录而不是 `app` 子目录——比较的是安装位置本身。
    #[test]
    fn registration_probe_receives_package_directory() {
        let temp = tempfile::tempdir().unwrap();
        let app = store_package_app_dir(temp.path());
        std::fs::create_dir_all(&app).unwrap();

        let mut probed = None;
        let _ = packaged_app_user_model_id_when_registered(&app, |dir| {
            probed = Some(dir.to_path_buf());
            true
        });
        assert_eq!(probed.as_deref(), app.parent());
    }
}

#[cfg(test)]
mod saved_path_tests {
    use super::resolve_codex_app_dir_with_saved;
    use std::path::PathBuf;

    fn store_package_app_dir(root: &std::path::Path) -> PathBuf {
        root.join("OpenAI.Codex_26.901.6511.0_x64__2p2nqsd0c76g0")
            .join("app")
    }

    /// issue #2394：保存的 Store 包目录仍然存在时必须原样返回，
    /// 不能被注册表查询结果覆盖（否则「保存了但重启后没用」）。
    #[test]
    fn saved_store_package_dir_wins_over_registry_lookup() {
        let temp = tempfile::tempdir().unwrap();
        let app = store_package_app_dir(temp.path());
        std::fs::create_dir_all(&app).unwrap();

        assert_eq!(
            resolve_codex_app_dir_with_saved(None, Some(&app.to_string_lossy())).as_deref(),
            Some(app.as_path())
        );
    }

    /// 保存路径已被删除（Store 更新删掉旧版本目录）时不再返回它，
    /// 由自动探测接手——这条保证「优先」不会把用户卡在失效路径上。
    #[test]
    fn removed_saved_store_package_dir_falls_back_to_detection() {
        let temp = tempfile::tempdir().unwrap();
        let missing = store_package_app_dir(temp.path());

        assert_ne!(
            resolve_codex_app_dir_with_saved(None, Some(&missing.to_string_lossy())).as_deref(),
            Some(missing.as_path())
        );
    }
}

#[cfg(test)]
mod cli_path_tests {
    use super::{find_desktop_managed_codex_cli_from_var, is_windows_store_cli_path};
    use std::path::Path;
    use std::time::{Duration, SystemTime};

    fn touch(path: &Path, ago_secs: u64) {
        let file = std::fs::File::options().append(true).open(path).unwrap();
        file.set_modified(SystemTime::now() - Duration::from_secs(ago_secs))
            .unwrap();
    }

    /// #2028：桌面版把 CLI 维护在 bin\<哈希>\ 下，哈希目录随更新变化，
    /// 解析必须挑含 codex.exe 的最新子目录，跳过只放辅助工具的目录。
    #[test]
    fn picks_newest_hash_dir_containing_codex_exe() {
        let temp = tempfile::tempdir().unwrap();
        let bin = temp.path().join("OpenAI").join("Codex").join("bin");
        let old = bin.join("aaa111");
        let new = bin.join("bbb222");
        let rg_only = bin.join("ccc333");
        std::fs::create_dir_all(&old).unwrap();
        std::fs::create_dir_all(&new).unwrap();
        std::fs::create_dir_all(&rg_only).unwrap();
        std::fs::write(old.join("codex.exe"), "old").unwrap();
        std::fs::write(new.join("codex.exe"), "new").unwrap();
        std::fs::write(rg_only.join("rg.exe"), "rg").unwrap();
        touch(&old.join("codex.exe"), 10_000);
        touch(&new.join("codex.exe"), 60);
        touch(&rg_only.join("rg.exe"), 1);

        let found = find_desktop_managed_codex_cli_from_var(Some(temp.path()));
        assert_eq!(found.as_deref(), Some(new.join("codex.exe").as_path()));
    }

    #[test]
    fn flat_bin_layout_is_still_accepted() {
        let temp = tempfile::tempdir().unwrap();
        let bin = temp.path().join("OpenAI").join("Codex").join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("codex.exe"), "flat").unwrap();

        let found = find_desktop_managed_codex_cli_from_var(Some(temp.path()));
        assert_eq!(found.as_deref(), Some(bin.join("codex.exe").as_path()));
    }

    #[test]
    fn missing_bin_directory_returns_none() {
        let temp = tempfile::tempdir().unwrap();
        assert_eq!(
            find_desktop_managed_codex_cli_from_var(Some(temp.path())),
            None
        );
        assert_eq!(find_desktop_managed_codex_cli_from_var(None), None);
    }

    #[test]
    fn detects_windows_store_paths_across_separators_and_cases() {
        assert!(is_windows_store_cli_path(
            r"C:\Program Files\WindowsApps\OpenAI.Codex_1.0_x64__p\app\resources\codex.exe"
        ));
        assert!(is_windows_store_cli_path(
            "c:/program files/windowsapps/someapp/app/codex.exe"
        ));
        // 桌面版维护的 bin 目录 / macOS 内置路径 / 裸命令名都不能误伤
        assert!(!is_windows_store_cli_path(
            r"C:\Users\a\AppData\Local\OpenAI\Codex\bin\abc123\codex.exe"
        ));
        assert!(!is_windows_store_cli_path(
            "/Applications/ChatGPT.app/Contents/Resources/codex"
        ));
        assert!(!is_windows_store_cli_path("codex"));
    }
}

#[cfg(all(test, not(windows)))]
mod macos_discovery_tests {
    use super::{
        describe_codex_app_dir_not_found, describe_codex_app_dir_rejection, find_macos_codex_app,
    };
    use std::path::Path;

    fn write_bundle(app: &Path, bundle_id: &str) {
        let contents = app.join("Contents");
        std::fs::create_dir_all(&contents).unwrap();
        std::fs::write(
            contents.join("Info.plist"),
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0">
<dict>
  <key>CFBundleIdentifier</key>
  <string>{bundle_id}</string>
</dict>
</plist>
"#
            ),
        )
        .unwrap();
    }

    /// issue #2204：应用装在根目录下的一层子目录里（如
    /// `/Applications/OpenAI/Codex.app`）时也要能找到。
    #[test]
    fn finds_app_one_level_below_search_root() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("Applications");
        let app = root.join("OpenAI").join("Codex.app");
        write_bundle(&app, "com.openai.codex");

        assert_eq!(
            find_macos_codex_app(&[root]).as_deref(),
            Some(app.as_path())
        );
    }

    /// bundle 被改名（`Codex 2.app`）时按 CFBundleIdentifier 兜底。
    #[test]
    fn finds_renamed_bundle_by_identifier() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("Applications");
        let app = root.join("OpenAI").join("Codex 2.app");
        write_bundle(&app, "com.openai.codex");

        assert_eq!(
            find_macos_codex_app(&[root]).as_deref(),
            Some(app.as_path())
        );
    }

    /// 无关 bundle 不能被误认——bundle id 判据必须真的比对。
    #[test]
    fn ignores_unrelated_bundles() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("Applications");
        write_bundle(
            &root.join("OpenAI").join("Some Tool.app"),
            "com.example.tool",
        );

        assert_eq!(find_macos_codex_app(&[root]), None);
    }

    /// 固定名字仍然优先于 bundle id 兜底，避免改动探测顺序影响既有选择。
    #[test]
    fn fixed_names_still_win_over_bundle_id_fallback() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("Applications");
        let named = root.join("Codex.app");
        std::fs::create_dir_all(&named).unwrap();
        // 同根下还有一个 bundle id 匹配但名字陌生的候选。
        write_bundle(&root.join("OpenAI").join("Mystery.app"), "com.openai.codex");

        assert_eq!(
            find_macos_codex_app(&[root]).as_deref(),
            Some(named.as_path())
        );
    }

    /// 四种失败原因要能分辨，且都保留既有英文前缀便于日志检索（issue #2204）。
    #[test]
    fn rejection_reasons_are_distinguishable() {
        let temp = tempfile::tempdir().unwrap();

        let missing = temp.path().join("nope");
        assert_eq!(describe_codex_app_dir_rejection(&missing), "路径不存在");

        let empty_dir = temp.path().join("empty");
        std::fs::create_dir_all(&empty_dir).unwrap();
        assert!(describe_codex_app_dir_rejection(&empty_dir).contains("可执行文件"));

        let manager = temp.path().join("Programs").join("Codex++");
        std::fs::create_dir_all(&manager).unwrap();
        std::fs::write(manager.join("codex-plus-plus-manager.exe"), "").unwrap();
        assert!(describe_codex_app_dir_rejection(&manager).contains("Codex++"));
    }

    #[test]
    fn unified_app_is_rejected_as_official_codex_even_with_a_codex_binary() {
        let temp = tempfile::tempdir().unwrap();
        let windows_app = temp.path().join("Codex++");
        std::fs::create_dir(&windows_app).unwrap();
        std::fs::write(windows_app.join("codex-plus-plus.exe"), "app").unwrap();
        std::fs::write(windows_app.join("Codex.exe"), "official-looking").unwrap();
        assert!(super::normalize_codex_app_path(&windows_app).is_none());

        let macos_app = temp.path().join("Codex++.app");
        let macos = macos_app.join("Contents/MacOS");
        std::fs::create_dir_all(&macos).unwrap();
        std::fs::write(macos.join("CodexPlusPlus"), "app").unwrap();
        assert!(super::normalize_codex_app_path(&macos_app).is_none());
    }

    #[test]
    fn not_found_message_names_the_source_of_the_path() {
        let explicit = Path::new("/nope/Codex.app");
        let message = describe_codex_app_dir_not_found(Some(explicit), None);
        assert!(message.starts_with("Codex App directory not found"));
        assert!(message.contains("--app-path"));

        let saved = describe_codex_app_dir_not_found(None, Some("/nope/Codex.app"));
        assert!(saved.contains("已保存的路径"));

        let none = describe_codex_app_dir_not_found(None, None);
        assert!(none.contains("没有配置应用路径"));
        // 纯自动探测的文案要自述搜索面，用户才知道该把应用放到哪里。
        assert!(none.contains("已搜索"));
    }

    #[test]
    fn linux_default_bin_dirs_collects_nix_profiles_and_path_without_duplicates() {
        let home = Path::new("/home/alice");
        let path_env = std::env::join_paths([
            Path::new("/home/alice/.nix-profile/bin"),
            Path::new("/usr/local/bin"),
            Path::new("/run/current-system/sw/bin"),
        ])
        .unwrap();
        let dirs = super::linux_default_bin_dirs(
            Some(home),
            Some(std::ffi::OsStr::new("alice")),
            Some(&path_env),
        );
        assert_eq!(
            dirs,
            vec![
                std::path::PathBuf::from("/home/alice/.nix-profile/bin"),
                std::path::PathBuf::from("/home/alice/.local/state/nix/profiles/profile/bin"),
                std::path::PathBuf::from("/etc/profiles/per-user/alice/bin"),
                std::path::PathBuf::from("/run/current-system/sw/bin"),
                std::path::PathBuf::from("/usr/local/bin"),
            ]
        );
    }

    #[test]
    fn nix_wrapper_and_sibling_resources_detect_desktop_app_and_reject_plain_cli() {
        let temp = tempfile::tempdir().unwrap();
        // 1. 同包兄弟目录布局：/nix/store/<hash>-chatgpt-26.1120.50957/{bin/chatgpt, lib/chatgpt/resources/app.asar}
        let pkg = temp.path().join("rpm0v41g-chatgpt-26.1120.50957");
        let bin_dir = pkg.join("bin");
        let lib_dir = pkg.join("lib").join("chatgpt");
        std::fs::create_dir_all(&bin_dir).unwrap();
        std::fs::create_dir_all(lib_dir.join("resources")).unwrap();
        let wrapper = bin_dir.join("chatgpt");
        std::fs::write(&wrapper, "#!/bin/sh\nexec echo hi\n").unwrap();
        std::fs::write(lib_dir.join("resources").join("app.asar"), "electron").unwrap();
        assert_eq!(
            super::nix_or_wrapper_electron_resources_dir(&bin_dir, &wrapper).as_deref(),
            Some(lib_dir.as_path())
        );
        assert_eq!(
            super::nix_store_package_version(&pkg).as_deref(),
            Some("26.1120.50957")
        );

        // 2. 分离式 wrapper 脚本布局：wrapper 脚本直接 exec 引用另一 store 路径的 app.asar
        let wrapper_pkg = temp.path().join("wrapper-pkg").join("bin");
        let res_pkg = temp.path().join("electron-app").join("share").join("chatgpt");
        std::fs::create_dir_all(&wrapper_pkg).unwrap();
        std::fs::create_dir_all(res_pkg.join("resources")).unwrap();
        let asar = res_pkg.join("resources").join("app.asar");
        std::fs::write(&asar, "electron").unwrap();
        let script_wrapper = wrapper_pkg.join("chatgpt");
        std::fs::write(
            &script_wrapper,
            format!("#!/bin/sh\nexec /usr/bin/electron \"{}\" \"$@\"\n", asar.display()),
        )
        .unwrap();
        assert_eq!(
            super::nix_or_wrapper_electron_resources_dir(&wrapper_pkg, &script_wrapper).as_deref(),
            Some(res_pkg.as_path())
        );

        // 3. 纯 Codex CLI（无 Electron 资源）：绝不能误判为桌面宿主
        let cli_pkg = temp.path().join("abc123-codex-0.112.0").join("bin");
        std::fs::create_dir_all(&cli_pkg).unwrap();
        let cli_bin = cli_pkg.join("codex");
        std::fs::write(&cli_bin, b"\x7fELFnot-a-script").unwrap();
        assert_eq!(super::nix_or_wrapper_electron_resources_dir(&cli_pkg, &cli_bin), None);
    }

    #[cfg(unix)]
    #[test]
    fn normalize_follows_symlink_and_resolves_nix_package_layout() {
        let temp = tempfile::tempdir().unwrap();
        let pkg = temp.path().join("rpm0v41g-chatgpt-26.1120.50957");
        let bin_dir = pkg.join("bin");
        let lib_dir = pkg.join("lib").join("chatgpt");
        std::fs::create_dir_all(&bin_dir).unwrap();
        std::fs::create_dir_all(lib_dir.join("resources")).unwrap();
        std::fs::write(lib_dir.join("resources").join("app.asar"), "electron").unwrap();
        #[cfg(target_os = "linux")]
        let exe_name = "chatgpt";
        #[cfg(not(target_os = "linux"))]
        let exe_name = "ChatGPT.exe";
        let real_exe = bin_dir.join(exe_name);
        std::fs::write(&real_exe, "#!/bin/sh\nexec true\n").unwrap();

        let profile_bin = temp.path().join(".nix-profile").join("bin");
        std::fs::create_dir_all(&profile_bin).unwrap();
        let link = profile_bin.join(exe_name);
        std::os::unix::fs::symlink(&real_exe, &link).unwrap();

        let expected_bin = std::fs::canonicalize(&bin_dir).unwrap();
        assert_eq!(super::normalize_codex_app_path(&link).as_deref(), Some(expected_bin.as_path()));
        assert_eq!(super::normalize_codex_app_path(&profile_bin).as_deref(), Some(expected_bin.as_path()));
        assert_eq!(super::normalize_codex_app_path(&pkg).as_deref(), Some(bin_dir.as_path()));
        assert_eq!(super::codex_app_version(&bin_dir).as_deref(), Some("26.1120.50957"));
    }
}
