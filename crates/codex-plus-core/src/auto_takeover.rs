//! 「自动接管官方 App」的判据与状态机。
//!
//! 背景：Codex++ 原本只有「管理工具点启动」一条接管入口。用户自己双击 / `open -a`
//! 启动官方 App 时，App 不带 `--remote-debugging-port`，Codex++ 接不上去。
//! 本模块只负责**判断该不该动作**——纯逻辑、无 IO、无平台依赖，便于跨平台单测；
//! 真正的探测（`ps`/`osascript`）与退出在 `launcher` 里，触发源在管理器进程。
//!
//! 设计约束（来自对既有链路的实测，改动前请先读 `docs/plans/2026-10-13-官方App自动接管-design.md`）：
//!
//! 1. **宽限期**：`open` 返回后到页面可注入之间有 2.5~3.4 秒空窗，期间
//!    `cdp::endpoint_available` 为假。没有宽限期就会把「自己刚拉起的实例」判成
//!    「用户裸启动的实例」，进而自杀式重启，形成 quit 风暴。
//! 2. **会话归属**：launcher 被当库链进管理器进程，`launcher_guard_port()` 的锁在
//!    同一进程内自证无效，只能读 launcher 的内存态快照。
//! 3. **降级态**：注入失败会写 `running_degraded` 且不启 watchdog，再点启动也只走
//!    activate 不重注入。这种状态必须显式暴露，不能显示成「已接管」。
//! 4. **多开**：`osascript quit` 按应用名发事件，会把用户正在用的多开实例一起退出，
//!    必须先跳过。
//! 5. **平台**：macOS、Linux、Windows 支持，其它平台一律 `Skip`。Windows 自动接管只向
//!    核验过的主窗口请求正常退出，不按 PID 强停进程树或清理子进程。

use std::path::Path;
use std::time::Duration;

/// 宽限期：距我们上次发起启动不足这么久，不判定「需要接管」。
pub const TAKEOVER_GRACE_MS: u64 = 10_000;
/// 睡眠/唤醒后的 CDP 恢复宽限。
pub const WAKE_GRACE_MS: u64 = 30_000;
/// 活跃探针间隔。
pub const PROBE_INTERVAL_ACTIVE_MS: u64 = 2_000;
/// 判定「需要接管」前，CDP 要连续探测失败这么多次。
pub const CDP_MISS_CONFIRMATIONS: u32 = 3;
/// App 长时间未出现后的探针间隔（降频，避免白烧 CPU）。
pub const PROBE_INTERVAL_IDLE_MS: u64 = 10_000;
/// 进入降频前，「App 未出现」需要持续多久。
pub const IDLE_BEFORE_SLOWDOWN_MS: u64 = 60_000;
/// 失败退避上限。
pub const BACKOFF_CAP_MS: u64 = 30 * 60 * 1000;
/// 滑动窗口长度与窗口内允许的重启次数上限（唯一的防风暴闸门）。
pub const RESTART_WINDOW_MS: u64 = 60 * 60 * 1000;
pub const MAX_RESTARTS_PER_WINDOW: usize = 6;

/// 一个 App 实例的代际键。`lstart` 用来防 PID 复用与换代误伤。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct InstanceKey {
    pub pid: u32,
    pub lstart: String,
}

impl InstanceKey {
    pub fn new(pid: u32, lstart: impl Into<String>) -> Self {
        Self {
            pid,
            lstart: lstart.into(),
        }
    }

    /// 旧版 Windows 的秒级创建时间只用于延续「本次不接管」，绝不用于授权退出。
    pub fn matches_pause(&self, paused: &Self) -> bool {
        #[cfg(windows)]
        use crate::windows_integration::process_started_at_secs_from_birth_id;
        #[cfg(windows)]
        if self.pid == paused.pid
            && let Ok(birth) = self.lstart.parse::<u64>()
            && let Some(seconds) = process_started_at_secs_from_birth_id(birth)
            && seconds.to_string() == paused.lstart
        {
            return true;
        }
        self == paused
    }

    /// 落盘用的稳定串（跳过标记按这个比对）。
    pub fn storage_key(&self) -> String {
        format!("{}|{}", self.pid, self.lstart)
    }
}

/// 官方 App 主进程的探测结果。**三态**：探测失败不能当成「没在运行」——
/// `is_macos_app_running` 原先就是把两者压成 false，导致退出等待误判「已退出」。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppProbe {
    Running(InstanceKey),
    NotRunning,
    Unknown,
}

impl Default for AppProbe {
    /// 默认是「未知」而不是「没在运行」：判据在未知时必须保守。
    fn default() -> Self {
        Self::Unknown
    }
}

/// launcher 会话的内存态快照（由 `codex_plus_launcher::session_snapshot` 提供）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionSnapshot {
    /// 本进程当前是否有 launcher 会话。
    pub owned: bool,
    /// 会话是否已 ready（注入流程走完）。
    pub ready: bool,
    /// `latest-status.json` 的 status（`running` / `running_degraded` / …）。
    pub status: Option<String>,
    pub debug_port: Option<u16>,
    pub started_at_ms: Option<u64>,
}

impl SessionSnapshot {
    pub fn is_degraded(&self) -> bool {
        self.owned && self.status.as_deref() == Some("running_degraded")
    }

    pub fn is_running(&self) -> bool {
        self.owned && self.status.as_deref() == Some("running")
    }
}

/// 「疑似有人在用」时的策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActivePolicy {
    /// 疑似有人在用就先不动，等下一轮或用户手动触发（默认）。
    Defer,
    /// 不判断，直接按判据接管。
    Immediate,
}

impl ActivePolicy {
    pub fn parse(value: &str) -> Self {
        match value.trim() {
            "immediate" => Self::Immediate,
            _ => Self::Defer,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Defer => "defer",
            Self::Immediate => "immediate",
        }
    }
}

impl Default for ActivePolicy {
    fn default() -> Self {
        Self::Defer
    }
}

/// 除「当前实例」之外，是否还有同一个 App 的主进程在跑（多开实例）。
///
/// `current_pid` 是正在评估的那个主进程（`AppProbe::Running` 里的 pid）：
/// 必须把它排除，否则任何一次裸启动都会被判成「有多开实例」而永远跳过接管。
///
/// 不能干扰多开窗口，或接管其他工具拉起的调试实例。
pub fn has_other_desktop_instance(
    app_dir: &Path,
    exclude_port: u16,
    current_pid: Option<u32>,
) -> bool {
    #[cfg(target_os = "macos")]
    {
        let expected = crate::app_paths::build_codex_executable(app_dir)
            .to_string_lossy()
            .to_string();
        let all = crate::watcher::find_macos_codex_desktop_main_processes(None);
        let excluded = crate::watcher::find_macos_codex_desktop_main_processes(Some(exclude_port));
        let on_our_port = excluded
            .into_iter()
            .map(|process| process.pid)
            .collect::<Vec<_>>();
        return all.iter().any(|process| {
            process.executable == expected
                && counts_as_other_instance(
                    process.pid,
                    process.has_debug_port,
                    &on_our_port,
                    current_pid,
                )
        });
    }
    #[cfg(windows)]
    {
        let Ok(instances) = windows_instances(app_dir) else {
            return true;
        };
        return instances.iter().any(|(key, port)| {
            Some(key.pid) != current_pid || port.is_some_and(|port| port != exclude_port)
        });
    }
    #[cfg(target_os = "linux")]
    {
        let expected = crate::app_paths::build_codex_executable(app_dir);
        let expected_str = expected.to_string_lossy();
        let all = crate::watcher::find_linux_codex_desktop_main_processes(None);
        let excluded = crate::watcher::find_linux_codex_desktop_main_processes(Some(exclude_port));
        let on_our_port = excluded
            .into_iter()
            .map(|process| process.pid)
            .collect::<Vec<_>>();
        return all.iter().any(|process| {
            let matches_expected = process.executable == expected_str
                || std::fs::read_link(format!("/proc/{}/exe", process.pid))
                    .map(|target| target == expected || target.starts_with(app_dir))
                    .unwrap_or(false);
            matches_expected
                && counts_as_other_instance(
                    process.pid,
                    process.has_debug_port,
                    &on_our_port,
                    current_pid,
                )
        });
    }
    #[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
    {
        let _ = (app_dir, exclude_port, current_pid);
        false
    }
}

/// 一个主进程算不算「别的实例」（多开判据的纯逻辑部分）。
///
/// - 跑在我们调试端口上的，是我们管的实例，不算。
/// - 当前评估的实例本身也不算——**除非**它自带了别的调试端口：那是多开实例、
///   截图/调试用的隔离实例，或别的工具拉起的，不是用户裸启动的。接管它要先
///   `osascript quit`，而那会按应用名把所有实例一起退出。
#[cfg_attr(not(any(target_os = "macos", windows, target_os = "linux")), allow(dead_code))]
fn counts_as_other_instance(
    pid: u32,
    has_debug_port: bool,
    on_our_port: &[u32],
    current_pid: Option<u32>,
) -> bool {
    if on_our_port.contains(&pid) {
        return false;
    }
    Some(pid) != current_pid || has_debug_port
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DesktopRuntime {
    pid: u32,
    /// macOS 用 `ps` 的 lstart；Windows 用进程启动时刻（秒）。
    incarnation: u64,
}

/// 一次完整探测的结果。把「进程判据」与「CDP 判据」一起算出来，便于端到端验证。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopProbe {
    pub app: AppProbe,
    pub cdp_ready: bool,
    pub actual_port: u16,
    /// 除 `actual_port` 之外还有同一个 App 的实例在跑（多开）。
    pub other_instance: bool,
}

/// 探测官方 App 的实时状态（只读：枚举进程 + 探测回环端口，无任何副作用）。
pub fn probe_desktop_app_state(app_dir: &Path, requested_port: u16) -> DesktopProbe {
    let actual_port = crate::ports::select_packaged_codex_debug_port(requested_port);
    let app = probe_desktop_app(app_dir);
    let current_pid = match &app {
        AppProbe::Running(key) => Some(key.pid),
        _ => None,
    };
    DesktopProbe {
        app,
        cdp_ready: crate::cdp::endpoint_available(actual_port),
        actual_port,
        other_instance: has_other_desktop_instance(app_dir, actual_port, current_pid),
    }
}

/// 官方 App 主进程的精确探测（macOS / Windows 各自实现）。
///
/// 判据只回答一件事：**同一个 App 目录对应的主进程在不在跑**。
/// 不在这里判断「有没有被接管」——那由 `cdp::endpoint_available` 与
/// `SessionSnapshot` 负责，混在一起会让两种失败无法区分。
pub fn probe_desktop_app(app_dir: &Path) -> AppProbe {
    #[cfg(target_os = "macos")]
    {
        let expected = crate::app_paths::build_codex_executable(app_dir)
            .to_string_lossy()
            .to_string();
        // 不带端口过滤：主进程可能在跑但没带调试端口（正是要接管的场景）。
        let processes = crate::watcher::find_macos_codex_desktop_main_processes(None);
        return match processes
            .into_iter()
            .find(|process| process.executable == expected)
        {
            Some(process) => AppProbe::Running(InstanceKey::new(
                process.pid,
                process.lstart.clone(),
            )),
            None => AppProbe::NotRunning,
        };
    }
    #[cfg(windows)]
    {
        return probe_windows_desktop_app(app_dir);
    }
    #[cfg(target_os = "linux")]
    {
        return probe_linux_desktop_app(app_dir);
    }
    #[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
    {
        let _ = app_dir;
        AppProbe::Unknown
    }
}

#[cfg(target_os = "linux")]
fn probe_linux_desktop_app(app_dir: &Path) -> AppProbe {
    let expected = crate::app_paths::build_codex_executable(app_dir);
    let expected_str = expected.to_string_lossy();
    let processes = crate::watcher::find_linux_codex_desktop_main_processes(None);
    match processes.into_iter().find(|process| {
        process.executable == expected_str
            || std::fs::read_link(format!("/proc/{}/exe", process.pid))
                .map(|target| target == expected || target.starts_with(app_dir))
                .unwrap_or(false)
    }) {
        Some(process) => AppProbe::Running(InstanceKey::new(
            process.pid,
            process.lstart.clone(),
        )),
        None => AppProbe::NotRunning,
    }
}

#[cfg(any(windows, test))]
/// 从 WindowsApps 路径提取 Package Family（`<Name>__<PublisherId>`），忽略中间版本号与架构段（#3504）。
/// 例如 `C:\Program Files\WindowsApps\OpenAI.Codex_26.1205.0_x64__abc\app\Codex.exe`
/// -> `openai.codex__abc`。
fn windows_store_package_family(path: &Path) -> Option<String> {
    let raw = path.to_string_lossy();
    let segments: Vec<&str> = raw.split(['\\', '/']).filter(|s| !s.is_empty()).collect();
    let windows_apps_idx = segments
        .iter()
        .position(|segment| segment.eq_ignore_ascii_case("WindowsApps"))?;
    let package_dir = segments.get(windows_apps_idx + 1)?;
    let (before_pub, publisher_id) = package_dir.rsplit_once("__")?;
    let (package_name, _) = before_pub.split_once('_')?;
    if package_name.is_empty() || publisher_id.is_empty() {
        return None;
    }
    Some(format!(
        "{}__{}",
        package_name.to_ascii_lowercase(),
        publisher_id.to_ascii_lowercase()
    ))
}

#[cfg(any(windows, test))]
fn windows_executable_path_matches(path: &Path, expected: &Path) -> bool {
    if path == expected {
        return true;
    }
    let path_str = path.to_string_lossy();
    let expected_str = expected.to_string_lossy();
    fn file_name(text: &str) -> &str {
        text.rsplit(['\\', '/']).next().unwrap_or("")
    }
    fn parent_dir(text: &str) -> &str {
        text.rfind(['\\', '/'])
            .map(|idx| &text[..idx])
            .unwrap_or("")
    }
    let same_name = !file_name(&path_str).is_empty()
        && file_name(&path_str).eq_ignore_ascii_case(file_name(&expected_str));
    if !same_name {
        return false;
    }
    if parent_dir(&path_str).eq_ignore_ascii_case(parent_dir(&expected_str)) {
        return true;
    }
    // Windows Store 升级版本号后会换 WindowsApps 子目录，同 Package Family + 同文件名仍视为同一应用（#3504）。
    windows_store_package_family(path)
        .zip(windows_store_package_family(expected))
        .is_some_and(|(left, right)| left == right)
}

#[cfg(any(windows, test))]
fn windows_command_line_is_electron_child(executable_name: &str, command_line: &str) -> bool {
    if !crate::app_paths::is_supported_app_executable_name(executable_name) {
        return false;
    }
    // 带空格的 EXE/用户目录必须保持为一个参数，不能在引号内误认 --type=。
    let mut quoted = false;
    let mut backslashes = 0;
    let mut argument = String::new();
    for character in command_line.chars().chain(std::iter::once(' ')) {
        if character == '"' && backslashes % 2 == 0 {
            quoted = !quoted;
        } else if !quoted && matches!(character, ' ' | '\t') {
            if argument == "--type" || argument.starts_with("--type=") {
                return true;
            }
            argument.clear();
        } else {
            argument.push(character);
        }
        backslashes = if character == '\\' { backslashes + 1 } else { 0 };
    }
    false
}

#[cfg(windows)]
fn windows_instances(app_dir: &Path) -> anyhow::Result<Vec<(InstanceKey, Option<u16>)>> {
    use crate::windows_integration::VerifiedStopProcess;
    use anyhow::Context;

    let expected = crate::app_paths::build_codex_executable(app_dir);
    let name = expected
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| crate::app_paths::is_windows_desktop_app_executable_name(name))
        .context("无法确认 Codex 入口")?;
    let owner = VerifiedStopProcess::capture(std::process::id(), false)?
        .context("无法确认管理器身份")?
        .stop_owner()?;
    let mut instances = Vec::new();
    for pid in crate::watcher::session_candidates(name, owner.session_id)? {
        if pid == std::process::id() {
            continue;
        }
        let Some(process) = VerifiedStopProcess::capture(pid, false)? else {
            continue;
        };
        if !process.is_alive()?
            || process.stop_owner()? != owner
            || !windows_executable_path_matches(&process.image()?, &expected)
        {
            continue;
        }
        let line = process.command_line()?;
        if windows_command_line_is_electron_child(name, &line) || !process.is_alive()? {
            continue;
        }
        let port = crate::watcher::debug_port_from_command_line(&line);
        anyhow::ensure!(
            port.is_some() || !line.contains("--remote-debugging-port"),
            "无法确认 Codex 调试端口"
        );
        // 不能用秒级时间或 0 代替创建身份，换代时必须取消旧请求。
        anyhow::ensure!(process.birth_id != 0, "无法确认 Codex 创建身份");
        instances.push((InstanceKey::new(pid, process.birth_id.to_string()), port));
    }
    Ok(instances)
}

#[cfg(windows)]
fn probe_windows_desktop_app(app_dir: &Path) -> AppProbe {
    match windows_instances(app_dir) {
        Ok(instances) => instances
            .into_iter()
            .next()
            .map_or(AppProbe::NotRunning, |(instance, _)| {
                AppProbe::Running(instance)
            }),
        Err(_) => AppProbe::Unknown,
    }
}

/// Windows 的回环端口由所有登录会话共享。附着只认已核验的主实例，重启时连
/// 暂时不响应 CDP 的监听者也要保护（MSIX 主进程可能没有调试命令行参数）。
#[cfg(windows)]
pub fn windows_takeover_port_matches(
    app_dir: &Path,
    port: u16,
    attaching: Option<&InstanceKey>,
) -> bool {
    use crate::windows_integration::{capture_debug_listener, loopback_listener_process_ids};
    let Some(instance) = attaching else {
        return loopback_listener_process_ids(port).is_ok_and(|ids| ids.is_empty());
    };
    let expected = crate::app_paths::build_codex_executable(app_dir);
    matches!(capture_debug_listener(port, &expected), Ok(Some(listener))
        if listener.process_id == instance.pid
            && listener.birth_id.to_string() == instance.lstart
            && listener.is_alive().unwrap_or(false))
}

/// 返回退出请求是否送达。实际退出需要调用方另行确认。
#[allow(unused_variables)]
pub fn request_desktop_exit(app_dir: &Path, instance: &InstanceKey, graceful: bool) -> bool {
    #[cfg(target_os = "macos")]
    {
        return request_macos_exit(app_dir, instance, graceful);
    }
    #[cfg(windows)]
    {
        let executable = crate::app_paths::build_codex_executable(app_dir);
        return graceful && crate::watcher::request_takeover_close(&executable, instance).unwrap_or(false);
    }
    #[cfg(target_os = "linux")]
    {
        return request_linux_exit(instance, graceful);
    }
    #[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
    {
        false
    }
}

#[cfg(target_os = "linux")]
fn request_linux_exit(instance: &InstanceKey, graceful: bool) -> bool {
    // 结束前复核进程启动时间，防止 PID 被操作系统回收并复用后误杀无关进程
    if !instance.lstart.is_empty() {
        if let Some(current_starttime) = crate::watcher::linux_process_starttime(instance.pid) {
            if current_starttime != instance.lstart {
                let _ = crate::diagnostic_log::append_diagnostic_log(
                    "takeover.exit_request_skipped_reused_pid",
                    serde_json::json!({
                        "pid": instance.pid,
                        "expected_lstart": instance.lstart,
                        "actual_lstart": current_starttime,
                    }),
                );
                return false;
            }
        } else {
            // /proc/<pid>/stat 已不存在，说明进程已经退出
            return true;
        }
    }

    let sig = if graceful { "-15" } else { "-9" };
    #[cfg(target_os = "linux")]
    let accepted = std::process::Command::new("kill")
        .arg(sig)
        .arg(instance.pid.to_string())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    let _ = crate::diagnostic_log::append_diagnostic_log(
        if accepted {
            "takeover.exit_request"
        } else {
            "takeover.exit_request_failed"
        },
        serde_json::json!({
            "pid": instance.pid,
            "force": !graceful,
            "accepted": accepted,
        }),
    );
    accepted
}

#[cfg(any(target_os = "macos", test))]
fn build_macos_exit_osascript_args(app_dir: &Path) -> Vec<String> {
    let app_name = app_dir
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or("ChatGPT");
    vec![
        "-e".to_string(),
        "on run argv\nignoring application responses\ntell application (item 1 of argv) to quit\nend ignoring\nend run".to_string(),
        "--".to_string(),
        app_name.to_string(),
    ]
}

#[cfg(target_os = "macos")]
fn request_macos_exit(app_dir: &Path, _instance: &InstanceKey, _graceful: bool) -> bool {
    let args = build_macos_exit_osascript_args(app_dir);
    match std::process::Command::new("osascript")
        .args(&args)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .output()
    {
        Ok(output) => {
            if !output.status.success() {
                // 既有实现把 osascript 的退出码丢掉了：自动化授权被拒时表现为
                // 「App 没退出」而不是「授权失败」，用户完全无从下手。
                let reason = String::from_utf8_lossy(&output.stderr);
                let reason = reason.trim();
                let _ = crate::diagnostic_log::append_diagnostic_log(
                    "takeover.exit_request_failed",
                    serde_json::json!({
                        "app_dir": app_dir.to_string_lossy(),
                        "message": if reason.is_empty() { "osascript 退出码非 0" } else { reason },
                    }),
                );
                return false;
            }
            true
        }
        Err(error) => {
            let _ = crate::diagnostic_log::append_diagnostic_log(
                "takeover.exit_request_failed",
                serde_json::json!({ "message": error.to_string() }),
            );
            false
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct TakeoverInputs {
    pub enabled: bool,
    /// macOS、Linux、Windows 为 true；其它平台恒 `Skip`。
    pub platform_supported: bool,
    pub session: SessionSnapshot,
    pub app: AppProbe,
    /// `cdp::endpoint_available(actual_port)`——严格判据。
    pub cdp_ready: bool,
    /// 实际调试端口（不是硬编码的 9229：端口被占时会自动换位）。
    pub actual_port: u16,
    /// 存在 Codex++ 多开 worker 实例。
    pub multi_instance_running: bool,
    /// 管理器进程内有启动/重启在途（`LAUNCH_IN_PROGRESS`）。
    pub takeover_in_progress: bool,
    /// 距我们上次发起启动的毫秒数（必须在调用 `start()` **之前**打点）。
    pub ms_since_our_launch: Option<u64>,
    /// 距上次接管尝试的毫秒数。
    pub ms_since_last_attempt: Option<u64>,
    /// 距上次「睡眠唤醒」的毫秒数。
    pub ms_since_wake: Option<u64>,
    /// 连续失败次数（决定退避档位）。
    pub consecutive_failures: u32,
    /// 当前是否疑似有人在用（本地只读信号）。
    pub user_active: bool,
    pub active_policy: ActivePolicy,
    /// 用户对某个实例点了「本次不接管」。
    pub paused_instance: Option<InstanceKey>,
    /// 滑动窗口内的重启时间戳（毫秒，越早越前）。
    pub restart_history_ms: Vec<u64>,
    /// 当前时间戳（毫秒），用于滑动窗口计算。
    pub now_ms: u64,
}

impl TakeoverInputs {
    /// 探针间隔：App 长时间没出现就降频。
    pub fn probe_interval(&self) -> Duration {
        match self.app {
            AppProbe::Running(_) => Duration::from_millis(PROBE_INTERVAL_ACTIVE_MS),
            _ => match self.ms_since_last_attempt {
                Some(elapsed) if elapsed < IDLE_BEFORE_SLOWDOWN_MS => {
                    Duration::from_millis(PROBE_INTERVAL_ACTIVE_MS)
                }
                _ => Duration::from_millis(PROBE_INTERVAL_IDLE_MS),
            },
        }
    }

    /// 退避是否未到期。
    fn backoff_pending(&self) -> bool {
        if self.consecutive_failures == 0 {
            return false;
        }
        match self.ms_since_last_attempt {
            Some(elapsed) => elapsed < backoff_delay_ms(self.consecutive_failures),
            None => false,
        }
    }

    fn restart_budget_left(&self) -> bool {
        restarts_in_window(&self.restart_history_ms, self.now_ms) < MAX_RESTARTS_PER_WINDOW
    }

    /// 手动「立即接管」是否还有额度。手动触发可以绕过「疑似有人在用」的等待，
    /// 但**不能绕过**防风暴闸门——那是防无限重启的最后一道。
    pub fn restart_budget_left_for_manual(&self) -> bool {
        self.restart_budget_left()
    }
}

/// 决策结果。`reason` 用稳定英文串，进诊断日志与状态行。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TakeoverDecision {
    Wait(&'static str),
    Skip(&'static str),
    Degraded(&'static str),
    Takeover,
}

impl TakeoverDecision {
    pub fn reason(&self) -> &'static str {
        match self {
            Self::Wait(reason) | Self::Skip(reason) | Self::Degraded(reason) => reason,
            Self::Takeover => "takeover",
        }
    }

    pub fn is_takeover(&self) -> bool {
        matches!(self, Self::Takeover)
    }
}

/// 退避阶梯：30s → 60s → 2min → … → 30min（指数，封顶）。
pub fn backoff_delay_ms(consecutive_failures: u32) -> u64 {
    if consecutive_failures == 0 {
        return 0;
    }
    let factor = 1_u64
        .checked_shl((consecutive_failures - 1).min(16))
        .unwrap_or(u64::MAX);
    (30_000_u64.saturating_mul(factor)).min(BACKOFF_CAP_MS)
}

/// 唤醒检测（纯逻辑，供探针线程与单测共用）。
///
/// 单调时钟的间隙**在 macOS 上不可靠**：`Instant` 走的是
/// `CLOCK_UPTIME_RAW`（mach 绝对时间），系统睡眠期间不走字，
/// 「长睡眠后唤醒」不会留下单调间隙，于是唤醒宽限从未生效，
/// CDP 还没恢复就被判成「需要接管」，形成 quit 风暴（#3188）。
/// 墙钟（`SystemTime`）在睡眠期间照常前进，必须一并参与判定。
/// 墙钟也可能因 NTP 校时前跳，误报一次唤醒的代价只是多等一段宽限，无害。
pub fn is_wake_gap(
    mono_gap: Option<Duration>,
    wall_gap: Option<Result<Duration, std::time::SystemTimeError>>,
    threshold: Duration,
) -> bool {
    let mono_jumped = mono_gap.is_some_and(|gap| gap > threshold);
    let wall_jumped = match wall_gap {
        Some(Ok(gap)) => gap > threshold,
        // 墙钟倒拨：几毫秒的 NTP 校时不算，大幅回拨才当作唤醒给一段宽限。
        Some(Err(back)) => back.duration() > threshold,
        None => false,
    };
    mono_jumped || wall_jumped
}

/// 只有重启才需要连续探测失败。补挂已有窗口时 CDP 正常，失败计数始终为零。
///
/// 探针单次只等 300ms，App 刚启动或正忙时端口明明在却会偶发超时（#3188 的日志里
/// `cdpReady` 两秒内真假交替）。只凭一次失败就接管，会把刚拉起来的 App 再杀一遍。
pub fn decide_after_probe(inputs: &TakeoverInputs, consecutive_cdp_misses: u32) -> TakeoverDecision {
    let decision = decide(inputs);
    if decision.is_takeover() && !inputs.cdp_ready && consecutive_cdp_misses < CDP_MISS_CONFIRMATIONS {
        TakeoverDecision::Wait("cdp_unconfirmed")
    } else {
        decision
    }
}

/// 滑动一小时窗口内的重启次数。
pub fn restarts_in_window(history_ms: &[u64], now_ms: u64) -> usize {
    history_ms
        .iter()
        .filter(|timestamp| now_ms.saturating_sub(**timestamp) < RESTART_WINDOW_MS)
        .count()
}

/// 追加一条重启记录并丢弃过期项。
pub fn push_restart(history: &mut Vec<u64>, now_ms: u64) {
    history.retain(|timestamp| now_ms.saturating_sub(*timestamp) < RESTART_WINDOW_MS);
    history.push(now_ms);
}

/// 核心判据。顺序即优先级，注释里写了每条为什么必须在前面。
pub fn decide(inputs: &TakeoverInputs) -> TakeoverDecision {
    if !inputs.enabled {
        return TakeoverDecision::Skip("disabled");
    }
    // Windows 走 AUMID 激活，且 find_codex_processes_for_debug_port 在非 macOS
    // 会退化成不带端口过滤的实现，误伤面太大，直接门禁。
    if !inputs.platform_supported {
        return TakeoverDecision::Skip("platform_unsupported");
    }
    // 启动/重启在途（用户点了启动或本模块刚发起）：不叠加第二次动作。
    if inputs.takeover_in_progress {
        return TakeoverDecision::Wait("launch_in_progress");
    }
    // 注入降级：端口可能在、页面却没注入成功，且没有 watchdog 自愈。
    // 必须在「已有端口就当已接管」之前判掉，否则会谎报「已接管」。
    if inputs.session.is_degraded() {
        return TakeoverDecision::Degraded("injection_ready_failed");
    }
    // 多开实例在跑：osascript quit 按应用名走，会连带退出用户正在用的第二实例。
    if inputs.multi_instance_running {
        return TakeoverDecision::Skip("multi_instance");
    }
    // 探测失败 ≠ 没在运行。宁可不动，也不要基于未知状态重启。
    if matches!(inputs.app, AppProbe::Unknown) {
        return TakeoverDecision::Skip("probe_unknown");
    }
    if let (Some(paused), AppProbe::Running(current)) = (&inputs.paused_instance, &inputs.app)
        && current.matches_pause(paused)
    {
        return TakeoverDecision::Wait("paused_for_instance");
    }
    if matches!(inputs.app, AppProbe::NotRunning) {
        return TakeoverDecision::Wait("app_not_running");
    }
    // 已接管：会话 running 才算，光有端口不算（降级态已在前面拦掉）。
    if inputs.cdp_ready && inputs.session.is_running() {
        return TakeoverDecision::Wait("already_attached");
    }
    // #3788：仍由 launcher 管理的会话既不能重启，也不能重复补挂。
    if inputs.session.owned {
        return TakeoverDecision::Wait("session_owned");
    }
    // 唤醒后的 CDP 恢复宽限：睡眠/唤醒后端口常短暂不可连，等它自己恢复。
    if matches!(inputs.ms_since_wake, Some(elapsed) if elapsed < WAKE_GRACE_MS) {
        return TakeoverDecision::Wait("wake_grace");
    }
    // 宽限期：我们自己刚拉起 App，页面还没就绪属正常，不能据此重启。
    if matches!(inputs.ms_since_our_launch, Some(elapsed) if elapsed < TAKEOVER_GRACE_MS) {
        return TakeoverDecision::Wait("grace");
    }
    // 防风暴闸门：滑动一小时窗口内重启次数用尽。
    if !inputs.restart_budget_left() {
        return TakeoverDecision::Degraded("restart_budget_exhausted");
    }
    if inputs.backoff_pending() {
        return TakeoverDecision::Wait("backoff");
    }
    // 疑似有人在用：默认策略是等（用户可手动「立即接管」）。
    if inputs.user_active && inputs.active_policy == ActivePolicy::Defer {
        return TakeoverDecision::Wait("user_active");
    }
    TakeoverDecision::Takeover
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn beta_electron_children_are_not_taken_over_as_desktop_main_processes() {
        assert!(windows_command_line_is_electron_child(
            "ChatGPT (Beta).exe",
            r#""C:\Program Files\WindowsApps\OpenAI.CodexBeta_26.727.4816.0_x64__abc\app\ChatGPT (Beta).exe" --type=renderer"#,
        ));
        assert!(windows_command_line_is_electron_child(
            "Codex.exe",
            "Codex.exe --type=gpu-process"
        ));
        assert!(!windows_command_line_is_electron_child(
            "ChatGPT (Beta).exe",
            r#""ChatGPT (Beta).exe" --remote-debugging-port=9229"#,
        ));
        assert!(!windows_command_line_is_electron_child(
            "ChatGPT.exe",
            r#"ChatGPT.exe --user-data-dir=C:\cache--type=main"#,
        ));
        assert!(!windows_command_line_is_electron_child(
            "ChatGPT (Beta).exe",
            r#""ChatGPT (Beta).exe" --user-data-dir="C:\cache --type=main""#,
        ));
    }

    /// 只剩一个自带别的调试端口的实例（截图隔离实例、别的工具拉起的）：
    /// 它不是裸启动，不能当成要接管的那个去 quit。
    #[test]
    fn instance_with_a_foreign_debug_port_counts_as_other() {
        // 当前实例、没带端口：裸启动，不算别的实例。
        assert!(!counts_as_other_instance(10, false, &[], Some(10)));
        // 当前实例、自带别的端口：算。
        assert!(counts_as_other_instance(10, true, &[], Some(10)));
        // 跑在我们端口上的：不算。
        assert!(!counts_as_other_instance(10, true, &[10], Some(10)));
        assert!(!counts_as_other_instance(20, true, &[20], Some(10)));
        // 另一个进程：算。
        assert!(counts_as_other_instance(20, false, &[], Some(10)));
    }

    fn running_instance() -> AppProbe {
        AppProbe::Running(InstanceKey::new(4242, "Tue Oct 13 13:19:56 2026"))
    }

    /// 基线：官方 App 裸启动（无调试端口），没有任何宽限/退避 → 应当接管。
    fn base_inputs() -> TakeoverInputs {
        TakeoverInputs {
            enabled: true,
            platform_supported: true,
            session: SessionSnapshot::default(),
            app: running_instance(),
            cdp_ready: false,
            actual_port: 9229,
            multi_instance_running: false,
            takeover_in_progress: false,
            ms_since_our_launch: None,
            ms_since_last_attempt: Some(600_000),
            ms_since_wake: Some(600_000),
            consecutive_failures: 0,
            user_active: false,
            active_policy: ActivePolicy::Defer,
            paused_instance: None,
            restart_history_ms: Vec::new(),
            now_ms: 1_000_000,
        }
    }

    #[test]
    fn bare_launch_is_taken_over() {
        assert!(decide(&base_inputs()).is_takeover());
    }

    #[test]
    fn single_cdp_probe_miss_does_not_trigger_takeover() {
        let mut inputs = base_inputs();
        for misses in 0..CDP_MISS_CONFIRMATIONS {
            assert_eq!(
                decide_after_probe(&inputs, misses),
                TakeoverDecision::Wait("cdp_unconfirmed")
            );
        }
        assert!(decide_after_probe(&inputs, CDP_MISS_CONFIRMATIONS).is_takeover());
        inputs.ms_since_our_launch = Some(0);
        assert_eq!(
            decide_after_probe(&inputs, 0),
            TakeoverDecision::Wait("grace")
        );
    }

    #[test]
    fn live_cdp_after_handover_can_reattach_without_missing_probes() {
        let mut inputs = base_inputs();
        inputs.cdp_ready = true;
        assert!(decide_after_probe(&inputs, 0).is_takeover());
        inputs.user_active = true;
        assert_eq!(decide_after_probe(&inputs, 0), TakeoverDecision::Wait("user_active"));
        inputs.user_active = false;
        inputs.session.owned = true;
        assert_eq!(decide_after_probe(&inputs, 0), TakeoverDecision::Wait("session_owned"));
    }

    #[test]
    fn disabled_or_unsupported_platform_skips() {
        let mut inputs = base_inputs();
        inputs.enabled = false;
        assert_eq!(decide(&inputs), TakeoverDecision::Skip("disabled"));

        let mut inputs = base_inputs();
        inputs.platform_supported = false;
        assert_eq!(
            decide(&inputs),
            TakeoverDecision::Skip("platform_unsupported")
        );
    }

    /// 最关键的一条：我们自己刚拉起 App 之后的那段空窗里，绝不能再次重启。
    #[test]
    fn grace_period_blocks_self_inflicted_restart() {
        let mut inputs = base_inputs();
        inputs.ms_since_our_launch = Some(TAKEOVER_GRACE_MS - 1);
        assert_eq!(decide(&inputs), TakeoverDecision::Wait("grace"));

        inputs.ms_since_our_launch = Some(TAKEOVER_GRACE_MS);
        assert!(decide(&inputs).is_takeover());
    }

    #[test]
    fn already_attached_session_waits() {
        let mut inputs = base_inputs();
        inputs.cdp_ready = true;
        inputs.session = SessionSnapshot {
            owned: true,
            ready: true,
            status: Some("running".to_string()),
            debug_port: Some(9229),
            started_at_ms: Some(1),
        };
        assert_eq!(decide(&inputs), TakeoverDecision::Wait("already_attached"));
    }

    #[cfg(windows)]
    #[test]
    fn old_seconds_key_preserves_pause_but_never_matches_exact_creation_time() {
        let current = InstanceKey::new(10, "116444736123456789");
        let old = InstanceKey::new(10, "12");
        assert!(current.matches_pause(&old));
        assert_ne!(current, old);
        assert!(!current.matches_pause(&InstanceKey::new(11, "12")));
        assert!(!current.matches_pause(&InstanceKey::new(10, "13")));
    }

    #[test]
    fn repeated_cdp_misses_never_restart_an_owned_session() {
        let mut inputs = base_inputs();
        inputs.session.owned = true;
        inputs.session.ready = true;
        for status in [Some("running"), None] {
            inputs.session.status = status.map(str::to_owned);
            assert_eq!(
                decide_after_probe(&inputs, 100),
                TakeoverDecision::Wait("session_owned")
            );
        }
    }

    /// 端口在、会话却降级：不能显示「已接管」，也不能重启 App。
    #[test]
    fn degraded_session_is_reported_not_restarted() {
        let mut inputs = base_inputs();
        inputs.cdp_ready = true;
        inputs.session = SessionSnapshot {
            owned: true,
            ready: true,
            status: Some("running_degraded".to_string()),
            debug_port: Some(9229),
            started_at_ms: Some(1),
        };
        assert_eq!(
            decide(&inputs),
            TakeoverDecision::Degraded("injection_ready_failed")
        );
    }

    #[test]
    fn multi_instance_is_skipped() {
        let mut inputs = base_inputs();
        inputs.multi_instance_running = true;
        assert_eq!(decide(&inputs), TakeoverDecision::Skip("multi_instance"));
    }

    #[test]
    fn unknown_probe_never_restarts() {
        let mut inputs = base_inputs();
        inputs.app = AppProbe::Unknown;
        assert_eq!(decide(&inputs), TakeoverDecision::Skip("probe_unknown"));
    }

    #[test]
    fn not_running_waits() {
        let mut inputs = base_inputs();
        inputs.app = AppProbe::NotRunning;
        assert_eq!(decide(&inputs), TakeoverDecision::Wait("app_not_running"));
    }

    #[test]
    fn paused_instance_waits_until_instance_changes() {
        let mut inputs = base_inputs();
        let current = match &inputs.app {
            AppProbe::Running(key) => key.clone(),
            _ => unreachable!(),
        };
        inputs.paused_instance = Some(current);
        assert_eq!(
            decide(&inputs),
            TakeoverDecision::Wait("paused_for_instance")
        );

        // 用户重启了 App（新的 lstart）→ 恢复尝试。
        inputs.app = AppProbe::Running(InstanceKey::new(4242, "Tue Oct 13 14:00:00 2026"));
        assert!(decide(&inputs).is_takeover());
    }

    #[test]
    fn failures_trigger_backoff_then_recovery() {
        let mut inputs = base_inputs();
        inputs.consecutive_failures = 1;
        inputs.ms_since_last_attempt = Some(1_000);
        assert_eq!(decide(&inputs), TakeoverDecision::Wait("backoff"));

        inputs.ms_since_last_attempt = Some(backoff_delay_ms(1));
        assert!(decide(&inputs).is_takeover());
    }

    #[test]
    fn backoff_ladder_is_exponential_and_capped() {
        assert_eq!(backoff_delay_ms(1), 30_000);
        assert_eq!(backoff_delay_ms(2), 60_000);
        assert_eq!(backoff_delay_ms(3), 120_000);
        assert_eq!(backoff_delay_ms(20), BACKOFF_CAP_MS);
    }

    #[test]
    fn restart_budget_is_a_hard_gate() {
        let mut inputs = base_inputs();
        for _ in 0..MAX_RESTARTS_PER_WINDOW {
            let now = inputs.now_ms;
            push_restart(&mut inputs.restart_history_ms, now);
        }
        assert_eq!(
            decide(&inputs),
            TakeoverDecision::Degraded("restart_budget_exhausted")
        );

        // 窗口外的旧记录不该占额度。
        inputs.restart_history_ms = vec![0];
        assert!(decide(&inputs).is_takeover());
    }

    #[test]
    fn restart_history_drops_expired_entries() {
        // 窗口是 1 小时：now=3600010 时，0 已过期，1000 刚好还在窗口内。
        let mut history = vec![0, 1_000];
        push_restart(&mut history, RESTART_WINDOW_MS + 10);
        assert_eq!(history, vec![1_000, RESTART_WINDOW_MS + 10]);
    }

    #[test]
    fn wake_gap_detects_wall_clock_jump_after_sleep() {
        // macOS 长睡眠：单调时钟没走（间隙 < 阈值），墙钟走了一晚。
        let threshold = Duration::from_secs(90);
        assert!(is_wake_gap(
            Some(Duration::from_secs(2)),
            Some(Ok(Duration::from_secs(12 * 3600))),
            threshold,
        ));
        // 单调间隙足够大（Windows 等睡眠也走字的平台）照旧检测。
        assert!(is_wake_gap(
            Some(Duration::from_secs(120)),
            Some(Ok(Duration::from_secs(120))),
            threshold,
        ));
        // 两个钟都没跳：不是唤醒。
        assert!(!is_wake_gap(
            Some(Duration::from_secs(2)),
            Some(Ok(Duration::from_secs(2))),
            threshold,
        ));
        // 首次 tick（无历史）：不算唤醒。
        assert!(!is_wake_gap(None, None, threshold));
        // 墙钟倒拨：大幅回拨当唤醒给宽限，几毫秒的 NTP 校时不算。
        let back = |by: Duration| {
            Some(Err(std::time::UNIX_EPOCH
                .duration_since(std::time::UNIX_EPOCH + by)
                .unwrap_err()))
        };
        assert!(is_wake_gap(Some(Duration::from_secs(2)), back(Duration::from_secs(1_000)), threshold));
        assert!(!is_wake_gap(Some(Duration::from_secs(2)), back(Duration::from_millis(5)), threshold));
    }

    #[test]
    fn wake_grace_blocks_restart() {
        let mut inputs = base_inputs();
        inputs.ms_since_wake = Some(WAKE_GRACE_MS - 1);
        assert_eq!(decide(&inputs), TakeoverDecision::Wait("wake_grace"));

        inputs.ms_since_wake = Some(WAKE_GRACE_MS);
        assert!(decide(&inputs).is_takeover());
    }

    #[test]
    fn launch_in_progress_waits() {
        let mut inputs = base_inputs();
        inputs.takeover_in_progress = true;
        assert_eq!(
            decide(&inputs),
            TakeoverDecision::Wait("launch_in_progress")
        );
    }

    #[test]
    fn user_activity_defers_by_default_but_immediate_policy_overrides() {
        let mut inputs = base_inputs();
        inputs.user_active = true;
        assert_eq!(decide(&inputs), TakeoverDecision::Wait("user_active"));

        inputs.active_policy = ActivePolicy::Immediate;
        assert!(decide(&inputs).is_takeover());
    }

    /// 端口自动换位（9229 被占）后，判据必须跟着用实际端口——
    /// 拿错端口会判成「没有 CDP」而反复重启。
    #[test]
    fn actual_port_is_used_for_attachment_check() {
        let mut inputs = base_inputs();
        inputs.actual_port = 9231;
        inputs.cdp_ready = true;
        inputs.session = SessionSnapshot {
            owned: true,
            ready: true,
            status: Some("running".to_string()),
            debug_port: Some(9231),
            started_at_ms: Some(1),
        };
        assert_eq!(decide(&inputs), TakeoverDecision::Wait("already_attached"));
    }

    #[test]
    fn probe_interval_slows_down_when_app_absent() {
        let mut inputs = base_inputs();
        assert_eq!(
            inputs.probe_interval(),
            Duration::from_millis(PROBE_INTERVAL_ACTIVE_MS)
        );

        inputs.app = AppProbe::NotRunning;
        inputs.ms_since_last_attempt = Some(IDLE_BEFORE_SLOWDOWN_MS + 1);
        assert_eq!(
            inputs.probe_interval(),
            Duration::from_millis(PROBE_INTERVAL_IDLE_MS)
        );
    }

    #[test]
    fn active_policy_parsing_defaults_to_defer() {
        assert_eq!(ActivePolicy::parse(""), ActivePolicy::Defer);
        assert_eq!(ActivePolicy::parse("nonsense"), ActivePolicy::Defer);
        assert_eq!(ActivePolicy::parse("defer"), ActivePolicy::Defer);
        assert_eq!(ActivePolicy::parse("immediate"), ActivePolicy::Immediate);
        assert_eq!(ActivePolicy::Immediate.as_str(), "immediate");
    }

    #[test]
    fn windows_executable_path_matches_store_package_family_across_versions() {
        // #3504：Windows Store 升级版本号换目录后，同 Package Family + 同文件名仍应识别为同一应用。
        let old = Path::new(
            r"C:\Program Files\WindowsApps\OpenAI.Codex_26.1101.0.0_x64__2p2nqsd0c76g0\app\Codex.exe",
        );
        let newer = Path::new(
            r"C:\Program Files\WindowsApps\OpenAI.Codex_26.1205.41126.0_x64__2p2nqsd0c76g0\app\Codex.exe",
        );
        let different_pub = Path::new(
            r"C:\Program Files\WindowsApps\OpenAI.Codex_26.1205.41126.0_x64__otherpub1234\app\Codex.exe",
        );
        let different_exe = Path::new(
            r"C:\Program Files\WindowsApps\OpenAI.Codex_26.1205.41126.0_x64__2p2nqsd0c76g0\app\Other.exe",
        );
        assert!(windows_executable_path_matches(old, old));
        assert!(windows_executable_path_matches(newer, old));
        assert!(!windows_executable_path_matches(different_pub, old));
        assert!(!windows_executable_path_matches(different_exe, old));
        assert_eq!(
            windows_store_package_family(newer).as_deref(),
            Some("openai.codex__2p2nqsd0c76g0")
        );
    }

    #[test]
    fn macos_exit_osascript_passes_app_name_as_argv_without_interpolation() {
        let payload = r#"/Applications/Evil" & do shell script "id.app"#;
        let args = build_macos_exit_osascript_args(Path::new(payload));
        assert_eq!(args[0], "-e");
        assert!(args[1].contains("on run argv"));
        assert!(args[1].contains("ignoring application responses"));
        assert!(!args[1].contains("Evil"));
        assert!(!args[1].contains("do shell script"));
        assert_eq!(args[2], "--");
        assert_eq!(args[3], r#"Evil" & do shell script "id"#);
    }
}
