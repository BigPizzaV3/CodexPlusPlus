//! Claude Desktop 汉化：受管副本、启动注入与可恢复的用户语言设置。
//! 命令只由管理器调用，不开放 HTTP / 第三方扩展路由。
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{bail, ensure, Context, Result};
use serde::Serialize;
use serde_json::{json, Value};

use crate::gateway::restore::{read_optional, write_or_remove};

static OPERATION: Mutex<()> = Mutex::new(());

// 单次探测（查应用包、读版本号、查进程）的上限。Windows 上 PowerShell 第一次启动要加载
// Appx 模块，冷启动常超过 3 秒，旧的 3 秒上限会让检测一直报超时、只有先打开 Claude
// 预热后才检测得到（#2831）。卡死的探测仍会在上限后被终止回收。
const PROBE_TIMEOUT: Duration = Duration::from_secs(12);
// 一次完整状态检测的总上限：Windows 上要依次跑三四次 PowerShell。
const STATUS_TIMEOUT: Duration = Duration::from_secs(40);

/// 探测输出落在临时文件，避免子进程填满管道后阻塞；超时确实终止并回收子进程。
#[derive(Debug)]
struct ProbeOutput {
    status: ExitStatus,
    #[cfg_attr(not(windows), allow(dead_code))]
    stdout: Vec<u8>,
}

fn probe_output(command: &mut Command, deadline: Instant) -> Result<ProbeOutput> {
    ensure!(Instant::now() < deadline, "Claude 检测超时，请重试");
    let path = std::env::temp_dir().join(format!("codex-plus-claude-probe-{}.tmp", uuid::Uuid::new_v4()));
    struct Capture(PathBuf);
    impl Drop for Capture {
        fn drop(&mut self) { let _ = fs::remove_file(&self.0); }
    }
    let mut capture = fs::OpenOptions::new().read(true).write(true).create_new(true).open(&path)?;
    // 句柄必须先关闭再移除（Windows 不允许删除仍打开的文件）。
    let cleanup = Capture(path);
    let result = (|| {
        command.stdin(Stdio::null()).stdout(capture.try_clone()?).stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(crate::windows_create_no_window());
        }
        let mut child = command.spawn().context("无法启动 Claude 检测程序")?;
        let deadline = deadline.min(Instant::now() + PROBE_TIMEOUT);
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
                result => {
                    let _ = child.kill();
                    let _ = child.wait();
                    if let Err(error) = result { return Err(error.into()); }
                    bail!("Claude 检测超时，检测进程已结束，请重试");
                }
            }
        };
        capture.seek(SeekFrom::Start(0))?;
        let mut stdout = Vec::new();
        capture.by_ref().take(64 * 1024).read_to_end(&mut stdout)?;
        Ok(ProbeOutput { status, stdout })
    })();
    // Command 自身也持有重定向句柄，结束后释放它们才可清理临时文件。
    command.stdout(Stdio::null());
    drop(capture);
    drop(cleanup);
    result
}

#[derive(Clone, Copy)]
enum AppLayout { Bundle, Executable }

impl AppLayout {
    fn current() -> Self {
        if cfg!(windows) { Self::Executable } else { Self::Bundle }
    }

    fn exists(self, app: &Path) -> bool {
        match self { Self::Bundle => app.is_dir(), Self::Executable => app.is_file() }
    }

    fn root(self, app: &Path) -> Result<&Path> {
        match self {
            Self::Bundle => Ok(app),
            Self::Executable => app.parent().filter(|p| !p.as_os_str().is_empty()).context("Claude 可执行文件缺少目录"),
        }
    }
}

/// 替换完整应用目录（Windows 不能只移动 exe，resources 等文件必须一起移动）。
/// 校验过的暂存目录才会进入这里；替换失败时恢复旧副本，不删除任何副本。
fn replace_copy(layout: AppLayout, staged: &Path, copy: &Path, backup: &Path) -> Result<()> {
    replace_copy_with(layout, staged, copy, backup, |from, to| fs::rename(from, to))
}

fn replace_copy_with(
    layout: AppLayout, staged: &Path, copy: &Path, backup: &Path,
    mut rename: impl FnMut(&Path, &Path) -> std::io::Result<()>,
) -> Result<()> {
    ensure!(layout.exists(staged), "Claude 暂存副本不存在，保留旧副本");
    let staged = layout.root(staged)?;
    let copy = layout.root(copy)?;
    let backup = layout.root(backup)?;
    ensure!(staged != copy && copy != backup && staged != backup, "Claude 副本目录不能相同");
    ensure!(!backup.exists(), "Claude 备份目录已存在，保留旧副本");
    if let Some(parent) = copy.parent() { fs::create_dir_all(parent)?; }
    let had_copy = copy.exists();
    if had_copy { rename(copy, backup)?; }
    if let Err(error) = rename(staged, copy) {
        if had_copy { rename(backup, copy).context("替换失败且旧副本还原失败，旧副本保留在备份目录")?; }
        return Err(error.into());
    }
    Ok(())
}

const ASSETS: &[(&str, &[u8])] = &[
    (
        "bash-timeout.js",
        include_bytes!("../../../assets/claude-localization/bash-timeout.js"),
    ),
    (
        "build-copy.py",
        include_bytes!("../../../assets/claude-localization/build-copy.py"),
    ),
    (
        "sign-copy.py",
        include_bytes!("../../../assets/claude-localization/sign-copy.py"),
    ),
    (
        "build-copy.ps1",
        include_bytes!("../../../assets/claude-localization/build-copy.ps1"),
    ),
    (
        "inject-cn.ps1",
        include_bytes!("../../../assets/claude-localization/inject-cn.ps1"),
    ),
    (
        "inject-cn.js",
        include_bytes!("../../../assets/claude-localization/inject-cn.js"),
    ),
    (
        "hook.js",
        include_bytes!("../../../assets/claude-localization/hook.js"),
    ),
    (
        "page-shim.js",
        include_bytes!("../../../assets/claude-localization/page-shim.js"),
    ),
    (
        "page-dictation.js",
        include_bytes!("../../../assets/claude-localization/page-dictation.js"),
    ),
    (
        "catalogs/zh-Hans.json",
        include_bytes!("../../../assets/claude-localization/catalogs/zh-Hans.json"),
    ),
    (
        "catalogs/dynamic/zh-Hans.json",
        include_bytes!("../../../assets/claude-localization/catalogs/dynamic/zh-Hans.json"),
    ),
    (
        "catalogs/zh-Hans.overrides.json",
        include_bytes!("../../../assets/claude-localization/catalogs/zh-Hans.overrides.json"),
    ),
];

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClaudeLocalizationStatus {
    pub supported: bool,
    pub source_app: String,
    pub copy_app: String,
    pub source_version: String,
    pub copy_version: String,
    pub prepared: bool,
    pub needs_rebuild: bool,
    pub running: bool,
    pub node_available: bool,
    pub python_available: bool,
    pub shell_locale: Option<String>,
    pub catalog_entries: usize,
    /// 副本页面里是否带语音入口；关掉后已在运行的副本要重启才会消失。
    pub voice_input: bool,
    /// 是否注入中文界面；关掉后副本按原语言启动，与「准备副本」互不影响。
    pub localization: bool,
    /// 是否在受管副本里加载明确适配 Claude Code 的拓展。
    pub extensions: bool,
    /// 是否在副本里解锁 Computer Use（改写 asar + 关闭 asar 完整性校验）。
    pub computer_use: bool,
    /// 当前平台是否真的能应用 Computer Use；Windows 的构建脚本不改写 asar，
    /// 打开开关只会存设置，界面据此禁用该开关（#2673）。
    pub computer_use_supported: bool,
    pub bash_timeout: crate::settings::ClaudeBashTimeoutSettings,
    /// 最近一次启动的 Cowork 适配提示，不改变其他增强的成功状态。
    pub bash_timeout_warning: Option<String>,
    pub bash_timeout_pending: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClaudeLocalizationResult {
    pub status: ClaudeLocalizationStatus,
    pub message: String,
}

fn runtime_dir() -> PathBuf {
    crate::paths::default_app_state_dir().join("claude-localization")
}

/// MSIX 入口是否只是 App Execution Alias（`claude-desktop.exe`）。
///
/// 别名是重解析点，所在目录是放满各应用别名的 `Microsoft\WindowsApps`，
/// 不能当成 Claude 应用目录整个复制；只有包内真实的 `app\Claude.exe` 才能复制成副本。
#[cfg(any(target_os = "windows", test))]
pub(crate) fn is_claude_msix_alias(path: &Path) -> bool {
    let text = path.to_string_lossy().replace('/', "\\");
    let name = text.rsplit('\\').next().unwrap_or_default();
    is_claude_msix_path(path) && name.eq_ignore_ascii_case("claude-desktop.exe")
}

#[cfg(target_os = "windows")]
fn windows_msix_source(path: &Path) -> bool {
    is_claude_msix_path(path)
}

#[cfg(not(target_os = "windows"))]
fn windows_msix_source(_path: &Path) -> bool { false }

/// Electron fuse 表前的固定标记；其后依次是版本字节、长度字节和逐个 fuse 的 ASCII 值。
#[cfg(any(target_os = "windows", test))]
const ELECTRON_FUSE_SENTINEL: &[u8] = b"dL7pKGdnNz796PbbjQWNKmHXBZaB9tsX";
/// fuse 表里 `EnableNodeCliInspectArguments` 的位置（从 0 计）；为 '0' 时 `--inspect` 会被忽略。
#[cfg(any(target_os = "windows", test))]
const INSPECT_FUSE_INDEX: usize = 3;

/// 关闭 inspect fuse 的 Claude 没法通过调试端口注入（#2818）：说清原因和用户能做什么。
#[cfg(any(target_os = "windows", test))]
const INSPECT_FUSE_DISABLED_MESSAGE: &str = "补丁版副本的 Electron 调试开关（EnableNodeCliInspectArguments fuse）处于关闭状态，\
Claude 会忽略 --inspect 参数，汉化与 Bash 时限补丁都无法注入。请完全退出 Claude 后，\
在 Codex++「补丁 Desktop」里点「制作补丁版 / 更新副本」重新制作副本再启动；\
若重新制作后仍提示此错误，请在 issue 中附上 Codex++ 状态目录下 claude-localization\\operation.log。";

#[cfg(any(target_os = "windows", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InspectFuse {
    Enabled,
    Disabled,
}

/// 找出每一处有效 fuse 表中第 `index` 个 fuse 字节的偏移。
///
/// 与 macOS 的 build-copy.py 同口径：标记后第二个字节是 fuse 个数，fuse 值只能是
/// '0' / '1' / 'r'（已移除），目标那一位必须是 '0' 或 '1'，否则视为格式变化。
#[cfg(any(target_os = "windows", test))]
fn fuse_offsets(bytes: &[u8], index: usize) -> Vec<usize> {
    let mut found = Vec::new();
    let mut from = 0;
    while let Some(position) = bytes
        .get(from..)
        .and_then(|rest| rest.windows(ELECTRON_FUSE_SENTINEL.len()).position(|window| window == ELECTRON_FUSE_SENTINEL))
    {
        let start = from + position + ELECTRON_FUSE_SENTINEL.len();
        from = start;
        let Some(&count) = bytes.get(start + 1) else { break };
        let count = count as usize;
        let Some(flags) = bytes.get(start + 2..start + 2 + count) else { continue };
        if count > index
            && count <= 32
            && flags.iter().all(|flag| matches!(flag, b'0' | b'1' | b'r'))
            && matches!(flags[index], b'0' | b'1')
        {
            found.push(start + 2 + index);
        }
    }
    found
}

#[cfg(any(target_os = "windows", test))]
fn inspect_fuse_offsets(bytes: &[u8]) -> Vec<usize> {
    fuse_offsets(bytes, INSPECT_FUSE_INDEX)
}

/// fuse 表里 `EnableEmbeddedAsarIntegrityValidation` 的位置；改写 ion-dist.asar 后必须关掉（#2884）。
#[cfg(any(target_os = "windows", test))]
const ASAR_INTEGRITY_FUSE_INDEX: usize = 4;

/// 在内存中关掉所有 asar 完整性校验 fuse，返回需要改写的偏移。
#[cfg(any(target_os = "windows", test))]
fn disable_asar_integrity_fuse(bytes: &mut [u8]) -> Result<Vec<usize>> {
    let offsets = fuse_offsets(bytes, ASAR_INTEGRITY_FUSE_INDEX);
    ensure!(!offsets.is_empty(), "此版本缺少 asar 完整性 fuse，无法汉化打包成 ion-dist.asar 的本地界面");
    let changed = offsets.into_iter().filter(|&offset| bytes[offset] != b'0').collect::<Vec<_>>();
    for &offset in &changed {
        bytes[offset] = b'0';
    }
    Ok(changed)
}

#[cfg(any(target_os = "windows", test))]
fn asar_integrity_fuse_disabled(bytes: &[u8]) -> bool {
    let offsets = fuse_offsets(bytes, ASAR_INTEGRITY_FUSE_INDEX);
    !offsets.is_empty() && offsets.iter().all(|&offset| bytes[offset] == b'0')
}

/// 读取 inspect fuse：多处 fuse 表（多架构拼接）必须全部打开才算打开。
#[cfg(any(target_os = "windows", test))]
fn inspect_fuse_state(bytes: &[u8]) -> Result<InspectFuse> {
    let offsets = inspect_fuse_offsets(bytes);
    ensure!(!offsets.is_empty(), "找不到 Electron fuse，此 Claude 版本的格式已变化，无法安全注入");
    Ok(if offsets.iter().all(|&offset| bytes[offset] == b'1') { InspectFuse::Enabled } else { InspectFuse::Disabled })
}

/// 在内存中打开所有 inspect fuse，返回需要改写的偏移（已打开的不重复写）。
#[cfg(any(target_os = "windows", test))]
fn enable_inspect_fuse(bytes: &mut [u8]) -> Result<Vec<usize>> {
    let offsets = inspect_fuse_offsets(bytes);
    ensure!(!offsets.is_empty(), "找不到 Electron fuse，此 Claude 版本的格式已变化，无法安全注入");
    let changed = offsets.into_iter().filter(|&offset| bytes[offset] != b'1').collect::<Vec<_>>();
    for &offset in &changed {
        bytes[offset] = b'1';
    }
    Ok(changed)
}

/// 只改副本可执行文件里的 fuse 字节，不重写整个文件；返回是否真的改动过。
/// 官方安装（含 WindowsApps 里的 MSIX 包）从不经过这里。
#[cfg(any(target_os = "windows", test))]
fn enable_inspect_fuse_file(path: &Path) -> Result<bool> {
    use std::io::Write;
    let mut bytes = fs::read(path).with_context(|| format!("无法读取 Claude 副本 {}", path.display()))?;
    let changed = enable_inspect_fuse(&mut bytes)?;
    if changed.is_empty() {
        return Ok(false);
    }
    let mut file = fs::OpenOptions::new().write(true).open(path)
        .with_context(|| format!("无法写入 Claude 副本 {}", path.display()))?;
    for offset in &changed {
        file.seek(SeekFrom::Start(*offset as u64))?;
        file.write_all(b"1")?;
    }
    file.sync_all()?;
    ensure!(inspect_fuse_state(&fs::read(path)?)? == InspectFuse::Enabled, "{INSPECT_FUSE_DISABLED_MESSAGE}");
    Ok(true)
}

/// 副本里打包成 asar 的本地界面（新版 Claude，#2884）：ion-dist 目录里没有真实界面时返回 ion-dist.asar。
/// 新版在 asar 旁边留了个只有占位 index.html 的 ion-dist 目录（#2943），不能凭 index.html 判定。
#[cfg(any(target_os = "windows", test))]
fn packed_ion_asar(copy_exe: &Path) -> Option<PathBuf> {
    let resources = copy_exe.parent()?.join("resources");
    let asar = resources.join("ion-dist.asar");
    (!ion_dir_has_ui(&resources.join("ion-dist")) && asar.is_file()).then_some(asar)
}

/// 与 build-copy.py 的 `ion_dir_has_ui` 同口径：index.html 加 assets 下至少一个 .js。
#[cfg(any(target_os = "windows", test))]
fn ion_dir_has_ui(ion: &Path) -> bool {
    fn has_js(dir: &Path) -> bool {
        fs::read_dir(dir).into_iter().flatten().flatten().any(|entry| {
            let path = entry.path();
            if path.is_dir() { has_js(&path) } else { path.extension().is_some_and(|ext| ext == "js") }
        })
    }
    ion.join("index.html").is_file() && has_js(&ion.join("assets"))
}

/// 内置中文词表，按 `i18n` 下的相对路径给出。
#[cfg(any(target_os = "windows", test))]
fn ion_catalogs() -> Vec<(&'static str, &'static [u8])> {
    ASSETS
        .iter()
        .filter_map(|(name, bytes)| name.strip_prefix("catalogs/").map(|relative| (relative, *bytes)))
        .collect()
}

/// 只改副本：改写 ion-dist.asar 并关掉 asar 完整性 fuse，改完复核。
#[cfg(any(target_os = "windows", test))]
fn localize_packed_ion_copy(copy_exe: &Path) -> Result<()> {
    use std::io::Write;
    let Some(asar) = packed_ion_asar(copy_exe) else { return Ok(()) };
    let mut bytes = fs::read(copy_exe).with_context(|| format!("无法读取 Claude 副本 {}", copy_exe.display()))?;
    let changed = disable_asar_integrity_fuse(&mut bytes)?;
    crate::claude_ion_asar::localize_ion_asar(&asar, &ion_catalogs())?;
    if !changed.is_empty() {
        let mut file = fs::OpenOptions::new().write(true).open(copy_exe)
            .with_context(|| format!("无法写入 Claude 副本 {}", copy_exe.display()))?;
        for offset in &changed {
            file.seek(SeekFrom::Start(*offset as u64))?;
            file.write_all(b"0")?;
        }
        file.sync_all()?;
    }
    verify_packed_ion_copy(copy_exe)
}

#[cfg(any(target_os = "windows", test))]
fn verify_packed_ion_copy(copy_exe: &Path) -> Result<()> {
    let Some(asar) = packed_ion_asar(copy_exe) else { return Ok(()) };
    crate::claude_ion_asar::verify_ion_asar(&asar)?;
    ensure!(
        asar_integrity_fuse_disabled(&fs::read(copy_exe)?),
        "补丁版副本改写了 ion-dist.asar，但 asar 完整性校验 fuse 仍是打开的，Claude 会拒绝加载。请在 Codex++「补丁 Desktop」里点「制作补丁版 / 更新副本」重新制作副本。"
    );
    Ok(())
}

/// 读取 Claude 安装目录失败时的说明：WindowsApps 有专门的 ACL，要讲清楚原因与出路。
#[cfg(any(target_os = "windows", test))]
fn source_read_error_message(path: &Path, error: &std::io::Error, copy_root: &Path) -> String {
    let path = path.display();
    let copy_root = copy_root.display();
    match error.kind() {
        std::io::ErrorKind::PermissionDenied => format!(
            "无法读取 Claude 安装文件 {path}：当前账户没有读取权限（{error}）。\
Windows 商店版（MSIX）Claude 的官方程序关闭了 Electron 调试开关，Codex++ 需要先把它复制到 {copy_root} \
并在副本里打开调试开关，才能注入汉化与 Bash 时限补丁。请用安装 Claude 的同一个 Windows 账户运行 Codex++，\
不要以管理员或其他用户身份运行；若仍被拒绝，可改装 Claude 官网安装包后重新「制作补丁版」。"
        ),
        std::io::ErrorKind::NotFound => format!(
            "找不到 Claude 安装文件 {path}：Claude 可能正在更新或已被卸载。请打开一次官方 Claude 确认能正常启动，\
再回到 Codex++ 重新「制作补丁版」。"
        ),
        _ => format!("读取 Claude 安装文件 {path} 失败：{error}。请确认 Claude 已安装完整后重新「制作补丁版」。"),
    }
}

/// 复制前先确认官方程序可读，避免 robocopy 只给一个退出码。
#[cfg(any(target_os = "windows", test))]
fn ensure_source_readable(path: &Path, copy_root: &Path) -> Result<()> {
    let result = fs::File::open(path).and_then(|mut file| file.read(&mut [0u8; 1]).map(|_| ()));
    result.map_err(|error| anyhow::anyhow!(source_read_error_message(path, &error, copy_root)))
}

/// 准备 Windows 副本前的检查：别名入口无法定位应用目录，官方文件必须可读。
#[cfg(target_os = "windows")]
fn windows_prepare_preflight(source: &Path) -> Result<()> {
    ensure!(
        !is_claude_msix_alias(source),
        "只找到了 Windows 商店版 Claude 的启动别名 {}，无法定位 WindowsApps 里的应用目录。\
请确认 Windows 应用包服务（AppX 部署服务）正常、能在 PowerShell 里用 Get-AppxPackage 查到 Claude 后重试。",
        source.display()
    );
    let root = source.parent().context("Claude 可执行文件缺少目录")?;
    let copy_root = runtime_dir().join(COPY_DIR_NAME);
    ensure_source_readable(source, &copy_root)?;
    ensure_source_readable(&root.join(r"resources\app.asar"), &copy_root)
}

#[cfg(not(target_os = "windows"))]
fn windows_prepare_preflight(_source: &Path) -> Result<()> { Ok(()) }

/// Windows 副本必须打开 inspect fuse：准备时打开，启动前再核对一次。
#[cfg(target_os = "windows")]
fn windows_copy_inspect_fuse(copy: &Path, patch: bool) -> Result<()> {
    if patch {
        enable_inspect_fuse_file(copy)?;
        return Ok(());
    }
    let bytes = fs::read(copy).with_context(|| format!("无法读取 Claude 副本 {}", copy.display()))?;
    ensure!(inspect_fuse_state(&bytes)? == InspectFuse::Enabled, "{INSPECT_FUSE_DISABLED_MESSAGE}");
    Ok(())
}

#[cfg(not(target_os = "windows"))]
fn windows_copy_inspect_fuse(_copy: &Path, _patch: bool) -> Result<()> { Ok(()) }

#[cfg(target_os = "windows")]
fn windows_packed_ion(copy: &Path, patch: bool) -> Result<()> {
    if patch { localize_packed_ion_copy(copy) } else { verify_packed_ion_copy(copy) }
}

#[cfg(not(target_os = "windows"))]
fn windows_packed_ion(_copy: &Path, _patch: bool) -> Result<()> { Ok(()) }

/// 本机安装的原版 Claude Desktop（与 claude-local / ClaudeMom 同一份探测逻辑）。
pub(crate) fn source_app(deadline: Instant) -> Result<PathBuf> {
    claude_local::desktop::source_app(deadline)
}

pub(crate) fn app_version(app: &Path, key: &str, deadline: Instant) -> Result<String> {
    claude_local::desktop::app_version(app, key, deadline)
}

#[cfg(any(target_os = "windows", test))]
pub(crate) fn is_claude_msix_path(path: &Path) -> bool {
    claude_local::desktop::is_claude_msix_path(path)
}

fn home_dir() -> PathBuf {
    crate::user_dirs::BaseDirs::new()
        .map(|dirs| dirs.home_dir().to_path_buf())
        .unwrap_or_default()
}

/// 副本名不再带「CN」：汉化只是可选增强之一，装了 Computer Use 之类的功能时名字不该暗示语言。
#[cfg(target_os = "macos")]
const COPY_BUNDLE_NAME: &str = "Claude Enhanced.app";
#[cfg(not(target_os = "macos"))]
const COPY_DIR_NAME: &str = "Claude Enhanced";
#[cfg(target_os = "macos")]
const LEGACY_BUNDLE_NAME: &str = "Claude CN.app";
#[cfg(not(target_os = "macos"))]
const LEGACY_DIR_NAME: &str = "Claude CN";

#[cfg(target_os = "macos")]
fn copy_app(_source: &Path) -> PathBuf { runtime_dir().join(COPY_BUNDLE_NAME) }

/// MSIX 版也用可写目录里的副本：商店版 4.4212 起官方程序关闭了 inspect fuse，
/// 直接启动官方 exe 时 `--inspect` 会被忽略（#2818）。
#[cfg(target_os = "windows")]
fn copy_app(_source: &Path) -> PathBuf { runtime_dir().join(COPY_DIR_NAME).join("Claude.exe") }

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn copy_app(_source: &Path) -> PathBuf { runtime_dir().join(COPY_DIR_NAME) }

/// 老副本还叫「Claude CN」，改名后原地迁移一次，避免用户被迫重新准备。
fn migrate_legacy_copy() {
    let root = runtime_dir();
    #[cfg(target_os = "macos")]
    let (legacy, current) = (root.join(LEGACY_BUNDLE_NAME), root.join(COPY_BUNDLE_NAME));
    #[cfg(not(target_os = "macos"))]
    let (legacy, current) = (root.join(LEGACY_DIR_NAME), root.join(COPY_DIR_NAME));
    if legacy.exists() && !current.exists() {
        let _ = fs::rename(&legacy, &current);
    }
}

#[cfg(target_os = "windows")]
fn staged_copy_path(label: &str) -> PathBuf {
    runtime_dir().join(label).join("Claude.exe")
}

#[cfg(not(target_os = "windows"))]
fn staged_copy_path(label: &str) -> PathBuf {
    runtime_dir().join(format!("{label}.app"))
}

#[cfg(target_os = "macos")]
fn config_path() -> PathBuf {
    let support = home_dir().join("Library/Application Support");
    for name in ["Claude-3p", "Claude"] {
        let dir = support.join(name);
        if dir.is_dir() {
            return dir.join("config.json");
        }
    }
    // 无现有档案时按应用部署类型选择；不输出或解析其他配置字段。
    let local = source_app(Instant::now() + PROBE_TIMEOUT)
        .is_ok_and(|source| source.join("Contents/Resources/ion-dist").is_dir());
    support
        .join(if local { "Claude-3p" } else { "Claude" })
        .join("config.json")
}

/// Windows 上可能同时存在好几份 Claude 外壳配置，不能只挑第一个：官方版装过就会有
/// `%APPDATA%\Claude`，但商店版（MSIX）与增强副本实际读的是 `Claude-3p`
/// （见 issue #2616，用户机器上在 `%LOCALAPPDATA%\Claude-3p`）。只写 Roaming\Claude
/// 时界面仍是英文。这里返回所有已存在的候选，汉化与还原逐个处理。
#[cfg(target_os = "windows")]
fn config_paths() -> Vec<PathBuf> {
    let roaming = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir().join("AppData/Roaming"));
    let local = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
    windows_config_paths(&roaming, local.as_deref())
}

/// Windows 候选的纯计算部分，目录由调用方注入，便于在任意平台上测试。
///
/// 顺序即读取优先级：`%LOCALAPPDATA%\Claude-3p`、`%APPDATA%\Claude-3p`、
/// MSIX 虚拟化目录（`Packages\<包>\LocalCache\Roaming\Claude-3p|Claude`）、
/// `%APPDATA%\Claude`。只收已存在的目录，绝不新建；一个都没有时沿用旧行为
/// 回退到 `%APPDATA%\Claude\config.json`。
#[cfg(any(target_os = "windows", test))]
fn windows_config_paths(roaming: &Path, local: Option<&Path>) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(local) = local {
        dirs.push(local.join("Claude-3p"));
    }
    dirs.push(roaming.join("Claude-3p"));
    if let Some(local) = local {
        let mut packages: Vec<PathBuf> = fs::read_dir(local.join("Packages"))
            .into_iter()
            .flatten()
            .filter_map(|entry| entry.ok())
            .filter(|entry| {
                let name = entry.file_name().to_string_lossy().to_string();
                ["AnthropicPBC.Claude_", "Claude_"].iter().any(|prefix| {
                    name.get(..prefix.len())
                        .is_some_and(|value| value.eq_ignore_ascii_case(prefix))
                })
            })
            .map(|entry| entry.path().join("LocalCache").join("Roaming"))
            .collect();
        // read_dir 顺序不稳定，排序后结果可复现。
        packages.sort();
        for package in packages {
            dirs.push(package.join("Claude-3p"));
            dirs.push(package.join("Claude"));
        }
    }
    dirs.push(roaming.join("Claude"));
    let mut paths: Vec<PathBuf> = Vec::new();
    for dir in dirs {
        let path = dir.join("config.json");
        // 大小写不敏感的文件系统上同一目录可能被两种写法各收一次，去重防止重复写备份。
        if dir.is_dir() && !paths.contains(&path) {
            paths.push(path);
        }
    }
    if paths.is_empty() {
        paths.push(roaming.join("Claude").join("config.json"));
    }
    paths
}

#[cfg(target_os = "macos")]
fn config_paths() -> Vec<PathBuf> { vec![config_path()] }

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn config_paths() -> Vec<PathBuf> { vec![home_dir().join(".claude/config.json")] }

/// 读外壳语言时取第一个已有 config.json 的候选；都没有就取第一个候选（读出来为空）。
fn primary_config(configs: &[PathBuf]) -> Option<&PathBuf> {
    configs.iter().find(|path| path.is_file()).or_else(|| configs.first())
}

/// 每份配置的语言备份都放在它自己的目录里，各自还原、互不覆盖。
fn locale_backup_path(config: &Path) -> PathBuf {
    config.with_extension("codex-plus-locale-backup.json")
}

/// 失败时按实际写入的逆序还原。配置、语言备份和注入计划都可能包含用户数据，
/// 只有仍是本次写入的内容才可覆盖；新建文件则恢复到原本缺失的状态。
struct LocalizationChange {
    path: PathBuf,
    before: Option<String>,
    written: Option<String>,
}

#[derive(Default)]
struct LocalizationChanges {
    files: Vec<LocalizationChange>,
}

fn with_localization_changes<T>(operation: impl FnOnce(&mut LocalizationChanges) -> Result<T>) -> Result<T> {
    let mut changes = LocalizationChanges::default();
    match operation(&mut changes) {
        Ok(value) => Ok(value),
        Err(error) => match changes.rollback() {
            Ok(()) => Err(error),
            Err(rollback) => {
                let message = format!("{error}；还原补丁 Desktop 配置失败：{rollback:#}");
                Err(error.context(message))
            }
        },
    }
}

impl LocalizationChanges {
    fn write(&mut self, path: &Path, before: Option<String>, written: Option<String>) -> Result<()> {
        if before == written {
            return Ok(());
        }
        ensure!(
            read_optional(path)? == before,
            "{} 已被其他程序修改，已停止写入",
            path.display()
        );
        write_or_remove(path, written.as_deref())?;
        self.files.push(LocalizationChange {
            path: path.to_owned(),
            before,
            written,
        });
        Ok(())
    }

    /// 启动脚本报错后仍可能有进程在写配置。保留已应用的语言以及新备份，
    /// 回滚注入计划并补回本次移除的旧备份，等用户确认进程退出后再试。
    fn preserve_running_locales(&mut self, configs: &[PathBuf]) {
        self.files.retain(|change| {
            !configs.iter().any(|config| {
                change.path == *config
                    || (change.path == locale_backup_path(config) && change.written.is_some())
            })
        });
    }

    fn rollback(&self) -> Result<()> {
        let mut errors = Vec::new();
        let mut keep_backups = std::collections::HashSet::new();
        for change in self.files.iter().rev() {
            if keep_backups.contains(&change.path) {
                continue;
            }
            let restore = || -> Result<()> {
                let current = read_optional(&change.path)?;
                if current == change.before {
                    return Ok(());
                }
                ensure!(current == change.written, "文件已被其他程序修改，已保留当前内容");
                write_or_remove(&change.path, change.before.as_deref())
            };
            if let Err(error) = restore() {
                keep_backups.insert(locale_backup_path(&change.path));
                errors.push(format!("{}：{error}", change.path.display()));
            }
        }
        ensure!(errors.is_empty(), "{}", errors.join("；"));
        Ok(())
    }

    /// 只备份 locale，成功还原后立即消费备份。用户已另选语言时保留新选择。
    fn set_locales(&mut self, configs: &[PathBuf], locale: Option<&str>) -> Result<Option<Option<String>>> {
        let mut first = None;
        for config in configs {
            let backup = locale_backup_path(config);
            let saved = read_optional(&backup)?;
            let saved_locale = saved
                .as_deref()
                .map(parse_locale_backup)
                .transpose()
                .with_context(|| format!("无法解析语言备份 {}", backup.display()))?;
            if locale.is_none() && saved.is_none() {
                continue;
            }
            let before = read_optional(config)?;
            let mut value = parse_config(config, before.as_deref())?;
            let current = match value.get("locale") {
                Some(Value::String(text)) => Some(text.as_str()),
                None | Some(Value::Null) => None,
                _ => bail!("{} 的语言格式异常，未修改语言", config.display()),
            };
            let next = if let Some(locale) = locale {
                if saved.is_none() || (before.is_some() && current != Some(locale)) {
                    self.write(
                        &backup,
                        saved.clone(),
                        Some(json!({"locale": current}).to_string()),
                    )?;
                }
                Some(locale)
            } else if before.is_none() || current == Some("zh-Hans") {
                saved_locale.as_ref().and_then(|v| v.as_deref())
            } else {
                current
            };
            first.get_or_insert_with(|| next.map(str::to_owned));
            if next != current {
                if let Some(next) = next {
                    value["locale"] = Value::String(next.to_owned());
                } else {
                    value.as_object_mut().context("配置格式异常")?.remove("locale");
                }
                self.write(config, before, Some(serde_json::to_string_pretty(&value)?))?;
            }
            if locale.is_none() {
                self.write(&backup, saved, None)?;
            }
        }
        Ok(first)
    }

    fn write_page_injection(&mut self, root: &Path, plan: &claude_local::extensions::PagePlan) -> Result<()> {
        let path = root.join(PAGE_INJECT_FILE);
        self.write(&path, read_optional(&path)?, Some(serde_json::to_string(plan)?))?;
        let legacy = root.join(LEGACY_PAGE_EXTENSIONS_FILE);
        self.write(&legacy, read_optional(&legacy)?, None)
    }
}

fn restore_saved_locales(configs: &[PathBuf]) -> Result<Option<Option<String>>> {
    with_localization_changes(|changes| changes.set_locales(configs, None))
}

#[cfg(test)]
fn localize_configs(configs: &[PathBuf], locale: &str) -> Result<()> {
    with_localization_changes(|changes| changes.set_locales(configs, Some(locale)).map(|_| ()))
}

// Finder 启动时没有 shell 的 nvm PATH；直接扫描安装目录，不运行用户的 shell 初始化脚本。
fn node_runtime_candidates(
    home: &Path,
    env: impl Fn(&str) -> Option<std::ffi::OsString>,
) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(path) = env("CODEX_PLUS_NODE").map(PathBuf::from).filter(|path| path.is_absolute()) {
        candidates.push(path);
    }
    #[cfg(unix)]
    {
        let mut roots = Vec::new();
        if let Some(root) = env("NVM_DIR").map(PathBuf::from).filter(|path| path.is_absolute()) {
            roots.push(root);
        }
        roots.push(home.join(".nvm"));
        let mut versions = Vec::new();
        for root in roots {
            let Ok(entries) = fs::read_dir(root.join("versions/node")) else { continue; };
            for entry in entries.flatten() {
                let name = entry.file_name();
                let Some(version) = name.to_str().and_then(node_install_version) else { continue; };
                versions.push((version, entry.path().join("bin/node")));
            }
        }
        // 按数字版本排序，v24.10.0 应排在 v24.9.0 前；旧版本仍由能力探测兜底。
        versions.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        candidates.extend(versions.into_iter().map(|(_, path)| path));
        candidates.push(home.join(".volta/bin/node"));
    }
    #[cfg(not(unix))]
    let _ = home;
    candidates
}

#[cfg(unix)]
fn node_install_version(name: &str) -> Option<(u32, u32, u32)> {
    let mut parts = name.strip_prefix('v')?.split('.');
    let version = (parts.next()?.parse().ok()?, parts.next()?.parse().ok()?, parts.next()?.parse().ok()?);
    if parts.next().is_some() { return None; }
    Some(version)
}

fn find_runtime(name: &str, deadline: Instant) -> Result<Option<PathBuf>> {
    #[cfg(target_os = "windows")]
    let names: Vec<String> = if name == "python3" {
        vec!["python.exe".to_string(), "py.exe".to_string(), "python3.exe".to_string()]
    } else {
        vec![format!("{name}.exe"), name.to_string()]
    };
    #[cfg(target_os = "windows")]
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .into_iter()
        .flat_map(|paths| std::env::split_paths(&paths).collect::<Vec<_>>())
        .collect();
    // 进程 PATH 可能早于 Node 安装：补上常见安装目录，和完整功能模式找 Node 的位置一致（#3291）。
    #[cfg(target_os = "windows")]
    if name == "node" {
        dirs.extend(claude_local::node::windows_install_dirs(|name| std::env::var_os(name)));
    }
    #[cfg(target_os = "windows")]
    let mut candidates: Vec<PathBuf> = dirs
        .into_iter()
        .flat_map(|dir| names.iter().map(move |name| dir.join(name)).collect::<Vec<_>>())
        .collect();
    #[cfg(not(target_os = "windows"))]
    let mut candidates = vec![home_dir().join(".local/bin").join(name)];
    #[cfg(not(target_os = "windows"))]
    candidates.extend(
        ["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin"].map(|dir| Path::new(dir).join(name)),
    );
    #[cfg(not(target_os = "windows"))]
    if let Some(paths) = std::env::var_os("PATH") {
        candidates.extend(std::env::split_paths(&paths).map(|dir| dir.join(name)));
    }
    if name == "node" {
        let mut node_candidates = node_runtime_candidates(&home_dir(), |name| std::env::var_os(name));
        node_candidates.extend(candidates);
        candidates = node_candidates;
    }
    find_runtime_in_candidates(name, candidates, deadline)
}

fn find_runtime_in_candidates(
    name: &str,
    candidates: Vec<PathBuf>,
    deadline: Instant,
) -> Result<Option<PathBuf>> {
    let mut checked = std::collections::BTreeSet::new();
    for path in candidates {
        if !checked.insert(path.clone()) || !path.is_file() { continue; }
        let mut command = Command::new(&path);
        if name == "node" {
            command.args(["-e", "process.exit(typeof WebSocket === 'function' && typeof fetch === 'function' ? 0 : 1)"]);
        } else if name == "powershell" {
            command.args(["-NoProfile", "-NonInteractive", "-Command", "exit 0"]);
        } else {
            command.arg("--version");
        }
        match probe_output(&mut command, deadline) {
            Ok(output) if output.status.success() => return Ok(Some(path)),
            Ok(_) => {},
            // PATH 里不可执行/已经失效的候选沿用旧行为继续找；超时必须反馈给用户。
            Err(error) if error.downcast_ref::<std::io::Error>().is_some_and(|error| {
                matches!(error.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied)
            }) => {},
            Err(error) => return Err(error),
        }
    }
    Ok(None)
}


#[cfg(target_os = "macos")]
fn claude_running(deadline: Instant) -> Result<bool> {
    let output = probe_output(Command::new("/usr/bin/pgrep")
        .args(["-f", "/Contents/MacOS/Claude( |$)"]), deadline)?;
    ensure!(matches!(output.status.code(), Some(0 | 1)), "无法检测 Claude 运行状态");
    Ok(output.status.success())
}

#[cfg(any(windows, test))]
fn tasklist_contains_claude(output: &[u8]) -> bool {
    String::from_utf8_lossy(output).lines().any(|line| {
        let name = line.trim().strip_prefix('"').and_then(|line| line.split('"').next());
        name.is_some_and(|name| name.eq_ignore_ascii_case("Claude.exe") || name.eq_ignore_ascii_case("claude-desktop.exe"))
    })
}

#[cfg(target_os = "windows")]
fn claude_running(deadline: Instant) -> Result<bool> {
    let output = probe_output(Command::new("tasklist.exe").args(["/FO", "CSV", "/NH", "/FI", "IMAGENAME eq Claude*"]), deadline)?;
    ensure!(output.status.success(), "无法检测 Claude 运行状态");
    Ok(tasklist_contains_claude(&output.stdout))
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn claude_running(_deadline: Instant) -> Result<bool> { Ok(false) }

fn catalog_entries() -> usize {
    ASSETS.iter().find(|(name, _)| *name == "catalogs/zh-Hans.json")
        .and_then(|(_, bytes)| serde_json::from_slice::<Value>(bytes).ok())
        .and_then(|value| value.as_object().map(|obj| obj.len())).unwrap_or(0)
}

fn initial_status(source: &Path, copy: &Path) -> ClaudeLocalizationStatus {
    let settings = crate::settings::SettingsStore::default().load().ok();
    ClaudeLocalizationStatus {
        supported: false,
        source_app: source.to_string_lossy().to_string(),
        copy_app: copy.to_string_lossy().to_string(),
        source_version: String::new(), copy_version: String::new(),
        prepared: false, needs_rebuild: false, running: false,
        node_available: false, python_available: false, shell_locale: None,
        catalog_entries: catalog_entries(),
        voice_input: settings.as_ref().is_none_or(|settings| settings.claude_app_voice_input),
        localization: settings.as_ref().is_none_or(|settings| settings.claude_app_localization),
        extensions: settings.as_ref().is_some_and(|settings| settings.claude_app_extensions),
        computer_use: settings.as_ref().is_some_and(|settings| settings.claude_app_computer_use),
        computer_use_supported: cfg!(target_os = "macos"),
        bash_timeout: bash_timeout_settings(),
        bash_timeout_warning: None,
        bash_timeout_pending: false,
    }
}

/// 副本是否需要用当前源码与设置重新制作。
///
/// Computer Use 只在能改写 asar 的平台参与比较。Windows 的准备脚本不改 asar，
/// 旧版 MSIX 回执也可能缺少该字段，开关变化时无需重建（#2673）。
fn copy_needs_rebuild(
    prepared: bool,
    receipt: Option<&Value>,
    current_build: &str,
    copy_version: &str,
    source_version: &str,
    computer_use: bool,
    computer_use_supported: bool,
) -> bool {
    if !prepared {
        return false;
    }
    let prepared_computer_use = receipt
        .and_then(|r| r.get("computerUse"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    receipt.and_then(|r| r.get("sourceBuild")).and_then(Value::as_str) != Some(current_build)
        || copy_version != source_version
        || (computer_use_supported && prepared_computer_use != computer_use)
}

/// 未安装时不能继续探测运行时、版本或读取官方配置；测试注入探测器守住早退边界。
fn inspect_installed_source(
    source: &Path,
    layout: AppLayout,
    mut state: ClaudeLocalizationStatus,
    inspect: impl FnOnce(&mut ClaudeLocalizationStatus) -> Result<()>,
) -> Result<ClaudeLocalizationStatus> {
    if !layout.exists(source) { return Ok(state); }
    state.supported = true;
    inspect(&mut state)?;
    Ok(state)
}

pub fn status() -> Result<ClaudeLocalizationStatus> {
    migrate_legacy_copy();
    let deadline = Instant::now() + STATUS_TIMEOUT;
    let source = source_app(deadline)?;
    let copy = copy_app(&source);
    inspect_installed_source(&source, AppLayout::current(), initial_status(&source, &copy), |state| {
        state.source_version = app_version(&source, "CFBundleShortVersionString", deadline)?;
        state.copy_version = app_version(&copy, "CFBundleShortVersionString", deadline)?;
        let current_build = if cfg!(windows) { state.source_version.clone() }
            else { app_version(&source, "CFBundleVersion", deadline)? };
        let receipt = fs::read(runtime_dir().join("prepared.json")).ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
        state.prepared = AppLayout::current().exists(&copy) && receipt.is_some();
        state.needs_rebuild = copy_needs_rebuild(
            state.prepared,
            receipt.as_ref(),
            &current_build,
            &state.copy_version,
            &state.source_version,
            state.computer_use,
            state.computer_use_supported,
        );
        state.shell_locale = primary_config(&config_paths())
            .and_then(|config| read_config(config).ok())
            .and_then(|v| v.get("locale")?.as_str().map(str::to_string));
        state.running = claude_running(deadline)?;
        let report = runtime_dir().join("operation.log");
        if state.prepared && report.is_file() {
            let timeout = bash_timeout_status_at(&report, &state.bash_timeout);
            state.bash_timeout_warning = timeout.warning;
            state.bash_timeout_pending = timeout.pending;
        }
        state.node_available = find_runtime("node", deadline)?.is_some();
        // Windows 的准备脚本用 PowerShell，不需遍历或执行 Python 安装别名。
        state.python_available = if cfg!(windows) { false } else { find_runtime("python3", deadline)?.is_some() };
        Ok(())
    })
}

/// 语音入口开关。读不到设置时按开启处理，与 settings 里的默认值保持一致。
fn voice_input_enabled() -> bool {
    crate::settings::SettingsStore::default()
        .load()
        .map(|settings| settings.claude_app_voice_input)
        .unwrap_or(true)
}

/// 副本的语音入口靠 Codex++ helper 转写（hook.js 读 helper 落下的凭据）。helper 原本只随
/// Codex 会话或协议代理常驻，没在跑 Codex 时 Claude 里点麦克风只会提示「语音服务未运行」。
/// 所以开关打开且已经制作过副本时，管理器要把 helper 常驻起来。
///
/// 只看副本凭据，不探测版本与进程，启动链路可以廉价调用；没做过副本的用户不占端口。
pub fn voice_input_needs_helper(settings: &crate::settings::BackendSettings) -> bool {
    voice_input_needs_helper_at(&runtime_dir(), settings.claude_app_voice_input)
}

fn voice_input_needs_helper_at(root: &Path, voice_input: bool) -> bool {
    voice_input && root.join("prepared.json").is_file()
}

/// Computer Use 开关。读不到按关闭处理——这条会改 asar，不能默认开。
fn computer_use_enabled() -> bool {
    crate::settings::SettingsStore::default()
        .load()
        .map(|settings| settings.claude_app_computer_use)
        .unwrap_or(false)
}

/// 界面汉化开关。同样是读不到就按开启处理。
fn localization_enabled() -> bool {
    crate::settings::SettingsStore::default()
        .load()
        .map(|settings| settings.claude_app_localization)
        .unwrap_or(true)
}

fn extensions_enabled() -> bool {
    crate::settings::SettingsStore::default()
        .load()
        .map(|settings| settings.claude_app_extensions)
        .unwrap_or(false)
}

/// 写入语音入口开关。只改 Codex++ 自己的设置，不触碰副本与官方应用。
pub fn set_voice_input(enabled: bool) -> Result<ClaudeLocalizationStatus> {
    let store = crate::settings::SettingsStore::default();
    let mut settings = store.load()?;
    settings.claude_app_voice_input = enabled;
    store.save(&settings)?;
    status()
}

/// 仅保存受管副本的拓展开关，插件在下一次启动增强版时生成和加载。
pub fn set_extensions_enabled(enabled: bool) -> Result<ClaudeLocalizationStatus> {
    let store = crate::settings::SettingsStore::default();
    let mut settings = store.load()?;
    settings.claude_app_extensions = enabled;
    store.save(&settings)?;
    status()
}

/// 写入界面汉化开关。副本是否已准备、是否重建，与这个开关无关。
/// 写入 Computer Use 开关。只改设置；副本要重新准备才会带上/去掉 asar 改写。
pub fn set_computer_use(enabled: bool) -> Result<ClaudeLocalizationStatus> {
    let store = crate::settings::SettingsStore::default();
    let mut settings = store.load()?;
    settings.claude_app_computer_use = enabled;
    store.save(&settings)?;
    status()
}

/// Claude 增强的生效方式。
pub const DELIVERY_FULL: &str = "full";
pub const DELIVERY_COPY: &str = "copy";

/// 当前的生效方式。没选过时按现状推断：做过补丁副本、又没开完整功能模式的，是在用副本；其余按完整功能模式。
pub fn enhance_delivery(settings: &crate::settings::BackendSettings) -> &'static str {
    enhance_delivery_at(&runtime_dir(), settings)
}

fn enhance_delivery_at(root: &Path, settings: &crate::settings::BackendSettings) -> &'static str {
    match settings.claude_enhance_delivery.as_deref() {
        Some(DELIVERY_COPY) => DELIVERY_COPY,
        Some(DELIVERY_FULL) => DELIVERY_FULL,
        _ if root.join("prepared.json").is_file() && !settings.claude_desktop_local.enabled => DELIVERY_COPY,
        _ => DELIVERY_FULL,
    }
}

pub fn set_enhance_delivery(mode: &str) -> Result<&'static str> {
    let mode = match mode {
        DELIVERY_FULL => DELIVERY_FULL,
        DELIVERY_COPY => DELIVERY_COPY,
        _ => bail!("未知的生效方式"),
    };
    let store = crate::settings::SettingsStore::default();
    let mut settings = store.load()?;
    settings.claude_enhance_delivery = Some(mode.to_string());
    store.save(&settings)?;
    Ok(mode)
}

/// 要注入页面的内容交给副本的主进程 hook：一份注入计划（旧格式页面扩展、拓展包的页面运行时和每个包、
/// 页面调后台用的通道名），hook.js 照着执行。计划由 claude-local 渲染，完整功能模式下本地服务用的是同一份规则。
///
/// 没有东西要注入时也照写：通道名在里面，副本启动之后才启用的拓展刷新页面就能用上。
const PAGE_INJECT_FILE: &str = "page-inject.json";
/// 旧版副本用的清单，现在由注入计划取代；留着会让人以为它还生效。
const LEGACY_PAGE_EXTENSIONS_FILE: &str = "page-extensions.json";

fn write_page_injection(root: &Path, plan: &claude_local::extensions::PagePlan) -> Result<()> {
    with_localization_changes(|changes| changes.write_page_injection(root, plan))
}

/// 「万物皆拓展」里对 Claude 的开关、拓展配置、拓展包的装卸变了之后调：两种生效方式的注入计划都重新生成。
/// 完整功能模式、补丁副本都是刷新 Claude 页面就按新的来，不用重启（旧格式页面扩展在副本里仍是重启生效）。
pub fn refresh_page_injection() {
    crate::claude_local_backend::refresh_page_plan();
    let root = runtime_dir();
    // 副本还没制作过就没有这个目录，不为了写计划去建它。
    if root.is_dir() {
        if let Err(error) = write_page_injection(&root, &crate::claude_local_backend::page_injection_plan()) {
            let _ = crate::diagnostic_log::append_diagnostic_log(
                "claude_localization.page_injection_failed",
                json!({ "error": format!("{error:#}") }),
            );
        }
    }
}

fn bash_timeout_settings() -> crate::settings::ClaudeBashTimeoutSettings {
    crate::settings::SettingsStore::default()
        .load()
        .map(|settings| settings.claude_app_bash_timeout)
        .unwrap_or_default()
}

pub fn set_bash_timeout(
    mut timeout: crate::settings::ClaudeBashTimeoutSettings,
) -> Result<ClaudeLocalizationStatus> {
    timeout.normalize();
    let store = crate::settings::SettingsStore::default();
    let mut settings = store.load()?;
    settings.claude_app_bash_timeout = timeout;
    store.save(&settings)?;
    status()
}

const BASH_PENDING_MESSAGE: &str = "已准备，暂未确认。将在补丁版启动后自动确认。";

#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClaudeBashTimeoutStatus {
    pub warning: Option<String>,
    pub pending: bool,
}

/// 轮询只读状态文件，不重复探测 Claude、Node 或 PowerShell。
pub fn bash_timeout_status() -> ClaudeBashTimeoutStatus {
    bash_timeout_status_at(&runtime_dir().join("operation.log"), &bash_timeout_settings())
}

fn bash_timeout_status_at(
    report: &Path,
    settings: &crate::settings::ClaudeBashTimeoutSettings,
) -> ClaudeBashTimeoutStatus {
    if !settings.enabled || (!settings.default_enabled && !settings.max_enabled) {
        return ClaudeBashTimeoutStatus::default();
    }
    let text = fs::read_to_string(report).unwrap_or_default();
    let logged_id = text.lines().find_map(|line| line.strip_prefix("CODEX_PLUS_CLAUDE_BASH_LAUNCH="));
    let root = report.parent().unwrap_or_else(|| Path::new("."));
    let launch = fs::read(root.join("bash-timeout-launch.json")).ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
    let launch_id = launch.as_ref().and_then(|value| value.get("launchId"))
        .and_then(Value::as_str).or(logged_id)
        .and_then(|value| uuid::Uuid::parse_str(value).ok());
    let live = launch_id.and_then(|id| {
        let value: Value = serde_json::from_slice(&fs::read(root.join(format!("bash-timeout-{id}.json"))).ok()?).ok()?;
        (value.get("launchId")?.as_str()? == id.to_string()).then(|| value.get("result").cloned()).flatten()
    });
    let result = live.or_else(|| {
        // 兼容旧启动器的快照；新启动的快照必须属于本次 launchId。
        if launch_id.is_some_and(|id| logged_id != Some(id.to_string().as_str())) { return None; }
        text.lines().rev().find_map(|line| line.strip_prefix("CODEX_PLUS_CLAUDE_BASH_RESULT="))
            .and_then(|json| serde_json::from_str::<Value>(json).ok())
    });
    if let Some(error) = result.as_ref().and_then(|value| value.get("error")).and_then(Value::as_str) {
        return ClaudeBashTimeoutStatus { warning: Some(error.to_string()), pending: false };
    }
    if result.as_ref().is_some_and(|value| value.get("prepared").and_then(Value::as_bool) == Some(true)
        && value.get("loaded").and_then(Value::as_bool) == Some(true)) {
        return ClaudeBashTimeoutStatus::default();
    }
    ClaudeBashTimeoutStatus { warning: Some(BASH_PENDING_MESSAGE.to_string()), pending: true }
}

pub fn set_localization(enabled: bool) -> Result<ClaudeLocalizationStatus> {
    let _guard = OPERATION
        .try_lock()
        .map_err(|_| anyhow::anyhow!("另一项补丁 Desktop 操作正在进行"))?;
    let store = crate::settings::SettingsStore::default();
    let mut settings = store.load()?;
    settings.claude_app_localization = enabled;
    store.save_with_commit(&settings, |_| {
        if !enabled {
            restore_saved_locales(&config_paths())?;
        }
        Ok(())
    })?;
    status()
}

fn parse_locale_backup(text: &str) -> Result<Option<String>> {
    match serde_json::from_str::<Value>(text)?.get("locale") {
        Some(Value::String(locale)) => Ok(Some(locale.clone())),
        Some(Value::Null) => Ok(None),
        _ => bail!("Claude 语言备份格式异常"),
    }
}

fn install_assets(root: &Path) -> Result<()> {
    for (relative, bytes) in ASSETS {
        let path = root.join(relative);
        fs::create_dir_all(path.parent().context("缺少运行目录")?)?;
        fs::write(path, bytes)?;
    }
    Ok(())
}

fn hidden_script_command(program: &Path) -> Command {
    let mut command = Command::new(program);
    command.stdin(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(crate::windows_create_no_window());
    }
    command
}

pub(crate) fn merged_plugin_dirs(existing: Option<&std::ffi::OsStr>, plugin: &Path) -> Result<std::ffi::OsString> {
    ensure!(plugin.is_absolute(), "Claude 拓展插件路径必须是绝对路径");
    let mut paths: Vec<PathBuf> = existing
        .map(std::env::split_paths)
        .into_iter()
        .flatten()
        .filter(|path| !path.as_os_str().is_empty())
        .collect();
    if !paths.iter().any(|path| path == plugin) {
        paths.push(plugin.to_path_buf());
    }
    std::env::join_paths(paths).context("无法合并 Claude 拓展插件路径")
}

fn run_script(
    program: &Path,
    script: &str,
    source: &Path,
    copy: &Path,
    computer_use: bool,
    args: &[&str],
    progress: &dyn Fn(u8, &str),
) -> Result<()> {
    let root = runtime_dir();
    let log = root.join("operation.log");
    let mut output = fs::File::create(&log)?;
    // 只隐藏脚本宿主，不给 Claude 本身加 WindowStyle Hidden，否则会破坏注入。
    let mut command = hidden_script_command(program);
    if cfg!(target_os = "windows") && script.ends_with(".ps1") {
        command.args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"]);
    }
    if script.starts_with("inject-cn.") {
        let launch_id = uuid::Uuid::new_v4().to_string();
        fs::write(root.join("bash-timeout-launch.json"), serde_json::to_vec(&json!({ "launchId": launch_id }))?)?;
        std::io::Write::write_all(&mut output, format!("CODEX_PLUS_CLAUDE_BASH_LAUNCH={launch_id}\n").as_bytes())?;
        command.env("CODEX_PLUS_CLAUDE_BASH_LAUNCH_ID", &launch_id)
            .env("CODEX_PLUS_CLAUDE_BASH_REPORT_FILE", root.join(format!("bash-timeout-{launch_id}.json")));
        let timeout = bash_timeout_settings();
        command.env(
            "CODEX_PLUS_CLAUDE_BASH_TIMEOUT",
            serde_json::to_string(&timeout)?,
        );
        for (key, value) in timeout.environment() {
            command.env(key, value);
        }
        if extensions_enabled() {
            let plugin = crate::extension_claude::prepare_managed_plugin()?;
            command.env(
                "CLAUDE_CODE_PLUGIN_DIRS",
                merged_plugin_dirs(std::env::var_os("CLAUDE_CODE_PLUGIN_DIRS").as_deref(), &plugin)?,
            );
        }
    }
    let mut child = command
        .arg(root.join(script))
        .args(args)
        .env("CODEX_PLUS_CLAUDE_SOURCE", source)
        .env("CODEX_PLUS_CLAUDE_COPY", copy)
        // 启动脚本据此决定要不要给页面注入语音入口；构建/校验脚本读到也无害。
        .env(
            "CODEX_PLUS_CLAUDE_VOICE_INPUT",
            if voice_input_enabled() { "1" } else { "0" },
        )
        // 只有勾选后才改写副本 asar（并关闭 asar 完整性校验）。
        .env(
            "CODEX_PLUS_CLAUDE_COMPUTER_USE",
            if computer_use { "1" } else { "0" },
        )
        // 同理：注入器按这个决定要不要带中文界面那一段。
        .env(
            "CODEX_PLUS_CLAUDE_LOCALIZATION",
            if localization_enabled() { "1" } else { "0" },
        )
        .env(
            "CODEX_PLUS_CLAUDE_PROGRESS",
            root.join("progress.json"),
        )
        .stdout(output.try_clone()?)
        .stderr(output)
        .spawn()
        .context("无法启动汉化组件")?;
    let deadline = Instant::now() + Duration::from_secs(300);
    let progress_file = root.join("progress.json");
    let mut last_percent = 0u8;
    loop {
        if let Ok(text) = fs::read_to_string(&progress_file) {
            if let Ok(value) = serde_json::from_str::<Value>(&text) {
                let percent = value.get("percent").and_then(Value::as_u64).unwrap_or(0).min(100) as u8;
                let message = value.get("message").and_then(Value::as_str).unwrap_or("");
                if percent != last_percent {
                    last_percent = percent;
                    progress(percent, message);
                }
            }
        }
        if let Some(exit) = child.try_wait()? {
            if exit.success() {
                return Ok(());
            }
            let text = fs::read_to_string(&log).unwrap_or_default();
            let tail = text
                .lines()
                .rev()
                .take(6)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect::<Vec<_>>()
                .join("\n");
            bail!("汉化操作失败：{tail}");
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!("汉化操作超时；保留旧副本。请检查 Claude 是否等待钥匙串授权。");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn read_config(path: &Path) -> Result<Value> {
    parse_config(path, read_optional(path)?.as_deref())
}

fn parse_config(path: &Path, contents: Option<&str>) -> Result<Value> {
    let Some(contents) = contents else {
        return Ok(json!({}));
    };
    // Windows 上 Claude 的 config.json 可能带 UTF-8 BOM（#2728）。
    let contents = contents.strip_prefix('\u{feff}').unwrap_or(contents);
    let value: Value = serde_json::from_str(contents)
        .with_context(|| format!("{} 不是合法 JSON，未修改语言", path.display()))?;
    ensure!(value.is_object(), "Claude 配置格式异常，未修改语言");
    Ok(value)
}

fn launch_with_locales(
    configs: &[PathBuf],
    root: &Path,
    plan: &claude_local::extensions::PagePlan,
    localization: bool,
    restore: bool,
    launch: impl FnOnce(&str) -> Result<()>,
    running: impl FnOnce() -> Result<bool>,
) -> Result<()> {
    with_localization_changes(|changes| {
        let locale = if localization && !restore {
            changes.set_locales(configs, Some("zh-Hans"))?;
            "zh-Hans".to_string()
        } else {
            // 另一份配置即使从未汉化，也可能被启动脚本读取，先验证所有候选。
            let previous = configs
                .iter()
                .map(|config| read_config(config))
                .collect::<Result<Vec<_>>>()?
                .iter()
                .find_map(|value| value.get("locale")?.as_str().map(str::to_owned));
            let restored = changes.set_locales(configs, None)?;
            ensure!(!restore || restored.is_some(), "没有 codex++ 保存的语言备份");
            restored.unwrap_or(previous).unwrap_or_else(|| "en-US".to_string())
        };
        changes.write_page_injection(root, plan)?;
        if let Err(error) = launch(&locale) {
            if running().unwrap_or(true) {
                changes.preserve_running_locales(configs);
                return Err(error.context("Claude 可能仍在运行，已保留语言备份，请退出后重试"));
            }
            return Err(error);
        }
        Ok(())
    })
}

/// 清理多余的 `Claude-backup-*` 目录，最多保留最新 1 份，防止 500MB-1GB 副本持续堆积。
fn prune_old_backups(root: &Path, latest_backup: &Path) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    let mut backups: Vec<(bool, std::time::SystemTime, String, PathBuf)> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_str()?.to_string();
            if !name.starts_with("Claude-backup-") {
                return None;
            }
            let path = entry.path();
            let meta = fs::symlink_metadata(&path).ok()?;
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return None;
            }
            let modified = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
            Some((path == latest_backup, modified, name, path))
        })
        .collect();
    backups.sort_by(|left, right| {
        right
            .0
            .cmp(&left.0)
            .then_with(|| right.1.cmp(&left.1))
            .then_with(|| right.2.cmp(&left.2))
    });
    for (_, _, _, path) in backups.into_iter().skip(1) {
        let _ = fs::remove_dir_all(&path);
    }
}

fn prepared_receipt(source_build: &str, computer_use: bool, msix: bool) -> Value {
    let mut receipt = json!({ "sourceBuild": source_build, "computerUse": computer_use });
    if msix {
        receipt["msix"] = Value::Bool(true);
    }
    receipt
}

pub fn perform(action: &str) -> Result<ClaudeLocalizationResult> {
    perform_with_progress(action, &|_, _| {})
}

/// 带进度回调的版本：percent 0-100，message 是给用户看的中文短句。
pub fn perform_with_progress(
    action: &str,
    progress: &dyn Fn(u8, &str),
) -> Result<ClaudeLocalizationResult> {
    ensure!(cfg!(any(target_os = "macos", target_os = "windows")), "补丁 Desktop 目前支持 macOS 和 Windows");
    ensure!(
        ["prepare", "check", "launch", "restore"].contains(&action),
        "未知汉化操作"
    );
    let _guard = OPERATION
        .try_lock()
        .map_err(|_| anyhow::anyhow!("另一项补丁 Desktop 操作正在进行"))?;
    // 切换页面后设置仍可改变。制作、复核和回执共用操作开始时的值，结束时 status() 再读当前设置。
    let computer_use = computer_use_enabled();
    let deadline = Instant::now() + STATUS_TIMEOUT;
    let source = source_app(deadline)?;
    ensure!(AppLayout::current().exists(&source), "未检测到 Claude，请先安装官方应用");
    let script_runtime = if cfg!(target_os = "windows") {
        find_runtime("powershell", deadline)?.context("未找到 Windows PowerShell")?
    } else {
        find_runtime("python3", deadline)?.context("未找到 Python 3，请安装后再准备副本")?
    };
    if action != "check" {
        ensure!(
            !claude_running(deadline)?,
            "Claude 正在运行，请先完全退出，再执行此操作"
        );
    }
    let root = runtime_dir();
    install_assets(&root)?;
    let copy = copy_app(&source);
    let message = match action {
        "prepare" => {
            ensure!(
                find_runtime("node", Instant::now() + STATUS_TIMEOUT)?.is_some(),
                "需要带有内置 WebSocket 的 Node.js 22 或更新版本才能中文启动"
            );
            // MSIX 与普通安装同走副本流程：复制到状态目录、打开 inspect fuse、校验后替换（#2818）。
            let msix = windows_msix_source(&source);
            windows_prepare_preflight(&source)?;
            let staged = staged_copy_path(&format!("Claude-staging-{}", uuid::Uuid::new_v4()));
            let staged_root = AppLayout::current().root(&staged)?.to_path_buf();
            let old = staged_copy_path(&format!("Claude-backup-{}", uuid::Uuid::new_v4()));
            let old_root = AppLayout::current().root(&old)?.to_path_buf();
            let script = if cfg!(target_os = "windows") { "build-copy.ps1" } else { "build-copy.py" };
            progress(2, "准备补丁版目录");
            let prepare_result: Result<()> = (|| {
                run_script(&script_runtime, script, &source, &staged, computer_use, &[], progress)?;
                // Windows 的 fuse 由这里改写（PowerShell 逐字节扫描 exe 太慢），改完立即复核。
                windows_copy_inspect_fuse(&staged, true)?;
                // 新版 Claude 的本地界面打包成 ion-dist.asar：Windows 由这里改写（#2884）。
                windows_packed_ion(&staged, true)?;
                progress(92, "校验补丁版");
                run_script(&script_runtime, script, &source, &staged, computer_use, &["--check"], progress)?;
                windows_copy_inspect_fuse(&staged, false)?;
                windows_packed_ion(&staged, false)?;
                // 校验通过后才替换；旧副本保留，构建失败时不会影响它。
                replace_copy(AppLayout::current(), &staged, &copy, &old)?;
                Ok(())
            })();
            if let Err(error) = prepare_result {
                if fs::symlink_metadata(&staged_root)
                    .is_ok_and(|meta| meta.is_dir() && !meta.file_type().is_symlink())
                {
                    let _ = fs::remove_dir_all(&staged_root);
                }
                return Err(error);
            }
            // 替换成功后只保留最新一份 Claude-backup-*，避免每次重建堆积 500MB-1GB 副本。
            prune_old_backups(&root, &old_root);
            let source_build = app_version(&source, "CFBundleVersion", Instant::now() + STATUS_TIMEOUT)?;
            let receipt = prepared_receipt(&source_build, computer_use, msix);
            crate::settings::atomic_write(&root.join("prepared.json"), &serde_json::to_vec(&receipt)?)?;
            if msix {
                "已从 Windows 商店版 Claude 复制出补丁版并打开调试开关，官方包未修改。".to_string()
            } else {
                "补丁版已制作，签名与 app.asar 校验通过。".to_string()
            }
        }
        "check" => {
            let script = if cfg!(target_os = "windows") { "build-copy.ps1" } else { "build-copy.py" };
            run_script(&script_runtime, script, &source, &copy, computer_use, &["--check"], &|_, _| {})?;
            windows_copy_inspect_fuse(&copy, false)?;
            windows_packed_ion(&copy, false)?;
            "副本签名、中文词表、注入开关及 app.asar 一致性校验通过。".to_string()
        }
        "launch" | "restore" => {
            let launcher = if cfg!(target_os = "windows") {
                script_runtime.clone()
            } else {
                find_runtime("node", Instant::now() + STATUS_TIMEOUT)?.context("未找到带内置 WebSocket 的 Node.js 22 或更新版本")?
            };
            let script = if cfg!(target_os = "windows") { "build-copy.ps1" } else { "build-copy.py" };
            run_script(&script_runtime, script, &source, &copy, computer_use, &["--check"], &|_, _| {})?;
            // 启动前确认副本的 inspect fuse 是开的，不再等 45 秒才报「inspector 没有启动」。
            windows_copy_inspect_fuse(&copy, false)?;
            windows_packed_ion(&copy, false)?;
            // 所有候选配置逐个处理（Windows 上官方版与商店版各有一份，见 #2616）。
            let configs = config_paths();
            let localization = localization_enabled();
            let script = if cfg!(target_os = "windows") { "inject-cn.ps1" } else { "inject-cn.js" };
            launch_with_locales(
                &configs,
                &root,
                &crate::claude_local_backend::page_injection_plan(),
                localization,
                action == "restore",
                |locale| run_script(&launcher, script, &source, &copy, computer_use,
                    &[if cfg!(windows) { "-Locale" } else { "--locale" }, locale], &|_, _| {}),
                || claude_running(Instant::now() + PROBE_TIMEOUT),
            )?;
            if action == "restore" {
                "已还原保存的语言并启动副本。".to_string()
            } else if !localization {
                "已按原语言启动副本，其他补丁照常注入。".to_string()
            } else {
                "中文启动注入完成，主界面将在加载后应用中文。".to_string()
            }
        }
        _ => unreachable!(),
    };
    let state = status()?;
    Ok(ClaudeLocalizationResult {
        status: state,
        message,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn node_fixture(path: &Path, supported: bool) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        // 模拟 Node 对实际能力探测的返回值，拒绝意外改成只读版本号。
        fs::write(path, format!(
            "#!/bin/sh\n[ \"$1\" = '-e' ] || exit 2\ncase \"$2\" in *WebSocket*fetch*) exit {} ;; *) exit 2 ;; esac\n",
            if supported { 0 } else { 1 },
        )).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
        path.to_path_buf()
    }

    #[cfg(unix)]
    #[test]
    fn node_runtime_finds_newest_compatible_nvm_without_shell_path() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let root = home.join(".nvm/versions/node");
        let old = node_fixture(&root.join("v20.19.0/bin/node"), false);
        let nine = node_fixture(&root.join("v24.9.0/bin/node"), true);
        let ten = node_fixture(&root.join("v24.10.0/bin/node"), true);
        let unsupported = node_fixture(&root.join("v25.0.0/bin/node"), false);
        node_fixture(&root.join("not-a-version/bin/node"), true);
        let candidates = node_runtime_candidates(home, |_| None);
        assert_eq!(&candidates[..4], &[unsupported, ten.clone(), nine, old]);
        assert_eq!(
            find_runtime_in_candidates("node", candidates, Instant::now() + STATUS_TIMEOUT).unwrap(),
            Some(ten),
        );
    }

    #[cfg(unix)]
    #[test]
    fn node_runtime_honors_override_and_custom_nvm_dir() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let nvm = dir.path().join("custom nvm");
        let installed = node_fixture(&nvm.join("versions/node/v24.10.0/bin/node"), true);
        let explicit = node_fixture(&dir.path().join("explicit node"), true);
        let candidates = node_runtime_candidates(&home, |name| match name {
            "CODEX_PLUS_NODE" => Some(explicit.clone().into_os_string()),
            "NVM_DIR" => Some(nvm.clone().into_os_string()),
            _ => None,
        });
        assert_eq!(&candidates[..2], &[explicit.clone(), installed]);
        assert_eq!(
            find_runtime_in_candidates("node", candidates, Instant::now() + STATUS_TIMEOUT).unwrap(),
            Some(explicit),
        );
    }

    #[cfg(unix)]
    #[test]
    fn node_runtime_skips_stale_unsupported_and_nonexecutable_candidates() {
        let dir = tempfile::tempdir().unwrap();
        let old = node_fixture(&dir.path().join("old-node"), false);
        let current = node_fixture(&dir.path().join(".nvm/versions/node/v24.10.0/bin/node"), true);
        let not_executable = dir.path().join("not-executable");
        fs::write(&not_executable, b"not a program").unwrap();
        for explicit in [dir.path().join("missing"), old, not_executable] {
            let candidates = node_runtime_candidates(dir.path(), |name| {
                (name == "CODEX_PLUS_NODE").then(|| explicit.clone().into_os_string())
            });
            assert_eq!(
                find_runtime_in_candidates("node", candidates, Instant::now() + STATUS_TIMEOUT).unwrap(),
                Some(current.clone()),
            );
        }
        assert!(find_runtime_in_candidates("node", vec![], Instant::now() + STATUS_TIMEOUT).unwrap().is_none());
        assert!(!node_runtime_candidates(dir.path(), |_| Some("relative".into())).contains(&PathBuf::from("relative")));
    }

    #[test]
    fn claude_plugin_dirs_preserve_existing_paths_and_do_not_duplicate_managed_plugin() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("another plugin");
        let plugin = dir.path().join("codexpp");
        let existing = std::env::join_paths([&first]).unwrap();
        let merged = merged_plugin_dirs(Some(&existing), &plugin).unwrap();
        assert_eq!(std::env::split_paths(&merged).collect::<Vec<_>>(), vec![first, plugin.clone()]);
        assert_eq!(merged_plugin_dirs(Some(&merged), &plugin).unwrap(), merged);
        assert_eq!(
            std::env::split_paths(&merged_plugin_dirs(Some(std::ffi::OsStr::new("")), &plugin).unwrap()).collect::<Vec<_>>(),
            vec![plugin],
        );
        assert!(merged_plugin_dirs(None, Path::new("relative-plugin")).is_err());
    }

    /// 没选过生效方式时按现状推断；选过就按选的。
    #[test]
    fn enhance_delivery_follows_choice_then_existing_setup() {
        let root = tempfile::tempdir().unwrap();
        let mut settings = crate::settings::BackendSettings::default();
        assert_eq!(enhance_delivery_at(root.path(), &settings), DELIVERY_FULL);
        fs::write(root.path().join("prepared.json"), "{}").unwrap();
        assert_eq!(enhance_delivery_at(root.path(), &settings), DELIVERY_COPY, "做过副本、没开完整功能模式");
        settings.claude_desktop_local.enabled = true;
        assert_eq!(enhance_delivery_at(root.path(), &settings), DELIVERY_FULL);
        settings.claude_enhance_delivery = Some(DELIVERY_COPY.into());
        assert_eq!(enhance_delivery_at(root.path(), &settings), DELIVERY_COPY);
        settings.claude_enhance_delivery = Some("bogus".into());
        assert_eq!(enhance_delivery_at(root.path(), &settings), DELIVERY_FULL);
    }

    /// 副本的注入计划：照 claude-local 给的原样写出，只有本人可读；旧版的清单文件顺手清掉。
    #[test]
    fn page_injection_plan_is_written_privately_and_replaces_the_old_manifest() {
        let root = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        fs::write(root.path().join(LEGACY_PAGE_EXTENSIONS_FILE), "[]").unwrap();
        let plan = claude_local::extensions::plan::page_plan_in(home.path(), &[], claude_local::extensions::PageTransport::Binding);
        write_page_injection(root.path(), &plan).unwrap();
        assert!(!root.path().join(LEGACY_PAGE_EXTENSIONS_FILE).exists());
        let written: Value = serde_json::from_slice(&fs::read(root.path().join(PAGE_INJECT_FILE)).unwrap()).unwrap();
        // 没有拓展启用时也有通道名：之后启用的拓展刷新页面就能调后台。
        assert_eq!(written["transport"], "binding");
        assert_eq!(written["binding"], json!({ "name": "__codexPlusClaudeCall", "deliver": "__codexPlusClaudeDeliver" }));
        assert_eq!((written["runtime"].clone(), written["packages"].clone(), written["legacy"].clone()), (Value::Null, json!([]), json!([])));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(root.path().join(PAGE_INJECT_FILE)).unwrap().permissions().mode() & 0o777, 0o600);
        }
        write_page_injection(root.path(), &plan).unwrap();
    }

    /// Windows 上 Claude 的 config.json 带 UTF-8 BOM 时也能读、能汉化（#2728）。
    #[test]
    fn config_with_utf8_bom_is_read() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.json");
        fs::write(&config, b"\xEF\xBB\xBF{\"locale\":\"ja-JP\",\"other\":1}").unwrap();
        assert_eq!(read_config(&config).unwrap()["locale"], "ja-JP");
        localize_configs(&[config.clone()], "zh-Hans").unwrap();
        assert_eq!(read_config(&config).unwrap()["locale"], "zh-Hans");
        assert_eq!(read_config(&config).unwrap()["other"], 1);
    }

    #[test]
    fn optional_cowork_report_preserves_failure_and_unknown_without_failing_launch() {
        let dir = tempfile::tempdir().unwrap();
        let report = dir.path().join("operation.log");
        let mut settings = crate::settings::ClaudeBashTimeoutSettings::default();
        assert!(bash_timeout_status_at(&report, &settings).warning.is_none());
        settings.enabled = true;
        assert!(bash_timeout_status_at(&report, &settings).warning.unwrap().contains("暂未确认"));
        fs::write(&report, "CODEX_PLUS_CLAUDE_BASH_RESULT={\"prepared\":false,\"error\":\"unsupported workspace\"}\nlaunch complete").unwrap();
        assert_eq!(bash_timeout_status_at(&report, &settings).warning.as_deref(), Some("unsupported workspace"));
        fs::write(&report, "CODEX_PLUS_CLAUDE_BASH_RESULT={\"prepared\":true,\"loaded\":false}\nlaunch complete").unwrap();
        assert_eq!(bash_timeout_status_at(&report, &settings).warning.as_deref(), Some(BASH_PENDING_MESSAGE));
        fs::write(&report, "CODEX_PLUS_CLAUDE_BASH_RESULT={\"prepared\":true}\nlaunch complete").unwrap();
        assert_eq!(bash_timeout_status_at(&report, &settings).warning.as_deref(), Some(BASH_PENDING_MESSAGE));
        fs::write(&report, "CODEX_PLUS_CLAUDE_BASH_RESULT={\"prepared\":true,\"loaded\":true}\nlaunch complete").unwrap();
        assert!(bash_timeout_status_at(&report, &settings).warning.is_none());
        fs::write(&report, b"not json").unwrap();
        assert!(bash_timeout_status_at(&report, &settings).warning.is_some());
        settings.default_enabled = false;
        settings.max_enabled = false;
        assert!(bash_timeout_status_at(&report, &settings).warning.is_none());
    }

    #[test]
    fn bash_confirmation_is_live_and_scoped_to_each_launch() {
        let dir = tempfile::tempdir().unwrap();
        let report = dir.path().join("operation.log");
        let marker = dir.path().join("bash-timeout-launch.json");
        let settings = crate::settings::ClaudeBashTimeoutSettings { enabled: true, ..Default::default() };
        let old = uuid::Uuid::new_v4();
        let current = uuid::Uuid::new_v4();
        fs::write(&marker, json!({ "launchId": current.to_string() }).to_string()).unwrap();
        fs::write(&report, format!("CODEX_PLUS_CLAUDE_BASH_LAUNCH={old}\nCODEX_PLUS_CLAUDE_BASH_RESULT={{\"prepared\":true,\"loaded\":true}}\n")).unwrap();
        assert!(bash_timeout_status_at(&report, &settings).pending, "上次成功不能替本次确认");
        let receipt = dir.path().join(format!("bash-timeout-{current}.json"));
        fs::write(&receipt, json!({ "launchId": current.to_string(), "result": { "prepared": true, "loaded": false } }).to_string()).unwrap();
        assert!(bash_timeout_status_at(&report, &settings).pending);
        fs::write(&receipt, json!({ "launchId": current.to_string(), "result": { "prepared": true, "loaded": true } }).to_string()).unwrap();
        let confirmed = bash_timeout_status_at(&report, &settings);
        assert!(!confirmed.pending && confirmed.warning.is_none());
        fs::write(&report, "copy integrity check passed").unwrap();
        assert!(bash_timeout_status_at(&report, &settings).warning.is_none(), "检查副本不能抹掉确认结果");
        fs::write(&receipt, json!({ "launchId": old.to_string(), "result": { "prepared": true, "loaded": true } }).to_string()).unwrap();
        assert!(bash_timeout_status_at(&report, &settings).pending, "错误启动标识不能取消提示");
        fs::write(&receipt, b"partial json").unwrap();
        assert!(bash_timeout_status_at(&report, &settings).pending);
        fs::write(&receipt, json!({ "launchId": current.to_string(), "result": { "error": "unsupported workspace" } }).to_string()).unwrap();
        let failed = bash_timeout_status_at(&report, &settings);
        assert!(!failed.pending);
        assert_eq!(failed.warning.as_deref(), Some("unsupported workspace"));
    }

    #[test]
    fn claude_msix_classification_preserves_alias_and_rejects_lookalikes() {
        for path in [
            r"C:\Users\test\AppData\Local\Microsoft\WindowsApps\claude-desktop.exe",
            r"C:\Program Files\WindowsApps\Claude_1.0_x64__publisher\app\Claude.exe",
        ] {
            assert!(is_claude_msix_path(Path::new(path)), "{path}");
        }
        for path in [
            r"C:\Programs\Claude\Claude.exe",
            r"C:\WindowsApps-other\AnthropicPBC.Claude_1_x64__publisher\app\Claude.exe",
            r"C:\WindowsApps\ClaudeFork_1_x64__publisher\app\Claude.exe",
            r"C:\WindowsApps\AnthropicPBC.Claude_1_x64__publisher\other\Claude.exe",
        ] {
            assert!(!is_claude_msix_path(Path::new(path)), "{path}");
        }
    }


    /// 拼一段带 fuse 表的假可执行文件：前后填充无关字节，fuse 值按字符串给出。
    fn fake_electron_binary(flags: &str) -> Vec<u8> {
        let mut bytes = b"MZ padding before fuse".to_vec();
        bytes.extend_from_slice(ELECTRON_FUSE_SENTINEL);
        bytes.push(1); // fuse 表版本
        bytes.push(flags.len() as u8);
        bytes.extend_from_slice(flags.as_bytes());
        bytes.extend_from_slice(b"trailing bytes");
        bytes
    }

    /// #2818 报告里 MSIX 版 4.4212.0 的 fuse 为 010011011：第 4 位 inspect 关闭。
    #[test]
    fn msix_claude_fuse_from_issue_is_read_as_inspect_disabled_and_can_be_enabled() {
        let mut bytes = fake_electron_binary("010011011");
        assert_eq!(inspect_fuse_state(&bytes).unwrap(), InspectFuse::Disabled);
        let changed = enable_inspect_fuse(&mut bytes).unwrap();
        assert_eq!(changed.len(), 1);
        assert_eq!(inspect_fuse_state(&bytes).unwrap(), InspectFuse::Enabled);
        // 只动 inspect 这一位，其他 fuse（含 asar 完整性校验）保持原样。
        assert_eq!(bytes, fake_electron_binary("010111011"));
        // 已打开时不再改写。
        assert!(enable_inspect_fuse(&mut bytes).unwrap().is_empty());
    }

    #[test]
    fn inspect_fuse_requires_every_valid_table_and_rejects_changed_formats() {
        // 多架构拼接时有多处 fuse 表，必须全部打开才算打开。
        let mut bytes = fake_electron_binary("0101");
        bytes.extend(fake_electron_binary("0100"));
        assert_eq!(inspect_fuse_offsets(&bytes).len(), 2);
        assert_eq!(inspect_fuse_state(&bytes).unwrap(), InspectFuse::Disabled);
        assert_eq!(enable_inspect_fuse(&mut bytes).unwrap().len(), 1);
        assert_eq!(inspect_fuse_state(&bytes).unwrap(), InspectFuse::Enabled);
        // 其他位已移除（'r'）不影响；inspect 位本身被移除或格式异常时视为找不到。
        assert_eq!(inspect_fuse_state(&fake_electron_binary("r1r0r")).unwrap(), InspectFuse::Disabled);
        for broken in ["010r1", "010", "01x01"] {
            assert!(inspect_fuse_state(&fake_electron_binary(broken)).is_err(), "{broken}");
        }
        assert!(inspect_fuse_state(b"no fuse here").is_err());
        // 标记出现在文件末尾、长度字节被截断时不能越界。
        let mut truncated = b"xx".to_vec();
        truncated.extend_from_slice(ELECTRON_FUSE_SENTINEL);
        truncated.push(1);
        assert!(inspect_fuse_offsets(&truncated).is_empty());
    }

    /// #2884：副本只有 ion-dist.asar 时改写它、关掉 asar 完整性 fuse，并能通过复核。
    #[test]
    fn packed_ion_copy_is_localized_and_integrity_fuse_disabled() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("Claude.exe");
        fs::write(&exe, fake_electron_binary("010111011")).unwrap();
        // 没有 ion-dist.asar 时什么都不做。
        assert!(packed_ion_asar(&exe).is_none());
        localize_packed_ion_copy(&exe).unwrap();
        assert_eq!(fs::read(&exe).unwrap(), fake_electron_binary("010111011"));

        let resources = dir.path().join("resources");
        fs::create_dir_all(&resources).unwrap();
        let js = r#"x=["en-US","de-DE","fr-FR","ko-KR","ja-JP","es-419","es-ES","it-IT","hi-IN","pt-BR","id-ID"]"#;
        fs::write(resources.join("ion-dist.asar"), crate::claude_ion_asar::build_test_asar(&[
            ("assets/a.js", js.as_bytes()),
            ("i18n/en-US.json", b"{}"),
            ("index.html", b"<html><head></head></html>"),
        ])).unwrap();
        assert!(verify_packed_ion_copy(&exe).is_err(), "未汉化的副本不能通过复核");
        localize_packed_ion_copy(&exe).unwrap();
        // 只关第 4 位（asar 完整性），inspect 等其他位不动。
        assert_eq!(fs::read(&exe).unwrap(), fake_electron_binary("010101011"));
        verify_packed_ion_copy(&exe).unwrap();
        // #2943：ion-dist 目录只有占位 index.html（没有 assets 脚本）时仍走 asar。
        fs::create_dir_all(resources.join("ion-dist")).unwrap();
        fs::write(resources.join("ion-dist").join("index.html"), "<head></head>").unwrap();
        assert_eq!(packed_ion_asar(&exe), Some(resources.join("ion-dist.asar")));
        // 目录形态的老版本（目录里有真实界面脚本）不走这里。
        fs::create_dir_all(resources.join("ion-dist/assets/chunks")).unwrap();
        fs::write(resources.join("ion-dist/assets/chunks/a.js"), js).unwrap();
        assert!(packed_ion_asar(&exe).is_none());
    }

    /// #2943：macOS 走 build-copy.py。占位 ion-dist 目录 + 真 ion-dist.asar 时要选 asar；
    /// 目录里有真实界面时保持原行为走目录。直接调用脚本里的 `ion_asar_for`，机器上没有 python3 时跳过。
    #[test]
    fn build_copy_py_prefers_asar_over_placeholder_ion_dir() {
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/claude-localization/build-copy.py");
        let probe = r#"
import importlib.util, pathlib, sys
spec = importlib.util.spec_from_file_location("build_copy", sys.argv[1])
module = importlib.util.module_from_spec(spec)
spec.loader.exec_module(module)
found = module.ion_asar_for(pathlib.Path(sys.argv[2]))
print(found.name if found else "dir")
"#;
        let run = |app: &Path| -> Option<String> {
            let output = std::process::Command::new("python3").arg("-I").arg("-c").arg(probe).arg(&script).arg(app).output().ok()?;
            assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
            Some(String::from_utf8_lossy(&output.stdout).trim().to_string())
        };
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("Claude.app");
        let resources = app.join("Contents/Resources");
        fs::create_dir_all(resources.join("ion-dist")).unwrap();
        fs::write(resources.join("ion-dist/index.html"), "<head></head>").unwrap();
        fs::write(resources.join("ion-dist.asar"), b"asar").unwrap();
        let Some(placeholder) = run(&app) else { return; };
        assert_eq!(placeholder, "ion-dist.asar");
        // 两边都有真实内容时保持原行为：走目录。
        fs::create_dir_all(resources.join("ion-dist/assets")).unwrap();
        fs::write(resources.join("ion-dist/assets/index.js"), "x").unwrap();
        assert_eq!(run(&app).unwrap(), "dir");
        // 只有占位目录、没有 asar 时也走目录（随后照旧报不兼容）。
        fs::remove_file(resources.join("ion-dist/assets/index.js")).unwrap();
        fs::remove_file(resources.join("ion-dist.asar")).unwrap();
        assert_eq!(run(&app).unwrap(), "dir");
    }

    #[test]
    fn enabling_inspect_fuse_on_copy_file_only_touches_the_fuse_byte() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("Claude.exe");
        fs::write(&exe, fake_electron_binary("010011011")).unwrap();
        assert!(enable_inspect_fuse_file(&exe).unwrap());
        assert_eq!(fs::read(&exe).unwrap(), fake_electron_binary("010111011"));
        // 第二次准备（版本未变）不重复写。
        assert!(!enable_inspect_fuse_file(&exe).unwrap());
        fs::write(&exe, b"not electron").unwrap();
        assert!(enable_inspect_fuse_file(&exe).unwrap_err().to_string().contains("找不到 Electron fuse"));
    }

    #[test]
    fn msix_alias_is_not_copied_but_packaged_exe_is() {
        assert!(is_claude_msix_alias(Path::new(r"C:\Users\test\AppData\Local\Microsoft\WindowsApps\claude-desktop.exe")));
        assert!(is_claude_msix_alias(Path::new(r"C:\Users\test\AppData\Local\Microsoft\WindowsApps\Claude_pzs8sxrjxfjjc\claude-desktop.exe")));
        let packaged = r"C:\Program Files\WindowsApps\AnthropicPBC.Claude_4.4212.0.0_x64__fnn82j28hfe8t\app\Claude.exe";
        assert!(is_claude_msix_path(Path::new(packaged)));
        assert!(!is_claude_msix_alias(Path::new(packaged)));
        assert!(!is_claude_msix_alias(Path::new(r"C:\Users\test\AppData\Local\Programs\Claude\Claude.exe")));
    }

    #[test]
    fn unreadable_windowsapps_source_explains_cause_and_next_step() {
        let copy_root = Path::new("state/claude-localization/Claude Enhanced");
        let source = Path::new(r"C:\Program Files\WindowsApps\AnthropicPBC.Claude_4.4212.0.0_x64__fnn82j28hfe8t\app\Claude.exe");
        let denied = source_read_error_message(source, &std::io::Error::from(std::io::ErrorKind::PermissionDenied), copy_root);
        for needle in ["没有读取权限", "WindowsApps", "调试开关", "Claude Enhanced", "同一个 Windows 账户"] {
            assert!(denied.contains(needle), "{needle}: {denied}");
        }
        let missing = source_read_error_message(source, &std::io::Error::from(std::io::ErrorKind::NotFound), copy_root);
        assert!(missing.contains("找不到") && missing.contains("重新「制作补丁版」"));
        let dir = tempfile::tempdir().unwrap();
        let error = ensure_source_readable(&dir.path().join("Claude.exe"), copy_root).unwrap_err().to_string();
        assert!(error.contains("找不到 Claude 安装文件"), "{error}");
        let readable = dir.path().join("app.asar");
        fs::write(&readable, b"asar").unwrap();
        ensure_source_readable(&readable, copy_root).unwrap();
    }

    #[test]
    fn inspect_fuse_disabled_message_says_why_and_what_to_do() {
        for needle in ["EnableNodeCliInspectArguments", "--inspect", "更新副本", "operation.log"] {
            assert!(INSPECT_FUSE_DISABLED_MESSAGE.contains(needle), "{needle}");
        }
        let inject = std::str::from_utf8(ASSETS.iter().find(|(name, _)| *name == "inject-cn.ps1").unwrap().1).unwrap();
        assert!(!inject.contains("可能禁用了 Electron 调试参数"));
        assert!(inject.contains("$proc.HasExited") && inject.contains("EnableNodeCliInspectArguments"));
        // MSIX 不再直接启动 WindowsApps 里的官方 exe，而是复制后由 Rust 打开 fuse。
        let build = std::str::from_utf8(ASSETS.iter().find(|(name, _)| *name == "build-copy.ps1").unwrap().1).unwrap();
        assert!(!build.contains("Patch-Fuse"));
        assert!(build.contains("WindowsApps"));
    }

    /// 老的 MSIX 回执（`{"sourceBuild":..,"msix":true}`）配合新版本号应判为需要更新。
    #[test]
    fn msix_receipt_is_cached_per_source_build() {
        let receipt = json!({ "sourceBuild": "4.29.0", "msix": true });
        assert!(copy_needs_rebuild(true, Some(&receipt), "4.4212.0", "4.29.0", "4.4212.0", false, false));
        let receipt = json!({ "sourceBuild": "4.4212.0", "computerUse": false, "msix": true });
        assert!(!copy_needs_rebuild(true, Some(&receipt), "4.4212.0", "4.4212.0", "4.4212.0", false, false));
    }

    #[test]
    fn catalog_entries_come_from_the_chinese_catalog() {
        // 曾经用 ASSETS[7] 取词表：往资产清单里插一个文件就让下标整体错位，
        // 界面上的「官方词条」直接变成 0。这里钉住它按名字取、且确实读到了词条。
        let entries = catalog_entries();
        assert!(entries > 1000, "官方中文词表应有上千条，实际 {entries}");
    }

    fn empty_test_status() -> ClaudeLocalizationStatus {
        ClaudeLocalizationStatus {
            supported: false, source_app: String::new(), copy_app: String::new(),
            source_version: String::new(), copy_version: String::new(),
            prepared: false, needs_rebuild: false, running: false,
            node_available: false, python_available: false, shell_locale: None,
            catalog_entries: 0, voice_input: true, localization: true, extensions: false, computer_use: false,
            computer_use_supported: cfg!(target_os = "macos"),
            bash_timeout: Default::default(),
            bash_timeout_warning: None,
        bash_timeout_pending: false,
        }
    }

    #[test]
    fn copy_receipt_uses_the_build_option_when_settings_change_during_preparation() {
        for at_start in [true, false] {
            let receipt = prepared_receipt("26.1", at_start, false);
            assert_eq!(receipt["computerUse"], at_start);
            assert!(!copy_needs_rebuild(true, Some(&receipt), "26.1", "26.1", "26.1", at_start, true));
            assert!(copy_needs_rebuild(true, Some(&receipt), "26.1", "26.1", "26.1", !at_start, true));
        }
    }

    #[test]
    fn windows_never_asks_to_rebuild_for_computer_use() {
        // #2673：旧版 MSIX 回执可能没有 computerUse；开关打开时不能因此永远要求更新。
        let receipt = json!({ "sourceBuild": "26.1", "msix": true });
        assert!(!copy_needs_rebuild(true, Some(&receipt), "26.1", "26.1", "26.1", true, false));
        // macOS 仍按回执比较：开关与回执不一致就该重建。
        assert!(copy_needs_rebuild(true, Some(&receipt), "26.1", "26.1", "26.1", true, true));
        assert!(!copy_needs_rebuild(true, Some(&receipt), "26.1", "26.1", "26.1", false, true));
        // 版本变化与未准备的情况对所有平台一致。
        assert!(copy_needs_rebuild(true, Some(&receipt), "26.2", "26.1", "26.1", false, false));
        assert!(copy_needs_rebuild(true, Some(&receipt), "26.1", "26.2", "26.1", false, false));
        assert!(!copy_needs_rebuild(false, None, "26.1", "26.1", "26.1", true, false));
    }

    #[test]
    fn missing_claude_returns_without_running_any_deep_probe() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("Claude.exe");
        let result = inspect_installed_source(&missing, AppLayout::Executable, empty_test_status(), |_| {
            panic!("没有安装 Claude 时不应探测运行时、版本或读取官方配置");
        }).unwrap();
        assert!(!result.supported);
        assert!(!result.prepared);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn windows_executable_and_macos_bundle_use_their_own_layout() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("Claude.exe");
        fs::write(&exe, b"test exe").unwrap();
        let bundle = dir.path().join("Claude.app");
        fs::create_dir(&bundle).unwrap();
        assert!(AppLayout::Executable.exists(&exe));
        assert!(!AppLayout::Bundle.exists(&exe));
        assert!(AppLayout::Bundle.exists(&bundle));
        assert!(!AppLayout::Executable.exists(&bundle));
        let result = inspect_installed_source(&exe, AppLayout::Executable, empty_test_status(), |state| {
            state.prepared = true;
            Ok(())
        }).unwrap();
        assert!(result.supported && result.prepared);
    }

    #[test]
    fn tasklist_success_without_matching_process_is_not_running() {
        assert!(!tasklist_contains_claude(b"INFO: No tasks are running which match the specified criteria.\r\n"));
        assert!(!tasklist_contains_claude(b"\"NotClaude.exe\",\"12\",\"Console\"\r\n"));
        assert!(tasklist_contains_claude(b"\"cLaUdE.exe\",\"123\",\"Console\"\r\n"));
        assert!(tasklist_contains_claude(b"\"claude-desktop.exe\",\"123\",\"Console\"\r\n"));
    }

    fn seed_windows_copy(root: &Path, version: &[u8]) -> PathBuf {
        fs::create_dir_all(root.join("resources")).unwrap();
        fs::write(root.join("Claude.exe"), version).unwrap();
        fs::write(root.join("resources/app.asar"), version).unwrap();
        root.join("Claude.exe")
    }

    #[test]
    fn windows_preparation_moves_resources_with_exe_and_keeps_previous_copy() {
        let dir = tempfile::tempdir().unwrap();
        let staged = seed_windows_copy(&dir.path().join("staging"), b"new");
        let copy = seed_windows_copy(&dir.path().join("copy"), b"old");
        let backup = dir.path().join("backup/Claude.exe");
        replace_copy(AppLayout::Executable, &staged, &copy, &backup).unwrap();
        assert_eq!(fs::read(copy.parent().unwrap().join("resources/app.asar")).unwrap(), b"new");
        assert_eq!(fs::read(&copy).unwrap(), b"new");
        assert_eq!(fs::read(backup.parent().unwrap().join("resources/app.asar")).unwrap(), b"old");
    }

    #[test]
    fn failed_windows_copy_replacement_restores_entire_previous_directory() {
        let dir = tempfile::tempdir().unwrap();
        let staged = seed_windows_copy(&dir.path().join("staging"), b"new");
        let copy = seed_windows_copy(&dir.path().join("copy"), b"old");
        let backup = dir.path().join("backup/Claude.exe");
        let mut calls = 0;
        let result = replace_copy_with(AppLayout::Executable, &staged, &copy, &backup, |from, to| {
            calls += 1;
            if calls == 2 { return Err(std::io::Error::other("模拟第二次 rename 失败")); }
            fs::rename(from, to)
        });
        assert!(result.is_err());
        assert_eq!(calls, 3);
        assert_eq!(fs::read(&copy).unwrap(), b"old");
        assert_eq!(fs::read(copy.parent().unwrap().join("resources/app.asar")).unwrap(), b"old");
        assert_eq!(fs::read(staged.parent().unwrap().join("resources/app.asar")).unwrap(), b"new");
    }

    #[test]
    fn powershell_assets_are_utf8_bom_and_survive_checkout_newline_conversion() {
        for name in ["build-copy.ps1", "inject-cn.ps1"] {
            let bytes = ASSETS.iter().find(|(asset, _)| *asset == name).unwrap().1;
            assert!(bytes.starts_with(&[0xef, 0xbb, 0xbf]));
            let text = std::str::from_utf8(bytes).unwrap();
            assert!(!text.contains('\0'));
            assert!(text.contains("CODEX_PLUS_CLAUDE_COPY"));
            assert!(text.replace('\n', "\r\n").contains("$ErrorActionPreference"));
        }
        let build = std::str::from_utf8(ASSETS.iter().find(|(name, _)| *name == "build-copy.ps1").unwrap().1).unwrap();
        assert!(build.contains("[Security.Cryptography.SHA256]::Create()"));
        assert!(!build.contains("Get-FileHash"));
        let inject = std::str::from_utf8(ASSETS.iter().find(|(name, _)| *name == "inject-cn.ps1").unwrap().1).unwrap();
        assert!(!inject.contains("-WindowStyle Hidden"));
    }

    /// 超时回归的子进程就是当前测试二进制，不运行 shell 或用户安装的脚本。
    #[test]
    fn probe_fixture_child() {
        let Some(marker) = std::env::var_os("CODEX_PLUS_CLAUDE_TEST_PROBE") else { return; };
        fs::write(&marker, b"started").unwrap();
        std::thread::sleep(Duration::from_millis(900));
        fs::write(marker, b"not killed").unwrap();
    }

    #[test]
    fn probe_limits_leave_room_for_a_cold_powershell_start() {
        // #2831：Windows PowerShell 冷启动加载 Appx 模块要好几秒，上限太紧就会一直报检测超时。
        assert!(PROBE_TIMEOUT >= Duration::from_secs(10));
        assert!(STATUS_TIMEOUT >= PROBE_TIMEOUT * 3);
    }

    #[test]
    fn hung_probe_is_terminated_and_reaped_instead_of_timing_out_only_in_ui() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("probe-state");
        let mut command = Command::new(std::env::current_exe().unwrap());
        command.args(["--exact", "claude_localization::tests::probe_fixture_child", "--nocapture"])
            .env("CODEX_PLUS_CLAUDE_TEST_PROBE", &marker);
        let started = Instant::now();
        let result = probe_output(&mut command, started + Duration::from_millis(500));
        assert!(result.unwrap_err().to_string().contains("超时"));
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(fs::read(&marker).unwrap(), b"started", "子进程应已启动才能验证回收");
        std::thread::sleep(Duration::from_millis(700));
        assert_eq!(fs::read(marker).unwrap(), b"started", "超时返回后子进程不能继续运行");
    }

    #[test]
    fn locale_backup_rejects_broken_or_ambiguous_state() {
        assert_eq!(parse_locale_backup(r#"{"locale":"ja-JP","other":1}"#).unwrap().as_deref(), Some("ja-JP"));
        assert_eq!(parse_locale_backup(r#"{"locale":null}"#).unwrap(), None);
        for invalid in ["not json", "[]", "{}", r#"{"locale":1}"#] {
            assert!(parse_locale_backup(invalid).is_err());
        }
    }

    #[test]
    fn restoring_locales_consumes_each_backup_and_recaptures_the_next_choice() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.json");
        let configs = std::slice::from_ref(&config);
        for locale in ["de-DE", "ja-JP"] {
            fs::write(&config, json!({"locale": locale}).to_string()).unwrap();
            assert_eq!(restore_saved_locales(configs).unwrap(), None);
            assert_eq!(read_config(&config).unwrap()["locale"], locale);
            localize_configs(configs, "zh-Hans").unwrap();
            assert_eq!(
                restore_saved_locales(configs).unwrap(),
                Some(Some(locale.to_owned()))
            );
            assert!(!locale_backup_path(&config).exists());
            assert_eq!(read_config(&config).unwrap()["locale"], locale);
        }
        // 旧版可能残留早已还原的备份，用户之后手选的语言优先。
        fs::write(locale_backup_path(&config), r#"{"locale":"de-DE"}"#).unwrap();
        restore_saved_locales(configs).unwrap();
        assert_eq!(read_config(&config).unwrap()["locale"], "ja-JP");
        assert!(!locale_backup_path(&config).exists());
    }

    #[test]
    fn locale_backup_survives_a_missing_config_during_relaunch_and_restore() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.json");
        let configs = std::slice::from_ref(&config);
        fs::write(&config, r#"{"locale":"fr-FR"}"#).unwrap();
        localize_configs(configs, "zh-Hans").unwrap();
        fs::remove_file(&config).unwrap();
        localize_configs(configs, "zh-Hans").unwrap();
        fs::remove_file(&config).unwrap();
        restore_saved_locales(configs).unwrap();
        assert_eq!(read_config(&config).unwrap()["locale"], "fr-FR");
        assert!(!locale_backup_path(&config).exists());
    }

    #[test]
    fn locale_changes_roll_back_second_file_errors_in_both_directions() {
        let dir = tempfile::tempdir().unwrap();
        let configs = [dir.path().join("a.json"), dir.path().join("b.json")];
        let original = "{ \"locale\" : \"de-DE\", \"other\":true }\n";
        fs::write(&configs[0], original).unwrap();
        let blocked = locale_backup_path(&configs[1]);
        fs::create_dir(&blocked).unwrap();
        assert!(localize_configs(&configs, "zh-Hans").is_err());
        assert_eq!(fs::read_to_string(&configs[0]).unwrap(), original);
        assert!(!locale_backup_path(&configs[0]).exists());
        fs::remove_dir(&blocked).unwrap();
        localize_configs(&configs, "zh-Hans").unwrap();
        fs::write(&blocked, "{}").unwrap();
        assert!(restore_saved_locales(&configs).is_err());
        assert_eq!(read_config(&configs[0]).unwrap()["locale"], "zh-Hans");
        assert!(locale_backup_path(&configs[0]).is_file());
        assert_eq!(fs::read_to_string(&blocked).unwrap(), "{}");
    }

    #[test]
    fn failed_plan_or_launch_restores_locales_backups_and_both_manifests() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let plan = claude_local::extensions::plan::page_plan_in(
            root,
            &[],
            claude_local::extensions::PageTransport::Binding,
        );
        let config = root.join("config.json");
        let configs = std::slice::from_ref(&config);
        let injection = root.join(PAGE_INJECT_FILE);
        let legacy = root.join(LEGACY_PAGE_EXTENSIONS_FILE);
        fs::create_dir(&injection).unwrap();
        fs::write(&legacy, "[]").unwrap();
        assert!(
            launch_with_locales(
                configs,
                root,
                &plan,
                true,
                false,
                |_| panic!("注入计划失败应停止启动"),
                || panic!(),
            )
            .is_err()
        );
        assert!(!config.exists());
        assert!(!locale_backup_path(&config).exists());
        assert_eq!(fs::read_to_string(&legacy).unwrap(), "[]");
        fs::remove_dir(&injection).unwrap();
        fs::write(&injection, "{}").unwrap();
        fs::write(&config, r#"{"locale":"ja-JP"}"#).unwrap();
        localize_configs(configs, "zh-Hans").unwrap();
        let before = fs::read(&config).unwrap();
        let backup = fs::read(locale_backup_path(&config)).unwrap();
        assert!(
            launch_with_locales(
                configs,
                root,
                &plan,
                false,
                true,
                |locale| {
                    assert_eq!(locale, "ja-JP");
                    assert!(!legacy.exists());
                    assert!(!locale_backup_path(&config).exists());
                    bail!("模拟启动失败")
                },
                || Ok(false)
            )
            .is_err()
        );
        assert_eq!(fs::read(&config).unwrap(), before);
        assert_eq!(fs::read(locale_backup_path(&config)).unwrap(), backup);
        assert_eq!(fs::read_to_string(&legacy).unwrap(), "[]");
        assert_eq!(fs::read_to_string(&injection).unwrap(), "{}");
    }

    #[test]
    fn launch_error_preserves_concurrent_changes_and_their_recovery_backup() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let plan = claude_local::extensions::plan::page_plan_in(
            root,
            &[],
            claude_local::extensions::PageTransport::Binding,
        );
        let config = root.join("config.json");
        fs::write(&config, r#"{"locale":"it-IT"}"#).unwrap();
        let configs = std::slice::from_ref(&config);
        let error = launch_with_locales(
            configs,
            root,
            &plan,
            true,
            false,
            |_| {
                fs::write(&config, r#"{"locale":"zh-Hans","other":3}"#)?;
                bail!("模拟启动失败")
            },
            || Ok(false),
        )
        .unwrap_err();
        assert!(error.to_string().contains("已被其他程序修改"));
        assert!(error.to_string().contains("模拟启动失败"));
        assert!(!root.join(PAGE_INJECT_FILE).exists());
        assert!(locale_backup_path(&config).exists());
        restore_saved_locales(configs).unwrap();
        assert_eq!(read_config(&config).unwrap(), json!({"locale":"it-IT","other":3}));
    }

    #[test]
    fn launch_error_preserves_locale_recovery_until_exit_can_be_confirmed() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let plan = claude_local::extensions::plan::page_plan_in(
            root,
            &[],
            claude_local::extensions::PageTransport::Binding,
        );
        let config = root.join("config.json");
        let configs = std::slice::from_ref(&config);
        let backup = locale_backup_path(&config);
        fs::write(&config, r#"{"locale":"fr-FR"}"#).unwrap();
        for (localize, expected) in [(true, "zh-Hans"), (false, "fr-FR")] {
            let error = launch_with_locales(
                configs,
                root,
                &plan,
                localize,
                !localize,
                |_| bail!("模拟启动失败"),
                || {
                    if localize {
                        Ok(true)
                    } else {
                        bail!("无法确认退出")
                    }
                },
            )
            .unwrap_err();
            assert!(error.to_string().contains("已保留语言备份"));
            assert_eq!(read_config(&config).unwrap()["locale"], expected);
            assert_eq!(read_config(&backup).unwrap()["locale"], "fr-FR");
            assert!(!root.join(PAGE_INJECT_FILE).exists());
        }
        restore_saved_locales(configs).unwrap();
        assert!(!backup.exists());
        assert_eq!(read_config(&config).unwrap()["locale"], "fr-FR");
    }

    #[test]
    fn restore_preserves_later_settings_and_missing_locale() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.json");
        let backup = locale_backup_path(&config);
        fs::write(&config, br#"{"locale":"ja-JP","other":1}"#).unwrap();
        localize_configs(std::slice::from_ref(&config), "zh-Hans").unwrap();
        let mut newer = read_config(&config).unwrap();
        newer["other"] = json!(2);
        fs::write(&config, serde_json::to_vec(&newer).unwrap()).unwrap();
        localize_configs(std::slice::from_ref(&config), "zh-Hans").unwrap();
        let saved: Value = serde_json::from_slice(&fs::read(&backup).unwrap()).unwrap();
        assert_eq!(saved["locale"], "ja-JP");
        restore_saved_locales(std::slice::from_ref(&config)).unwrap();
        let restored = read_config(&config).unwrap();
        assert_eq!(restored["locale"], "ja-JP");
        assert_eq!(restored["other"], 2);
        assert!(!backup.exists());
        fs::write(&config, "{}").unwrap();
        localize_configs(std::slice::from_ref(&config), "zh-Hans").unwrap();
        restore_saved_locales(std::slice::from_ref(&config)).unwrap();
        assert!(read_config(&config).unwrap().get("locale").is_none());
    }

    #[test]
    fn malformed_config_is_never_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.json");
        fs::write(&config, b"broken").unwrap();
        assert!(
            localize_configs(std::slice::from_ref(&config), "zh-Hans").is_err()
        );
        assert_eq!(fs::read(&config).unwrap(), b"broken");
        assert!(!locale_backup_path(&config).exists());
    }

    #[test]
    fn windows_config_paths_cover_store_and_official_profiles_in_order() {
        // #2616：官方版的 Roaming\Claude 存在时，商店版读的 Claude-3p 也必须被写到。
        let dir = tempfile::tempdir().unwrap();
        let roaming = dir.path().join("Roaming");
        let local = dir.path().join("Local");
        // 都不存在：沿用旧回退，且不能顺手建目录。
        assert_eq!(
            windows_config_paths(&roaming, Some(&local)),
            vec![roaming.join("Claude/config.json")]
        );
        assert!(!roaming.exists() && !local.exists(), "计算候选不能新建目录");

        let package = local.join("Packages/AnthropicPBC.Claude_fnn82j28hfe8t/LocalCache/Roaming");
        for created in [
            roaming.join("Claude"),
            roaming.join("Claude-3p"),
            local.join("Claude-3p"),
            package.join("Claude"),
            package.join("Claude-3p"),
            // 名字相近的其他包不算。
            local.join("Packages/ClaudeFork_x/LocalCache/Roaming/Claude-3p"),
        ] {
            fs::create_dir_all(created).unwrap();
        }
        assert_eq!(
            windows_config_paths(&roaming, Some(&local)),
            vec![
                local.join("Claude-3p/config.json"),
                roaming.join("Claude-3p/config.json"),
                package.join("Claude-3p/config.json"),
                package.join("Claude/config.json"),
                roaming.join("Claude/config.json"),
            ]
        );
        // 只有部分存在时，缺的不出现、也不被创建。
        let dir = tempfile::tempdir().unwrap();
        let roaming = dir.path().join("Roaming");
        let local = dir.path().join("Local");
        fs::create_dir_all(roaming.join("Claude")).unwrap();
        fs::create_dir_all(local.join("Claude-3p")).unwrap();
        assert_eq!(
            windows_config_paths(&roaming, Some(&local)),
            vec![local.join("Claude-3p/config.json"), roaming.join("Claude/config.json")]
        );
        assert!(!roaming.join("Claude-3p").exists());
        assert!(!local.join("Packages").exists());
        // 拿不到 LOCALAPPDATA 时只看 Roaming。
        assert_eq!(windows_config_paths(&roaming, None), vec![roaming.join("Claude/config.json")]);
    }

    #[test]
    fn localize_and_restore_every_config_symmetrically() {
        let dir = tempfile::tempdir().unwrap();
        let official = dir.path().join("Roaming/Claude/config.json");
        let store = dir.path().join("Local/Claude-3p/config.json");
        fs::create_dir_all(official.parent().unwrap()).unwrap();
        fs::create_dir_all(store.parent().unwrap()).unwrap();
        fs::write(&official, br#"{"locale":"ja-JP","other":1}"#).unwrap();
        // 商店版这份没有 config.json（还没写过语言）。
        let configs = vec![store.clone(), official.clone()];
        assert_eq!(primary_config(&configs), Some(&official), "读取取第一个已有配置");

        localize_configs(&configs, "zh-Hans").unwrap();
        for config in &configs {
            assert_eq!(read_config(config).unwrap()["locale"], "zh-Hans", "{config:?}");
            assert!(locale_backup_path(config).is_file(), "每份配置各自备份：{config:?}");
        }
        assert_eq!(primary_config(&configs), Some(&store));
        // 再汉化一次不能用 zh-Hans 覆盖原备份。
        localize_configs(&configs, "zh-Hans").unwrap();

        // 第一个是商店版，汉化前没有语言。
        assert_eq!(restore_saved_locales(&configs).unwrap(), Some(None));
        assert_eq!(read_config(&official).unwrap()["locale"], "ja-JP");
        assert_eq!(read_config(&official).unwrap()["other"], 1);
        // 汉化前没有语言的那份要把 locale 删掉，不能停在 zh-Hans。
        assert!(read_config(&store).unwrap().get("locale").is_none());

        // 从没汉化过（没有备份）的配置不碰。
        let untouched = dir.path().join("Other/Claude/config.json");
        fs::create_dir_all(untouched.parent().unwrap()).unwrap();
        fs::write(&untouched, br#"{"locale":"fr-FR"}"#).unwrap();
        assert_eq!(restore_saved_locales(std::slice::from_ref(&untouched)).unwrap(), None);
        assert_eq!(read_config(&untouched).unwrap()["locale"], "fr-FR");
    }

    #[test]
    fn localize_configs_touches_nothing_when_any_config_is_malformed() {
        let dir = tempfile::tempdir().unwrap();
        let good = dir.path().join("a/config.json");
        let broken = dir.path().join("b/config.json");
        fs::create_dir_all(good.parent().unwrap()).unwrap();
        fs::create_dir_all(broken.parent().unwrap()).unwrap();
        fs::write(&good, br#"{"locale":"en-US"}"#).unwrap();
        fs::write(&broken, b"broken").unwrap();
        assert!(localize_configs(&[good.clone(), broken.clone()], "zh-Hans").is_err());
        assert_eq!(read_config(&good).unwrap()["locale"], "en-US");
        assert!(!locale_backup_path(&good).exists());
        assert_eq!(fs::read(&broken).unwrap(), b"broken");
    }

    #[test]
    fn bundled_catalogs_are_real_json_and_install_without_external_paths() {
        let dir = tempfile::tempdir().unwrap();
        install_assets(dir.path()).unwrap();
        let catalog: Value =
            serde_json::from_slice(&fs::read(dir.path().join("catalogs/zh-Hans.json")).unwrap())
                .unwrap();
        assert!(catalog.as_object().unwrap().len() > 30_000);
        let dynamic: Value = serde_json::from_slice(
            &fs::read(dir.path().join("catalogs/dynamic/zh-Hans.json")).unwrap(),
        )
        .unwrap();
        assert!(!dynamic.as_object().unwrap().is_empty());
    }

    #[test]
    fn voice_input_needs_helper_only_after_copy_is_prepared() {
        let dir = tempfile::tempdir().unwrap();
        // 没做过副本：语音开关默认开启也不能让管理器常驻 helper 占端口。
        assert!(!voice_input_needs_helper_at(dir.path(), true));
        fs::write(dir.path().join("prepared.json"), b"{}").unwrap();
        assert!(voice_input_needs_helper_at(dir.path(), true));
        assert!(!voice_input_needs_helper_at(dir.path(), false));
    }

    #[test]
    fn sign_and_check_scripts_guard_restricted_macos_entitlements() {
        let sign = std::str::from_utf8(
            ASSETS.iter().find(|(name, _)| *name == "sign-copy.py").unwrap().1,
        )
        .unwrap();
        let build = std::str::from_utf8(
            ASSETS.iter().find(|(name, _)| *name == "build-copy.py").unwrap().1,
        )
        .unwrap();
        let inject = std::str::from_utf8(
            ASSETS.iter().find(|(name, _)| *name == "inject-cn.js").unwrap().1,
        )
        .unwrap();
        for prefix in ["com.apple.developer.", "com.apple.vm.", "com.apple.private."] {
            assert!(sign.contains(prefix), "sign-copy.py 应剥离 {prefix}");
            assert!(build.contains(prefix), "build-copy.py --check 应拦截 {prefix}");
        }
        assert!(
            inject.contains("Launchd job spawn failed"),
            "inject-cn.js 应对 Launchd job spawn failed 给出重建提示"
        );
    }

    #[cfg(target_os = "macos")]
    fn create_synthetic_macos_app(app: &Path, entitlements_xml: &str, helper_entitlements_xml: Option<&str>) {
        use std::os::unix::fs::PermissionsExt;

        let macos_dir = app.join("Contents/MacOS");
        fs::create_dir_all(&macos_dir).unwrap();
        let exe = macos_dir.join("Claude");
        fs::copy("/usr/bin/true", &exe).unwrap();
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(
            app.join("Contents/Info.plist"),
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleExecutable</key><string>Claude</string>
<key>CFBundleIdentifier</key><string>com.anthropic.claudefordesktop</string>
<key>CFBundleName</key><string>Claude</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>CFBundleShortVersionString</key><string>19.9903.1</string>
<key>CFBundleVersion</key><string>19.9903.1</string>
</dict></plist>"#,
        )
        .unwrap();
        fs::write(app.join("Contents/embedded.provisionprofile"), b"dummy-profile").unwrap();

        let sign_with = |target: &Path, xml: &str| {
            let ent = target.with_extension("entitlements.plist");
            fs::write(&ent, xml).unwrap();
            let out = Command::new("/usr/bin/codesign")
                .args(["--force", "--sign", "-", "--options", "runtime", "--timestamp=none", "--entitlements"])
                .arg(&ent)
                .arg(target)
                .output()
                .unwrap();
            let _ = fs::remove_file(&ent);
            assert!(out.status.success(), "codesign {:?} failed: {}", target, String::from_utf8_lossy(&out.stderr));
        };

        if let Some(helper_xml) = helper_entitlements_xml {
            let helper = app.join("Contents/Frameworks/Claude Helper.app");
            let helper_macos = helper.join("Contents/MacOS");
            fs::create_dir_all(&helper_macos).unwrap();
            let helper_exe = helper_macos.join("Claude Helper");
            fs::copy("/usr/bin/true", &helper_exe).unwrap();
            fs::set_permissions(&helper_exe, fs::Permissions::from_mode(0o755)).unwrap();
            fs::write(
                helper.join("Contents/Info.plist"),
                r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleExecutable</key><string>Claude Helper</string>
<key>CFBundleIdentifier</key><string>com.anthropic.claudefordesktop.helper</string>
<key>CFBundleName</key><string>Claude Helper</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>CFBundleVersion</key><string>19.9903.1</string>
</dict></plist>"#,
            )
            .unwrap();
            fs::write(helper.join("Contents/embedded.provisionprofile"), b"dummy-helper-profile").unwrap();
            sign_with(&helper, helper_xml);
        }

        sign_with(app, entitlements_xml);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_sign_copy_strips_restricted_entitlements_and_launches_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let assets_dir = dir.path().join("assets");
        install_assets(&assets_dir).unwrap();

        let outer_ent = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>com.apple.application-identifier</key><string>Q6L2SF6YDW.com.anthropic.claudefordesktop</string>
<key>com.apple.developer.team-identifier</key><string>Q6L2SF6YDW</string>
<key>com.apple.developer.associated-domains</key><array><string>applinks:claude.ai</string></array>
<key>com.apple.vm.networking</key><true/>
<key>keychain-access-groups</key><array><string>Q6L2SF6YDW.com.anthropic.claude.webauthn</string></array>
<key>com.apple.security.automation.apple-events</key><true/>
<key>com.apple.security.cs.allow-jit</key><true/>
<key>com.apple.security.virtualization</key><true/>
</dict></plist>"#;
        let helper_ent = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>com.apple.vm.networking</key><true/>
<key>com.apple.security.cs.allow-jit</key><true/>
<key>com.apple.security.virtualization</key><true/>
</dict></plist>"#;

        let source = dir.path().join("Claude.app");
        let copy = dir.path().join("Claude Enhanced.app");
        create_synthetic_macos_app(&source, outer_ent, Some(helper_ent));
        let cp = Command::new("/bin/cp").args(["-R"]).arg(&source).arg(&copy).output().unwrap();
        assert!(cp.status.success(), "cp failed: {}", String::from_utf8_lossy(&cp.stderr));

        let sign = Command::new("/usr/bin/python3")
            .arg(assets_dir.join("sign-copy.py"))
            .arg(&source)
            .arg(&copy)
            .env("CODEX_PLUS_CLAUDE_SIGN_IDENTITY", "-")
            .output()
            .unwrap();
        assert!(
            sign.status.success(),
            "sign-copy.py 失败:\nstdout={}\nstderr={}",
            String::from_utf8_lossy(&sign.stdout),
            String::from_utf8_lossy(&sign.stderr)
        );

        // 原包的 embedded.provisionprofile 不动，副本里的必须移除。
        assert!(source.join("Contents/embedded.provisionprofile").is_file());
        assert!(!copy.join("Contents/embedded.provisionprofile").exists());
        assert!(!copy.join("Contents/Frameworks/Claude Helper.app/Contents/embedded.provisionprofile").exists());

        let dump = |target: &Path| -> String {
            let out = Command::new("/usr/bin/codesign")
                .args(["-d", "--entitlements", ":-", "--xml"])
                .arg(target)
                .output()
                .unwrap();
            assert!(out.status.success());
            String::from_utf8_lossy(&out.stdout).into_owned()
        };

        let copy_ent = dump(&copy);
        for forbidden in [
            "com.apple.developer.associated-domains",
            "com.apple.developer.team-identifier",
            "com.apple.application-identifier",
            "com.apple.vm.networking",
            "keychain-access-groups",
        ] {
            assert!(!copy_ent.contains(forbidden), "外层副本不应保留受限权限 {forbidden}: {copy_ent}");
        }
        for required in [
            "com.apple.security.virtualization",
            "com.apple.security.cs.allow-jit",
            "com.apple.security.automation.apple-events",
            "com.apple.security.cs.disable-library-validation",
        ] {
            assert!(copy_ent.contains(required), "外层副本应保留正常权限 {required}: {copy_ent}");
        }

        let helper_copy_ent = dump(&copy.join("Contents/Frameworks/Claude Helper.app"));
        assert!(!helper_copy_ent.contains("com.apple.vm.networking"), "嵌套 Helper 不应保留受限权限: {helper_copy_ent}");
        assert!(helper_copy_ent.contains("com.apple.security.virtualization"));

        // 真正走 LaunchServices / RunningBoard / AMFI 启动，验证不再报 Launchd job spawn failed。
        let open = Command::new("/usr/bin/open")
            .args(["-n", "-W", "-a"])
            .arg(&copy)
            .output()
            .unwrap();
        assert!(
            open.status.success(),
            "open 启动重签副本失败: {}",
            String::from_utf8_lossy(&open.stderr)
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_check_copy_rejects_existing_copy_with_restricted_entitlements() {
        let dir = tempfile::tempdir().unwrap();
        let assets_dir = dir.path().join("assets");
        install_assets(&assets_dir).unwrap();

        let restricted_ent = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>com.apple.developer.associated-domains</key><array><string>applinks:claude.ai</string></array>
<key>com.apple.security.cs.disable-library-validation</key><true/>
</dict></plist>"#;

        let source = dir.path().join("Claude.app");
        let copy = dir.path().join("Claude Enhanced.app");
        for app in [&source, &copy] {
            let fw_root = app.join("Contents/Frameworks/Electron Framework.framework");
            let ef = fw_root.join("Versions/A");
            fs::create_dir_all(ef.join("Resources")).unwrap();
            let mut fuse_blob = Vec::from(&b"dL7pKGdnNz796PbbjQWNKmHXBZaB9tsX"[..]);
            fuse_blob.push(1);
            fuse_blob.push(6);
            fuse_blob.extend_from_slice(b"000100");
            fs::write(ef.join("Electron Framework"), fuse_blob).unwrap();
            fs::write(
                ef.join("Resources/Info.plist"),
                r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleExecutable</key><string>Electron Framework</string>
<key>CFBundleIdentifier</key><string>com.github.Electron.framework</string>
<key>CFBundleName</key><string>Electron Framework</string>
<key>CFBundlePackageType</key><string>FMWK</string>
<key>CFBundleVersion</key><string>1.0</string>
</dict></plist>"#,
            )
            .unwrap();
            std::os::unix::fs::symlink("A", fw_root.join("Versions/Current")).unwrap();
            std::os::unix::fs::symlink("Versions/Current/Electron Framework", fw_root.join("Electron Framework")).unwrap();
            std::os::unix::fs::symlink("Versions/Current/Resources", fw_root.join("Resources")).unwrap();

            let ion = app.join("Contents/Resources/ion-dist");
            fs::create_dir_all(ion.join("i18n/dynamic")).unwrap();
            fs::create_dir_all(ion.join("assets")).unwrap();
            fs::write(ion.join("assets/app.js"), b"console.log(1);").unwrap();
            fs::write(ion.join("i18n/zh-Hans.json"), b"{}").unwrap();
            fs::write(ion.join("i18n/dynamic/zh-Hans.json"), b"{}").unwrap();
            fs::write(ion.join("index.html"), r#"<head><meta name="i18n-catalogs" data-i18n-catalogs="zh-Hans:1.1.1"></head>"#).unwrap();

            let sign_fw = Command::new("/usr/bin/codesign")
                .args(["--force", "--sign", "-", "--timestamp=none"])
                .arg(&fw_root)
                .output()
                .unwrap();
            assert!(sign_fw.status.success(), "codesign framework failed: {}", String::from_utf8_lossy(&sign_fw.stderr));

            create_synthetic_macos_app(app, restricted_ent, None);
        }

        let check = Command::new("/usr/bin/python3")
            .arg(assets_dir.join("build-copy.py"))
            .arg("--check")
            .env("CODEX_PLUS_CLAUDE_SOURCE", &source)
            .env("CODEX_PLUS_CLAUDE_COPY", &copy)
            .output()
            .unwrap();
        assert!(
            !check.status.success(),
            "包含受限权限的旧副本必须被 --check 拦下，stdout={}",
            String::from_utf8_lossy(&check.stdout)
        );
        let stderr = String::from_utf8_lossy(&check.stderr);
        assert!(stderr.contains("受限权限"), "错误信息应提示受限权限: {stderr}");
        assert!(
            stderr.contains("com.apple.developer.associated-domains"),
            "错误信息应列出具体受限权限名: {stderr}"
        );
    }
}
