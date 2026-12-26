use std::collections::{HashMap, HashSet};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

#[cfg(windows)]
pub use crate::windows_integration::WindowsProcessInfo;
#[cfg(any(windows, test))]
mod windows_main_stop;
#[cfg(windows)]
pub(crate) use windows_main_stop::{request_takeover_close, session_candidates};
#[cfg(windows)]
pub use windows_main_stop::{
    stop_windows_main_codex_processes_and_wait,
    stop_windows_main_codex_processes_excluding_and_wait,
    stop_windows_main_codex_processes_with_args_and_wait,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessSnapshotEntry {
    pub process_id: u32,
    pub executable: String,
}

/// 独立于桌面实例探测：保留 CLI 和边车，快照不完整时返回错误。
#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
pub fn checked_process_snapshot() -> anyhow::Result<Vec<ProcessSnapshotEntry>> {
    #[cfg(windows)]
    let entries = crate::windows_integration::checked_process_snapshot()?;
    #[cfg(target_os = "linux")]
    check_linux_proc_visibility(&std::fs::read_to_string("/proc/self/mountinfo")?)?;
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    let entries = {
        let output = Command::new("/bin/ps")
            .args(["-ww", "-axo", "pid=,comm="])
            .env_clear()
            .env("LC_ALL", "C")
            .output()?;
        anyhow::ensure!(
            output.status.success() && output.stderr.is_empty(),
            "ps did not return a complete process snapshot: {}",
            output.status
        );
        let text = std::str::from_utf8(&output.stdout)?;
        text.lines()
            .map(|line| {
                let (pid, executable) = line
                    .trim_start()
                    .split_once(char::is_whitespace)
                    .ok_or_else(|| anyhow::anyhow!("invalid process snapshot row"))?;
                Ok((pid.parse()?, executable.trim().to_owned()))
            })
            .collect::<anyhow::Result<Vec<_>>>()?
    };

    anyhow::ensure!(
        entries.iter().any(|(pid, _)| *pid == std::process::id())
            && entries.iter().all(|(_, name)| !name.is_empty()),
        "incomplete process snapshot"
    );
    Ok(entries
        .into_iter()
        .map(|(process_id, executable)| ProcessSnapshotEntry {
            process_id,
            executable,
        })
        .collect())
}

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
pub fn checked_process_snapshot() -> anyhow::Result<Vec<ProcessSnapshotEntry>> {
    anyhow::bail!("process snapshots are unsupported on this platform")
}

#[cfg(any(target_os = "linux", test))]
pub(crate) fn check_linux_proc_visibility(mounts: &str) -> anyhow::Result<()> {
    // ps can exit successfully on hidepid while omitting other users' processes.
    let mut proc_mounts = 0;
    for line in mounts.lines() {
        let (mount, filesystem) = line
            .split_once(" - ")
            .ok_or_else(|| anyhow::anyhow!("invalid mountinfo row"))?;
        let mut fields = mount.split_whitespace().skip(3);
        let root = fields.next();
        if fields.next() != Some("/proc") {
            continue;
        }
        let mut filesystem = filesystem.split_whitespace();
        anyhow::ensure!(
            root == Some("/") && filesystem.next() == Some("proc"),
            "unverified proc mount"
        );
        let options = filesystem
            .nth(1)
            .ok_or_else(|| anyhow::anyhow!("missing proc mount options"))?;
        anyhow::ensure!(
            options.split(',').all(|opt| opt
                .strip_prefix("hidepid=")
                .is_none_or(|mode| matches!(mode, "0" | "off"))),
            "proc mount hides processes"
        );
        proc_mounts += 1;
    }
    anyhow::ensure!(proc_mounts == 1, "ambiguous or missing proc mount");
    Ok(())
}

pub const WATCHER_INTERVAL_SECONDS: f64 = 3.0;
pub const CDP_PROBE_TIMEOUT_SECONDS: f64 = 0.5;
pub const TAKEOVER_FAILURE_BACKOFF_SECONDS: f64 = 30.0;
pub const RESTART_STOP_WAIT_TIMEOUT_MS: u64 = 5_000;
pub(crate) const RESTART_STOP_WAIT_INTERVAL_MS: u64 = 100;
/// 「等旧启动器退出」轮询退避的上限。
#[cfg(any(windows, test))]
const LAUNCHER_WAIT_BACKOFF_MAX_MS: u64 = 1_000;
/// 强制结束后，再等多久确认残留实例已经消失。
#[cfg(any(windows, target_os = "linux", test))]
const LAUNCHER_FORCE_KILL_GRACE_MS: u64 = 2_000;
pub const WATCHER_RUN_NAME: &str = "CodexPlusPlusWatcher";
pub const WATCHER_RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
pub const WATCHER_STARTUP_SHORTCUT_NAME: &str = "CodexPlusPlusWatcher.lnk";
/// macOS 开机启动用的 LaunchAgent 标签；plist 文件名即 `<标签>.plist`。
pub const MACOS_WATCHER_LABEL: &str = "com.bigpizzav3.codexplusplus.watcher";

/// Windows Chromium 接受多种 switch 前缀，比较名称时还须忽略 ASCII 大小写。
pub fn windows_codex_switch_name(argument: &str) -> Option<&str> {
    let argument = argument.trim();
    let switch = argument
        .strip_prefix("--")
        .or_else(|| argument.strip_prefix('-'))
        .or_else(|| argument.strip_prefix('/'))?;
    let name = switch.split('=').next()?;
    (!name.is_empty()).then_some(name)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatcherInstallPlan {
    pub run_value_name: String,
    pub run_value: String,
    pub shortcut_name: String,
    pub shortcut_target: String,
    pub shortcut_arguments: String,
}

pub fn watcher_disabled_flag(root: &Path) -> PathBuf {
    root.join("watcher.disabled")
}

pub fn watcher_start_minimized_flag(root: &Path) -> PathBuf {
    root.join("watcher.start-minimized")
}

pub fn watcher_start_codex_flag(root: &Path) -> PathBuf {
    root.join("watcher.start-codex")
}

pub fn watcher_start_codex_on_open_flag(root: &Path) -> PathBuf {
    root.join("watcher.start-codex-on-open")
}

pub fn default_watcher_disabled_flag() -> PathBuf {
    watcher_disabled_flag(&crate::paths::default_app_state_dir())
}

pub fn default_watcher_start_minimized_flag() -> PathBuf {
    watcher_start_minimized_flag(&crate::paths::default_app_state_dir())
}

pub fn default_watcher_start_codex_flag() -> PathBuf {
    watcher_start_codex_flag(&crate::paths::default_app_state_dir())
}

pub fn default_watcher_start_codex_on_open_flag() -> PathBuf {
    watcher_start_codex_on_open_flag(&crate::paths::default_app_state_dir())
}

pub fn set_watcher_start_minimized_at(root: &Path, minimized: bool) -> std::io::Result<()> {
    let flag = watcher_start_minimized_flag(root);
    if minimized {
        if let Some(parent) = flag.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(flag, b"enabled")
    } else {
        match std::fs::remove_file(flag) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    }
}

pub fn set_watcher_start_minimized(minimized: bool) -> std::io::Result<()> {
    set_watcher_start_minimized_at(&crate::paths::default_app_state_dir(), minimized)
}

pub fn watcher_start_minimized_at(root: &Path) -> bool {
    watcher_start_minimized_flag(root).is_file()
}

pub fn watcher_start_minimized() -> bool {
    watcher_start_minimized_at(&crate::paths::default_app_state_dir())
}

pub fn set_watcher_start_codex_at(root: &Path, start_codex: bool) -> std::io::Result<()> {
    let flag = watcher_start_codex_flag(root);
    if start_codex {
        if let Some(parent) = flag.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(flag, b"enabled")
    } else {
        match std::fs::remove_file(flag) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    }
}

pub fn set_watcher_start_codex(start_codex: bool) -> std::io::Result<()> {
    set_watcher_start_codex_at(&crate::paths::default_app_state_dir(), start_codex)
}

pub fn watcher_start_codex_at(root: &Path) -> bool {
    watcher_start_codex_flag(root).is_file()
}

pub fn watcher_start_codex() -> bool {
    watcher_start_codex_at(&crate::paths::default_app_state_dir())
}

pub fn set_watcher_start_codex_on_open_at(root: &Path, enabled: bool) -> std::io::Result<()> {
    let flag = watcher_start_codex_on_open_flag(root);
    if enabled {
        if let Some(parent) = flag.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(flag, b"enabled")
    } else {
        match std::fs::remove_file(flag) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    }
}

pub fn set_watcher_start_codex_on_open(enabled: bool) -> std::io::Result<()> {
    set_watcher_start_codex_on_open_at(&crate::paths::default_app_state_dir(), enabled)
}

pub fn watcher_start_codex_on_open_at(root: &Path) -> bool {
    watcher_start_codex_on_open_flag(root).is_file()
}

pub fn watcher_start_codex_on_open() -> bool {
    watcher_start_codex_on_open_at(&crate::paths::default_app_state_dir())
}

pub fn enable_watcher_at(root: &Path) -> std::io::Result<()> {
    let flag = watcher_disabled_flag(root);
    if flag.exists() {
        std::fs::remove_file(flag)?;
    }
    Ok(())
}

pub fn disable_watcher_at(root: &Path) -> std::io::Result<()> {
    let flag = watcher_disabled_flag(root);
    if let Some(parent) = flag.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(flag, b"disabled")
}

pub fn enable_watcher() -> std::io::Result<()> {
    enable_watcher_at(&crate::paths::default_app_state_dir())
}

pub fn disable_watcher() -> std::io::Result<()> {
    disable_watcher_at(&crate::paths::default_app_state_dir())
}

/// 开关式开机启动：开启时确保「已注册 + 未禁用」，关闭时确保「已注销 + 已禁用」。
/// 关闭时额外写禁用标记，是为了让「注销失败但仍残留的登记」也不会在下次登录打开界面。
pub fn set_watcher_enabled(enabled: bool, launcher_path: &Path, debug_port: u16) -> anyhow::Result<()> {
    if enabled {
        if !watcher_is_installed() {
            install_watcher(launcher_path, debug_port)?;
        }
        enable_watcher()?;
    } else {
        disable_watcher()?;
        uninstall_watcher()?;
    }
    Ok(())
}

/// LaunchAgent 的 plist 路径：`<home>/Library/LaunchAgents/<label>.plist`。
pub fn macos_launch_agent_path_at(home: &Path) -> PathBuf {
    home.join("Library")
        .join("LaunchAgents")
        .join(format!("{MACOS_WATCHER_LABEL}.plist"))
}

/// 登录时由 launchd 自动加载的 plist。`--autostart` 先打开管理器；是否同时启动
/// Codex 由独立的持久化开关决定。
pub fn macos_launch_agent_plist(launcher_path: &Path) -> String {
    let executable = xml_escape(&launcher_path.to_string_lossy());
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>{MACOS_WATCHER_LABEL}</string>
  <key>ProgramArguments</key>
  <array>
    <string>{executable}</string>
    <string>--autostart</string>
  </array>
  <key>RunAtLoad</key>
  <true/>
  <key>ProcessType</key>
  <string>Interactive</string>
</dict>
</plist>
"#
    )
}

/// 写入 LaunchAgent。写入本身不启动进程：launchd 在下次登录时读取该目录。
pub fn write_macos_launch_agent_at(home: &Path, launcher_path: &Path) -> std::io::Result<PathBuf> {
    let path = macos_launch_agent_path_at(home);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&path, macos_launch_agent_plist(launcher_path))?;
    Ok(path)
}

/// 移除 LaunchAgent；本登录会话里已经加载过的任务由 launchd 在注销时回收，
/// 而 `RunAtLoad` 只触发一次，所以这里不需要再调 launchctl。
pub fn remove_macos_launch_agent_at(home: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(macos_launch_agent_path_at(home)) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

pub fn macos_launch_agent_installed_at(home: &Path) -> bool {
    macos_launch_agent_path_at(home).is_file()
}

fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

#[cfg(target_os = "macos")]
fn macos_launch_agent_path() -> Option<PathBuf> {
    crate::user_dirs::BaseDirs::new().map(|dirs| macos_launch_agent_path_at(dirs.home_dir()))
}

pub fn watcher_is_installed() -> bool {
    #[cfg(windows)]
    {
        let registered =
            crate::windows_integration::read_current_user_string_values(WATCHER_RUN_KEY)
                .unwrap_or_default()
                .iter()
                .any(|(name, value)| {
                    name == WATCHER_RUN_NAME
                        && value.as_ref().is_some_and(|value| !value.is_empty())
                });
        registered || startup_shortcut_path().is_some_and(|path| path.is_file())
    }
    #[cfg(target_os = "macos")]
    {
        macos_launch_agent_path().is_some_and(|path| path.is_file())
    }
    #[cfg(target_os = "linux")]
    {
        linux_autostart_path().is_some_and(|path| path.is_file())
    }
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    {
        false
    }
}

pub fn linux_autostart_path() -> Option<PathBuf> {
    crate::user_dirs::BaseDirs::new().map(|dirs| {
        dirs.config_dir().join("autostart").join("codex-plus-plus.desktop")
    })
}

pub fn cdp_listening(port: u16) -> bool {
    [
        SocketAddr::from((Ipv4Addr::LOCALHOST, port)),
        SocketAddr::from((Ipv6Addr::LOCALHOST, port)),
    ]
    .into_iter()
    .any(|addr| TcpStream::connect_timeout(&addr, Duration::from_millis(500)).is_ok())
}

pub fn build_spawn_launcher_command(launcher_path: &str, _debug_port: u16) -> Vec<String> {
    vec![launcher_path.to_string(), "--autostart".to_string()]
}

pub fn build_watcher_install_plan(launcher_path: PathBuf, _debug_port: u16) -> WatcherInstallPlan {
    let launcher = launcher_path.to_string_lossy().to_string();
    let arguments = "--autostart".to_string();
    WatcherInstallPlan {
        run_value_name: WATCHER_RUN_NAME.to_string(),
        run_value: format!("\"{launcher}\" {arguments}"),
        shortcut_name: WATCHER_STARTUP_SHORTCUT_NAME.to_string(),
        shortcut_target: launcher,
        shortcut_arguments: arguments,
    }
}

pub fn codex_process_ids<'a>(processes: impl IntoIterator<Item = (u32, &'a str)>) -> Vec<u32> {
    processes
        .into_iter()
        .filter_map(|(process_id, executable)| {
            is_windowsapps_codex_app_process(executable).then_some(process_id)
        })
        .collect()
}

fn is_windowsapps_codex_app_process(executable: &str) -> bool {
    let executable = executable.replace('/', "\\").to_ascii_lowercase();
    let Some((_, after_windows_apps)) = executable.split_once("\\windowsapps\\") else {
        return false;
    };
    let Some((package_name, after_package)) = after_windows_apps.split_once('\\') else {
        return false;
    };
    let supported_package = crate::app_paths::is_supported_windows_app_package_name(package_name)
        || package_name.starts_with("openai.chatgpt-desktop_");
    supported_package
        && after_package.starts_with("app\\")
        && !after_package.starts_with("app\\resources\\")
        && after_package
            .rsplit('\\')
            .next()
            .is_some_and(crate::app_paths::is_supported_app_executable_name)
}

pub fn filter_killable_launcher_processes<'a>(
    processes: impl IntoIterator<Item = (u32, u32, &'a str)>,
    current_process_id: u32,
) -> Vec<u32> {
    let processes = processes.into_iter().collect::<Vec<_>>();
    let parents = processes
        .iter()
        .map(|(process_id, parent_process_id, _)| (*process_id, *parent_process_id))
        .collect::<HashMap<_, _>>();
    let mut protected = HashSet::new();
    let mut cursor = current_process_id;
    while cursor != 0 && protected.insert(cursor) {
        cursor = parents.get(&cursor).copied().unwrap_or(0);
    }
    processes
        .into_iter()
        .filter(|(process_id, _, exe_file)| {
            !protected.contains(process_id) && exe_file.eq_ignore_ascii_case("codex-plus-plus.exe")
        })
        .map(|(process_id, _, _)| process_id)
        .collect()
}

pub fn should_recover_stale_launcher(has_codex_process: bool, cdp_listening: bool) -> bool {
    !has_codex_process && !cdp_listening
}

pub fn process_ids_still_running(
    expected: &[u32],
    running: impl IntoIterator<Item = u32>,
) -> Vec<u32> {
    let expected = expected.iter().copied().collect::<HashSet<_>>();
    running
        .into_iter()
        .filter(|process_id| expected.contains(process_id))
        .collect()
}

pub fn macos_launcher_process_names() -> [&'static str; 2] {
    [
        crate::install::SILENT_BINARY,
        crate::install::MACOS_SILENT_EXECUTABLE,
    ]
}

pub fn linux_launcher_process_names() -> [&'static str; 3] {
    [
        "codex-plus-plus",
        "codex-plus-launcher",
        "codex-plus-manager",
    ]
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProcessInstanceState {
    NotRunning,
    Running {
        started_at_secs: Option<u64>,
        birth_id: Option<String>,
    },
    Unknown,
}

/// 同一次内核查询给出父进程和微秒级出生时间，供 macOS 上按代际停止应用使用。
#[cfg(target_os = "macos")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct MacosProcessIdentity {
    pub birth_micros: u64,
    pub parent_pid: u32,
}

#[cfg(target_os = "macos")]
pub(crate) fn macos_process_identity(pid: u32) -> std::io::Result<Option<MacosProcessIdentity>> {
    use std::io::{Error, ErrorKind};
    let pid = i32::try_from(pid)
        .ok()
        .filter(|pid| *pid > 1)
        .ok_or_else(|| Error::new(ErrorKind::InvalidInput, "无效的应用进程号"))?;
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::uninit();
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as i32;
    // SAFETY: 缓冲区的类型与 PROC_PIDTBSDINFO 一致，只在内核返回完整结构体后读取。
    let read = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, info.as_mut_ptr().cast(), size) };
    if read <= 0 {
        let error = Error::last_os_error();
        return if error.raw_os_error() == Some(libc::ESRCH) {
            Ok(None)
        } else {
            Err(error)
        };
    }
    if read != size {
        return Err(Error::new(ErrorKind::InvalidData, "读取进程身份不完整"));
    }
    let info = unsafe { info.assume_init() };
    if info.pbi_pid != pid as u32 || info.pbi_uid != unsafe { libc::geteuid() } {
        return Err(Error::new(ErrorKind::PermissionDenied, "无法确认进程归属"));
    }
    if info.pbi_start_tvsec == 0 || info.pbi_start_tvusec >= 1_000_000 {
        return Err(Error::new(ErrorKind::InvalidData, "无法确认进程启动时间"));
    }
    Ok(Some(MacosProcessIdentity {
        birth_micros: info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec,
        parent_pid: info.pbi_ppid,
    }))
}

/// 按 PID 取得应用对象，再核对代际。相同 bundle 的其它运行副本不会收到退出事件。
#[cfg(target_os = "macos")]
pub(crate) fn quit_macos_application(pid: u32, birth_micros: u64) -> bool {
    objc2::rc::autoreleasepool(|_| {
        let Some(app) =
            objc2_app_kit::NSRunningApplication::runningApplicationWithProcessIdentifier(pid as i32)
        else {
            return false;
        };
        !app.isTerminated()
            && matches!(macos_process_identity(pid), Ok(Some(info)) if info.birth_micros == birth_micros)
            && app.terminate()
    })
}

#[cfg(windows)]
pub fn inspect_process_instance(process_id: u32) -> ProcessInstanceState {
    if process_id == 0 {
        return ProcessInstanceState::NotRunning;
    }
    let processes = crate::windows_integration::enumerate_processes();
    if processes.is_empty() {
        return ProcessInstanceState::Unknown;
    }
    if !processes
        .iter()
        .any(|process| process.process_id == process_id)
    {
        return ProcessInstanceState::NotRunning;
    }
    let birth_id = crate::windows_integration::process_birth_id(process_id);
    ProcessInstanceState::Running {
        started_at_secs: birth_id
            .and_then(crate::windows_integration::process_started_at_secs_from_birth_id),
        birth_id: birth_id.map(|birth_id| birth_id.to_string()),
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn inspect_process_instance(process_id: u32) -> ProcessInstanceState {
    match process_id_is_running(process_id) {
        Some(false) => ProcessInstanceState::NotRunning,
        Some(true) => {
            let (started_at_secs, birth_id) = unix_process_identity(process_id);
            ProcessInstanceState::Running {
                started_at_secs,
                birth_id,
            }
        }
        None => ProcessInstanceState::Unknown,
    }
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
pub fn inspect_process_instance(process_id: u32) -> ProcessInstanceState {
    if process_id == 0 {
        ProcessInstanceState::NotRunning
    } else {
        ProcessInstanceState::Unknown
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn unix_process_identity(process_id: u32) -> (Option<u64>, Option<String>) {
    let process_id_arg = process_id.to_string();
    let output = std::process::Command::new("ps")
        .args([
            "-p",
            process_id_arg.as_str(),
            "-o",
            "etime=",
            "-o",
            "lstart=",
        ])
        .env("LC_ALL", "C")
        .output();
    let Ok(output) = output else {
        return (None, None);
    };
    if !output.status.success() {
        return (None, None);
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let text = text.trim();
    let Some(split_at) = text.find(char::is_whitespace) else {
        return (None, None);
    };
    let elapsed = parse_ps_elapsed_seconds(&text[..split_at]);
    let birth_id = text[split_at..].trim();
    let started_at_secs = elapsed.and_then(|elapsed| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .map(|now| now.as_secs().saturating_sub(elapsed))
    });
    (
        started_at_secs,
        (!birth_id.is_empty()).then(|| birth_id.to_string()),
    )
}

#[cfg(any(target_os = "linux", target_os = "macos", test))]
fn parse_ps_elapsed_seconds(value: &str) -> Option<u64> {
    let (days, time) = if let Some((days, time)) = value.split_once('-') {
        (days.parse().ok()?, time)
    } else {
        (0, value)
    };
    let parts = time
        .split(':')
        .map(str::parse::<u64>)
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    let (hours, minutes, seconds) = match parts.as_slice() {
        [minutes, seconds] => (0, *minutes, *seconds),
        [hours, minutes, seconds] => (*hours, *minutes, *seconds),
        _ => return None,
    };
    Some(days * 86_400 + hours * 3_600 + minutes * 60 + seconds)
}

#[cfg(test)]
mod process_identity_tests {
    use super::*;

    #[test]
    fn linux_main_stop_excludes_multi_data_even_on_the_requested_debug_port() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("codex-multi");
        let path = root.join("long name").join("user-data");
        std::fs::create_dir_all(&path).unwrap();
        let selected = path.canonicalize().unwrap();
        let port = "--remote-debugging-port=9533".to_string();
        assert!(linux_main_arguments_match(std::slice::from_ref(&port), 9533, None).unwrap());
        for args in [
            vec![port.clone(), format!("--user-data-dir={}", path.display())],
            vec![port.clone(), "--user-data-dir".into(), path.display().to_string()],
        ] {
            assert!(!linux_main_arguments_match(&args, 9533, None).unwrap());
            assert!(linux_main_arguments_match(&args, 9533, Some(&selected)).unwrap());
            assert!(check_main_data_dir(Some(&selected), std::slice::from_ref(&root)).is_err());
        }
        let invalid = vec![port.clone(), "--user-data-dir".into()];
        assert!(linux_main_arguments_match(&invalid, 9533, None).is_err());
        assert!(!linux_main_arguments_match(&[port, "--type=renderer".into()], 9533, None).unwrap());
    }

    #[test]
    fn linux_main_stop_waits_for_verified_exit_after_force() {
        use std::cell::Cell;
        for (forced_exit, expected) in [(false, false), (true, true)] {
            let alive = Cell::new(true);
            let mut requested = Vec::new();
            let result = stop_linux_main_with(
                || Ok(alive.get()),
                |force| {
                    requested.push(force);
                    if force && forced_exit {
                        alive.set(false);
                    }
                    Ok(())
                },
                Duration::ZERO,
                Duration::ZERO,
            );
            assert_eq!(result.is_ok(), expected);
            assert_eq!(requested, [false, true]);
        }
        let unknown = stop_linux_main_with(
            || anyhow::bail!("unknown"),
            |_| panic!("unknown identity must never receive a signal"),
            Duration::ZERO,
            Duration::ZERO,
        );
        assert!(unknown.is_err());
        let error = stop_linux_main_with(
            || Ok(true),
            |force| {
                anyhow::ensure!(!force, "force failed");
                Ok(())
            },
            Duration::ZERO,
            Duration::ZERO,
        );
        assert_eq!(error.unwrap_err().to_string(), "force failed");
    }

    #[test]
    fn parses_ps_elapsed_time_formats() {
        assert_eq!(parse_ps_elapsed_seconds("03:04"), Some(184));
        assert_eq!(parse_ps_elapsed_seconds("02:03:04"), Some(7_384));
        assert_eq!(parse_ps_elapsed_seconds("2-02:03:04"), Some(180_184));
        assert_eq!(parse_ps_elapsed_seconds("invalid"), None);
    }

    #[test]
    fn macos_main_process_selection_checks_user_data_before_debug_port_or_spki() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("isolated profile");
        std::fs::create_dir(&data).unwrap();
        let canonical = data.canonicalize().unwrap();
        for mut args in [
            vec![format!("--user-data-dir={}", data.display())],
            vec!["--user-data-dir".to_string(), data.to_string_lossy().to_string()],
        ] {
            assert!(macos_main_from_arguments(17, 100, &args, None).unwrap().is_none());
            args.extend([
                "--remote-debugging-port".to_owned(),
                "9229".to_owned(),
                "--ignore-certificate-errors-spki-list=abc=".to_owned(),
            ]);
            assert!(macos_main_from_arguments(17, 100, &args, None).unwrap().is_none());
            let process = macos_main_from_arguments(17, 100, &args, Some(&canonical))
                .unwrap()
                .unwrap();
            assert_eq!(process.debug_port, Some(9229));
            assert_eq!(process.compat_spki.as_deref(), Some("abc="));
            assert!(
                process
                    .owns_debug_listener(9229, |_| true, |_| Some((17, 100)))
                    .unwrap()
            );
            for owner in [None, Some((18, 100)), Some((17, 101))] {
                assert!(process.owns_debug_listener(9229, |_| true, |_| owner).is_err());
            }
            assert!(
                process
                    .owns_debug_listener(9300, |_| panic!(), |_| panic!())
                    .is_err()
            );
            assert_ne!(
                process,
                macos_main_from_arguments(17, 101, &args, Some(&canonical))
                    .unwrap()
                    .unwrap()
            );
        }
        let main = macos_main_from_arguments(18, 101, &[], None).unwrap().unwrap();
        assert_eq!(main.debug_port, None);
        assert!(main.compat_spki.is_none());
        assert!(
            !main
                .owns_debug_listener(9229, |_| panic!(), |_| panic!())
                .unwrap()
        );
        for args in [
            vec!["--type=renderer".to_owned()],
            vec!["--type".to_owned(), "gpu-process".to_owned()],
        ] {
            assert!(macos_main_from_arguments(19, 100, &args, None).unwrap().is_none());
        }
        for args in [
            vec!["--user-data-dir".to_owned()],
            vec!["--user-data-dir=".to_owned()],
            vec!["--user-data-dir=relative".to_owned()],
            vec![
                "--remote-debugging-port=9229".to_owned(),
                "--remote-debugging-port=9300".to_owned(),
            ],
        ] {
            assert!(macos_main_from_arguments(20, 100, &args, None).is_err());
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_codex_process_scan_matches_app_executables_not_command_arguments() {
        let processes = [
            "  42 /Applications/ChatGPT.app/Contents/MacOS/ChatGPT --remote-debugging-port=9229",
            "  11 /Applications/Codex Dev.app/Contents/MacOS/Codex Dev --remote-debugging-port=9229",
            "  43 /Applications/ChatGPT.app/Contents/Frameworks/Codex Framework.framework/Helpers/Codex (Renderer).app/Contents/MacOS/Codex (Renderer)",
            "  44 /Applications/Codex++.app/Contents/MacOS/CodexPlusPlus",
            "  45 /bin/zsh -lc '/Applications/ChatGPT.app/Contents/MacOS/ChatGPT'",
            "  46 /usr/bin/open -W -a /Applications/ChatGPT.app",
        ];

        // 真机上的 `ChatGPT.app` 是 Codex 桌面版（bundle id com.openai.codex），
        // `Codex Dev` 用点分子标识符；注入查表避免依赖本机是否装了这两个 App。
        let identifiers = |app_dir: &Path| match app_dir.to_string_lossy().as_ref() {
            "/Applications/ChatGPT.app" => Some("com.openai.codex".to_string()),
            "/Applications/Codex Dev.app" => Some("com.openai.codex.dev".to_string()),
            _ => None,
        };

        assert_eq!(
            macos_codex_process_ids_with(processes, identifiers),
            vec![11, 42]
        );
    }

    /// issue #2222：`ChatGPT Classic.app` 的主可执行文件也叫 `ChatGPT`，只按可执行名
    /// 匹配会把「普通 ChatGPT 会话」误判成「Codex 在运行」，导致 provider sync 的前置
    /// 守卫拦下供应商切换。bundle id 是 `com.openai.chat`，必须判为不是 Codex。
    #[cfg(target_os = "macos")]
    #[test]
    fn chatgpt_classic_is_not_treated_as_codex_desktop() {
        let processes = [
            "  51 /Applications/ChatGPT Classic.app/Contents/MacOS/ChatGPT",
            "  52 /Applications/ChatGPT.app/Contents/MacOS/ChatGPT",
        ];

        let identifiers = |app_dir: &Path| match app_dir.to_string_lossy().as_ref() {
            "/Applications/ChatGPT Classic.app" => Some("com.openai.chat".to_string()),
            "/Applications/ChatGPT.app" => Some("com.openai.codex".to_string()),
            _ => None,
        };

        assert_eq!(
            macos_codex_process_ids_with(processes, identifiers),
            vec![52]
        );
    }

    /// 外部启动（Dock / Finder）的主进程不带调试端口，「停止 Codex」靠这个集合找到它；
    /// 带端口的主实例 / 多开实例和辅助进程都不能落进来。
    #[cfg(target_os = "macos")]
    #[test]
    fn macos_codex_scan_without_debug_port_keeps_only_externally_launched_main() {
        let processes = [
            "  61 /Applications/ChatGPT.app/Contents/MacOS/ChatGPT",
            "  62 /Applications/ChatGPT.app/Contents/MacOS/ChatGPT --remote-debugging-port=9229",
            "  63 /Applications/ChatGPT.app/Contents/MacOS/ChatGPT --remote-debugging-port 9301",
            "  64 /Applications/ChatGPT.app/Contents/Frameworks/Codex Framework.framework/Helpers/Codex (Renderer).app/Contents/MacOS/Codex (Renderer) --type=renderer",
            "  65 /Applications/Codex++.app/Contents/MacOS/CodexPlusPlus",
            // 包内 CLI 的 bundle id 也在 com.openai.codex.* 下，但它不是桌面主进程。
            "  66 /Applications/ChatGPT.app/Contents/Resources/codex-cli/CodexCLI.app/Contents/MacOS/codex app-server --listen stdio://",
            "  67 /Applications/ChatGPT.app/Contents/MacOS/ChatGPT --user-data-dir=/tmp/worker",
            "  68 /Applications/ChatGPT.app/Contents/MacOS/ChatGPT --user-data-dir /tmp/worker",
            "  69 /Applications/ChatGPT.app/Contents/MacOS/ChatGPT --type=renderer",
        ];
        let identifiers = |app_dir: &Path| match app_dir.to_string_lossy().as_ref() {
            "/Applications/ChatGPT.app" => Some("com.openai.codex".to_string()),
            "/Applications/ChatGPT.app/Contents/Resources/codex-cli/CodexCLI.app" => {
                Some("com.openai.codex.cli".to_string())
            }
            _ => None,
        };

        assert_eq!(
            macos_codex_process_ids_without_debug_port_with(processes, identifiers),
            vec![61]
        );
    }

    /// bundle id 读不到（二进制 plist / 文件缺失）时才退回可执行名判据。
    #[cfg(target_os = "macos")]
    #[test]
    fn macos_codex_scan_falls_back_to_executable_name_without_bundle_identifier() {
        assert!(is_macos_codex_desktop_main_with(
            "/Applications/ChatGPT.app/Contents/MacOS/ChatGPT",
            |_| None
        ));
        assert!(is_macos_codex_desktop_main_with(
            "/Applications/Codex Dev.app/Contents/MacOS/Codex Dev",
            |_| None
        ));
        // 可执行名不在兜底列表里，即便读不到 bundle id 也不能命中。
        assert!(!is_macos_codex_desktop_main_with(
            "/Applications/ChatGPT Classic.app/Contents/MacOS/ChatGPT Classic",
            |_| None
        ));
    }

    #[cfg(any(target_os = "macos", test))]
    #[test]
    fn codex_bundle_identifier_matches_only_the_codex_family() {
        assert!(is_macos_codex_bundle_identifier("com.openai.codex"));
        assert!(is_macos_codex_bundle_identifier("com.openai.codex.dev"));
        assert!(is_macos_codex_bundle_identifier("com.openai.codex.beta"));
        assert!(!is_macos_codex_bundle_identifier("com.openai.chat"));
        assert!(!is_macos_codex_bundle_identifier("com.openai.chatgpt"));
        // 前缀相同但不是点分子标识符，不能算同一族。
        assert!(!is_macos_codex_bundle_identifier(
            "com.openai.codexextension"
        ));
        assert!(!is_macos_codex_bundle_identifier(""));
    }

    #[cfg(any(target_os = "macos", test))]
    #[test]
    fn plist_string_value_reads_the_requested_key() {
        let plist = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0">
<dict>
	<key>CFBundleIdentifier</key>
	<string>com.openai.chat</string>
	<key>CFBundleName</key>
	<string>ChatGPT</string>
</dict>
</plist>
"#;

        assert_eq!(
            plist_string_value(plist, "CFBundleIdentifier").as_deref(),
            Some("com.openai.chat")
        );
        assert_eq!(
            plist_string_value(plist, "CFBundleName").as_deref(),
            Some("ChatGPT")
        );
        assert_eq!(plist_string_value(plist, "CFBundleVersion"), None);
    }

    /// 端到端走一遍真实的 plist 读取：临时目录里摆出 `.app` 布局，
    /// 断言从可执行路径推出的 bundle id 判据生效。
    #[cfg(target_os = "macos")]
    #[test]
    fn macos_codex_app_layout_is_detected_through_the_real_plist_reader() {
        let temp = tempfile::tempdir().unwrap();
        let write_app = |name: &str, executable: &str, identifier: &str| {
            let contents = temp.path().join(name).join("Contents");
            std::fs::create_dir_all(contents.join("MacOS")).unwrap();
            std::fs::write(
                contents.join("Info.plist"),
                format!(
                    "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<plist version=\"1.0\">\n<dict>\n\t<key>CFBundleIdentifier</key>\n\t<string>{identifier}</string>\n</dict>\n</plist>\n"
                ),
            )
            .unwrap();
            format!(
                "{}/Contents/MacOS/{executable}",
                temp.path().join(name).display()
            )
        };

        let codex = write_app("ChatGPT.app", "ChatGPT", "com.openai.codex");
        let classic = write_app("ChatGPT Classic.app", "ChatGPT", "com.openai.chat");

        assert!(is_macos_codex_desktop_main(&codex));
        assert!(
            !is_macos_codex_desktop_main(&classic),
            "ChatGPT Classic.app 不能被当成 Codex 桌面版"
        );
    }

    #[cfg(windows)]
    #[test]
    fn current_windows_process_has_a_stable_birth_identity() {
        let ProcessInstanceState::Running {
            started_at_secs,
            birth_id,
        } = inspect_process_instance(std::process::id())
        else {
            panic!("current process should be visible");
        };

        assert!(started_at_secs.is_some());
        assert!(birth_id.is_some());
    }
}

/// macOS 上「官方 App 主进程」的精确快照。
///
/// 与 [`find_codex_processes`] 的区别（这正是自动接管不能用后者的原因）：
/// 后者按 bundle id 的「点子标识符」规则匹配，会把包内 `Contents/Resources/`
/// 下的官方 CLI（`com.openai.codex.cli`，App 运行期一定存在）也算成「Codex 在跑」，
/// 且宁可漏判也不误判的场合下完全不可用。Windows 侧早有对应排除
/// （`is_windowsapps_codex_app_process` 要求 `app\` 且非 `app\resources\`），
/// macOS 侧这里对齐同一思路。
#[cfg(any(target_os = "macos", test))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MacosDesktopProcess {
    pub pid: u32,
    /// `ps` 的 `lstart`，用作实例代际键（防 PID 复用与换代误伤）。
    pub lstart: String,
    /// 主可执行文件的绝对路径。
    pub executable: String,
    pub bundle_identifier: Option<String>,
    /// 启动参数里带了 `--remote-debugging-port`（不论哪个端口）。
    pub has_debug_port: bool,
}

/// 从 `ps -axo pid=,uid=,lstart=,args=` 的快照里挑出官方 App 主进程。
///
/// `uid` 为 `None` 时表示「用本进程的 uid」，实现方式是在快照里找到自己的 PID
/// 取其 uid——这样不必引入 `libc` 之类的平台依赖，也天然排除了其它登录用户的同名进程。
/// `debug_port` 给了就只保留带该端口的实例（同机可能有多个实例各带各的端口）。
#[cfg(any(target_os = "macos", test))]
pub fn macos_desktop_main_processes_from_snapshot<'a>(
    process_lines: impl IntoIterator<Item = &'a str>,
    uid: Option<u32>,
    debug_port: Option<u16>,
    bundle_identifier: impl Fn(&Path) -> Option<String>,
) -> Vec<MacosDesktopProcess> {
    let parsed = process_lines
        .into_iter()
        .filter_map(parse_macos_process_line)
        .collect::<Vec<_>>();
    let uid = uid.or_else(|| {
        let own_process_id = std::process::id();
        parsed
            .iter()
            .find(|process| process.pid == own_process_id)
            .map(|process| process.uid)
    });
    let mut processes = Vec::new();
    for process in parsed {
        let Some(uid) = uid else {
            break;
        };
        if process.uid != uid {
            continue;
        }
        if !is_macos_codex_desktop_main_with(&process.args, &bundle_identifier) {
            continue;
        }
        if let Some(expected_port) = debug_port
            && debug_port_from_command_line(&process.args) != Some(expected_port)
        {
            continue;
        }
        // 「主包内、不在 Resources 里」：包内 CLI/工具都在 Contents/Resources 下。
        let executable_end = process.args.find(" -").unwrap_or(process.args.len());
        let executable = process.args[..executable_end].trim_end();
        if executable.contains("/Contents/Resources/") {
            continue;
        }
        let Some(app_dir) = executable
            .rsplit_once(".app/Contents/MacOS/")
            .map(|(app_dir, _)| PathBuf::from(format!("{app_dir}.app")))
        else {
            continue;
        };
        processes.push(MacosDesktopProcess {
            pid: process.pid,
            lstart: process.lstart,
            executable: executable.to_string(),
            bundle_identifier: bundle_identifier(&app_dir),
            has_debug_port: process.args.contains("--remote-debugging-port"),
        });
    }
    processes.sort_by_key(|process| process.pid);
    processes.dedup_by_key(|process| process.pid);
    processes
}

#[cfg(any(target_os = "macos", test))]
struct MacosProcessLine {
    pid: u32,
    uid: u32,
    lstart: String,
    args: String,
}

#[cfg(any(target_os = "macos", test))]
fn parse_macos_process_line(line: &str) -> Option<MacosProcessLine> {
    let trimmed = line.trim_start();
    let mut fields = trimmed.split_whitespace();
    let pid = fields.next()?.parse::<u32>().ok()?;
    let uid = fields.next()?.parse::<u32>().ok()?;
    // lstart 固定 5 个字段（星期 月 日 时:分:秒 年），其后才是 args。
    let lstart = fields.by_ref().take(5).collect::<Vec<_>>().join(" ");
    let args = fields.collect::<Vec<_>>().join(" ");
    if lstart.split_whitespace().count() != 5 || args.is_empty() {
        return None;
    }
    Some(MacosProcessLine {
        pid,
        uid,
        lstart,
        args,
    })
}

/// 扫描当前系统上的官方 App 主进程（`debug_port` 为 `None` 时不过滤端口）。
#[cfg(target_os = "macos")]
pub fn find_macos_codex_desktop_main_processes(
    debug_port: Option<u16>,
) -> Vec<MacosDesktopProcess> {
    let Ok(output) = std::process::Command::new("ps")
        .args(["-axo", "pid=,uid=,lstart=,args="])
        .output()
    else {
        return Vec::new();
    };
    macos_desktop_main_processes_from_snapshot(
        String::from_utf8_lossy(&output.stdout).lines(),
        None,
        debug_port,
        read_macos_bundle_identifier,
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinuxDesktopProcess {
    pub pid: u32,
    pub lstart: String,
    pub executable: String,
    /// 启动参数里带了调试端口（不论哪个端口）。
    pub has_debug_port: bool,
}

/// 判定参数列表中是否包含合法的 Chrome / Electron 调试端口参数。
/// 仅接受：
/// - `--remote-debugging-pipe`（当 expected_port 为 None 时）
/// - `--remote-debugging-port=<port>`（port 为 1..=65535 的合法 u16，若指定 expected_port 则必须匹配）
/// - `--remote-debugging-port` 与后继 token `<port>`（同上）
pub fn has_linux_codex_debug_flag(tokens: &[String], expected_port: Option<u16>) -> bool {
    let match_port = |val_str: &str| -> bool {
        if let Ok(port) = val_str.parse::<u16>() {
            if port > 0 {
                if let Some(expected) = expected_port {
                    return port == expected;
                }
                return true;
            }
        }
        false
    };

    let mut i = 0;
    while i < tokens.len() {
        let token = &tokens[i];
        if token == "--remote-debugging-pipe" && expected_port.is_none() {
            return true;
        }
        if let Some(port_str) = token.strip_prefix("--remote-debugging-port=") {
            if match_port(port_str) {
                return true;
            }
        } else if token == "--remote-debugging-port" {
            if let Some(next_token) = tokens.get(i + 1) {
                if match_port(next_token) {
                    return true;
                }
            }
        }
        i += 1;
    }
    false
}

/// 依据进程真实的 argv 列表、可执行文件实际符号链接路径（/proc/<pid>/exe）及预期的应用安装目录，
/// 严格判定是否为 Linux 桌面端主进程。
///
/// 纯函数设计，不产生系统 I/O，无命令拼接或 shell escaping 隐患，便于单元测试完备覆盖。
pub fn is_linux_codex_desktop_process(
    argv: &[String],
    exe_path: Option<&Path>,
    expected_app_dir: Option<&Path>,
    expected_port: Option<u16>,
) -> bool {
    if argv.is_empty() {
        return false;
    }

    // 1. 过滤 Electron 子进程（如 --type=renderer, --type=gpu-process 等）
    // 以及 Crashpad 崩溃收集进程、内置 CLI 和 Codex++ 自身
    for token in argv {
        if token.starts_with("--type=") {
            return false;
        }
        if token.contains("crashpad_handler") {
            return false;
        }
        if token.contains("/resources/codex") || token.contains("codex-cli") {
            return false;
        }
        if token.contains("codex-plus-plus")
            || token.contains("codex-plus-launcher")
            || token.contains("codex-plus-manager")
        {
            return false;
        }
    }

    // 2. 确定当前进程的可执行文件路径与文件名
    let candidate_path = exe_path.unwrap_or_else(|| Path::new(&argv[0]));
    let exe_str = candidate_path.to_string_lossy();

    // 严禁将 node、python、npm 全局安装或 snap cli 误判
    if exe_str.contains("/node_modules/")
        || exe_str.starts_with("/snap/bin/")
        || exe_str.ends_with("/node")
        || exe_str == "node"
        || exe_str.ends_with("/python")
        || exe_str.ends_with("/python3")
        || exe_str == "python"
        || exe_str == "python3"
    {
        return false;
    }

    let file_name = candidate_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(&argv[0]);

    // 候选可执行文件名仅限官方支持的 ChatGPT 与 Codex 主程序
    let is_candidate_name = matches!(
        file_name,
        "ChatGPT" | "chatgpt" | "Codex" | "codex" | "ChatGPT Dev" | "Codex Dev"
    );

    if !is_candidate_name {
        return false;
    }

    // 3. 桌面应用路径判定（若提供了 expected_app_dir，则严格与 expected_app_dir / build_codex_executable 比对）
    // 对于 AppImage：运行时 exe 指向挂载目录，比对由 expected_app_dir / resolve_codex_app_dir 覆盖
    let is_resolved_app = if let Some(app_dir) = expected_app_dir {
        let expected_exe = crate::app_paths::build_codex_executable(app_dir);
        candidate_path == expected_exe || candidate_path.starts_with(app_dir)
    } else {
        false
    };

    // 白名单目录（不含 /usr/lib/codex/）
    let is_install_dir = is_resolved_app
        || exe_str.starts_with("/opt/chatgpt/")
        || exe_str.starts_with("/opt/ChatGPT/")
        || exe_str.starts_with("/opt/codex/")
        || exe_str.starts_with("/opt/Codex/")
        || exe_str.starts_with("/opt/chatgpt-dev/")
        || exe_str.starts_with("/opt/codex-dev/")
        || exe_str.starts_with("/usr/lib/chatgpt/")
        || exe_str.starts_with("/app/bin/");

    // 4. 调试端口参数匹配
    let has_debug_flag = has_linux_codex_debug_flag(argv, expected_port);

    if expected_port.is_some() {
        has_debug_flag
    } else {
        is_install_dir || has_debug_flag
    }
}

/// 解析 Linux `/proc/<pid>/stat` 中的进程启动时间（starttime，第 22 个字段，即系统启动后的时钟滴答数）。
///
/// 提取为纯函数以便在非 Linux 平台及单测中验证。
/// 注意：第 2 个字段 comm 格式为 `(filename)`，内部可能包含空格或括号，
/// 因此必须从最后一个 `)` 之后开始切分剩余字段。
pub fn parse_linux_proc_stat_starttime(stat_content: &str) -> Option<String> {
    let rparen_idx = stat_content.rfind(')')?;
    let rest = stat_content.get(rparen_idx + 1..)?.trim_start();
    // rest 的第 1 个字段是 state（原本第 3 字段），按空白切分后第 19 个字段（0-indexed）即为 starttime（原本第 22 字段）
    let mut parts = rest.split_whitespace();
    parts.nth(19).map(|s| s.to_string())
}

#[cfg(any(target_os = "linux", test))]
pub fn linux_process_starttime(pid: u32) -> Option<String> {
    let stat_content = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    parse_linux_proc_stat_starttime(&stat_content)
}

#[cfg(target_os = "linux")]
fn current_uid() -> u32 {
    unsafe extern "C" {
        fn getuid() -> u32;
    }
    // SAFETY: POSIX `getuid(2)` takes no parameters, cannot fail, and has no memory-safety
    // preconditions; Linux `uid_t` is `u32`.
    unsafe { getuid() }
}

#[cfg(target_os = "linux")]
pub fn find_linux_codex_desktop_main_processes(
    debug_port: Option<u16>,
) -> Vec<LinuxDesktopProcess> {
    let uid = current_uid();
    let expected_app_dir = crate::app_paths::resolve_codex_app_dir(None);
    let mut processes = Vec::new();

    let proc_dir = match std::fs::read_dir("/proc") {
        Ok(dir) => dir,
        Err(_) => return Vec::new(),
    };

    for entry in proc_dir.flatten() {
        let file_name = entry.file_name();
        let name_str = file_name.to_string_lossy();
        let Ok(pid) = name_str.parse::<u32>() else {
            continue;
        };

        // 1. 检查 UID：读取 /proc/<pid>/status 中的 Uid 行
        let status_path = format!("/proc/{pid}/status");
        let Ok(status_content) = std::fs::read_to_string(&status_path) else {
            continue;
        };
        let mut proc_uid = None;
        for line in status_content.lines() {
            if let Some(rest) = line.strip_prefix("Uid:") {
                if let Some(uid_str) = rest.split_whitespace().next() {
                    proc_uid = uid_str.parse::<u32>().ok();
                    break;
                }
            }
        }
        if proc_uid != Some(uid) {
            continue;
        }

        // 2. 读取 /proc/<pid>/cmdline：读取失败或为空必须排除（绝不放行）
        let cmdline_path = format!("/proc/{pid}/cmdline");
        let Ok(bytes) = std::fs::read(&cmdline_path) else {
            continue;
        };
        if bytes.is_empty() {
            continue;
        }
        let argv: Vec<String> = bytes
            .split(|&b| b == 0)
            .filter(|slice| !slice.is_empty())
            .map(|slice| String::from_utf8_lossy(slice).to_string())
            .collect();
        if argv.is_empty() {
            continue;
        }

        // 3. 读取 /proc/<pid>/exe 符号链接
        let exe_path = std::fs::read_link(format!("/proc/{pid}/exe")).ok();

        // 4. 调用纯函数判定
        if !is_linux_codex_desktop_process(
            &argv,
            exe_path.as_deref(),
            expected_app_dir.as_deref(),
            debug_port,
        ) {
            continue;
        }

        // 5. 进程启动时间标记：必须读取 /proc/<pid>/stat 的 starttime；读不到则直接跳过该进程（防止复核时格式不一致导致永远无法结束）
        let Some(lstart) = linux_process_starttime(pid) else {
            continue;
        };

        let executable = exe_path
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_else(|| argv[0].clone());

        processes.push(LinuxDesktopProcess {
            pid,
            lstart,
            executable,
            has_debug_port: has_linux_codex_debug_flag(&argv, None),
        });
    }

    processes.sort_by_key(|p| p.pid);
    processes.dedup_by_key(|p| p.pid);
    processes
}

#[cfg(test)]
mod desktop_main_process_tests {
    use super::*;

    const UID: u32 = 501;

    fn snapshot(processes: &[&str]) -> Vec<MacosDesktopProcess> {
        let identifiers = |app_dir: &Path| match app_dir.to_string_lossy().as_ref() {
            "/Applications/ChatGPT.app" => Some("com.openai.codex".to_string()),
            // 包内官方 CLI：bundle id 是 com.openai.codex.cli，会命中点子标识符规则。
            "/Applications/ChatGPT.app/Contents/Resources/codex-cli/CodexCLI.app" => {
                Some("com.openai.codex.cli".to_string())
            }
            _ => None,
        };
        macos_desktop_main_processes_from_snapshot(
            processes.iter().copied(),
            Some(UID),
            Some(9229),
            identifiers,
        )
    }

    /// 官方 App 运行期一定有包内 CLI（`codex … app-server`）。它必须被排除，
    /// 否则「App 是否在运行」永远为真，自动接管与 provider sync 闸门都会失准。
    #[test]
    fn packaged_cli_is_not_treated_as_the_desktop_app() {
        let processes = snapshot(&[
            "16959 501 Tue Oct 13 13:19:56 2026 /Applications/ChatGPT.app/Contents/MacOS/ChatGPT --remote-debugging-port=9229 --remote-allow-origins=http://127.0.0.1:9229",
            "17014 501 Tue Oct 13 13:19:57 2026 /Applications/ChatGPT.app/Contents/Resources/codex-cli/CodexCLI.app/Contents/MacOS/codex -c features.code_mode_host=true app-server --remote-debugging-port=9229",
        ]);

        assert_eq!(processes.len(), 1);
        assert_eq!(processes[0].pid, 16959);
        assert_eq!(
            processes[0].executable,
            "/Applications/ChatGPT.app/Contents/MacOS/ChatGPT"
        );
        assert!(processes[0].has_debug_port);
    }

    /// renderer / gpu / utility 在 `Contents/Frameworks/.../Helpers/` 下；包内
    /// `native/`、`cua_node/` 辅助进程不在 `.app/Contents/MacOS/` 里，都要排除。
    #[test]
    fn helpers_and_resource_tools_are_excluded() {
        let processes = snapshot(&[
            "17001 501 Tue Oct 13 13:19:56 2026 /Applications/ChatGPT.app/Contents/Frameworks/Codex Framework.framework/Versions/155.0/Helpers/Codex (Renderer).app/Contents/MacOS/Codex (Renderer) --type=renderer --remote-debugging-port=9229",
            "84919 501 Tue Oct 13 13:20:00 2026 /Applications/ChatGPT.app/Contents/Resources/native/bare-modifier-monitor --key DoubleCommand",
            "18346 501 Tue Oct 13 13:20:01 2026 /Applications/ChatGPT.app/Contents/Resources/cua_node/bin/node server.js",
        ]);

        assert!(processes.is_empty());
    }

    /// 只有带我们端口的实例才算「已接管的那个」：同机可能有别的端口实例。
    #[test]
    fn debug_port_filter_keeps_only_the_matching_instance() {
        let processes = snapshot(&[
            "16959 501 Tue Oct 13 13:19:56 2026 /Applications/ChatGPT.app/Contents/MacOS/ChatGPT --remote-debugging-port=9229",
            "20001 501 Tue Oct 13 14:00:00 2026 /Applications/ChatGPT.app/Contents/MacOS/ChatGPT --remote-debugging-port=9231",
            "20002 501 Tue Oct 13 14:00:01 2026 /Applications/ChatGPT.app/Contents/MacOS/ChatGPT",
        ]);

        assert_eq!(
            processes
                .iter()
                .map(|process| process.pid)
                .collect::<Vec<_>>(),
            vec![16959]
        );
    }

    /// 快速用户切换：别的登录用户的同名进程不能被当成本用户的 App。
    #[test]
    fn other_users_are_filtered_out_by_uid() {
        let processes = snapshot(&[
            "31000 502 Tue Oct 13 13:30:00 2026 /Applications/ChatGPT.app/Contents/MacOS/ChatGPT --remote-debugging-port=9229",
        ]);

        assert!(processes.is_empty());
    }

    /// `lstart` 是代际键的组成部分，解析不能错位（否则「用户重启了 App」判不出来）。
    #[test]
    fn incarnation_key_is_parsed_from_lstart() {
        let processes = snapshot(&[
            "16959 501 Tue Oct 13 13:19:56 2026 /Applications/ChatGPT.app/Contents/MacOS/ChatGPT --remote-debugging-port=9229",
        ]);

        assert_eq!(processes[0].lstart, "Tue Oct 13 13:19:56 2026");
    }
}

#[cfg(windows)]
pub fn process_id_is_running(process_id: u32) -> Option<bool> {
    match inspect_process_instance(process_id) {
        ProcessInstanceState::NotRunning => Some(false),
        ProcessInstanceState::Running { .. } => Some(true),
        ProcessInstanceState::Unknown => None,
    }
}

#[cfg(target_os = "linux")]
pub fn process_id_is_running(process_id: u32) -> Option<bool> {
    if process_id == 0 {
        return Some(false);
    }
    match std::fs::metadata(Path::new("/proc").join(process_id.to_string())) {
        Ok(_) => Some(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Some(false),
        Err(_) => None,
    }
}

#[cfg(target_os = "macos")]
pub fn process_id_is_running(process_id: u32) -> Option<bool> {
    if process_id == 0 {
        return Some(false);
    }
    let process_id_arg = process_id.to_string();
    let output = Command::new("ps")
        .args(["-p", process_id_arg.as_str(), "-o", "pid="])
        .output()
        .ok()?;
    if !output.status.success() {
        return match output.status.code() {
            Some(1) => Some(false),
            _ => None,
        };
    }
    let process_ids = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter(|value| !value.trim().is_empty())
        .map(|value| value.trim().parse::<u32>())
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    Some(process_ids.contains(&process_id))
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
pub fn process_id_is_running(_process_id: u32) -> Option<bool> {
    None
}

#[cfg(windows)]
pub fn install_watcher(launcher_path: &Path, debug_port: u16) -> anyhow::Result<()> {
    let plan = build_watcher_install_plan(launcher_path.to_path_buf(), debug_port);
    crate::windows_integration::set_current_user_string_value(
        WATCHER_RUN_KEY,
        &plan.run_value_name,
        &plan.run_value,
    )?;
    create_startup_shortcut(launcher_path, &plan.shortcut_arguments)?;
    spawn_launcher(launcher_path, debug_port);
    Ok(())
}

#[cfg(target_os = "macos")]
pub fn install_watcher(launcher_path: &Path, _debug_port: u16) -> anyhow::Result<()> {
    if !launcher_path.is_file() {
        anyhow::bail!("找不到 Codex++ 可执行文件：{}", launcher_path.display());
    }
    let home = crate::user_dirs::BaseDirs::new()
        .map(|dirs| dirs.home_dir().to_path_buf())
        .ok_or_else(|| anyhow::anyhow!("无法定位当前用户主目录"))?;
    write_macos_launch_agent_at(&home, launcher_path)?;
    Ok(())
}

#[cfg(not(any(windows, target_os = "macos")))]
pub fn install_watcher(_launcher_path: &Path, _debug_port: u16) -> anyhow::Result<()> {
    anyhow::bail!("watcher install is only supported on Windows and macOS")
}

#[cfg(windows)]
pub fn uninstall_watcher() -> anyhow::Result<()> {
    let _ =
        crate::windows_integration::delete_current_user_value(WATCHER_RUN_KEY, WATCHER_RUN_NAME);
    if let Some(shortcut) = startup_shortcut_path() {
        let _ = std::fs::remove_file(shortcut);
    }
    // 开机项现在打开主界面，不再有独立 watcher/launcher 进程需要停止。
    Ok(())
}

#[cfg(target_os = "macos")]
pub fn uninstall_watcher() -> anyhow::Result<()> {
    let Some(home) = crate::user_dirs::BaseDirs::new().map(|dirs| dirs.home_dir().to_path_buf()) else {
        return Ok(());
    };
    remove_macos_launch_agent_at(&home)?;
    Ok(())
}

#[cfg(target_os = "linux")]
pub fn uninstall_watcher() -> anyhow::Result<()> {
    if let Some(desktop_path) = linux_autostart_path() {
        if desktop_path.is_file() {
            let _ = std::fs::remove_file(desktop_path);
        }
    }
    Ok(())
}

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
pub fn uninstall_watcher() -> anyhow::Result<()> {
    Ok(())
}

#[cfg(windows)]
pub fn find_codex_processes() -> Vec<u32> {
    let processes = crate::windows_integration::enumerate_processes_matching(
        crate::app_paths::is_supported_app_executable_name,
    );
    find_codex_processes_from_snapshot(&processes)
}

/// Filter the list of already enumerated Windows processes for Codex processes.
/// Exposed so the Windows-specific logic can be unit-tested without scanning the live system.
#[cfg(windows)]
pub fn find_codex_processes_from_snapshot(
    processes: &[crate::windows_integration::WindowsProcessInfo],
) -> Vec<u32> {
    let mut ids = codex_process_ids(
        processes
            .iter()
            .filter_map(|process| {
                process
                    .executable_path
                    .as_deref()
                    .map(|path| (process.process_id, path.to_string_lossy().to_string()))
            })
            .collect::<Vec<_>>()
            .iter()
            .map(|(pid, path)| (*pid, path.as_str())),
    );

    // Local/portable installs use Codex.exe as the Electron main process. Do not match
    // lowercase codex.exe here; that is commonly the CLI binary. ChatGPT.exe is accepted
    // only for packaged Store apps above, because the standalone ChatGPT app can be a
    // normal ChatGPT session rather than Codex.
    for process in processes {
        if process.exe_file == "Codex.exe" {
            ids.push(process.process_id);
        }
    }

    ids.sort_unstable();
    ids.dedup();
    ids
}

/// Return desktop processes that can write Codex task state while a destructive
/// session-index cleanup is running. This is intentionally stricter than the
/// watcher filter: any supported ChatGPT desktop process blocks deletion,
/// including portable installs outside WindowsApps.
#[cfg(windows)]
pub fn find_session_index_cleanup_blocking_processes() -> Vec<u32> {
    find_session_index_cleanup_blocking_processes_from_snapshot(
        &crate::windows_integration::enumerate_processes(),
    )
}

#[cfg(windows)]
pub fn find_session_index_cleanup_blocking_processes_from_snapshot(
    processes: &[crate::windows_integration::WindowsProcessInfo],
) -> Vec<u32> {
    let mut ids = processes
        .iter()
        .filter(|process| crate::app_paths::is_windows_desktop_app_executable_name(&process.exe_file))
        .map(|process| process.process_id)
        .collect::<Vec<_>>();
    ids.sort_unstable();
    ids.dedup();
    ids
}

#[cfg(target_os = "macos")]
pub fn find_codex_processes() -> Vec<u32> {
    let Ok(output) = std::process::Command::new("ps")
        .args(["-axo", "pid=,args="])
        .output()
    else {
        return Vec::new();
    };
    macos_codex_process_ids(String::from_utf8_lossy(&output.stdout).lines())
}

#[cfg(target_os = "macos")]
pub fn find_session_index_cleanup_blocking_processes() -> Vec<u32> {
    find_codex_processes()
}

#[cfg(target_os = "linux")]
pub fn find_codex_processes() -> Vec<u32> {
    find_linux_codex_desktop_main_processes(None)
        .into_iter()
        .map(|process| process.pid)
        .collect()
}

#[cfg(target_os = "linux")]
pub fn find_session_index_cleanup_blocking_processes() -> Vec<u32> {
    find_codex_processes()
}

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
pub fn find_codex_processes() -> Vec<u32> {
    Vec::new()
}

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
pub fn find_session_index_cleanup_blocking_processes() -> Vec<u32> {
    Vec::new()
}

#[cfg(windows)]
pub fn stop_launcher_processes() {
    let processes = crate::windows_integration::enumerate_processes();
    let killable = filter_killable_launcher_processes(
        processes.iter().map(|process| {
            (
                process.process_id,
                process.parent_process_id,
                process.exe_file.as_str(),
            )
        }),
        std::process::id(),
    );
    for process_id in killable {
        let _ = crate::windows_integration::terminate_process(process_id);
    }
}

#[cfg(target_os = "macos")]
pub fn stop_launcher_processes() {
    for process_id in find_launcher_processes() {
        let _ = terminate_macos_process(process_id);
    }
}

#[cfg(target_os = "linux")]
pub fn stop_launcher_processes() {
    for process_id in find_launcher_processes() {
        let _ = terminate_linux_process(process_id);
    }
}

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
pub fn stop_launcher_processes() {}

#[cfg(windows)]
pub fn stop_launcher_processes_and_wait() {
    let processes = crate::windows_integration::enumerate_processes();
    let killable = filter_killable_launcher_processes(
        processes.iter().map(|process| {
            (
                process.process_id,
                process.parent_process_id,
                process.exe_file.as_str(),
            )
        }),
        std::process::id(),
    );
    terminate_and_wait_for_exit(
        killable,
        RESTART_STOP_WAIT_TIMEOUT_MS,
        RESTART_STOP_WAIT_INTERVAL_MS,
    );
}

#[cfg(windows)]
pub struct LauncherExitSnapshot {
    processes: Vec<(u32, u64)>,
}

#[cfg(windows)]
impl LauncherExitSnapshot {
    pub fn capture() -> anyhow::Result<Self> {
        let processes = crate::windows_integration::enumerate_processes();
        let ids = filter_killable_launcher_processes(
            processes
                .iter()
                .map(|p| (p.process_id, p.parent_process_id, p.exe_file.as_str())),
            std::process::id(),
        );
        let mut captured = Vec::new();
        for pid in ids {
            if let Some(birth) = crate::windows_integration::process_birth_id(pid) {
                captured.push((pid, birth));
            } else {
                anyhow::bail!("Cannot verify launcher process identity: {pid}");
            }
        }
        Ok(Self {
            processes: captured,
        })
    }

    pub fn wait_for_exit_or_force(self, timeout: Duration) -> LauncherExitOutcome {
        let outcome = wait_for_launcher_exit_with(
            &self.processes,
            timeout,
            |pid| crate::windows_integration::process_birth_id(pid),
            std::time::Instant::now,
            |pid| {
                let _ = crate::windows_integration::terminate_process(pid);
            },
            |duration| std::thread::sleep(duration),
        );
        if !outcome.forced_process_ids.is_empty() {
            let _ = crate::diagnostic_log::append_diagnostic_log(
                "watcher.launcher_force_terminated",
                serde_json::json!({
                    "process_ids": outcome.forced_process_ids,
                    "timeout_ms": timeout.as_millis() as u64,
                    "still_running": outcome.still_running
                }),
            );
        }
        outcome
    }
}

/// 「等待旧启动器退出」的结果。
///
/// 旧实现超时后直接抛错，既不结束任何进程也不启动新实例，用户侧表现为
/// 「重启失败后没有任何可用实例，还要手工结束进程」（issue #2403）。
#[cfg(any(windows, test))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LauncherExitOutcome {
    /// 超时后被强制结束的启动器进程；旧启动器自行退出时为空。
    pub forced_process_ids: Vec<u32>,
    /// 强制结束后是否仍有残留启动器未退出。
    pub still_running: bool,
}

#[cfg(any(windows, test))]
impl LauncherExitOutcome {
    /// 旧启动器是否已确认全部退出（可以安全启动新实例）。
    pub fn is_clean(&self) -> bool {
        !self.still_running
    }
}

/// 等旧启动器退出的轮询间隔：起步 [`RESTART_STOP_WAIT_INTERVAL_MS`]，
/// 逐次翻倍到上限 [`LAUNCHER_WAIT_BACKOFF_MAX_MS`]。
#[cfg(any(windows, test))]
fn launcher_wait_interval_ms(attempt: u32) -> u64 {
    RESTART_STOP_WAIT_INTERVAL_MS
        .saturating_mul(1u64 << attempt.min(8))
        .min(LAUNCHER_WAIT_BACKOFF_MAX_MS)
}

/// 等待旧启动器退出；超时则强制结束残留实例。
///
/// 所有副作用（读进程身份、结束进程、取时间、休眠）都通过参数注入，
/// 便于在非 Windows 平台上用替代实现做单元测试。
#[cfg(any(windows, test))]
fn wait_for_launcher_exit_with(
    captured: &[(u32, u64)],
    timeout: Duration,
    mut birth_id: impl FnMut(u32) -> Option<u64>,
    mut now: impl FnMut() -> std::time::Instant,
    mut terminate: impl FnMut(u32),
    mut sleep: impl FnMut(Duration),
) -> LauncherExitOutcome {
    let start = now();
    let mut attempt: u32 = 0;

    // 阶段一：先给旧启动器自己退出的机会。带退避轮询，避免 10 秒里打满 CPU。
    loop {
        if launcher_incarnations_still_running(captured, &mut birth_id).is_empty() {
            return LauncherExitOutcome {
                forced_process_ids: Vec::new(),
                still_running: false,
            };
        }
        let waited = now().saturating_duration_since(start);
        if waited >= timeout {
            break;
        }
        let remaining_ms = timeout.saturating_sub(waited).as_millis().max(1) as u64;
        sleep(Duration::from_millis(
            launcher_wait_interval_ms(attempt).min(remaining_ms),
        ));
        attempt += 1;
    }

    // 阶段二：超时未退出，强制结束残留启动器。只结束「进程身份仍与快照一致」的
    // 实例——pid 可能已被系统回收给别的进程，身份复核是避免误杀的关键。
    let remaining = launcher_incarnations_still_running(captured, &mut birth_id);
    if remaining.is_empty() {
        // 恰好在超时边界上退出了，属于自行退出。
        return LauncherExitOutcome {
            forced_process_ids: Vec::new(),
            still_running: false,
        };
    }
    let mut forced_process_ids = Vec::new();
    for process_id in remaining {
        terminate(process_id);
        forced_process_ids.push(process_id);
    }

    // 阶段三：确认强制结束是否生效，仍有残留就如实上报，不再假装成功。
    let grace_start = now();
    loop {
        if launcher_incarnations_still_running(captured, &mut birth_id).is_empty() {
            return LauncherExitOutcome {
                forced_process_ids,
                still_running: false,
            };
        }
        if now().saturating_duration_since(grace_start)
            >= Duration::from_millis(LAUNCHER_FORCE_KILL_GRACE_MS)
        {
            return LauncherExitOutcome {
                forced_process_ids,
                still_running: true,
            };
        }
        sleep(Duration::from_millis(RESTART_STOP_WAIT_INTERVAL_MS));
    }
}

#[cfg(any(windows, test))]
fn launcher_incarnations_still_running(
    captured: &[(u32, u64)],
    mut birth_id: impl FnMut(u32) -> Option<u64>,
) -> Vec<u32> {
    captured
        .iter()
        .filter_map(|(pid, birth)| (birth_id(*pid) == Some(*birth)).then_some(*pid))
        .collect()
}

#[cfg(test)]
mod launcher_exit_tests {
    use super::{
        LAUNCHER_FORCE_KILL_GRACE_MS, LAUNCHER_WAIT_BACKOFF_MAX_MS, RESTART_STOP_WAIT_INTERVAL_MS,
        launcher_incarnations_still_running, launcher_wait_interval_ms,
        wait_for_launcher_exit_with,
    };
    use std::cell::{Cell, RefCell};
    use std::time::{Duration, Instant};

    #[test]
    fn only_the_captured_launcher_incarnation_is_waited_for() {
        let captured = [(10, 100), (20, 200), (30, 300)];
        let remaining = launcher_incarnations_still_running(&captured, |pid| match pid {
            10 => Some(100),
            20 => Some(999),
            _ => None,
        });
        assert_eq!(remaining, [10]);
    }

    #[test]
    fn launcher_wait_backoff_grows_then_plateaus() {
        assert_eq!(launcher_wait_interval_ms(0), RESTART_STOP_WAIT_INTERVAL_MS);
        assert_eq!(
            launcher_wait_interval_ms(1),
            RESTART_STOP_WAIT_INTERVAL_MS * 2
        );
        assert_eq!(
            launcher_wait_interval_ms(2),
            RESTART_STOP_WAIT_INTERVAL_MS * 4
        );
        // 退避必须封顶，否则长等待会睡过头。
        assert_eq!(launcher_wait_interval_ms(30), LAUNCHER_WAIT_BACKOFF_MAX_MS);
    }

    /// 旧启动器在超时前自行退出：不该强制结束任何进程。
    #[test]
    fn launcher_exiting_on_its_own_is_never_force_killed() {
        let clock = Cell::new(Instant::now());
        let terminated = RefCell::new(Vec::new());
        let captured = [(10, 100)];
        // 第一次查询已判定退出。
        let alive = Cell::new(false);

        let outcome = wait_for_launcher_exit_with(
            &captured,
            Duration::from_secs(10),
            |_| alive.get().then_some(100),
            || clock.get(),
            |pid| terminated.borrow_mut().push(pid),
            |duration| clock.set(clock.get() + duration),
        );

        assert_eq!(outcome.forced_process_ids, Vec::<u32>::new());
        assert!(outcome.is_clean());
        assert!(terminated.borrow().is_empty());
    }

    /// issue #2403：超时后必须强制结束残留启动器，并如实报告结果。
    #[test]
    fn stuck_launcher_is_force_killed_after_timeout() {
        let clock = Cell::new(Instant::now());
        let terminated = RefCell::new(Vec::new());
        let captured = [(10, 100), (20, 200)];
        // 两个实例在超时前都不肯退出，被强制结束后才消失。
        let killed = RefCell::new(Vec::new());

        let outcome = wait_for_launcher_exit_with(
            &captured,
            Duration::from_millis(500),
            |pid| match pid {
                10 if !killed.borrow().contains(&10) => Some(100),
                20 if !killed.borrow().contains(&20) => Some(200),
                _ => None,
            },
            || clock.get(),
            |pid| {
                terminated.borrow_mut().push(pid);
                killed.borrow_mut().push(pid);
            },
            |duration| clock.set(clock.get() + duration),
        );

        // 两个残留实例都被强制结束，且等待期间带退避而不是忙等。
        assert_eq!(terminated.borrow().as_slice(), &[10, 20]);
        assert_eq!(outcome.forced_process_ids, vec![10, 20]);
        assert!(outcome.is_clean());
    }

    /// 强制结束也失败时，必须如实上报 still_running，不能假装成功。
    #[test]
    fn force_kill_that_does_not_take_effect_reports_still_running() {
        let clock = Cell::new(Instant::now());
        let captured = [(10, 100)];
        let kill_attempts = Cell::new(0u32);

        let outcome = wait_for_launcher_exit_with(
            &captured,
            Duration::from_millis(500),
            |_| Some(100),
            || clock.get(),
            |_| kill_attempts.set(kill_attempts.get() + 1),
            |duration| clock.set(clock.get() + duration),
        );

        assert_eq!(kill_attempts.get(), 1);
        assert_eq!(outcome.forced_process_ids, vec![10]);
        assert!(outcome.still_running);
        assert!(!outcome.is_clean());
    }

    /// pid 已被系统回收给别的进程时，身份复核必须拦住误杀。
    #[test]
    fn recycled_pid_is_not_force_killed() {
        let clock = Cell::new(Instant::now());
        let terminated = RefCell::new(Vec::new());
        let captured = [(10, 100)];

        let outcome = wait_for_launcher_exit_with(
            &captured,
            Duration::from_millis(500),
            // 记录的 10 号实例已经不在，当前 10 号是别人。
            |_| Some(999),
            || clock.get(),
            |pid| terminated.borrow_mut().push(pid),
            |duration| clock.set(clock.get() + duration),
        );

        assert!(terminated.borrow().is_empty());
        assert_eq!(outcome.forced_process_ids, Vec::<u32>::new());
        assert!(outcome.is_clean());
    }

    /// 强制结束后的确认窗口有上限，不会无限等待。
    #[test]
    fn force_kill_confirmation_window_is_bounded() {
        let start = Instant::now();
        let clock = Cell::new(start);
        let captured = [(10, 100)];

        wait_for_launcher_exit_with(
            &captured,
            Duration::from_millis(500),
            |_| Some(100),
            || clock.get(),
            |_| {},
            |duration| clock.set(clock.get() + duration),
        );

        // 500ms 等待 + 2s 确认窗口，加上退避的整段开销；有上限即可，不能是无限循环。
        let elapsed = clock.get().saturating_duration_since(start);
        assert!(
            elapsed >= Duration::from_millis(500),
            "至少应等满传入的超时时间，实际 {elapsed:?}"
        );
        assert!(
            elapsed
                < Duration::from_millis(500)
                    + Duration::from_millis(LAUNCHER_FORCE_KILL_GRACE_MS)
                    + Duration::from_secs(1),
            "确认窗口必须封顶，实际 {elapsed:?}"
        );
    }
}

#[cfg(target_os = "macos")]
pub fn stop_launcher_processes_and_wait() {
    terminate_macos_processes_and_wait(
        find_launcher_processes(),
        || find_launcher_processes(),
        RESTART_STOP_WAIT_TIMEOUT_MS,
        RESTART_STOP_WAIT_INTERVAL_MS,
    );
}

#[cfg(target_os = "linux")]
pub fn stop_launcher_processes_and_wait() {
    terminate_linux_processes_and_wait(
        find_launcher_processes(),
        find_launcher_processes,
        RESTART_STOP_WAIT_TIMEOUT_MS,
        RESTART_STOP_WAIT_INTERVAL_MS,
    );
}

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
pub fn stop_launcher_processes_and_wait() {}

#[cfg(windows)]
pub fn stop_codex_processes() {
    for process_id in find_codex_processes() {
        let _ = crate::windows_integration::terminate_process(process_id);
    }
}

#[cfg(target_os = "macos")]
pub fn stop_codex_processes() {
    for process_id in find_codex_processes() {
        let _ = terminate_macos_process(process_id);
    }
}

#[cfg(target_os = "linux")]
pub fn stop_codex_processes() {
    for process_id in find_codex_processes() {
        let _ = terminate_linux_process(process_id);
    }
}

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
pub fn stop_codex_processes() {}

#[cfg(windows)]
pub fn stop_codex_processes_and_wait() {
    terminate_and_wait_for_exit(
        find_codex_processes(),
        RESTART_STOP_WAIT_TIMEOUT_MS,
        RESTART_STOP_WAIT_INTERVAL_MS,
    );
}

#[cfg(target_os = "macos")]
pub fn stop_codex_processes_and_wait() {
    terminate_macos_processes_and_wait(
        find_codex_processes(),
        || find_codex_processes(),
        RESTART_STOP_WAIT_TIMEOUT_MS,
        RESTART_STOP_WAIT_INTERVAL_MS,
    );
}

#[cfg(target_os = "linux")]
pub fn stop_codex_processes_and_wait() {
    terminate_linux_processes_and_wait(
        find_codex_processes(),
        find_codex_processes,
        RESTART_STOP_WAIT_TIMEOUT_MS,
        RESTART_STOP_WAIT_INTERVAL_MS,
    );
}

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
pub fn stop_codex_processes_and_wait() {}

#[cfg(target_os = "macos")]
pub fn find_codex_processes_for_debug_port(debug_port: u16) -> Vec<u32> {
    find_macos_codex_processes_for_debug_port(debug_port)
}

/// Windows：只认命令行里带该端口的实例，不再退化成「任意 Codex 在跑都算活」。
#[cfg(windows)]
pub fn find_codex_processes_for_debug_port(debug_port: u16) -> Vec<u32> {
    codex_instance_processes_for_debug_port(debug_port)
}

#[cfg(target_os = "linux")]
pub fn find_codex_processes_for_debug_port(debug_port: u16) -> Vec<u32> {
    find_linux_codex_desktop_main_processes(Some(debug_port))
        .into_iter()
        .map(|process| process.pid)
        .collect()
}

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
pub fn find_codex_processes_for_debug_port(_debug_port: u16) -> Vec<u32> {
    find_codex_processes()
}

/// Windows：返回确实属于该调试端口的 Codex 进程。
///
/// 供调用方在「结束 / 重启」前确认该端口还有活进程：同机多开时主 Codex 与各实例
/// 各带各的端口（见 `build_codex_arguments`），端口不同就是不同实例。
#[cfg(windows)]
pub fn codex_instance_processes_for_debug_port(debug_port: u16) -> Vec<u32> {
    let processes = crate::windows_integration::enumerate_processes();
    codex_process_ids_for_debug_port(
        find_codex_processes_from_snapshot(&processes),
        debug_port,
        crate::windows_integration::process_command_line,
    )
}

/// 端口过滤的纯逻辑：命令行读不到的候选进程直接排除。
///
/// 这里必须「宁漏不误」——调用方会据此结束进程，而退回「任意 Codex 都算」正是要
/// 修掉的 bug。平台调用（枚举进程、读 PEB 命令行）都通过参数注入，便于在非 Windows
/// 平台上用替身做单元测试。
#[cfg(any(windows, test))]
fn codex_process_ids_for_debug_port(
    candidates: impl IntoIterator<Item = u32>,
    debug_port: u16,
    mut command_line: impl FnMut(u32) -> Option<String>,
) -> Vec<u32> {
    let mut ids = candidates
        .into_iter()
        .filter(|process_id| {
            command_line(*process_id).is_some_and(|command_line| {
                debug_port_from_command_line(&command_line) == Some(debug_port)
            })
        })
        .collect::<Vec<_>>();
    ids.sort_unstable();
    ids.dedup();
    ids
}

/// 解析命令行里的 `--remote-debugging-port`，`=` 与空格两种写法都认。
///
/// 按整词解析而不是子串匹配：`--remote-debugging-port=9229` 不能被端口 922 命中。
pub(crate) fn debug_port_from_command_line(command_line: &str) -> Option<u16> {
    let mut tokens = command_line
        .split_whitespace()
        .map(|token| token.trim_matches('"'));
    while let Some(token) = tokens.next() {
        let Some(rest) = token.strip_prefix("--remote-debugging-port") else {
            continue;
        };
        let value = if rest.is_empty() {
            // `--remote-debugging-port 9229`：值在下一个参数里。
            match tokens.next() {
                Some(value) => value,
                None => continue,
            }
        } else {
            match rest.strip_prefix('=') {
                Some(value) => value,
                None => continue,
            }
        };
        if let Ok(port) = value.parse::<u16>() {
            return Some(port);
        }
    }
    None
}

/// 结束目标的选择逻辑：按端口匹配到的优先；一个都没匹配到且允许退回时才用全局集合。
///
/// 抽成纯函数是为了能在 macOS 上测「多开不允许退回、主实例允许退回」这条关键分支
/// （Windows 分支本身在本机不编译）。
#[cfg(any(windows, test))]
fn select_stop_targets(
    port_matched: Vec<u32>,
    all_codex: impl FnOnce() -> Vec<u32>,
    allow_global_fallback: bool,
) -> Vec<u32> {
    if port_matched.is_empty() && allow_global_fallback {
        return all_codex();
    }
    port_matched
}

#[cfg(target_os = "macos")]
pub fn stop_codex_processes_for_debug_port_and_wait(debug_port: u16) {
    terminate_macos_processes_and_wait(
        find_macos_codex_processes_for_debug_port(debug_port),
        || find_macos_codex_processes_for_debug_port(debug_port),
        RESTART_STOP_WAIT_TIMEOUT_MS,
        RESTART_STOP_WAIT_INTERVAL_MS,
    );
}

/// Windows：只结束该端口对应的实例，禁止退化成全局 `stop_codex_processes_and_wait()`。
///
/// 多开必须用这个语义：同机每个实例各带各的调试端口，按端口过滤才不会误杀。
#[cfg(windows)]
pub fn stop_codex_processes_for_debug_port_and_wait(debug_port: u16) {
    stop_codex_processes_for_debug_port_with_fallback(debug_port, false);
}

/// Windows：结束指定调试端口的 Codex，允许在「按端口一个都没匹配到」时退回全局结束。
///
/// `allow_global_fallback` 只给**单实例**（主 Codex）用：主实例走 AUMID 激活，
/// 激活出来的进程命令行未必带 `--remote-debugging-port`，而进程扫描读不到命令行时
/// 按端口过滤会返回空。若这里坚持只按端口，结果会是「一个都不杀 + 上层判定
/// 端口仍活着 → 硬失败」，重启 Codex 从此停不下来。
///
/// 多开**不要**打开这个开关，否则又会退化成「结束一个实例杀掉全部 Codex」。
#[cfg(windows)]
pub fn stop_codex_processes_for_debug_port_with_fallback(
    debug_port: u16,
    allow_global_fallback: bool,
) {
    let process_ids = select_stop_targets(
        codex_instance_processes_for_debug_port(debug_port),
        || find_codex_processes(),
        allow_global_fallback,
    );
    terminate_and_wait_for_exit(
        process_ids,
        RESTART_STOP_WAIT_TIMEOUT_MS,
        RESTART_STOP_WAIT_INTERVAL_MS,
    );
}

#[cfg(target_os = "linux")]
pub fn stop_codex_processes_for_debug_port_and_wait(debug_port: u16) {
    terminate_linux_processes_and_wait(
        find_codex_processes_for_debug_port(debug_port),
        || find_codex_processes_for_debug_port(debug_port),
        RESTART_STOP_WAIT_TIMEOUT_MS,
        RESTART_STOP_WAIT_INTERVAL_MS,
    );
}

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
pub fn stop_codex_processes_for_debug_port_and_wait(_debug_port: u16) {
    stop_codex_processes_and_wait();
}

#[cfg(test)]
mod select_stop_targets_tests {
    use super::select_stop_targets;

    // 多开：不允许退回全局，否则「结束一个实例」会杀掉全部 Codex（本次修的 P0）。
    #[test]
    fn multi_instance_stop_never_falls_back_to_all_codex_processes() {
        assert_eq!(
            select_stop_targets(vec![], || vec![1, 2, 3], false),
            Vec::<u32>::new()
        );
        assert_eq!(
            select_stop_targets(vec![7], || vec![1, 2, 3], false),
            vec![7]
        );
    }

    // 主实例：Windows 上走 AUMID 激活，命令行未必带调试端口，按端口可能一个都匹配不到；
    // 这时必须退回全局结束，否则「重启 Codex」会卡在「进程尚未退出」。
    #[test]
    fn main_instance_stop_falls_back_only_when_nothing_matched() {
        assert_eq!(
            select_stop_targets(vec![], || vec![1, 2, 3], true),
            vec![1, 2, 3]
        );
        assert_eq!(
            select_stop_targets(vec![7], || vec![1, 2, 3], true),
            vec![7]
        );
    }

    // 退回是惰性的：已匹配到进程时不应该再去枚举全局列表。
    #[test]
    fn fallback_enumeration_is_lazy() {
        let mut called = false;
        let _ = select_stop_targets(
            vec![7],
            || {
                called = true;
                vec![1]
            },
            true,
        );
        assert!(!called);
    }
}

#[cfg(test)]
mod codex_debug_port_filter_tests {
    use super::{codex_process_ids_for_debug_port, debug_port_from_command_line};

    /// 一个主实例（9229）、一个多开实例（9231）、一个读不到命令行的进程。
    fn command_line(process_id: u32) -> Option<String> {
        match process_id {
            10 => Some(
                r#""C:\Program Files\WindowsApps\OpenAI.ChatGPT-Desktop_1.0.0.0_x64__2p2nqsd0c76g0\app\Codex.exe" --remote-debugging-port=9229 --remote-allow-origins=http://127.0.0.1:9229"#
                    .to_string(),
            ),
            20 => Some(
                r#""C:\Program Files\WindowsApps\OpenAI.ChatGPT-Desktop_1.0.0.0_x64__2p2nqsd0c76g0\app\Codex.exe" --remote-debugging-port=9231"#
                    .to_string(),
            ),
            // 权限不足 / PID 已退出：读不到命令行。
            _ => None,
        }
    }

    /// 端口不同就是不同实例：多开实例（9231）不能被算进 9229 的判活结果，
    /// 反之亦然；否则「结束多开」会连带杀掉主 Codex。
    #[test]
    fn only_processes_carrying_the_port_belong_to_that_instance() {
        assert_eq!(
            codex_process_ids_for_debug_port([10, 20, 30], 9229, command_line),
            vec![10]
        );
        assert_eq!(
            codex_process_ids_for_debug_port([10, 20, 30], 9231, command_line),
            vec![20]
        );
    }

    /// 命令行读不到时宁可漏判，也不能退回「任意 Codex 在跑就算活」。
    #[test]
    fn unreadable_command_line_is_never_counted_as_a_live_instance() {
        assert!(
            codex_process_ids_for_debug_port([30], 9229, command_line).is_empty(),
            "读不到命令行的进程不能算该端口的实例"
        );
        assert!(
            codex_process_ids_for_debug_port([30, 31], 9229, |_| None).is_empty(),
            "一个候选都读不到时不能退化成全局判活"
        );
    }

    /// 端口必须整词比较：`922` 不能被 `--remote-debugging-port=9229` 命中。
    #[test]
    fn port_flag_is_parsed_as_a_whole_token() {
        assert_eq!(
            debug_port_from_command_line("Codex.exe --remote-debugging-port=9229"),
            Some(9229)
        );
        assert_eq!(
            debug_port_from_command_line("Codex.exe --remote-debugging-port 9229"),
            Some(9229)
        );
        assert_eq!(
            debug_port_from_command_line(r#"Codex.exe "--remote-debugging-port=9231""#),
            Some(9231)
        );
        // `--remote-allow-origins` 里的端口不是调试端口，但同一命令行里的调试端口要认。
        assert_eq!(
            debug_port_from_command_line(
                "--remote-allow-origins=http://127.0.0.1:9229 --remote-debugging-port=9231"
            ),
            Some(9231)
        );
        assert_eq!(
            debug_port_from_command_line("--remote-debugging-port"),
            None
        );
        assert_eq!(
            debug_port_from_command_line("--remote-debugging-port=70000"),
            None
        );
        assert_eq!(
            debug_port_from_command_line("--remote-debugging-port=abc"),
            None
        );
        assert_eq!(
            debug_port_from_command_line("Codex.exe --force_high_performance_gpu"),
            None
        );
        assert!(codex_process_ids_for_debug_port([10, 20], 922, command_line).is_empty());
    }
}

#[cfg(target_os = "macos")]
fn terminate_macos_processes_and_wait<F>(
    process_ids: Vec<u32>,
    mut find_processes: F,
    timeout_ms: u64,
    interval_ms: u64,
) where
    F: FnMut() -> Vec<u32>,
{
    if process_ids.is_empty() {
        return;
    }
    for process_id in &process_ids {
        let _ = terminate_macos_process(*process_id);
    }
    let deadline = std::time::Instant::now() + Duration::from_millis(timeout_ms);
    loop {
        let remaining = process_ids_still_running(&process_ids, find_processes());
        if remaining.is_empty() || std::time::Instant::now() >= deadline {
            if !remaining.is_empty() {
                let _ = crate::diagnostic_log::append_diagnostic_log(
                    "watcher.stop_wait_timeout",
                    serde_json::json!({
                        "remaining_process_ids": remaining,
                        "timeout_ms": timeout_ms,
                        "platform": "macos"
                    }),
                );
            }
            break;
        }
        std::thread::sleep(Duration::from_millis(interval_ms));
    }
}

#[cfg(target_os = "macos")]
fn terminate_macos_process(process_id: u32) -> std::io::Result<()> {
    Command::new("kill")
        .arg(process_id.to_string())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|_| ())
}

#[cfg(target_os = "macos")]
fn find_launcher_processes() -> Vec<u32> {
    let current_process_id = std::process::id();
    let mut process_ids = macos_launcher_process_names()
        .into_iter()
        .flat_map(|process_name| {
            std::process::Command::new("pgrep")
                .args(["-x", process_name])
                .output()
                .ok()
                .into_iter()
                .flat_map(|output| {
                    String::from_utf8_lossy(&output.stdout)
                        .lines()
                        .filter_map(|value| value.trim().parse::<u32>().ok())
                        .collect::<Vec<_>>()
                })
                .collect::<Vec<_>>()
        })
        .filter(|process_id| *process_id != current_process_id)
        .collect::<Vec<_>>();
    process_ids.sort_unstable();
    process_ids.dedup();
    process_ids
}

#[cfg(target_os = "linux")]
fn terminate_linux_process(process_id: u32) -> std::io::Result<()> {
    Command::new("kill")
        .arg("-15")
        .arg(process_id.to_string())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|_| ())
}

#[cfg(target_os = "linux")]
fn terminate_linux_processes_and_wait<F>(
    process_ids: Vec<u32>,
    mut find_processes: F,
    timeout_ms: u64,
    interval_ms: u64,
) where
    F: FnMut() -> Vec<u32>,
{
    if process_ids.is_empty() {
        return;
    }
    for process_id in &process_ids {
        let _ = terminate_linux_process(*process_id);
    }
    let deadline = std::time::Instant::now() + Duration::from_millis(timeout_ms);
    loop {
        let remaining = process_ids_still_running(&process_ids, find_processes());
        if remaining.is_empty() || std::time::Instant::now() >= deadline {
            if !remaining.is_empty() {
                for process_id in &remaining {
                    #[cfg(target_os = "linux")]
                    let _ = Command::new("kill")
                        .arg("-9")
                        .arg(process_id.to_string())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status();
                }
                let _ = crate::diagnostic_log::append_diagnostic_log(
                    "watcher.stop_wait_timeout",
                    serde_json::json!({
                        "remaining_process_ids": remaining,
                        "timeout_ms": timeout_ms,
                        "platform": "linux"
                    }),
                );
            }
            break;
        }
        std::thread::sleep(Duration::from_millis(interval_ms));
    }
}

#[cfg(target_os = "linux")]
fn find_launcher_processes() -> Vec<u32> {
    let current_process_id = std::process::id();
    let uid = current_uid();
    let mut process_ids = linux_launcher_process_names()
        .into_iter()
        .flat_map(|process_name| {
            std::process::Command::new("pgrep")
                .args(["-u", &uid.to_string(), "-x", process_name])
                .output()
                .ok()
                .into_iter()
                .flat_map(|output| {
                    String::from_utf8_lossy(&output.stdout)
                        .lines()
                        .filter_map(|value| value.trim().parse::<u32>().ok())
                        .collect::<Vec<_>>()
                })
                .collect::<Vec<_>>()
        })
        .filter(|process_id| *process_id != current_process_id)
        .collect::<Vec<_>>();
    process_ids.sort_unstable();
    process_ids.dedup();
    process_ids
}

#[cfg(target_os = "macos")]
pub(crate) fn find_macos_codex_processes_for_debug_port(debug_port: u16) -> Vec<u32> {
    let Ok(output) = std::process::Command::new("ps")
        .args(["-axo", "pid=,args="])
        .output()
    else {
        return Vec::new();
    };
    macos_codex_process_ids_for_debug_port(
        String::from_utf8_lossy(&output.stdout).lines(),
        debug_port,
    )
}

#[cfg(target_os = "macos")]
fn macos_codex_process_ids_for_debug_port<'a>(
    process_lines: impl IntoIterator<Item = &'a str>,
    debug_port: u16,
) -> Vec<u32> {
    let mut ids = process_lines
        .into_iter()
        .filter_map(|line| {
            let trimmed = line.trim_start();
            let (pid, args) = trimmed.split_once(char::is_whitespace)?;
            let process_id = pid.parse::<u32>().ok()?;
            let is_desktop_main = is_macos_codex_desktop_main(args);
            (is_desktop_main && debug_port_from_command_line(args) == Some(debug_port))
                .then_some(process_id)
        })
        .collect::<Vec<_>>();
    ids.sort_unstable();
    ids.dedup();
    ids
}

/// macOS：没带任何 `--remote-debugging-port` 的官方 App 主进程，
/// 即从 Dock / Finder / Spotlight 外部启动的 Codex。
#[cfg(target_os = "macos")]
pub fn find_macos_codex_processes_without_debug_port() -> Vec<u32> {
    let Ok(output) = std::process::Command::new("ps")
        .args(["-axo", "pid=,args="])
        .output()
    else {
        return Vec::new();
    };
    macos_codex_process_ids_without_debug_port_with(
        String::from_utf8_lossy(&output.stdout).lines(),
        read_macos_bundle_identifier,
    )
}

/// 外部启动的判据：主进程参数里没有调试端口。Codex++ 拉起的主实例和多开实例
/// 都带各自的端口，不会落进这个集合，按它结束不会误杀多开。
#[cfg(target_os = "macos")]
fn macos_codex_process_ids_without_debug_port_with<'a>(
    process_lines: impl IntoIterator<Item = &'a str>,
    bundle_identifier: impl Fn(&Path) -> Option<String>,
) -> Vec<u32> {
    macos_codex_process_ids_with(
        process_lines
            .into_iter()
            .filter(|line| !line.contains("--remote-debugging-port")
                && !line.contains("--user-data-dir") && !line.contains(" --type")),
        bundle_identifier,
    )
}

#[cfg(any(target_os = "macos", test))]
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct MacosMainProcess {
    pub pid: u32,
    pub birth_micros: u64,
    pub debug_port: Option<u16>,
    pub compat_spki: Option<String>,
    user_data_dir: Option<PathBuf>,
}

#[cfg(any(target_os = "macos", test))]
impl MacosMainProcess {
    /// CDP 可用却无法证实监听者时，不能据此复用或重启当前进程。
    pub(crate) fn owns_debug_listener(
        &self,
        requested: u16,
        available: impl FnOnce(u16) -> bool,
        owner: impl FnOnce(u16) -> Option<(u32, u64)>,
    ) -> anyhow::Result<bool> {
        let Some(port) = self.debug_port else {
            return Ok(false);
        };
        anyhow::ensure!(port == requested, "Codex 主实例调试端口已变化，已取消重启");
        if !available(port) {
            return Ok(false);
        }
        anyhow::ensure!(
            owner(port) == Some((self.pid, self.birth_micros)),
            "无法确认 Codex 主实例调试端口的归属，已取消重启"
        );
        Ok(true)
    }
}

#[cfg(any(target_os = "macos", target_os = "linux", test))]
fn desktop_argument<'a>(args: &'a [String], name: &str) -> anyhow::Result<Option<&'a str>> {
    let mut found = None;
    for (index, arg) in args.iter().enumerate() {
        let value = if arg == name {
            args.get(index + 1).map(String::as_str).unwrap_or_default()
        } else if let Some(value) = arg.strip_prefix(name).and_then(|rest| rest.strip_prefix('=')) {
            value
        } else {
            continue;
        };
        anyhow::ensure!(
            found.is_none() && !value.is_empty() && !value.starts_with("--"),
            "无法确认 Codex 启动参数 {name}"
        );
        found = Some(value);
    }
    Ok(found)
}

#[cfg(any(target_os = "macos", target_os = "linux", test))]
fn desktop_user_data_dir(args: &[String]) -> anyhow::Result<Option<PathBuf>> {
    let Some(value) = desktop_argument(args, "--user-data-dir")? else {
        return Ok(None);
    };
    let path = Path::new(value);
    anyhow::ensure!(path.is_absolute(), "无法确认 Codex 数据目录");
    match path.canonicalize() {
        Ok(path) => Ok(Some(path)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Some(path.to_owned())),
        Err(error) => Err(error.into()),
    }
}

#[cfg(any(target_os = "macos", test))]
fn macos_main_from_arguments(
    pid: u32,
    birth_micros: u64,
    args: &[String],
    expected_user_data: Option<&Path>,
) -> anyhow::Result<Option<MacosMainProcess>> {
    if args
        .iter()
        .any(|arg| arg == "--type" || arg.starts_with("--type="))
    {
        return Ok(None);
    }
    let user_data_dir = desktop_user_data_dir(args)?;
    if user_data_dir.as_deref() != expected_user_data {
        return Ok(None);
    }
    let debug_port = desktop_argument(args, "--remote-debugging-port")?
        .map(str::parse::<u16>)
        .transpose()?;
    anyhow::ensure!(debug_port != Some(0), "无法确认 Codex 调试端口");
    let compat_spki = desktop_argument(args, "--ignore-certificate-errors-spki-list")?.map(str::to_owned);
    Ok(Some(MacosMainProcess {
        pid,
        birth_micros,
        debug_port,
        compat_spki,
        user_data_dir,
    }))
}

/// 按当前用户、实际可执行文件和原始 argv 选择唯一主实例。隔离实例与主实例使用同一 .app。
#[cfg(target_os = "macos")]
pub(crate) fn macos_main_process(
    app_dir: &Path,
    extra_args: &[String],
) -> anyhow::Result<Option<MacosMainProcess>> {
    let executable = crate::app_paths::build_codex_executable(app_dir).canonicalize()?;
    let expected = desktop_user_data_dir(extra_args)?;
    let mut main = None;
    for pid in crate::multi_worker::macos_process_ids_for_image(&executable)? {
        let Some(info) = macos_process_identity(pid)? else {
            continue;
        };
        let arguments = crate::multi_worker::macos_process_arguments(pid)?;
        anyhow::ensure!(
            arguments.first().is_some_and(|image| Path::new(image)
                .canonicalize()
                .is_ok_and(|path| path == executable)),
            "无法确认 Codex 主程序路径"
        );
        let Some(candidate) =
            macos_main_from_arguments(pid, info.birth_micros, &arguments[1..], expected.as_deref())?
        else {
            continue;
        };
        anyhow::ensure!(
            macos_process_identity(pid)?
                .is_some_and(|current| current.birth_micros == candidate.birth_micros),
            "核验期间 Codex 进程已更换"
        );
        anyhow::ensure!(main.is_none(), "多个 Codex 进程使用同一数据目录，无法确认主实例");
        main = Some(candidate);
    }
    Ok(main)
}

#[cfg(target_os = "macos")]
impl MacosMainProcess {
    pub(crate) fn request_quit(&self, app_dir: &Path, args: &[String]) -> anyhow::Result<()> {
        anyhow::ensure!(
            macos_main_process(app_dir, args)?.as_ref() == Some(self),
            "Codex 主实例已更换，已取消退出"
        );
        anyhow::ensure!(
            quit_macos_application(self.pid, self.birth_micros),
            "无法请求 Codex 主实例退出"
        );
        Ok(())
    }

    pub(crate) fn exited(&self) -> anyhow::Result<bool> {
        Ok(macos_process_identity(self.pid)?.is_none_or(|info| info.birth_micros != self.birth_micros))
    }
}

#[cfg(any(target_os = "linux", target_os = "macos", test))]
fn check_main_data_dir(data: Option<&Path>, excluded: &[PathBuf]) -> anyhow::Result<()> {
    if let Some(data) = data {
        anyhow::ensure!(
            !excluded.iter().any(|root| {
                data.starts_with(root) || root.canonicalize().is_ok_and(|root| data.starts_with(root))
            }),
            "所选数据目录属于多开实例，已取消退出"
        );
    }
    Ok(())
}

#[cfg(any(target_os = "linux", test))]
fn linux_main_arguments_match(
    args: &[String],
    debug_port: u16,
    expected_user_data: Option<&Path>,
) -> anyhow::Result<bool> {
    if args.iter().any(|arg| arg == "--type" || arg.starts_with("--type=")) {
        return Ok(false);
    }
    // 端口可被多开复用。没有显式主目录时，只能选择未传数据目录的进程。
    if desktop_user_data_dir(args)?.as_deref() != expected_user_data {
        return Ok(false);
    }
    let port = desktop_argument(args, "--remote-debugging-port")?
        .map(str::parse::<u16>)
        .transpose()?;
    Ok(port == Some(debug_port) && debug_port != 0)
}

#[cfg(target_os = "linux")]
fn linux_main_process(
    executable: &Path,
    debug_port: u16,
    expected_user_data: Option<&Path>,
) -> anyhow::Result<Option<(u32, u64)>> {
    use crate::multi_worker::{linux_process_arguments, linux_process_lifetime};
    use std::os::unix::fs::MetadataExt;

    let uid = current_uid();
    let mut main = None;
    for entry in std::fs::read_dir("/proc")? {
        let entry = entry?;
        let Some(pid) = entry.file_name().to_str().and_then(|name| name.parse::<u32>().ok()) else {
            continue;
        };
        let metadata = match entry.metadata() {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        if metadata.uid() != uid {
            continue;
        }
        let image = match std::fs::read_link(entry.path().join("exe")) {
            Ok(image) => image,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            // 其它不可调试的同用户进程不应阻止退出，目标身份不明时由上层核对托管会话。
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => continue,
            Err(error) => return Err(error.into()),
        };
        if image != executable {
            continue;
        }
        let Some((birth, false)) = linux_process_lifetime(pid)? else {
            continue;
        };
        let arguments = linux_process_arguments(pid)?;
        anyhow::ensure!(!arguments.is_empty(), "无法确认 Codex 启动参数");
        if !linux_main_arguments_match(&arguments[1..], debug_port, expected_user_data)? {
            continue;
        }
        anyhow::ensure!(
            linux_process_lifetime(pid)? == Some((birth, false))
                && std::fs::read_link(entry.path().join("exe"))? == executable,
            "核验期间 Codex 进程已更换"
        );
        anyhow::ensure!(main.is_none(), "多个 Codex 进程使用同一数据目录，无法确认主实例");
        main = Some((pid, birth));
    }
    Ok(main)
}

#[cfg(any(target_os = "linux", test))]
fn stop_linux_main_with(
    mut alive: impl FnMut() -> anyhow::Result<bool>,
    mut send_signal: impl FnMut(bool) -> anyhow::Result<()>,
    graceful: Duration,
    forced: Duration,
) -> anyhow::Result<()> {
    for (force, timeout) in [(false, graceful), (true, forced)] {
        if !alive()? {
            return Ok(());
        }
        if let Err(error) = send_signal(force) {
            return if alive()? { Err(error) } else { Ok(()) };
        }
        let deadline = std::time::Instant::now() + timeout;
        while alive()? {
            if std::time::Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(RESTART_STOP_WAIT_INTERVAL_MS));
        }
    }
    anyhow::ensure!(!alive()?, "Codex 进程尚未退出");
    Ok(())
}

#[cfg(target_os = "linux")]
pub fn stop_main_codex_processes_and_wait(
    app_dir: &Path,
    debug_port: u16,
    extra_args: &[String],
    excluded_user_data_roots: &[PathBuf],
) -> anyhow::Result<usize> {
    let executable = crate::app_paths::build_codex_executable(app_dir).canonicalize()?;
    let expected = desktop_user_data_dir(extra_args)?;
    check_main_data_dir(expected.as_deref(), excluded_user_data_roots)?;
    let find = || linux_main_process(&executable, debug_port, expected.as_deref());
    let Some((pid, birth)) = find()? else {
        return Ok(0);
    };
    stop_linux_main_with(
        || Ok(crate::multi_worker::linux_process_lifetime(pid)? == Some((birth, false))),
        |force| {
            anyhow::ensure!(find()? == Some((pid, birth)), "Codex 主实例已更换，已取消退出");
            let status = Command::new("kill")
                .arg(if force { "-9" } else { "-15" })
                .arg(pid.to_string())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()?;
            anyhow::ensure!(status.success(), "无法请求 Codex 主实例退出");
            Ok(())
        },
        Duration::from_millis(RESTART_STOP_WAIT_TIMEOUT_MS),
        Duration::from_millis(LAUNCHER_FORCE_KILL_GRACE_MS),
    )?;
    anyhow::ensure!(find()?.is_none(), "Codex 主实例已经重开，已停止重启");
    Ok(1)
}

/// 管理器停止和重启共用。只允许已选中的主实例退出，端口相同的多开进程也不属于主实例。
#[cfg(target_os = "macos")]
pub fn stop_main_codex_processes_and_wait(
    app_dir: &Path,
    debug_port: u16,
    extra_args: &[String],
    excluded_user_data_roots: &[PathBuf],
) -> anyhow::Result<usize> {
    let Some(main) = macos_main_process(app_dir, extra_args)? else {
        return Ok(0);
    };
    check_main_data_dir(main.user_data_dir.as_deref(), excluded_user_data_roots)?;
    anyhow::ensure!(
        main.debug_port.is_none_or(|port| port == debug_port),
        "Codex 主实例调试端口已变化，已取消退出"
    );
    main.request_quit(app_dir, extra_args)?;
    let deadline = std::time::Instant::now() + Duration::from_millis(RESTART_STOP_WAIT_TIMEOUT_MS);
    while !main.exited()? {
        anyhow::ensure!(std::time::Instant::now() < deadline, "Codex 进程尚未退出");
        std::thread::sleep(Duration::from_millis(RESTART_STOP_WAIT_INTERVAL_MS));
    }
    anyhow::ensure!(
        macos_main_process(app_dir, extra_args)?.is_none(),
        "Codex 主实例已经重开，已停止重启"
    );
    Ok(1)
}

#[cfg(target_os = "macos")]
fn macos_codex_process_ids<'a>(process_lines: impl IntoIterator<Item = &'a str>) -> Vec<u32> {
    macos_codex_process_ids_with(process_lines, read_macos_bundle_identifier)
}

#[cfg(target_os = "macos")]
fn macos_codex_process_ids_with<'a>(
    process_lines: impl IntoIterator<Item = &'a str>,
    bundle_identifier: impl Fn(&Path) -> Option<String>,
) -> Vec<u32> {
    let mut ids = process_lines
        .into_iter()
        .filter_map(|line| {
            let trimmed = line.trim_start();
            let (pid, args) = trimmed.split_once(char::is_whitespace)?;
            let process_id = pid.parse::<u32>().ok()?;
            is_macos_codex_desktop_main_with(args, &bundle_identifier).then_some(process_id)
        })
        .collect::<Vec<_>>();
    ids.sort_unstable();
    ids.dedup();
    ids
}

#[cfg(target_os = "macos")]
fn is_macos_codex_desktop_main(args: &str) -> bool {
    is_macos_codex_desktop_main_with(args, read_macos_bundle_identifier)
}

/// 读 `.app` 内 `Contents/Info.plist` 的 `CFBundleIdentifier`。
///
/// `app_paths` 里同名函数是私有的，跨模块用不了；这里保留一份等价的局部实现。
/// 只解析文本 plist：macOS 上 OpenAI 官方 App 都是 XML plist，若遇到二进制 plist
/// （以 `bplist00` 开头）会读不到标识符，此时退回到可执行名判据，不会更宽松。
#[cfg(target_os = "macos")]
fn read_macos_bundle_identifier(app_dir: &Path) -> Option<String> {
    let plist = std::fs::read_to_string(app_dir.join("Contents").join("Info.plist")).ok()?;
    plist_string_value(&plist, "CFBundleIdentifier")
}

/// 从 plist 文本里抠出某个 key 对应的首个 `<string>` 值。
#[cfg(any(target_os = "macos", test))]
fn plist_string_value(plist: &str, key: &str) -> Option<String> {
    let (_, after_key) = plist.split_once(&format!("<key>{key}</key>"))?;
    let (_, after_open) = after_key.split_once("<string>")?;
    let (value, _) = after_open.split_once("</string>")?;
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_string())
}

/// ChatGPT 桌面版的正式 bundle id；`Codex Dev` 等衍生构建使用其点分子标识符。
#[cfg(any(target_os = "macos", test))]
const MACOS_CODEX_BUNDLE_IDENTIFIER: &str = "com.openai.codex";

/// bundle id 是否指向 Codex 桌面应用。用点分子标识符判定，避免把
/// `com.openai.chat`（ChatGPT Classic）、`com.openai.chatgpt` 这类同名可执行
/// 文件的产品误判成 Codex（issue #2222）。
#[cfg(any(target_os = "macos", test))]
fn is_macos_codex_bundle_identifier(identifier: &str) -> bool {
    identifier == MACOS_CODEX_BUNDLE_IDENTIFIER
        || identifier
            .strip_prefix(MACOS_CODEX_BUNDLE_IDENTIFIER)
            .is_some_and(|suffix| suffix.starts_with('.'))
}

#[cfg(any(target_os = "macos", test))]
fn is_macos_codex_desktop_main_with(
    args: &str,
    bundle_identifier: impl Fn(&Path) -> Option<String>,
) -> bool {
    let args = args.trim_start();
    if !args.starts_with('/') || args.contains("/Helpers/") {
        return false;
    }

    let executable_end = args.find(" -").unwrap_or(args.len());
    let executable = args[..executable_end].trim_end();
    // 包内 CLI / 工具都在 Contents/Resources 下：`CodexCLI.app` 的 bundle id 是
    // `com.openai.codex.cli`，会被下面的 bundle id 判据当成桌面主进程；它常驻的
    // `codex app-server` 不带调试端口，曾让「未挂载」误报。
    if executable.contains("/Contents/Resources/") {
        return false;
    }
    let Some((app_dir, executable_name)) = executable.rsplit_once(".app/Contents/MacOS/") else {
        return false;
    };
    let app_dir = format!("{app_dir}.app");

    // 一级判据：`.app` 的 bundle id。读得到就以此为准——`ChatGPT.app`（Codex 桌面版）
    // 与 `ChatGPT Classic.app` 的主可执行文件都叫 `ChatGPT`，只有 bundle id 能区分。
    if let Some(identifier) = bundle_identifier(Path::new(&app_dir)) {
        return is_macos_codex_bundle_identifier(&identifier);
    }

    // 二级判据：读不到 bundle id 时才退回可执行名。
    matches!(
        executable_name,
        "Codex" | "Codex Dev" | "ChatGPT" | "ChatGPT Dev"
    )
}

#[cfg(windows)]
fn terminate_and_wait_for_exit(process_ids: Vec<u32>, timeout_ms: u64, interval_ms: u64) {
    if process_ids.is_empty() {
        return;
    }
    for process_id in &process_ids {
        let _ = crate::windows_integration::terminate_process(*process_id);
    }
    let remaining = wait_for_processes_to_exit(&process_ids, timeout_ms, interval_ms);
    if !remaining.is_empty() {
        let _ = crate::diagnostic_log::append_diagnostic_log(
            "watcher.stop_wait_timeout",
            serde_json::json!({
                "remaining_process_ids": remaining,
                "timeout_ms": timeout_ms
            }),
        );
    }
}

/// 轮询等待指定进程全部退出，返回超时后仍在运行的 PID（全部退出时为空）。
#[cfg(windows)]
pub(crate) fn wait_for_processes_to_exit(
    process_ids: &[u32],
    timeout_ms: u64,
    interval_ms: u64,
) -> Vec<u32> {
    let deadline = std::time::Instant::now() + Duration::from_millis(timeout_ms);
    loop {
        let running_process_ids = crate::windows_integration::enumerate_processes()
            .into_iter()
            .map(|process| process.process_id);
        let remaining = process_ids_still_running(process_ids, running_process_ids);
        if remaining.is_empty() || std::time::Instant::now() >= deadline {
            return remaining;
        }
        std::thread::sleep(Duration::from_millis(interval_ms));
    }
}

#[cfg(windows)]
fn create_startup_shortcut(launcher_path: &Path, arguments: &str) -> anyhow::Result<()> {
    let Some(shortcut_path) = startup_shortcut_path() else {
        anyhow::bail!("无法定位 Windows 启动目录")
    };
    crate::windows_integration::create_shortcut(&crate::windows_integration::ShortcutSpec {
        path: shortcut_path,
        target: launcher_path.to_path_buf(),
        arguments: arguments.to_string(),
        working_directory: launcher_path.parent().map(Path::to_path_buf),
        description: "打开 Codex++ 界面".to_string(),
        icon: None,
        show_minimized: false,
    })
}

#[cfg(target_os = "linux")]
fn spawn_launcher(launcher_path: &Path, debug_port: u16) {
    let command = build_spawn_launcher_command(&launcher_path.to_string_lossy(), debug_port);
    if let Some((exe, args)) = command.split_first() {
        let _ = Command::new(exe)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
    }
}

#[cfg(windows)]
fn spawn_launcher(launcher_path: &Path, debug_port: u16) {
    let command = build_spawn_launcher_command(&launcher_path.to_string_lossy(), debug_port);
    if let Some((exe, args)) = command.split_first() {
        let mut command = Command::new(exe);
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        use std::os::windows::process::CommandExt;
        command.creation_flags(crate::windows_integration::CREATE_NO_WINDOW);
        let _ = command.spawn();
    }
}

#[cfg(windows)]
fn startup_shortcut_path() -> Option<PathBuf> {
    std::env::var_os("APPDATA").map(|appdata| {
        PathBuf::from(appdata)
            .join("Microsoft")
            .join("Windows")
            .join("Start Menu")
            .join("Programs")
            .join("Startup")
            .join(WATCHER_STARTUP_SHORTCUT_NAME)
    })
}
