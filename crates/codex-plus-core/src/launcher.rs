use std::future::Future;
use std::io::Read;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Context;
use async_trait::async_trait;
use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};
use tokio::sync::Mutex;
use tokio_tungstenite::tungstenite::{
    Message,
    handshake::server::{Request as WebSocketRequest, create_response, write_response},
    protocol::{CloseFrame, Role, WebSocketConfig},
};

const DICTATION_WS_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
const DICTATION_WS_SESSION_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(16 * 60);
const DICTATION_WS_MAX_FRAME_BYTES: usize = 1024 * 1024;
const DICTATION_WS_MAX_CONTROL_BYTES: usize = 16 * 1024;
const DICTATION_WS_MAX_INPUT_BYTES: usize = crate::dictation::MAX_AUDIO_BODY_BYTES;
const DICTATION_WS_MAX_OUTPUT_BYTES: usize = 64 * 1024;
const DICTATION_WS_MAX_FRAMES: usize = 65_536;
const DICTATION_PCM_FRAME_BYTES: usize = 640;
const DICTATION_PCM_INTERIM_BYTES: usize = 4 * 32_000;
const DICTATION_PCM_MAX_SEGMENT_BYTES: usize = 12 * 32_000;
const DICTATION_PCM_SILENCE_BYTES: usize = 600 * 32;
const DICTATION_PCM_PREROLL_BYTES: usize = 200 * 32;
const DICTATION_PCM_VOICE_RMS: i64 = 160;
static DICTATION_WS_SESSION_SLOTS: std::sync::LazyLock<Arc<tokio::sync::Semaphore>> =
    std::sync::LazyLock::new(|| Arc::new(tokio::sync::Semaphore::new(1)));

fn try_acquire_dictation_ws_slot(
    slots: Arc<tokio::sync::Semaphore>,
) -> Result<tokio::sync::OwnedSemaphorePermit, ()> {
    slots.try_acquire_owned().map_err(|_| ())
}

use crate::settings::{BackendSettings, SettingsStore, normalize_codex_extra_args};
use crate::status::{LaunchStatus, StatusStore};

static PET_OVERLAY_SYNC_FAILED: AtomicBool = AtomicBool::new(false);
#[cfg(any(windows, target_os = "macos"))]
static PET_CURSOR_DRIVER_FAILED: AtomicBool = AtomicBool::new(false);
const BRIDGE_HEALTH_FAILURE_THRESHOLD: u8 = 2;
/// 重注入退避：首次重注入立即执行，此后若桥仍不健康，重注入间隔按
/// 10s → 20s → 40s … 指数增长并封顶。对重注入修不好的失效（如应用更新
/// 改变了页面上下文），避免每 10~15 秒重发一次完整注入脚本（issue #2169）。
const BRIDGE_REINJECT_BACKOFF_BASE_SECS: u64 = 10;
const BRIDGE_REINJECT_BACKOFF_CAP_SECS: u64 = 300;
/// 重注入后紧接着的那次健康检查必然通过（`lastInjectionAt` 还在 5 秒窗口内），
/// 若一见健康就清零，退避会永远停在第一档、根本挡不住周期性重注入（issue #2330）。
/// 必须持续健康满这么久才清零。
const BRIDGE_REINJECT_BACKOFF_RESET_AFTER_SECS: u64 = 60;

/// 看门狗内跟踪重注入退避状态；持续健康一段时间或应用实例更换时重置。
#[derive(Debug, Default)]
struct BridgeReinjectBackoff {
    consecutive_attempts: u32,
    next_allowed_at: Option<std::time::Instant>,
    healthy_since: Option<std::time::Instant>,
}

fn reinject_backoff_delay(consecutive_attempts: u32) -> std::time::Duration {
    let factor = 1u64
        .checked_shl(consecutive_attempts.min(u64::BITS - 1))
        .unwrap_or(u64::MAX);
    std::time::Duration::from_secs(
        BRIDGE_REINJECT_BACKOFF_BASE_SECS
            .saturating_mul(factor)
            .min(BRIDGE_REINJECT_BACKOFF_CAP_SECS),
    )
}

impl BridgeReinjectBackoff {
    fn ready(&self, now: std::time::Instant) -> bool {
        self.next_allowed_at.is_none_or(|deadline| now >= deadline)
    }

    fn record_attempt(&mut self, now: std::time::Instant) {
        let delay = reinject_backoff_delay(self.consecutive_attempts);
        self.next_allowed_at = Some(now + delay);
        self.consecutive_attempts = self.consecutive_attempts.saturating_add(1);
    }

    fn reset(&mut self) {
        self.consecutive_attempts = 0;
        self.next_allowed_at = None;
        self.healthy_since = None;
    }

    /// 观测到一次健康：持续健康满 `BRIDGE_REINJECT_BACKOFF_RESET_AFTER_SECS` 才清零。
    fn observe_healthy(&mut self, now: std::time::Instant) {
        let since = *self.healthy_since.get_or_insert(now);
        if now.saturating_duration_since(since)
            >= std::time::Duration::from_secs(BRIDGE_REINJECT_BACKOFF_RESET_AFTER_SECS)
        {
            self.reset();
        }
    }

    /// 观测到一次不健康：重新计时。
    fn observe_unhealthy(&mut self) {
        self.healthy_since = None;
    }
}
#[cfg(target_os = "macos")]
const MACOS_DEBUG_TAKEOVER_WAIT_MS: u64 = 5_000;
#[cfg(target_os = "macos")]
const MACOS_DEBUG_TAKEOVER_INTERVAL_MS: u64 = 100;

/// 协议代理的端口写死在 `config.toml` 的 `base_url = "http://127.0.0.1:57321/v1"` 里，
/// 不能像普通 helper 端口那样临时换一个空闲的，否则 Codex CLI 会连到没人监听的地址。
/// 而管理器的「重启」是先强杀旧 launcher 再拉新的，旧 helper 交还监听要一小会儿；
/// 过去这里一次 bind 失败就整个启动中止，用户侧就是重启必失败、直接双击 exe 反而正常（issue #1933）。
/// 所以固定端口下给前任一个让位的窗口。端口被占用，以及 Windows 在旧进程
/// 退出瞬间暂时返回的 10013，都放在这一段里重试。窗口结束仍是 10013，
/// 才当成端口被系统永久保留。
const HELPER_BIND_RETRY_TIMEOUT_MS: u64 = 6_000;
const PROTOCOL_PROXY_BIND_RETRY_TIMEOUT_MS: u64 = 10_000;
const HELPER_BIND_RETRY_INTERVAL_MS: u64 = 200;

/// 注入重试的总时长预算（issue #2681）。
///
/// 过去这里只有「最多 120 次」这一个上限，而单次失败本身还要等 CDP 连接超时
/// （实测约 92 秒），于是 Codex 根本没监听调试端口时，启动器会空转三个多小时，
/// 期间界面上一直停在「启动中」。改成按总时长收敛：预算耗尽即判失败并降级，
/// 由上层写入 `running_degraded` 让用户知道增强没生效。
const INJECTION_TOTAL_BUDGET: std::time::Duration = std::time::Duration::from_secs(90);
const INJECTION_ATTEMPT_BUDGET: std::time::Duration = std::time::Duration::from_secs(30);
/// 两次注入尝试之间的间隔；失败很快时用它避免忙等。
const INJECTION_RETRY_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);
/// 注入失败日志的节流周期：只在第 1 次和之后每隔这么多次各记一条。
///
/// 每次失败都记完整错误串会把诊断日志刷到十几 MB（issue #2681），
/// 而这些记录内容彼此相同，保留首末与次数就够了。
const INJECTION_LOG_EVERY_ATTEMPTS: u32 = 10;

/// Asynchronous callback used by the bridge watchdog to restore a launcher-specific bridge.
///
/// Callers that install a custom [`crate::routes::BridgeContext`] should configure this callback
/// before starting the watchdog. Without one, the watchdog falls back to the core bridge injector.
pub type BridgeReinjector =
    Arc<dyn Fn() -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send>> + Send + Sync>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodexLaunch {
    Process {
        command: Vec<String>,
        wait_strategy: ProcessWaitStrategy,
        macos_cleanup_policy: Option<MacosCleanupPolicy>,
    },
    PackagedActivation {
        app_user_model_id: String,
        arguments: String,
        process_id: Option<u32>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessWaitStrategy {
    TrackedChild,
    ExternalWaitCommand,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MacosCleanupPolicy {
    QuitIfNotPreviouslyRunning,
    SkipQuitBecauseAlreadyRunning,
}

impl MacosCleanupPolicy {
    /// 只有启动时确认过的同一监听进程才允许在失败清理时退出。
    pub fn permits_quit(self, observed: Option<(u32, u64)>, current: (u32, u64)) -> bool {
        self == Self::QuitIfNotPreviouslyRunning
            && current.0 > 1
            && current.1 != 0
            && observed == Some(current)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MacosDebugLaunchAction {
    LaunchNew,
    ReuseRunningDebugApp,
    RestartRunningApp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowsProcessControlStrategy {
    NativeWindowsApi,
}

#[cfg(windows)]
pub fn windows_process_control_strategy() -> WindowsProcessControlStrategy {
    WindowsProcessControlStrategy::NativeWindowsApi
}

impl CodexLaunch {
    /// 启动命令携带的最终端口；包上下文 wrapper 可能改选过端口。
    pub fn debug_port(&self) -> Option<u16> {
        let tokens = match self {
            Self::Process { command, .. } => command.iter().map(String::as_str).collect::<Vec<_>>(),
            Self::PackagedActivation { arguments, .. } => arguments.split_whitespace().collect(),
        };
        let mut ports = tokens.iter().enumerate().filter_map(|(index, token)| {
            token
                .strip_prefix("--remote-debugging-port=")
                .or_else(|| {
                    (*token == "--remote-debugging-port")
                        .then(|| tokens.get(index + 1).copied())
                        .flatten()
                })
                .and_then(|value| value.parse::<u16>().ok())
        });
        let first = ports.next()?;
        (first != 0 && ports.all(|port| port == first)).then_some(first)
    }

    pub fn process_id(&self) -> Option<u32> {
        match self {
            Self::PackagedActivation { process_id, .. } => *process_id,
            Self::Process { .. } => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct LaunchOptions {
    pub app_dir: Option<PathBuf>,
    pub debug_port: u16,
    pub helper_port: u16,
    pub status_store: StatusStore,
    /// 本次启动使用的 Codex++ 状态目录（多开实例隔离用）。
    ///
    /// 多开原先只靠给 worker 换 `HOME`，但 Windows 上 `directories` 走
    /// `SHGetKnownFolderPath`、不读 `HOME`，导致实例会读写主实例的状态文件。
    /// 这里显式传路径：既用于子进程环境（`CODEX_PLUS_STATE_DIR`），也用于
    /// Windows 包上下文启动时选择 wrapper 落点。
    pub state_dir: Option<PathBuf>,
    /// Codex 配置目录（`CODEX_HOME`），多开实例各自独立；用于包上下文 wrapper。
    pub codex_home: Option<PathBuf>,
    /// Codex SQLite 目录（`CODEX_SQLITE_HOME`），多开实例各自独立。
    pub sqlite_home: Option<PathBuf>,
    /// 由「重启 Codex」发起（issue #2764 后续）：Windows 商店版主 Codex 已在运行却没带
    /// 本次调试端口时，结束它再按正常流程启动。普通「启动 Codex」保持 `false`，
    /// 只提示用户自行退出，不结束用户正在用的 Codex。
    pub replace_blocking_main_instance: bool,
}

impl Default for LaunchOptions {
    fn default() -> Self {
        Self {
            app_dir: None,
            debug_port: 9229,
            helper_port: 57321,
            status_store: StatusStore::default(),
            state_dir: None,
            codex_home: None,
            sqlite_home: None,
            replace_blocking_main_instance: false,
        }
    }
}

/// 本次启动所属的实例隔离上下文（多开用；单实例启动时全是 `None`）。
///
/// 刻意用参数传递而不是进程环境：多开 worker 复用管理器进程且已是多线程，
/// edition 2024 下 `set_var` 属未定义行为；状态目录这种决定「数据写到哪」的
/// 关键输入也不该走全局可变状态。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LaunchInstance {
    /// Codex++ 状态目录（`settings.json` / `latest-status.json` / 诊断日志）。
    pub state_dir: Option<PathBuf>,
    /// Codex 配置目录（`CODEX_HOME`）。
    pub codex_home: Option<PathBuf>,
    /// Codex SQLite 目录（`CODEX_SQLITE_HOME`）。
    pub sqlite_home: Option<PathBuf>,
    /// 见 [`LaunchOptions::replace_blocking_main_instance`]。
    pub replace_blocking_main_instance: bool,
}

impl LaunchInstance {
    pub fn from_options(options: &LaunchOptions) -> Self {
        Self {
            state_dir: options.state_dir.clone(),
            codex_home: options.codex_home.clone(),
            sqlite_home: options.sqlite_home.clone(),
            replace_blocking_main_instance: options.replace_blocking_main_instance,
        }
    }
}

#[derive(Clone)]
pub struct LaunchHandle {
    pub debug_port: u16,
    pub helper_port: u16,
    pub app_dir: PathBuf,
    pub launch: CodexLaunch,
    pub status_store: StatusStore,
    status_started_at_ms: u64,
    helper_started: bool,
    isolated_quota_gate: Option<Arc<IsolatedQuotaGateRuntime>>,
    /// 启用中拓展的启动前后声明：Codex 退出后跑 `launch.after`。
    extension_launches: Vec<(String, Value, crate::extension_launch::ExtensionLaunch)>,
    extension_launch_context: crate::extension_launch::LaunchContext,
    extension_after: Arc<tokio::sync::OnceCell<()>>,
    hooks: Arc<dyn LaunchHooks>,
}

struct IsolatedQuotaGateRuntime {
    shutdown: tokio::sync::watch::Sender<bool>,
    task: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl IsolatedQuotaGateRuntime {
    fn start(debug_port: u16) -> Arc<Self> {
        let (shutdown, receiver) = tokio::sync::watch::channel(false);
        let task = tokio::spawn(crate::bridge::supervise_isolated_api_quota_gate(
            debug_port, receiver,
        ));
        Arc::new(Self {
            shutdown,
            task: Mutex::new(Some(task)),
        })
    }

    async fn stop(&self) {
        self.shutdown.send_replace(true);
        let mut owned_task = self.task.lock().await;
        if let Some(mut task) = owned_task.take() {
            // CDP 清理有自己的超时；最后兜底等待并终止任务，不能留下端口重连。
            if tokio::time::timeout(std::time::Duration::from_secs(4), &mut task)
                .await
                .is_err()
            {
                task.abort();
                let _ = task.await;
            }
        }
    }
}

impl Drop for IsolatedQuotaGateRuntime {
    fn drop(&mut self) {
        // 最后一个会话 handle 被释放时也必须取消，包括等待 future 被提前丢弃。
        self.shutdown.send_replace(true);
    }
}

impl std::fmt::Debug for LaunchHandle {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("LaunchHandle")
            .field("debug_port", &self.debug_port)
            .field("helper_port", &self.helper_port)
            .field("app_dir", &self.app_dir)
            .field("launch", &self.launch)
            .field("status_store", &self.status_store)
            .finish_non_exhaustive()
    }
}

/// 自动更新后旧受管进程正常退出、新版本 Codex 主进程已接管的终态 phase 标识（#3823）。
pub const UPDATED_HANDOVER_PHASE: &str = "updated_handover";

/// 受管 Codex 进程退出分类（#3823）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodexExitKind {
    /// 常规停止或无替代进程的退出。
    Stopped,
    /// 受管进程以退出码 0 正常退出，且检测到同族新版本/替代 Codex 主进程已接管运行。
    UpdatedHandover,
}

/// 根据退出码与是否存在接替主进程，判定是否为自动更新交接（纯函数）。
///
/// 非零退出码一律按普通停止/异常退出处理，绝不误判为正常更新交接。
pub fn classify_codex_exit(exit_code: Option<u32>, replacement_running: bool) -> CodexExitKind {
    match (exit_code, replacement_running) {
        (Some(0), true) => CodexExitKind::UpdatedHandover,
        _ => CodexExitKind::Stopped,
    }
}

impl LaunchHandle {
    pub async fn stop_isolated_api_quota_gate(&self) {
        if let Some(runtime) = &self.isolated_quota_gate {
            runtime.stop().await;
        }
    }

    pub async fn wait_for_codex_exit(&self) -> anyhow::Result<()> {
        self.finish_codex_exit(self.monitor_codex_exit().await).await
    }

    /// 宿主只在监控阶段选择是否响应停止请求，确认退出后的收尾不能再被停止信号中断。
    pub async fn monitor_codex_exit(&self) -> anyhow::Result<CodexExitKind> {
        self.hooks
            .wait_for_codex_exit_outcome(&self.launch, self.debug_port)
            .await
    }

    /// 自然退出与管理器已确认的退出共用此入口。仅停止增强服务时不调用。
    pub async fn finish_codex_exit(&self, result: anyhow::Result<CodexExitKind>) -> anyhow::Result<()> {
        self.stop_isolated_api_quota_gate().await;
        if self.helper_started {
            self.hooks.shutdown_helper(self.helper_port).await;
        }
        self.hooks.stop_native_browser_compatibility().await;
        if result.is_ok() {
            self.extension_after.get_or_init(|| {
                crate::extension_launch::run_scripts("after", &self.extension_launch_context, &self.extension_launches)
            }).await;
        }
        let (status, phase, message) = match &result {
            Ok(CodexExitKind::UpdatedHandover) => (
                "stopped",
                Some(UPDATED_HANDOVER_PHASE),
                "Codex exited cleanly after updating to a new process; restart Codex from Codex++ to reattach enhancements.".to_string(),
            ),
            Ok(CodexExitKind::Stopped) => (
                "stopped",
                None,
                "Codex target is no longer available; launcher stopped.".to_string(),
            ),
            Err(error) => (
                "failed",
                None,
                format!("Codex process monitoring failed: {error:#}"),
            ),
        };
        let _ = crate::diagnostic_log::append_diagnostic_log(
            "launcher.exited",
            serde_json::json!({
                "debug_port": self.debug_port,
                "helper_port": self.helper_port,
                "status": status,
                "phase": phase,
                "message": message,
            }),
        );
        if let Err(error) = save_terminal_launch_status(
            &self.status_store,
            self.status_started_at_ms,
            status,
            phase,
            &message,
        ) {
            let _ = crate::diagnostic_log::append_diagnostic_log(
                "launcher.exit_status_failed",
                serde_json::json!({ "message": format!("{error:#}") }),
            );
        }
        result.map(|_| ())
    }
}

fn save_terminal_launch_status(
    store: &StatusStore,
    started_at_ms: u64,
    status: &str,
    phase: Option<&str>,
    message: &str,
) -> anyhow::Result<()> {
    let Some(mut latest) = store.load_latest()? else {
        return Ok(());
    };
    // 重启过程中管理器可能已写入新请求；旧 launcher 不能把它覆盖成 stopped。
    // 同样，管理器已写入用户主动停止（user_stopped）的终态也不能被擦成无 phase。
    if latest.started_at_ms != started_at_ms || latest.phase.as_deref() == Some("user_stopped") {
        return Ok(());
    }
    latest.status = status.to_string();
    latest.message = message.to_string();
    latest.phase = phase.map(str::to_string);
    latest.progress = Some(100);
    store.save_latest(&latest)
}

#[async_trait(?Send)]
pub trait LaunchHooks: Send + Sync {
    fn resolve_app_dir(
        &self,
        app_dir: Option<&Path>,
        settings: &BackendSettings,
    ) -> anyhow::Result<PathBuf>;
    fn select_debug_port(&self, requested: u16) -> u16;
    fn select_helper_port(&self, requested: u16) -> u16;
    async fn load_settings(&self) -> anyhow::Result<BackendSettings>;
    fn codex_home_dir(&self) -> PathBuf {
        crate::relay_config::default_codex_home_dir()
    }
    fn state_dir(&self) -> PathBuf {
        crate::paths::default_app_state_dir()
    }
    fn select_protocol_proxy_port(&self) -> u16 {
        crate::protocol_proxy::ensure_protocol_proxy_port_available()
    }
    async fn sanitize_local_storage_model_suffixes(&self, debug_port: u16) {
        crate::codex_local_storage::sanitize_local_storage_model_suffixes_nonfatal(debug_port)
            .await;
    }
    async fn start_native_browser_compatibility(&self, _settings: &BackendSettings) {}
    async fn stop_native_browser_compatibility(&self) {}
    fn cleanup_unsupported_config(&self, _settings: &BackendSettings) -> anyhow::Result<()> {
        Ok(())
    }
    async fn run_provider_sync(&self) -> anyhow::Result<()>;
    fn has_pending_remote_control_session_recoveries(&self) -> bool {
        false
    }
    fn remote_control_session_recovery_is_safe_to_run(&self) -> bool {
        true
    }
    /// Codex 桌面端是否在运行。运行中改 `.codex-global-state.json` 会被它的内存状态覆盖回去。
    fn codex_desktop_running(&self) -> bool {
        false
    }
    async fn run_remote_control_session_recovery(&self) -> anyhow::Result<()>;
    async fn apply_active_relay_profile(&self, _settings: &BackendSettings) -> anyhow::Result<()> {
        Ok(())
    }
    async fn ensure_active_protocol_proxy_config(
        &self,
        _settings: &BackendSettings,
    ) -> anyhow::Result<()> {
        Ok(())
    }
    async fn start_helper(&self, helper_port: u16) -> anyhow::Result<()>;
    async fn launch_codex(
        &self,
        app_dir: &Path,
        debug_port: u16,
        settings: &BackendSettings,
        extra_args: &[String],
        instance: &LaunchInstance,
    ) -> anyhow::Result<CodexLaunch>;
    async fn bridge_context(
        &self,
        _debug_port: u16,
        _app_dir: &Path,
    ) -> anyhow::Result<Option<crate::routes::BridgeContext>> {
        Ok(None)
    }
    async fn inject(&self, debug_port: u16, helper_port: u16) -> anyhow::Result<()>;
    /// 原生模块补丁（Fast、输入预测）需要在启动时重载一次页面才能生效。
    /// 被拓展顶替的内置拓展按「关」处理后的设置（见 [`crate::builtin_takeover`]）。测试用的钩子原样返回。
    fn effective_settings(&self, settings: BackendSettings) -> BackendSettings {
        settings
    }
    /// 新的一次启动开始：上一场「跳过拓展」会话留下的标记到此为止（见 `UserScriptConfig::skipped_session`）。
    /// 测试用的钩子不碰真实配置。
    fn begin_extension_session(&self) {}
    /// 启用中拓展的启动前后声明（codexpp.json 的 `launch`）。测试用的钩子没有。
    fn extension_launches(&self) -> Vec<(String, Value, crate::extension_launch::ExtensionLaunch)> {
        Vec::new()
    }
    /// 有拓展的页面最早期脚本要求启动后重载一次时，整页重载并等页面就绪。
    async fn reload_for_extension_preloads(&self, _debug_port: u16) -> anyhow::Result<()> {
        Ok(())
    }
    async fn apply_native_module_patches_on_launch(&self, _debug_port: u16) -> anyhow::Result<()> {
        Ok(())
    }
    async fn inject_bridge(
        &self,
        debug_port: u16,
        helper_port: u16,
        _ctx: crate::routes::BridgeContext,
    ) -> anyhow::Result<()> {
        self.inject(debug_port, helper_port).await
    }
    async fn ensure_injection(&self, debug_port: u16, helper_port: u16, app_dir: &Path) -> bool {
        let outcome = run_injection_attempts(
            INJECTION_TOTAL_BUDGET,
            INJECTION_ATTEMPT_BUDGET,
            INJECTION_RETRY_INTERVAL,
            INJECTION_LOG_EVERY_ATTEMPTS,
            |attempt, message| {
                let _ = crate::diagnostic_log::append_diagnostic_log(
                    "launcher.ensure_injection_retry_failed",
                    serde_json::json!({
                        "debug_port": debug_port,
                        "helper_port": helper_port,
                        "attempt": attempt,
                        "message": message,
                    }),
                );
            },
            |_attempt| async move {
                match self.bridge_context(debug_port, app_dir).await {
                    Ok(Some(ctx)) => self.inject_bridge(debug_port, helper_port, ctx).await,
                    Ok(None) => self.inject(debug_port, helper_port).await,
                    Err(error) => Err(error),
                }
            },
        )
        .await;
        // 只在结束时记一条结论，避免每次失败都刷一整条 JSON（issue #2681）。
        let _ = crate::diagnostic_log::append_diagnostic_log(
            "launcher.ensure_injection_done",
            serde_json::json!({
                "debug_port": debug_port,
                "helper_port": helper_port,
                "ready": outcome.ready,
                "attempts": outcome.attempts,
                "elapsed_ms": outcome.elapsed_ms,
                "reason": outcome.reason.as_str(),
                "last_error": outcome.last_error,
            }),
        );
        outcome.ready
    }
    /// 初次启动初始化结束时固定身份（包含注入降级）；watchdog 不能重新绑定实例。
    async fn capture_injected_launch_identity(&self, _debug_port: u16) {}
    async fn start_bridge_watchdog(
        &self,
        _debug_port: u16,
        _helper_port: u16,
    ) -> anyhow::Result<()> {
        Ok(())
    }
    async fn write_status(&self, status: &str);
    async fn wait_for_codex_exit(
        &self,
        launch: &CodexLaunch,
        debug_port: u16,
    ) -> anyhow::Result<()>;
    async fn wait_for_codex_exit_outcome(
        &self,
        launch: &CodexLaunch,
        debug_port: u16,
    ) -> anyhow::Result<CodexExitKind> {
        self.wait_for_codex_exit(launch, debug_port)
            .await
            .map(|()| CodexExitKind::Stopped)
    }
    async fn shutdown_helper(&self, helper_port: u16);
    async fn terminate_codex(&self, launch: &CodexLaunch);
}

#[derive(Default)]
pub struct DefaultLaunchHooks {
    child: Mutex<Option<Child>>,
    helper: Mutex<Option<HelperRuntime>>,
    bridge_watchdog: Mutex<Option<BridgeWatchdogRuntime>>,
    bridge_reinjector: Mutex<Option<BridgeReinjector>>,
    #[cfg(target_os = "macos")]
    macos_launch_identity: Mutex<Option<(u32, u64)>>,
    #[cfg(windows)]
    packaged_executable: Mutex<Option<PathBuf>>,
    #[cfg(windows)]
    packaged_activation_process: Mutex<Option<crate::windows_integration::TrackedWindowsProcess>>,
    #[cfg(windows)]
    packaged_launch_identity: Mutex<Option<PackagedLaunchIdentity>>,
}

#[cfg(windows)]
#[derive(Default)]
struct PackagedLaunchIdentity {
    browser_id: Option<String>,
    process: Arc<std::sync::OnceLock<crate::windows_integration::TrackedWindowsProcess>>,
}

struct HelperRuntime {
    shutdown: tokio::sync::oneshot::Sender<()>,
    task: tokio::task::JoinHandle<()>,
}

struct BridgeWatchdogRuntime {
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    task: tokio::task::JoinHandle<()>,
}

pub async fn launch_and_inject(options: LaunchOptions) -> anyhow::Result<LaunchHandle> {
    launch_and_inject_with_hooks(options, DefaultLaunchHooks::shared()).await
}

/// 判断错误链里是不是「端口已被占用」。只有这一种失败值得等前任让位重试，
/// 其余（权限不足、地址非法等）重试多少次都一样，直接冒泡更快也更好排查。
pub(crate) fn error_is_address_in_use(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io_error| io_error.kind() == std::io::ErrorKind::AddrInUse)
    })
}

/// 判断错误链里是不是「端口被系统禁止绑定」（issue #2189）。
/// Windows 上 Hyper-V/WSL 会在开机时把动态端口范围（49152-65535）里的一段段端口
/// 划进排除区间，落在区间里的端口 bind 报 os error 10013（PermissionDenied），
/// 和「被进程占用」不是一回事。真正被排除区间划走时重试不会成功，
/// 但重启瞬间旧套接字未放开也会暂时返回同一个错误，所以只有固定端口会在
/// 有限窗口内重试，窗口结束后仍失败才给出对症指引。
fn error_is_bind_forbidden(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(crate::ports::port_bind_forbidden)
    })
}

/// 一次注入重试过程为什么停下（issue #2681）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InjectionStopReason {
    /// 注入成功，可以继续启动流程。
    Succeeded,
    /// 总时长预算耗尽，按失败降级处理。
    BudgetExhausted,
}

impl InjectionStopReason {
    fn as_str(self) -> &'static str {
        match self {
            Self::Succeeded => "succeeded",
            Self::BudgetExhausted => "budget_exhausted",
        }
    }
}

/// 注入重试的结果，供调用方写一条结论日志。
#[derive(Debug, Clone)]
struct InjectionOutcome {
    ready: bool,
    attempts: u32,
    elapsed_ms: u128,
    reason: InjectionStopReason,
    last_error: Option<String>,
}

/// 带总时长预算的注入重试循环（issue #2681）。
///
/// 单次注入失败往往要等 CDP 连接超时（实测约 92 秒），只按次数封顶会让启动器
/// 空转数小时。这里改成到点即停，并把失败日志按 `log_every_attempts` 节流，
/// 既保证「注入失败」能很快反映到界面，也不会把诊断日志刷爆。
///
/// `log_failure` 由调用方注入，是为了让节流行为能在测试里直接数调用次数，
/// 而不必去动进程级的诊断日志路径（那是全局状态，并发测试会互相干扰）。
async fn run_injection_attempts<F, Fut, L>(
    budget: std::time::Duration,
    attempt_budget: std::time::Duration,
    retry_interval: std::time::Duration,
    log_every_attempts: u32,
    mut log_failure: L,
    mut attempt: F,
) -> InjectionOutcome
where
    F: FnMut(u32) -> Fut,
    Fut: Future<Output = anyhow::Result<()>>,
    L: FnMut(u32, &str),
{
    let started = std::time::Instant::now();
    let deadline = started + budget;
    let log_every_attempts = log_every_attempts.max(1);
    let mut attempts = 0u32;
    let mut last_error: Option<String> = None;

    loop {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return InjectionOutcome {
                ready: false,
                attempts,
                elapsed_ms: started.elapsed().as_millis(),
                reason: InjectionStopReason::BudgetExhausted,
                last_error,
            };
        }
        attempts += 1;
        let attempt_timeout = remaining.min(attempt_budget);
        match tokio::time::timeout(attempt_timeout, attempt(attempts)).await {
            Ok(Ok(())) => {
                return InjectionOutcome {
                    ready: true,
                    attempts,
                    elapsed_ms: started.elapsed().as_millis(),
                    reason: InjectionStopReason::Succeeded,
                    last_error: None,
                };
            }
            Ok(Err(error)) => last_error = Some(error.to_string()),
            Err(_) => {
                last_error = Some(format!(
                    "injection attempt timed out after {} ms",
                    attempt_timeout.as_millis()
                ));
            }
        }
        // 首次失败立刻记一条，之后每隔 N 次记一条，避免 100+ 条同内容记录。
        if attempts == 1 || attempts % log_every_attempts == 0 {
            log_failure(attempts, last_error.as_deref().unwrap_or_default());
        }
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return InjectionOutcome {
                ready: false,
                attempts,
                elapsed_ms: started.elapsed().as_millis(),
                reason: InjectionStopReason::BudgetExhausted,
                last_error,
            };
        }
        tokio::time::sleep(remaining.min(retry_interval)).await;
    }
}

/// 把 helper 端口 bind 失败翻译成用户能照着处理的提示。
///
/// 过去只有「端口被占用」会追加中文说明（issue #1933 的重试逻辑），
/// Windows 保留端口区间（os error 10013）直接裸抛英文 bind 报错，
/// 用户既看不懂也不知道为什么混入 Responses key 之后就再也起不来。
fn describe_helper_bind_failure(
    error: anyhow::Error,
    helper_port: u16,
    protocol_proxy_enabled: bool,
    bind_retry_timeout_ms: u64,
) -> anyhow::Error {
    if protocol_proxy_enabled && error_is_address_in_use(&error) {
        let _ = crate::diagnostic_log::append_diagnostic_log(
            "helper.bind_gave_up_on_busy_port",
            serde_json::json!({
                "helper_port": helper_port,
                "waited_ms": bind_retry_timeout_ms,
            }),
        );
        return error.context(format!(
            "协议代理端口 {helper_port} 被其他进程占用，等待 {} 秒后仍未释放。\
             该端口写在 config.toml 的 base_url 里，不能自动改用其他端口；\
             请退出仍在运行的 Codex++ 或占用该端口的程序后重试。",
            bind_retry_timeout_ms / 1000
        ));
    }
    if error_is_bind_forbidden(&error) {
        let _ = crate::diagnostic_log::append_diagnostic_log(
            "helper.bind_forbidden_port",
            serde_json::json!({ "helper_port": helper_port }),
        );
        if cfg!(windows) {
            return error.context(format!(
                "helper 端口 {helper_port} 被 Windows 保留，无法绑定\
                 （os error 10013，常见于 Hyper-V/WSL 开机划走的动态端口排除区间）。\
                 请以管理员运行 netsh interface ipv4 show excludedportrange protocol=tcp \
                 确认该端口是否在排除区间内，重启电脑通常可重新分配；\
                 协议代理模式下也可以设置环境变量 CODEX_PLUS_PROTOCOL_PROXY_PORT \
                 换一个端口后重试。"
            ));
        }
        return error.context(format!(
            "helper 端口 {helper_port} 绑定被系统拒绝，请检查端口占用与权限。"
        ));
    }
    error
}

/// 按 `interval_ms` 重试启动 helper，直到成功或超过 `timeout_ms`。
/// 端口被占用会重试；`retry_forbidden` 为真时，暂时的 10013 也放在同一段等待里。
async fn start_helper_waiting_for_busy_port<F, Fut>(
    mut start: F,
    timeout_ms: u64,
    interval_ms: u64,
    retry_forbidden: bool,
) -> anyhow::Result<()>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = anyhow::Result<()>>,
{
    let mut waited_ms = 0;
    let mut attempts = 0;
    loop {
        attempts += 1;
        let error = match start().await {
            Ok(()) => {
                if attempts > 1 {
                    let _ = crate::diagnostic_log::append_diagnostic_log(
                        "helper.bind_recovered_after_busy_port",
                        serde_json::json!({
                            "attempts": attempts,
                            "waited_ms": waited_ms,
                        }),
                    );
                }
                return Ok(());
            }
            Err(error) => error,
        };
        let retryable =
            error_is_address_in_use(&error) || (retry_forbidden && error_is_bind_forbidden(&error));
        if !retryable || waited_ms >= timeout_ms {
            return Err(error);
        }
        tokio::time::sleep(std::time::Duration::from_millis(interval_ms)).await;
        waited_ms += interval_ms;
    }
}

fn helper_bind_retry_timeout_ms(protocol_proxy_enabled: bool, is_macos: bool) -> u64 {
    if protocol_proxy_enabled {
        PROTOCOL_PROXY_BIND_RETRY_TIMEOUT_MS
    } else if is_macos {
        HELPER_BIND_RETRY_TIMEOUT_MS
    } else {
        0
    }
}

pub fn protocol_proxy_bind_retry_timeout_ms() -> u64 {
    PROTOCOL_PROXY_BIND_RETRY_TIMEOUT_MS
}

pub fn helper_bind_retry_interval_ms() -> u64 {
    HELPER_BIND_RETRY_INTERVAL_MS
}

/// 这次启动如果必须占用写进 `config.toml` 的协议代理端口，返回那个端口。
/// 不需要协议代理时返回 `None`，调用方不应去等一个用不到的端口。
pub fn required_fixed_helper_port(settings: &BackendSettings) -> Option<u16> {
    let enabled =
        relay_protocol_proxy_enabled(settings) || remote_control_provider_proxy_enabled(settings);
    enabled.then(crate::protocol_proxy::protocol_proxy_port)
}

/// 在拉起新 launcher 之前确认固定端口已经能绑定。
/// `probe` 成功表示端口已释放；占用和暂时的 10013 都继续等，其它错误立即返回。
pub fn wait_for_fixed_helper_port(
    port: u16,
    timeout_ms: u64,
    interval_ms: u64,
    mut probe: impl FnMut(u16) -> std::io::Result<()>,
    mut sleep: impl FnMut(u64),
) -> anyhow::Result<()> {
    let mut waited_ms = 0u64;
    loop {
        match probe(port) {
            Ok(()) => return Ok(()),
            Err(error) => {
                let error = anyhow::Error::from(error);
                let retryable = error_is_address_in_use(&error) || error_is_bind_forbidden(&error);
                if !retryable || waited_ms >= timeout_ms {
                    return Err(describe_helper_bind_failure(error, port, true, timeout_ms));
                }
                sleep(interval_ms);
                waited_ms = waited_ms.saturating_add(interval_ms);
            }
        }
    }
}

pub async fn launch_and_inject_with_hooks<H>(
    options: LaunchOptions,
    hooks: H,
) -> anyhow::Result<LaunchHandle>
where
    H: IntoLaunchHooks,
{
    let hooks = hooks.into_launch_hooks();
    let mut debug_port = hooks.select_debug_port(options.debug_port);
    let mut helper_port = hooks.select_helper_port(options.helper_port);
    hooks.begin_extension_session();
    // 被拓展顶替的内置拓展（原生 Fast、强制中文、Work 视图、原生浏览器兼容……）在这次启动里按「关」处理。
    let settings = hooks.effective_settings(hooks.load_settings().await?);
    // 请求体上限必须在 helper 绑定端口、开始接收请求前生效；环境变量优先级更高，
    // 由 configured_http_body_bytes 统一处理。
    set_http_body_limit_bytes(settings.helper_max_request_body_bytes());
    let app_dir = hooks.resolve_app_dir(options.app_dir.as_deref(), &settings)?;
    let status_store = options.status_store.clone();
    let mut helper_started = false;
    let mut launched = None;
    let mut keep_launched_on_error = false;
    let mut status_started_at_ms = 0;
    let mut thread_model_migration = None;

    let result: anyhow::Result<LaunchHandle> = async {
        // issue #2244：冷启动 80~110 秒期间既没有 latest-status 阶段，也没有带耗时的
        // 日志，用户无法区分「正在处理」与「已经卡死」。每个前置步骤前后都打一次
        // 阶段标记与耗时。
        let timeline = LaunchTimeline::new(options.status_store.clone());
        timeline.mark("start_native_browser_compatibility", 5);
        hooks.start_native_browser_compatibility(&settings).await;
        let home = hooks.codex_home_dir();
        timeline.mark("cleanup_unsupported_config", 10);
        hooks.cleanup_unsupported_config(&settings)?;
        crate::relay_config::ensure_windows_sandbox_usable_for_current_user(&home)?;
        if settings.provider_sync_enabled {
            timeline.mark("provider_sync", 15);
            crate::codex_app_state::capture_app_state_snapshot_nonfatal(&home, "launcher.before");
            hooks.run_provider_sync().await?;
            crate::codex_app_state::sync_app_state_after_provider_switch_nonfatal(
                &home,
                "launcher.after_provider_sync",
            );
        }
        // #2947 / #3018：非官方登录时 Codex 每次启动都清空匿名身份的项目，开关打开时启动前挪走账号容器。
        crate::codex_app_state::reconcile_account_scope_nonfatal(
            &home,
            &settings,
            hooks.codex_desktop_running(),
            "launcher.before_launch",
        );
        if hooks.has_pending_remote_control_session_recoveries()
            && hooks.remote_control_session_recovery_is_safe_to_run()
        {
            timeline.mark("remote_control_session_recovery", 25);
            hooks.run_remote_control_session_recovery().await?;
        } else if hooks.has_pending_remote_control_session_recoveries() {
            let _ = crate::diagnostic_log::append_diagnostic_log(
                "launcher.remote_control_session_finalization_deferred",
                serde_json::json!({"reason": "desktop_writer_active"}),
            );
        }
        timeline.mark("dream_skin_theme", 30);
        #[cfg(windows)]
        let _ = crate::dream_skin::sync_dream_skin_base_theme_in_home(
            &home,
            &hooks.state_dir(),
            settings.enhancements_enabled
                && settings.codex_app_dream_skin_enabled
                && !settings.codex_app_dream_skin_paused,
            &settings.codex_app_dream_skin_theme_config,
        )?;
        // 这一步在 #2244 的采样里是嫌疑最大的同步全表扫描，单独标记起止，
        // 从 latest-status 就能看出冷启动时间是否耗在这里。
        timeline.mark("sanitize_historical_model_suffixes", 40);
        match crate::codex_sqlite::sanitize_historical_model_suffixes(&home) {
            Ok(result) if result.updated > 0 => {
                let _ = crate::diagnostic_log::append_diagnostic_log(
                    "launcher.sanitize_historical_model_suffixes",
                    serde_json::json!({
                        "scanned": result.scanned,
                        "updated": result.updated
                    }),
                );
            }
            Ok(_) => {}
            Err(error) => {
                let _ = crate::diagnostic_log::append_diagnostic_log(
                    "launcher.sanitize_historical_model_suffixes_failed",
                    serde_json::json!({
                        "error": error.to_string()
                    }),
                );
            }
        }
        timeline.mark("sanitize_historical_model_suffixes_done", 50);
        // issue #2081：切换时只记录了待迁移项，这里 Codex 尚未启动，再回填旧会话模型。
        // 必须在下面的 align_live_config_model_with_goal_thread 之后执行（#3441）：
        // 对齐要先看到待迁移记录，才能不把用户刚明确切过去的默认模型拉回旧模型。
        // issue #2632：纯 API 供应商下 Work 视图要求 ChatGPT 账号身份，发送即失败。
        // 开关打开时在 Codex 启动前把详情模式写回 Codex 视图；失败不阻断启动。
        match crate::work_view::apply_detail_mode_preference(&home, &settings) {
            Ok(Some(previous)) => {
                let _ = crate::diagnostic_log::append_diagnostic_log(
                    "launcher.work_view_disabled",
                    serde_json::json!({ "previous": previous }),
                );
            }
            Ok(None) => {}
            Err(error) => {
                let _ = crate::diagnostic_log::append_diagnostic_log(
                    "launcher.work_view_disable_failed",
                    serde_json::json!({ "error": error.to_string() }),
                );
            }
        }
        let protocol_proxy_enabled = relay_protocol_proxy_enabled(&settings)
            || remote_control_provider_proxy_enabled(&settings);
        // issue #2264：重启链路上的模型漂移修复。launcher 不重放完整 apply（那会
        // 覆盖 Codex 在 UI 选择后回写的 live 值），只在 live config 的 model 仍是
        // 工具写入的隐式默认且有未归档目标任务时，对齐到目标任务模型。
        if settings.relay_profiles_enabled {
            // 只升级受管目录和指针，不重放 profile 或覆盖用户选定模型。
            if let Err(error) =
                crate::relay_config::migrate_managed_model_catalog_pointer_in_home(&home, &settings)
            {
                let _ = crate::diagnostic_log::append_diagnostic_log(
                    "launcher.model_catalog_pointer_migration_failed",
                    serde_json::json!({ "error": error.to_string() }),
                );
            }
            let profile = settings.active_relay_profile();
            if profile.relay_mode != crate::settings::RelayMode::Official {
                if let Err(error) =
                    crate::relay_config::align_live_config_model_with_goal_thread(&home, &profile)
                {
                    let _ = crate::diagnostic_log::append_diagnostic_log(
                        "launcher.goal_thread_model_align_failed",
                        serde_json::json!({
                            "message": error.to_string(),
                        }),
                    );
                }
            }
        }
        // issue #2081：消费待迁移记录，回填旧会话模型。放在目标模型对齐之后
        // （#3441）：对齐要先看到记录，才能不把用户刚明确切过去的默认模型拉回旧模型。
        let migration = crate::codex_sqlite::ThreadModelMigrationGuard::begin(&home)
            .and_then(|guard| {
                thread_model_migration = Some(guard);
                crate::codex_sqlite::apply_pending_thread_model_migration(
                    &home,
                    settings.thread_model_follow_switch_enabled,
                )
            });
        match migration {
            Ok(0) => {}
            Ok(updated) => {
                let _ = crate::diagnostic_log::append_diagnostic_log(
                    "launcher.thread_model_migration",
                    serde_json::json!({ "updated": updated }),
                );
            }
            Err(error) => {
                let _ = crate::diagnostic_log::append_diagnostic_log(
                    "launcher.thread_model_migration_failed",
                    serde_json::json!({ "error": error.to_string() }),
                );
            }
        }
        if protocol_proxy_enabled {
            timeline.mark("protocol_proxy_config", 55);
            // 端口落在 Windows 排除区间（10013）时永久不可绑，先迁移并持久化，
            // 再写 config.toml，保证 base_url、helper 与路由使用同一个端口（#1163）。
            helper_port = hooks.select_protocol_proxy_port();
            hooks.ensure_active_protocol_proxy_config(&settings).await?;
        }
        if settings.enhancements_enabled || protocol_proxy_enabled {
            // macOS 重启时旧 launcher 的 socket 释放可能稍晚于进程退出。
            timeline.mark("helper_bind", 60);
            let bind_retry_timeout_ms =
                helper_bind_retry_timeout_ms(protocol_proxy_enabled, cfg!(target_os = "macos"));
            start_helper_waiting_for_busy_port(
                || hooks.start_helper(helper_port),
                bind_retry_timeout_ms,
                HELPER_BIND_RETRY_INTERVAL_MS,
                protocol_proxy_enabled,
            )
            .await
            .map_err(|error| {
                describe_helper_bind_failure(
                    error,
                    helper_port,
                    protocol_proxy_enabled,
                    bind_retry_timeout_ms,
                )
            })?;
            helper_started = true;
            timeline.mark("helper_listening", 65);
        }

        // 拓展的启动前脚本与追加的启动参数（codexpp.json 的 `launch`）。
        let extension_launches = extension_launches_for_this_start(&settings, hooks.extension_launches());
        let extension_launch_context = crate::extension_launch::LaunchContext {
            codex_home: home.clone(),
            state_dir: hooks.state_dir(),
            app_dir: app_dir.clone(),
        };
        if !extension_launches.is_empty() {
            timeline.mark("extension_launch_before", 68);
            crate::extension_launch::run_scripts("before", &extension_launch_context, &extension_launches).await;
        }
        let launch_args = crate::extension_launch::merged_launch_args(&settings.codex_extra_args, &extension_launches);
        // 纯 API Key 下解锁 ChatGPT 登录专属入口。放在供应商配置都写完之后：切供应商会去掉
        // `chatgpt_base_url`，这里每次启动补回。关闭时仍指向兼容服务且无法恢复要提示用户。
        timeline.mark("chatgpt_compat", 69);
        reconcile_chatgpt_compat(&home, &settings, hooks.codex_desktop_running()).await?;
        timeline.mark("launch_codex", 70);
        // 启动 Codex 之前清一遍选择器残留：换过模型目录之后，
        // 「最近使用」里会留着上一个目录的模型 ID，用户点到就是必然 400 的模型。
        crate::codex_app_state::prune_stale_model_references_after_switch_nonfatal(
            &home,
            &settings,
            "launcher.before_launch_codex",
        );
        let launch = hooks
            .launch_codex(
                &app_dir,
                debug_port,
                &settings,
                &launch_args,
                &LaunchInstance::from_options(&options),
            )
            .await?;
        debug_port = launch.debug_port().unwrap_or(debug_port);
        launched = Some(launch.clone());
        keep_launched_on_error = true;
        timeline.mark("launch_codex_done", 80);

        let mut injection_degraded = false;
        if settings.enhancements_enabled {
            timeline.mark("ensure_injection", 85);
            let injection_ready = hooks
                .ensure_injection(debug_port, helper_port, &app_dir)
                .await;
            timeline.mark("ensure_injection_done", 95);
            if injection_ready {
                keep_launched_on_error = false;
                if settings.native_model_modules_requested()
                    && let Err(error) = hooks.apply_native_module_patches_on_launch(debug_port).await
                {
                    let _ = crate::diagnostic_log::append_diagnostic_log(
                        "launcher.native_module_patch_failed",
                        serde_json::json!({ "message": error.to_string() }),
                    );
                }
                if let Err(error) = hooks.reload_for_extension_preloads(debug_port).await {
                    let _ = crate::diagnostic_log::append_diagnostic_log(
                        "launcher.extension_preload_reload_failed",
                        serde_json::json!({ "message": error.to_string() }),
                    );
                }
                // 注入成功后页面已加载，此时可以通过 CDP 清理 Electron Local Storage
                // 中残留的带后缀模型名，避免模型选择器继续显示废弃项。
                hooks
                    .sanitize_local_storage_model_suffixes(debug_port)
                    .await;
            } else {
                let degraded = launch_status(
                    "running_degraded",
                    "Codex launched; Codex++ enhancements are still waiting for the page bridge.",
                    debug_port,
                    helper_port,
                    &app_dir,
                );
                options.status_store.save_latest(&degraded)?;
                status_started_at_ms = degraded.started_at_ms;
                hooks.write_status("running_degraded").await;
                injection_degraded = true;
            }
        }

        // 注入降级或只启用协议代理也要固定身份；后台重注入不能为旧启动器换绑实例。
        hooks.capture_injected_launch_identity(debug_port).await;
        if settings.enhancements_enabled {
            hooks.start_bridge_watchdog(debug_port, helper_port).await?;
        }

        if !settings.enhancements_enabled || !injection_degraded {
            timeline.mark("ready", 100);
            let status = launch_status(
                "running",
                "Codex++ launcher ready",
                debug_port,
                helper_port,
                &app_dir,
            );
            options.status_store.save_latest(&status)?;
            status_started_at_ms = status.started_at_ms;
            hooks.write_status("running").await;
        }

        // 全部可失败的启动步骤完成后才创建，错误清理路径不会遗留监督任务。
        let isolated_quota_gate = should_start_isolated_quota_gate(&settings)
            .then(|| IsolatedQuotaGateRuntime::start(debug_port));
        Ok(LaunchHandle {
            debug_port,
            helper_port,
            app_dir: app_dir.clone(),
            launch,
            status_store: status_store.clone(),
            status_started_at_ms,
            helper_started,
            isolated_quota_gate,
            extension_launches,
            extension_launch_context,
            extension_after: Arc::new(tokio::sync::OnceCell::new()),
            hooks: Arc::clone(&hooks),
        })
    }
    .await;

    match result {
        Ok(handle) => {
            if let Some(guard) = thread_model_migration
                && let Err(error) = guard.commit()
            {
                let _ = crate::diagnostic_log::append_diagnostic_log(
                    "launcher.thread_model_migration_commit_failed",
                    serde_json::json!({ "error": error.to_string() }),
                );
            }
            Ok(handle)
        }
        Err(error) => {
            hooks.stop_native_browser_compatibility().await;
            if helper_started {
                hooks.shutdown_helper(helper_port).await;
            }
            if let Some(launch) = &launched {
                if !keep_launched_on_error {
                    hooks.terminate_codex(launch).await;
                }
            }
            let error = match thread_model_migration.map(|guard| guard.rollback()) {
                Some(Err(restore)) => anyhow::anyhow!("{error}；恢复会话模型失败：{restore}"),
                _ => error,
            };
            let message = error.to_string();
            let failure = launch_status("failed", &message, debug_port, helper_port, &app_dir);
            let _ = status_store.save_latest(&failure);
            hooks.write_status("failed").await;
            Err(error)
        }
    }
}

/// 供 launcher 激活已有实例等路径复用：按设置对齐 `~/.codex` 并确保兼容服务在线（#3618）。
pub async fn ensure_chatgpt_compat_reconciled(
    home: &Path,
    settings: &BackendSettings,
) -> anyhow::Result<()> {
    let codex_running = !crate::watcher::find_session_index_cleanup_blocking_processes().is_empty();
    reconcile_chatgpt_compat(home, settings, codex_running).await
}

/// 普通兼容服务错误只记日志。关闭时缺少托管地址的恢复点，需要先修复再启动。
async fn reconcile_chatgpt_compat(
    home: &Path,
    settings: &BackendSettings,
    codex_running: bool,
) -> anyhow::Result<()> {
    // 当前供应商用不了本地账号：设置也退回「不登录」，不再每次启动都试着写、再被拒。
    let fell_back = crate::chatgpt_compat_apply::fall_back_when_blocked(
        home,
        &crate::settings::SettingsStore::default(),
    )
    .unwrap_or(false);
    let enabled = settings.chatgpt_compat_enabled && !fell_back;
    // 资料要在写假登录之前定：登录 token 里也带邮箱和名字。
    crate::chatgpt_compat::set_profile(crate::chatgpt_compat::Profile::from_settings(
        &settings.chatgpt_compat_name,
        &settings.chatgpt_compat_username,
        &settings.chatgpt_compat_email,
    ));
    match crate::chatgpt_compat_apply::reconcile(home, enabled, codex_running) {
        Ok(()) if enabled => {
            if let Err(error) = crate::chatgpt_compat::start().await {
                crate::chatgpt_compat::stop();
                let _ = crate::diagnostic_log::append_diagnostic_log(
                    "launcher.chatgpt_compat_start_failed",
                    serde_json::json!({ "error": error.to_string() }),
                );
                // 不能把登录和刷新地址交给证书归属不明的监听者。
                crate::chatgpt_compat_apply::disable(home)?;
            } else if !codex_running {
                prefer_work_home_nonfatal(home);
            }
        }
        Ok(()) => crate::chatgpt_compat::stop(),
        Err(error) if error.is::<crate::chatgpt_compat_apply::MissingManagedConfigBackup>() => {
            return Err(error);
        }
        Err(error) => {
            crate::chatgpt_compat::stop();
            let _ = crate::diagnostic_log::append_diagnostic_log(
                "launcher.chatgpt_compat_skipped",
                serde_json::json!({ "error": error.to_string() }),
            );
        }
    }
    Ok(())
}

/// 兼容服务开着时，启动桌面要带的环境变量：后端地址、本地证书、token 刷新地址。
///
/// 关着时返回空。证书写不出来时记日志并返回空，桌面会因证书校验失败连不上兼容服务，
/// 但不影响模型请求（模型不经过它）。
fn chatgpt_compat_launch_env(settings: &BackendSettings, app_dir: &Path, home: &Path) -> Vec<(&'static str, String)> {
    // 写入被拒绝（当前供应商依赖登录）时不带环境，Codex 按原样启动。
    if !settings.chatgpt_compat_enabled {
        return Vec::new();
    }
    if !crate::chatgpt_compat_apply::enabled_for(home) {
        let _ = crate::diagnostic_log::append_diagnostic_log(
            "launcher.chatgpt_compat_launch_env_skipped",
            serde_json::json!({ "reason": "config_stash_missing" }),
        );
        return Vec::new();
    }
    let env = crate::chatgpt_compat::launch_env().and_then(|mut env| {
        if crate::codex_login_proxy::active_for(home) {
            env.push(crate::codex_login_proxy::launch_env(app_dir)?);
        }
        Ok(env)
    });
    match env {
        Ok(env) => env,
        Err(error) => {
            let _ = crate::diagnostic_log::append_diagnostic_log(
                "launcher.chatgpt_compat_env_failed",
                serde_json::json!({ "error": error.to_string() }),
            );
            Vec::new()
        }
    }
}

fn prefer_work_home_nonfatal(home: &Path) {
    if let Err(error) = crate::chatgpt_compat_apply::prefer_work_home(home) {
        let _ = crate::diagnostic_log::append_diagnostic_log(
            "launcher.chatgpt_compat_work_home_failed",
            serde_json::json!({ "error": error.to_string() }),
        );
    }
}

fn compat_launch_env_incomplete(env: &[(&str, String)]) -> bool {
    let has = |key: &str| env.iter().any(|(name, value)| *name == key && !value.trim().is_empty());
    !has("CODEX_API_BASE_URL")
        || (crate::codex_login_proxy::active() && !has(crate::codex_login_proxy::CLI_PATH_ENV))
}

/// Codex 刚退出、还没重新启动：把以前写进文件的虚拟账号换成内存登录，返回这次启动该带的环境变量。
/// 若停止 Codex 之前因旧代理入口被占用而算出了残缺环境变量，退出后也一并重算补全。
fn launch_env_after_codex_stopped(
    settings: &BackendSettings,
    app_dir: &Path,
    instance: &LaunchInstance,
    env: Vec<(&'static str, String)>,
) -> Vec<(&'static str, String)> {
    if !settings.chatgpt_compat_enabled {
        return env;
    }
    let home = instance.codex_home.clone().unwrap_or_else(crate::relay_config::default_codex_home_dir);
    match crate::chatgpt_compat_apply::migrate_to_memory(&home) {
        Ok(true) => {
            // 刚迁移到内存登录且旧 Codex 已退出：补写「工作」首页偏好。
            if crate::chatgpt_compat_apply::enabled_for(&home) {
                prefer_work_home_nonfatal(&home);
            }
            codex_launch_env(settings, app_dir, &home)
        }
        Ok(false) => {
            // 兼容登录已在内存或文件模式下生效时，补调一次首页默认「工作」，弥补运行中跳过写入的情况。
            if crate::chatgpt_compat_apply::enabled_for(&home) {
                prefer_work_home_nonfatal(&home);
            }
            if crate::chatgpt_compat_apply::enabled_for(&home) && compat_launch_env_incomplete(&env) {
                codex_launch_env(settings, app_dir, &home)
            } else {
                env
            }
        }
        Err(error) => {
            let _ = crate::diagnostic_log::append_diagnostic_log(
                "launcher.chatgpt_compat_migration_failed",
                serde_json::json!({ "error": error.to_string() }),
            );
            if crate::chatgpt_compat_apply::enabled_for(&home) && compat_launch_env_incomplete(&env) {
                codex_launch_env(settings, app_dir, &home)
            } else {
                env
            }
        }
    }
}

/// 启动 Codex 桌面端时需要透传的额外环境变量（兼容服务 + 可选跳过云会话连接，#3435）。
fn codex_launch_env(settings: &BackendSettings, app_dir: &Path, home: &Path) -> Vec<(&'static str, String)> {
    let mut env = chatgpt_compat_launch_env(settings, app_dir, home);
    #[cfg(windows)]
    if settings.codex_browser_proxy_enabled {
        match crate::browser_repl_proxy::launch_env(&settings.codex_launch_proxy) {
            Ok(entry) => env.extend(entry),
            Err(error) => {
                let _ = crate::diagnostic_log::append_diagnostic_log(
                    "launcher.browser_proxy_unavailable",
                    serde_json::json!({"error": error.to_string()}),
                );
            }
        }
    }
    // app-server 不读 Chromium 参数。沿用各平台的子进程环境传递和 NO_PROXY 回环豁免。
    if let Ok(proxy) = crate::proxy::codex_launch_proxy(&settings.codex_launch_proxy)
        && !proxy.is_empty()
    {
        for key in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY"] {
            env.push((key, proxy.to_owned()));
        }
        #[cfg(not(windows))]
        for key in ["http_proxy", "https_proxy", "all_proxy"] {
            env.push((key, proxy.to_owned()));
        }
    }
    if settings.codex_app_skip_cloud_session {
        env.push(("CODEX_APP_SERVER_FORCE_CLI", "1".to_string()));
    }
    env
}

/// 兼容服务开着时追加的启动参数：信任兼容服务证书的公钥指纹。
fn chatgpt_compat_launch_args(settings: &BackendSettings, home: &Path) -> Vec<String> {
    if !settings.chatgpt_compat_enabled {
        return Vec::new();
    }
    if !crate::chatgpt_compat_apply::enabled_for(home) {
        let _ = crate::diagnostic_log::append_diagnostic_log(
            "launcher.chatgpt_compat_launch_args_skipped",
            serde_json::json!({ "reason": "config_stash_missing" }),
        );
        return Vec::new();
    }
    match crate::chatgpt_compat::spki_hash() {
        Ok(hash) => vec![format!("--ignore-certificate-errors-spki-list={hash}")],
        Err(error) => {
            let _ = crate::diagnostic_log::append_diagnostic_log(
                "launcher.chatgpt_compat_spki_failed",
                serde_json::json!({ "error": error.to_string() }),
            );
            Vec::new()
        }
    }
}

fn should_start_isolated_quota_gate(settings: &BackendSettings) -> bool {
    // 独立门禁脚本不在 renderer bundle 中。增强总开关打开时也必须启动，
    // 否则设置页显示已开启，Codex 页面却完全没有额度解锁注入。
    settings.codex_app_standalone_quota_unlock
}

fn relay_protocol_proxy_enabled(settings: &BackendSettings) -> bool {
    settings.active_relay_uses_protocol_proxy()
}

fn remote_control_provider_proxy_enabled(settings: &BackendSettings) -> bool {
    let profile = settings.active_relay_profile();
    profile.relay_mode == crate::settings::RelayMode::Official && profile.official_mix_api_key
}

pub trait IntoLaunchHooks {
    fn into_launch_hooks(self) -> Arc<dyn LaunchHooks>;
}

impl<T> IntoLaunchHooks for &T
where
    T: LaunchHooks + Clone + 'static,
{
    fn into_launch_hooks(self) -> Arc<dyn LaunchHooks> {
        Arc::new(self.clone())
    }
}

impl IntoLaunchHooks for Arc<dyn LaunchHooks> {
    fn into_launch_hooks(self) -> Arc<dyn LaunchHooks> {
        self
    }
}

impl IntoLaunchHooks for DefaultLaunchHooks {
    fn into_launch_hooks(self) -> Arc<dyn LaunchHooks> {
        Arc::new(self)
    }
}

impl DefaultLaunchHooks {
    /// 激活和退出监控共用同一份进程句柄，包括进入等待后才确认的监听进程。
    #[cfg(windows)]
    pub async fn packaged_listener_exit_probe(
        &self,
    ) -> Option<Box<dyn Fn() -> anyhow::Result<bool> + Send>> {
        let identity = self.packaged_launch_identity.lock().await;
        let process = identity.as_ref()?.process.clone();
        Some(Box::new(move || match process.get() {
            Some(listener) => Ok(!listener.is_alive()?),
            None => Ok(false),
        }))
    }

    pub fn shared() -> Arc<dyn LaunchHooks> {
        Arc::new(Self::default())
    }

    /// Configures the launcher-specific callback used by subsequent watchdog reinjections.
    pub async fn set_bridge_reinjector(&self, reinjector: BridgeReinjector) {
        *self.bridge_reinjector.lock().await = Some(reinjector);
    }

    /// 不再开始重注入，等待已经开始的工作完成后再释放 helper。
    pub async fn stop_bridge_watchdog(&self) {
        let mut slot = self.bridge_watchdog.lock().await;
        if let Some(runtime) = slot.as_mut() {
            if let Some(shutdown) = runtime.shutdown.take() {
                let _ = shutdown.send(());
            }
            // 退出等待可能被宿主 stop 分支取消；保留句柄让外层清理继续等待。
            let _ = (&mut runtime.task).await;
        }
        slot.take();
    }
}

fn helper_bind_host() -> String {
    std::env::var("CODEX_PLUS_HELPER_BIND")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "127.0.0.1".to_string())
}

#[async_trait(?Send)]
impl LaunchHooks for DefaultLaunchHooks {
    fn resolve_app_dir(
        &self,
        app_dir: Option<&Path>,
        settings: &BackendSettings,
    ) -> anyhow::Result<PathBuf> {
        crate::app_paths::resolve_codex_app_dir_with_saved(
            app_dir,
            Some(settings.codex_app_path.as_str()),
        )
        .ok_or_else(|| {
            // issue #2204：原来四种失败原因（不存在 / 是 Codex++ 目录 / 无可执行文件 /
            // 纯自动探测落空）共用一句「Codex App directory not found」，用户看不出
            // 该改什么。这里按来源细分，并保留原句前缀以便既有日志检索与用户既有
            // 报障文本仍能对上。
            let saved = settings.codex_app_path.trim();
            let message = crate::app_paths::describe_codex_app_dir_not_found(app_dir, Some(saved));
            let _ = crate::diagnostic_log::append_diagnostic_log(
                "launcher.app_dir_not_found",
                serde_json::json!({
                    "explicit_app_path": app_dir.map(|path| path.to_string_lossy().to_string()),
                    "saved_app_path": saved,
                    "reason": message,
                }),
            );
            anyhow::anyhow!(message)
        })
    }

    fn select_debug_port(&self, requested: u16) -> u16 {
        crate::ports::select_packaged_codex_debug_port(requested)
    }

    fn select_helper_port(&self, requested: u16) -> u16 {
        crate::ports::select_platform_loopback_port(requested)
    }

    async fn load_settings(&self) -> anyhow::Result<BackendSettings> {
        SettingsStore::default().load()
    }

    fn cleanup_unsupported_config(&self, settings: &BackendSettings) -> anyhow::Result<()> {
        let home = crate::relay_config::default_codex_home_dir();
        crate::relay_config::cleanup_unsupported_approval_policies_in_home(&home)?;
        if let Err(error) =
            crate::relay_config::ensure_managed_session_provider_in_home(&home, settings)
        {
            let _ = crate::diagnostic_log::append_diagnostic_log(
                "launcher.managed_session_provider_repair_failed",
                serde_json::json!({ "message": error.to_string() }),
            );
        }
        Ok(())
    }

    async fn run_provider_sync(&self) -> anyhow::Result<()> {
        anyhow::bail!("provider sync requires launcher hooks with codex-plus-data integration")
    }

    async fn run_remote_control_session_recovery(&self) -> anyhow::Result<()> {
        anyhow::bail!(
            "Remote Control session recovery requires launcher hooks with codex-plus-data integration"
        )
    }

    fn remote_control_session_recovery_is_safe_to_run(&self) -> bool {
        crate::watcher::find_session_index_cleanup_blocking_processes().is_empty()
    }

    fn codex_desktop_running(&self) -> bool {
        !crate::watcher::find_session_index_cleanup_blocking_processes().is_empty()
    }

    async fn apply_active_relay_profile(&self, settings: &BackendSettings) -> anyhow::Result<()> {
        if !settings.relay_profiles_enabled {
            return Ok(());
        }
        let profile = settings.active_relay_profile();
        let home = crate::relay_config::default_codex_home_dir();
        let common_config = crate::relay_config::normalize_config_text(
            &[
                settings.relay_common_config_contents.as_str(),
                settings.relay_context_config_contents.as_str(),
            ]
            .into_iter()
            .map(str::trim)
            .filter(|section| !section.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n"),
        );
        crate::relay_config::apply_relay_profile_with_preservation(
            &home, &profile, &common_config, crate::protocol_proxy::protocol_proxy_port(), settings.relay_preserve_nonprovider_settings,
        )?;
        Ok(())
    }

    async fn ensure_active_protocol_proxy_config(
        &self,
        settings: &BackendSettings,
    ) -> anyhow::Result<()> {
        let home = crate::relay_config::default_codex_home_dir();
        crate::relay_config::ensure_active_protocol_proxy_config_in_home(&home, settings)?;
        Ok(())
    }

    async fn start_helper(&self, helper_port: u16) -> anyhow::Result<()> {
        // 常驻 helper 已经监听同一端口时直接复用：会话不再二次 bind，也不会在
        // Codex 退出时关掉它（本实例没有持有它的 shutdown 句柄）。
        if crate::resident_helper::resident_helper_port() == Some(helper_port) {
            let _ = crate::diagnostic_log::append_diagnostic_log(
                "helper.reuse_resident",
                serde_json::json!({ "helper_port": helper_port }),
            );
            return Ok(());
        }
        let bind_host = helper_bind_host();
        let listener = tokio::net::TcpListener::bind((bind_host.as_str(), helper_port))
            .await
            .with_context(|| {
                format!("failed to bind helper runtime on {bind_host}:{helper_port}")
            })?;
        let _ = crate::diagnostic_log::append_diagnostic_log(
            "helper.listening",
            serde_json::json!({
                "helper_port": helper_port,
                "bind_host": bind_host,
                "address": format!("http://{bind_host}:{helper_port}")
            }),
        );
        // 端口绑定成功后立刻落凭据：Claude 汉化注入的 hook 靠它调用听写路由。
        write_dictation_helper_receipt(helper_port);
        let (shutdown_tx, mut shutdown_rx) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            let _usage_writer = crate::gateway::usage::start_writer();
            loop {
                tokio::select! {
                    _ = &mut shutdown_rx => break,
                    accepted = listener.accept() => {
                        if let Ok((stream, addr)) = accepted {
                            tokio::spawn(async move {
                                let _ = handle_helper_connection(stream, Some(addr)).await;
                            });
                        }
                    }
                }
            }
        });
        *self.helper.lock().await = Some(HelperRuntime {
            shutdown: shutdown_tx,
            task,
        });
        Ok(())
    }

    async fn launch_codex(
        &self,
        app_dir: &Path,
        debug_port: u16,
        _settings: &BackendSettings,
        extra_args: &[String],
        instance: &LaunchInstance,
    ) -> anyhow::Result<CodexLaunch> {
        // 远程控制开着时补上桌面镜像要的开关：Codex 窗口在后台、被挡住时照常出画面，不降帧。
        let mut launch_extra_args = crate::remote_control::with_mirror_launch_args(normalize_codex_extra_args(extra_args));
        // 手改配置也要校验，不能在地址无效时静默直连。
        let proxy = crate::proxy::codex_launch_proxy(&_settings.codex_launch_proxy)?;
        apply_codex_launch_proxy(&mut launch_extra_args, proxy);
        // 兼容服务开着时，让窗口信任它的自签证书（只认这一张，不关闭证书校验）。
        let home = instance.codex_home.clone().unwrap_or_else(crate::relay_config::default_codex_home_dir);
        anyhow::ensure!(
            !_settings.chatgpt_compat_enabled
                || !crate::chatgpt_compat_apply::enabled_for(&home)
                || crate::chatgpt_compat::running(),
            "无法确认本地登录兼容服务的归属，已取消启动"
        );
        launch_extra_args.extend(chatgpt_compat_launch_args(_settings, &home));
        let isolated_multi_instance =
            std::env::var_os("CODEX_PLUS_MULTI_INSTANCE").is_some_and(|value| value == "1");
        // 打包版（MSIX/Store）上的多开必须另走一条路。
        //
        // 主实例走 AUMID 激活，它是 Windows 上唯一能给进程包身份的方式；但 AUMID 激活
        // 只会把已存在的主实例拉到前台，起不出第二份隔离实例。而绕开 AUMID 按路径
        // `CreateProcess` 包内 exe 会丢包身份（APPMODEL_ERROR_NO_PACKAGE / Access denied），
        // 进程秒退、CDP 永不监听——这正是多开在 Windows 上「点了没窗口」的原因。
        //
        // 所以多开改为「包上下文里跑 wrapper」：`Invoke-CommandInDesktopPackage
        // -PreventBreakaway` 让 wrapper 及其子进程都带该 AppId 的包身份，wrapper 内再带
        // 上实例自己的 CODEX_HOME / --user-data-dir / 调试端口拉起 exe。该 cmdlet 属
        // 非契约接口，失败时按下面的 fallback 退回原有按路径启动（至少不比旧行为更差）。
        #[cfg_attr(not(windows), allow(unused_mut))]
        let mut launch_extra_env = codex_launch_env(_settings, app_dir, &home);
        if cfg!(windows) && isolated_multi_instance {
            match launch_packaged_multi_instance(
                app_dir,
                debug_port,
                &launch_extra_args,
                &launch_extra_env,
                instance.state_dir.as_deref(),
                instance.codex_home.as_deref(),
                instance.sqlite_home.as_deref(),
            )
            .await
            {
                Ok(Some(launch)) => return Ok(launch),
                Ok(None) => {}
                Err(error) => {
                    let _ = crate::diagnostic_log::append_diagnostic_log(
                        "launcher.packaged_multi_instance_fallback",
                        serde_json::json!({
                            "app_dir": app_dir,
                            "debug_port": debug_port,
                            "message": format!("{error:#}"),
                        }),
                    );
                }
            }
        }
        if cfg!(windows) && !isolated_multi_instance {
            // issue #2789：Codex++ 以管理员身份运行时，Codex 会被 Chromium 经 explorer 降权
            // 重启而脱离包上下文，这里补上豁免开关（见 `packaged_launch::DO_NOT_DE_ELEVATE_SWITCH`）。
            // 只影响打包版主实例这条分支；未提权时参数原样不变。
            let elevated = crate::windows_integration::current_process_is_elevated();
            let launch_extra_args =
                crate::packaged_launch::packaged_launch_extra_args(&launch_extra_args, elevated);
            // AUMID 解析留在调用点：它要查系统里的 Store 注册表（#2140），是有副作用
            // 的一步；下面的构造函数只做纯拼接。解析不出来（目录名像包、但系统里没
            // 这个包）就不再走打包激活，继续往下按路径启动——与既有回退路径一致。
            let activation =
                crate::app_paths::packaged_app_user_model_id(app_dir).map(|app_user_model_id| {
                    build_packaged_activation(&app_user_model_id, debug_port, &launch_extra_args)
                });
            if let Some(activation) = activation {
                let CodexLaunch::PackagedActivation {
                    app_user_model_id,
                    arguments,
                    ..
                } = &activation
                else {
                    unreachable!();
                };
                // issue #2764：主 Codex 已经开着（开始菜单 / 托盘）但没带本次调试端口时，
                // 单实例锁在它手里，AUMID 激活和包上下文兜底拉起的进程都会把参数交给它后
                // 立即退出，端口永远等不到。先识别出来：「重启 Codex」结束它再启动，
                // 「启动 Codex」直接给出可操作的提示，都不再空跑兜底。
                #[cfg(windows)]
                {
                    let executable = crate::app_paths::build_codex_executable(app_dir);
                    if let Some(blocking) = existing_main_instances_blocking_debug_launch(
                        &executable,
                        debug_port,
                        &launch_extra_args,
                    )
                    .await
                    {
                        let _ = crate::diagnostic_log::append_diagnostic_log(
                            "launcher.packaged_existing_main_instance_blocks_launch",
                            serde_json::json!({
                                "app_user_model_id": app_user_model_id,
                                "debug_port": debug_port,
                                "process_ids": &blocking.process_ids,
                                "reason": format!("{:?}", blocking.reason),
                                "replace": instance.replace_blocking_main_instance,
                            }),
                        );
                        // 「重启 Codex」：先请它们退出、再只结束主进程本身（不连树），等退出后走下面的正常激活。
                        if instance.replace_blocking_main_instance {
                            stop_main_instances_blocking_debug_launch(
                                &executable,
                                debug_port,
                                &launch_extra_args,
                                blocking.process_ids,
                            )
                            .await?;
                            launch_extra_env =
                                launch_env_after_codex_stopped(_settings, app_dir, instance, launch_extra_env);
                        } else {
                            // 「启动 Codex」：不结束用户正在用的 Codex，只提示怎么退出或重启。
                            let executable_name = executable
                                .file_name()
                                .map(|name| name.to_string_lossy().into_owned())
                                .unwrap_or_else(|| "Codex".to_string());
                            let message = match blocking.reason {
                                crate::packaged_launch::BlockingMainInstanceReason::MissingDebugPort => {
                                    crate::packaged_launch::existing_main_instance_blocks_launch_message(
                                        debug_port,
                                        &executable_name,
                                        &blocking.process_ids,
                                    )
                                }
                                crate::packaged_launch::BlockingMainInstanceReason::CompatArgsMismatch => {
                                    crate::packaged_launch::existing_main_instance_compat_mismatch_message(
                                        &executable_name,
                                        &blocking.process_ids,
                                        crate::packaged_launch::expected_compat_spki_arg(
                                            &launch_extra_args,
                                        )
                                        .is_some(),
                                    )
                                }
                            };
                            anyhow::bail!(message);
                        }
                    }
                }
                // 需要透传自定义启动环境变量（如 CODEX_APP_SERVER_FORCE_CLI=1，#3435）时，
                // AUMID 激活无法携带环境变量，直接走包上下文 wrapper 以确保环境变量生效。
                #[cfg(windows)]
                if !launch_extra_env.is_empty() {
                    if _settings.chatgpt_compat_enabled {
                        let env_keys: Vec<&str> =
                            launch_extra_env.iter().map(|(k, _)| *k).collect();
                        let has_spki_arg = crate::packaged_launch::expected_compat_spki_arg(
                            &launch_extra_args,
                        )
                        .is_some();
                        let _ = crate::diagnostic_log::append_diagnostic_log(
                            "launcher.chatgpt_compat_launch_attached",
                            serde_json::json!({
                                "env_keys": env_keys,
                                "has_spki_arg": has_spki_arg,
                                "launch_path": "windows_packaged_context",
                            }),
                        );
                    }
                    let executable = crate::app_paths::build_codex_executable(app_dir);
                    let process = launch_packaged_main_in_package_context(
                        app_dir,
                        app_user_model_id,
                        debug_port,
                        &launch_extra_args,
                        &launch_extra_env,
                        true,
                    )
                    .await?;
                    let discovered_pid = process.as_ref().map(|tracked| tracked.process_id);
                    *self.packaged_executable.lock().await = Some(executable);
                    *self.packaged_activation_process.lock().await = process;
                    *self.packaged_launch_identity.lock().await = None;
                    return Ok(CodexLaunch::PackagedActivation {
                        app_user_model_id: app_user_model_id.clone(),
                        arguments: arguments.clone(),
                        process_id: discovered_pid,
                    });
                }
                // 激活前留一条记录：日志停在这里就说明卡在激活调用本身（#2795）。
                let _ = crate::diagnostic_log::append_diagnostic_log(
                    "launcher.packaged_activation_begin",
                    serde_json::json!({
                        "app_user_model_id": app_user_model_id,
                        "debug_port": debug_port,
                        "elevated": elevated,
                        "arguments": arguments,
                    }),
                );
                match activate_packaged_app(app_user_model_id, arguments).await {
                    Ok(process_id) => {
                        #[cfg(windows)]
                        {
                            let executable = crate::app_paths::build_codex_executable(app_dir);
                            // 立即持有激活 PID，不能在漫长注入之后再按旧 PID 打开进程。
                            let process =
                                match crate::windows_integration::TrackedWindowsProcess::capture(
                                    process_id,
                                    &executable,
                                ) {
                                    Ok(process) => process,
                                    Err(error) => {
                                        let _ = crate::diagnostic_log::append_diagnostic_log(
                                            "launcher.packaged_process_wait_failed_nonfatal",
                                            serde_json::json!({ "process_id": process_id, "message": format!("{error:#}") }),
                                        );
                                        None
                                    }
                                };
                            // issue #2700：Codex 26.1021 起，带调试参数的 AUMID 激活会让
                            // 进程立即退出、调试端口永不监听。这里短暂观察激活结果，确认
                            // 秒退后改走包上下文 wrapper，而不是空等注入预算耗尽。
                            let verdict = verify_packaged_activation(
                                process_id,
                                process.as_ref(),
                                debug_port,
                            )
                            .await;
                            if verdict
                                == crate::packaged_launch::AumidActivationVerdict::FallbackToPackageContext
                            {
                                let _ = crate::diagnostic_log::append_diagnostic_log(
                                    "launcher.packaged_activation_exited_early",
                                    serde_json::json!({
                                        "app_user_model_id": app_user_model_id,
                                        "activation_pid": process_id,
                                        "debug_port": debug_port,
                                    }),
                                );
                                let process = launch_packaged_main_in_package_context(
                                    app_dir,
                                    app_user_model_id,
                                    debug_port,
                                    &launch_extra_args,
                                    &launch_extra_env,
                                    false,
                                )
                                .await?;
                                let discovered_pid = process.as_ref().map(|tracked| tracked.process_id);
                                *self.packaged_executable.lock().await = Some(executable);
                                *self.packaged_activation_process.lock().await = process;
                                *self.packaged_launch_identity.lock().await = None;
                                // 若能从调试端口监听表反查到实际主进程 PID（#3504），直接回填；
                                // 否则退出等待仍按调试端口归属去发现实际进程。
                                return Ok(CodexLaunch::PackagedActivation {
                                    app_user_model_id: app_user_model_id.clone(),
                                    arguments: arguments.clone(),
                                    process_id: discovered_pid,
                                });
                            }
                            *self.packaged_executable.lock().await = Some(executable);
                            *self.packaged_activation_process.lock().await = process;
                            *self.packaged_launch_identity.lock().await = None;
                        }
                        // 不改写打包版 Codex 窗口的 AppUserModelID：保留包身份，任务栏才能
                        // 解析官方图标并与原应用合并分组（#2499、#2668）。
                        return Ok(match activation {
                            CodexLaunch::PackagedActivation {
                                app_user_model_id,
                                arguments,
                                ..
                            } => CodexLaunch::PackagedActivation {
                                app_user_model_id,
                                arguments,
                                process_id: Some(process_id),
                            },
                            CodexLaunch::Process { .. } => unreachable!(),
                        });
                    }
                    Err(error) => {
                        // AUMID 激活失败（例如清单 Application Id 变化）时回退到
                        // 直接执行应用，避免整份配置无法启动。
                        let _ = crate::diagnostic_log::append_diagnostic_log(
                            "launcher.packaged_activation_fallback",
                            serde_json::json!({
                                "app_user_model_id": app_user_model_id,
                                "app_dir": app_dir,
                                "error": error.to_string()
                            }),
                        );
                        // 激活调用超时（#2795）：按路径启动同样拿不到包身份，回退没有意义，
                        // 直接给出可操作的提示。
                        if error
                            .downcast_ref::<crate::packaged_launch::AumidActivationTimedOut>()
                            .is_some()
                        {
                            let executable = crate::app_paths::build_codex_executable(app_dir);
                            let executable_name = executable
                                .file_name()
                                .map(|name| name.to_string_lossy().into_owned())
                                .unwrap_or_else(|| "Codex".to_string());
                            anyhow::bail!(
                                crate::packaged_launch::aumid_activation_timed_out_message(
                                    crate::packaged_launch::AUMID_ACTIVATION_CALL_TIMEOUT
                                        .as_secs(),
                                    &executable_name,
                                )
                            );
                        }
                        // 提权进程激活打包应用必然失败，按路径启动的进程会因缺少
                        // 包身份立即退出、注入也必然失败；此时必须如实失败并给出
                        // 指引，而不是静默回退导致 latest-status.json 误报 running
                        // （issue #2351）。
                        if let Some(reason) = packaged_activation_fallback_block_reason(
                            crate::windows_integration::current_process_is_elevated(),
                        ) {
                            anyhow::bail!("{reason}（激活错误：{error}）");
                        }
                    }
                }
            }
        }

        #[cfg(target_os = "macos")]
        if app_dir.extension().and_then(|value| value.to_str()) == Some("app")
            && !isolated_multi_instance
        {
            *self.macos_launch_identity.lock().await = None;
            let main = crate::watcher::macos_main_process(app_dir, &launch_extra_args)?;
            let expected_spki = launch_extra_args.iter()
                .find_map(|arg| arg.strip_prefix(CHATGPT_COMPAT_SPKI_ARG_PREFIX));
            let compat_args_match = main.as_ref().is_none_or(|process| {
                process.compat_spki.as_deref() == expected_spki
            });
            let owns_cdp = match &main {
                Some(process) => process.owns_debug_listener(
                    debug_port,
                    crate::cdp::endpoint_available,
                    macos_listener_identity,
                )?,
                None => false,
            };
            let launch_action = select_macos_debug_launch_action_with_compat(
                main.is_some(), owns_cdp, compat_args_match,
            );
            if let Some(main) = main {
                if launch_action == MacosDebugLaunchAction::ReuseRunningDebugApp {
                    // 复用时只激活核验过的 PID，避免 open -a 激活同一 bundle 的隔离窗口。
                    anyhow::ensure!(!main.exited()?, "Codex 主实例已更换，请重试");
                    crate::cu_activity::activate_pid(main.pid as i32);
                    return Ok(CodexLaunch::Process {
                        command: Vec::new(),
                        wait_strategy: ProcessWaitStrategy::ExternalWaitCommand,
                        macos_cleanup_policy: Some(MacosCleanupPolicy::SkipQuitBecauseAlreadyRunning),
                    });
                }
                let event = if owns_cdp && !compat_args_match {
                    "launcher.macos_existing_app_compat_mismatch_restart_requested"
                } else {
                    "launcher.macos_existing_app_without_cdp_restart_requested"
                };
                let _ = crate::diagnostic_log::append_diagnostic_log(
                    event,
                    serde_json::json!({ "app_dir": app_dir, "debug_port": debug_port, "pid": main.pid }),
                );
                main.request_quit(app_dir, &launch_extra_args)?;
                let deadline = tokio::time::Instant::now()
                    + std::time::Duration::from_millis(MACOS_DEBUG_TAKEOVER_WAIT_MS);
                while !main.exited()? {
                    anyhow::ensure!(tokio::time::Instant::now() < deadline, "Codex 主实例尚未退出");
                    tokio::time::sleep(std::time::Duration::from_millis(MACOS_DEBUG_TAKEOVER_INTERVAL_MS)).await;
                }
            }
            anyhow::ensure!(
                crate::watcher::macos_main_process(app_dir, &launch_extra_args)?.is_none(),
                "Codex 主实例已经重开，已停止本次启动"
            );
            // 若原始端口属于同一 bundle 的隔离实例，主实例另选空闲端口。
            let debug_port = if crate::ports::can_bind_loopback_port(debug_port) {
                debug_port
            } else {
                crate::ports::find_available_loopback_port()
            };
            let launch_extra_env = launch_env_after_codex_stopped(_settings, app_dir, instance, launch_extra_env);
            let mut command = build_macos_open_command(app_dir, debug_port, &launch_extra_args);
            let no_proxy_env = crate::proxy::codex_launch_no_proxy_env();
            // 兼容服务的后端地址/证书与回环直连 NO_PROXY 都必须用 `open --env` 传给目标 `.app`
            // （macOS LaunchServices 不会把 `open` 进程自身环境透传给拉起的应用，#3618）；
            // `--env` 必须放在 `--args` 之前，之后的内容会原样变成 Codex 的命令行参数。
            let env_args = macos_open_env_args(&launch_extra_env, &no_proxy_env);
            if let Some(index) = command.iter().position(|part| part == "--args") {
                command.splice(index..index, env_args);
            }
            if _settings.chatgpt_compat_enabled {
                let env_keys: Vec<&str> = launch_extra_env.iter().map(|(k, _)| *k).collect();
                let _ = crate::diagnostic_log::append_diagnostic_log(
                    "launcher.chatgpt_compat_launch_attached",
                    serde_json::json!({
                        "env_keys": env_keys,
                        "has_spki_arg": expected_spki.is_some(),
                        "macos_launch_action": format!("{launch_action:?}"),
                    }),
                );
            }
            let executable = command
                .first()
                .ok_or_else(|| anyhow::anyhow!("macOS open command is empty"))?;
            let child = Command::new(executable)
                .args(&command[1..])
                .envs(no_proxy_env)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .context("failed to launch macOS Codex app")?;
            *self.child.lock().await = Some(child);
            return Ok(CodexLaunch::Process {
                command,
                wait_strategy: ProcessWaitStrategy::ExternalWaitCommand,
                macos_cleanup_policy: Some(MacosCleanupPolicy::QuitIfNotPreviouslyRunning),
            });
        }

        let command = build_codex_command(app_dir, debug_port, &launch_extra_args);
        let executable = command
            .first()
            .ok_or_else(|| anyhow::anyhow!("Codex command is empty"))?;
        let mut child_command = Command::new(executable);
        child_command
            .args(&command[1..])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            // 兼容服务与额外启动开关的环境变量随进程环境带给桌面。
            .envs(launch_extra_env.iter().map(|(k, v)| (*k, v.as_str())));
        if let Some(user_data_dir) = multi_instance_user_data_dir_from_args(&launch_extra_args) {
            child_command.env("CODEX_ELECTRON_USER_DATA_PATH", user_data_dir);
        } else if isolated_multi_instance {
            child_command.env_remove("CODEX_ELECTRON_USER_DATA_PATH");
        }
        // 实例状态目录要显式传给子进程：多开原先只靠给 worker 换 HOME，
        // 而 Windows 上 `directories` 走 SHGetKnownFolderPath、不读 HOME。
        if let Some(state_dir) = instance.state_dir.as_deref() {
            child_command.env(crate::paths::STATE_DIR_ENV, state_dir);
        }
        // 发往本地网关 / 协议代理的请求不能被系统代理拦走（issue #3131）。
        child_command.envs(crate::proxy::codex_launch_no_proxy_env());
        #[cfg(windows)]
        child_command.creation_flags(crate::windows_integration::CREATE_NO_WINDOW);
        let child = child_command
            .spawn()
            .with_context(|| format!("failed to launch Codex executable {executable}"))?;
        *self.child.lock().await = Some(child);
        Ok(CodexLaunch::Process {
            command,
            wait_strategy: ProcessWaitStrategy::TrackedChild,
            macos_cleanup_policy: None,
        })
    }

    async fn inject(&self, debug_port: u16, helper_port: u16) -> anyhow::Result<()> {
        retry_injection(debug_port, helper_port).await
    }

    async fn apply_native_module_patches_on_launch(&self, debug_port: u16) -> anyhow::Result<()> {
        apply_native_module_patches_on_launch(debug_port).await
    }

    fn effective_settings(&self, settings: BackendSettings) -> BackendSettings {
        crate::builtin_takeover::mask_settings(settings)
    }

    fn begin_extension_session(&self) {
        // Codex 还开着就不是新的一场会话（多开、补回桥接）：那个页面要是带着「跳过拓展」启动的，现在仍然没有拓展。
        if !self.codex_desktop_running() {
            let _ = crate::user_scripts::default_user_script_manager().end_skipped_session();
        }
    }

    fn extension_launches(&self) -> Vec<(String, Value, crate::extension_launch::ExtensionLaunch)> {
        crate::user_scripts::default_user_script_manager().enabled_launches().unwrap_or_default()
    }

    async fn reload_for_extension_preloads(&self, debug_port: u16) -> anyhow::Result<()> {
        let (_, reload) = crate::user_scripts::default_user_script_manager().enabled_preloads()?;
        if reload {
            reload_page_for_extension_preloads(debug_port).await?;
        }
        Ok(())
    }

    async fn capture_injected_launch_identity(&self, debug_port: u16) {
        #[cfg(target_os = "macos")]
        {
            *self.macos_launch_identity.lock().await = macos_listener_identity(debug_port);
        }
        #[cfg(windows)]
        {
            let mut identity = self.packaged_launch_identity.lock().await;
            if identity.is_some() {
                return;
            }
            let Some(executable) = self.packaged_executable.lock().await.clone() else {
                return;
            };
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
            let mut last_discovery_error = None;
            loop {
                let browser_id = validated_codex_browser_id(debug_port).await;
                let mut process = match crate::windows_integration::capture_debug_listener(
                    debug_port,
                    &executable,
                ) {
                    Ok(process) => process,
                    Err(error) => {
                        let message = format!("{error:#}");
                        if last_discovery_error.as_ref() != Some(&message) {
                            let _ = crate::diagnostic_log::append_diagnostic_log(
                                "launcher.packaged_process_identity_unavailable",
                                serde_json::json!({ "debug_port": debug_port, "message": message }),
                            );
                        }
                        last_discovery_error = Some(message);
                        None
                    }
                };
                let activation = self.packaged_activation_process.lock().await;
                let activation_matches = activation.as_ref().zip(process.as_ref()).is_some_and(
                    |(activation, process)| {
                        activation.process_id == process.process_id
                            && activation.birth_id == process.birth_id
                    },
                );
                drop(activation);
                // target 列表、UUID 和 listener 查询之间可能发生替换；只接受稳定的 Codex UUID。
                let browser_still_matches = if let Some(initial) = browser_id.as_deref() {
                    validated_codex_browser_id(debug_port).await.as_deref() == Some(initial)
                } else {
                    false
                };
                if browser_id.is_some() && !activation_matches && !browser_still_matches {
                    process = None;
                }
                let browser_id = browser_id.filter(|_| browser_still_matches);
                // 无 CDP 页时，已验证可执行文件和句柄的 listener 仍可作为本次进程身份。
                if browser_id.is_some() || process.is_some() {
                    let _ = crate::diagnostic_log::append_diagnostic_log(
                        "launcher.packaged_launch_identity_captured",
                        serde_json::json!({
                            "debug_port": debug_port,
                            "browser_identity_bound": browser_id.is_some(),
                            "process_id": process.as_ref().map(|process| process.process_id),
                            "birth_id": process.as_ref().map(|process| process.birth_id),
                        }),
                    );
                    *identity = Some(PackagedLaunchIdentity {
                        browser_id,
                        process: Arc::new(process.map(std::sync::OnceLock::from).unwrap_or_default()),
                    });
                    return;
                }
                if tokio::time::Instant::now() >= deadline {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            }
        }
        #[cfg(not(windows))]
        let _ = debug_port;
    }
    async fn start_bridge_watchdog(&self, debug_port: u16, helper_port: u16) -> anyhow::Result<()> {
        crate::extension_hooks::watch_default(&crate::user_scripts::default_user_script_manager());
        // 拓展的定时任务跟着托管后台的这个进程走。
        crate::extension_backend::start_scheduler();
        let bridge_reinjector = self.bridge_reinjector.lock().await.clone();
        let (shutdown, mut shutdown_rx) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            #[cfg(any(windows, target_os = "macos"))]
            let pet_cursor_task = tokio::spawn(run_pet_real_mouse_cursor_driver(debug_port));
            let mut observed_browser_id: Option<String> = None;
            let mut bridge_health_failures = 0u8;
            let mut bridge_reinject_backoff = BridgeReinjectBackoff::default();
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(5));
            // Codex can replace the first page while restoring the workspace.
            // Probe only the bridge between regular watchdog ticks during startup.
            let mut startup_probe = tokio::time::interval(std::time::Duration::from_secs(1));
            startup_probe.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let started = tokio::time::Instant::now();
            loop {
                tokio::select! {
                    biased;
                    _ = &mut shutdown_rx => break,
                    _ = interval.tick() => {
                        let current_browser_id = match crate::cdp::browser_identity(debug_port).await {
                            Ok(identity) => identity.browser_id().ok(),
                            Err(_) => None,
                        };
                        let identity_changed = current_browser_id
                            .as_deref()
                            .is_some_and(|current| {
                                browser_identity_changed(observed_browser_id.as_deref(), current)
                            });
                        if let Some(current) = current_browser_id {
                            observed_browser_id = Some(current);
                        }
                        let (pet_result, _) = tokio::join!(
                            sync_pet_real_mouse_overlay(debug_port, helper_port),
                            check_and_reinject_bridge_inner(
                                debug_port,
                                helper_port,
                                identity_changed,
                                bridge_reinjector.clone(),
                                &mut bridge_health_failures,
                                &mut bridge_reinject_backoff,
                            ),
                        );
                        record_pet_overlay_sync_result(debug_port, helper_port, pet_result);
                        startup_probe.reset();
                    }
                    _ = startup_probe.tick(), if started.elapsed().as_secs() < 15 => {
                        check_and_reinject_bridge_inner(
                            debug_port,
                            helper_port,
                            false,
                            bridge_reinjector.clone(),
                            &mut bridge_health_failures,
                            &mut bridge_reinject_backoff,
                        ).await;
                    }
                }
            }
            #[cfg(any(windows, target_os = "macos"))]
            {
                pet_cursor_task.abort();
                let _ = pet_cursor_task.await;
            }
        });
        if let Some(mut runtime) = self
            .bridge_watchdog
            .lock()
            .await
            .replace(BridgeWatchdogRuntime { shutdown: Some(shutdown), task })
        {
            if let Some(shutdown) = runtime.shutdown.take() {
                let _ = shutdown.send(());
            }
            let _ = runtime.task.await;
        }
        Ok(())
    }

    async fn write_status(&self, _status: &str) {}

    async fn wait_for_codex_exit(
        &self,
        launch: &CodexLaunch,
        debug_port: u16,
    ) -> anyhow::Result<()> {
        self.wait_for_codex_exit_outcome(launch, debug_port)
            .await
            .map(|_| ())
    }

    async fn wait_for_codex_exit_outcome(
        &self,
        launch: &CodexLaunch,
        debug_port: u16,
    ) -> anyhow::Result<CodexExitKind> {
        match launch {
            CodexLaunch::Process { .. } => {
                if let Some(mut child) = self.child.lock().await.take() {
                    let _ = child.wait().await;
                }
            }
            CodexLaunch::PackagedActivation { process_id, .. } => {
                #[cfg(windows)]
                {
                    let executable = self
                        .packaged_executable
                        .lock()
                        .await
                        .take()
                        .context("missing packaged Codex executable identity")?;
                    let activation = self.packaged_activation_process.lock().await.take();
                    let identity = self
                        .packaged_launch_identity
                        .lock()
                        .await
                        .take()
                        .unwrap_or_default();
                    return wait_for_windows_packaged_exit(
                        &executable,
                        *process_id,
                        activation,
                        identity,
                        debug_port,
                    )
                    .await;
                }
                #[cfg(not(windows))]
                if let Some(process_id) = process_id {
                    if let Err(error) = wait_for_windows_process_id(*process_id).await {
                        let _ = crate::diagnostic_log::append_diagnostic_log(
                            "launcher.packaged_process_wait_failed_nonfatal",
                            serde_json::json!({
                                "process_id": process_id,
                                "message": format!("{error:#}")
                            }),
                        );
                    }
                }
            }
        }
        // Another Codex process must not keep this launcher holding the native
        // browser monitor. Directly owned processes and this debug port can.
        //
        // 单次探测失败不足以判定退出：macOS 的 `ps` 采样和 `/json` 探测都会在
        // 进程换代/监听重建的空档里瞬断，而这里一旦返回就会关掉 helper，让写死在
        // config.toml 里的 57321 失去对端（见 PackagedExitGrace 的注释）。
        // 传入 Some(...) 包一层，是因为该宽限在 Windows 那条路径上把「进程身份
        // 未知」表示为 None，语义是回落到 cdp_available。
        let mut exit_grace = PackagedExitGrace::default();
        loop {
            let owned_process_alive = launcher_owned_process_alive(launch, debug_port);
            // 已附加会话与桥接共用运行时；CDP 可能发完响应后仍不关闭连接。
            let debug_port_open =
                tokio::task::spawn_blocking(move || crate::cdp::endpoint_available(debug_port))
                    .await?;
            let target_alive = owned_launcher_target_alive(owned_process_alive, debug_port_open);
            if !exit_grace.keep_waiting(Some(target_alive), false, std::time::Instant::now()) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        }
        #[cfg(target_os = "macos")]
        {
            let unattached_main_running = tokio::task::spawn_blocking(|| {
                !crate::watcher::find_macos_codex_processes_without_debug_port().is_empty()
            })
            .await
            .unwrap_or(false);
            if unattached_main_running {
                return Ok(CodexExitKind::UpdatedHandover);
            }
        }
        Ok(CodexExitKind::Stopped)
    }

    async fn shutdown_helper(&self, helper_port: u16) {
        self.stop_bridge_watchdog().await;
        if let Some(runtime) = self.helper.lock().await.take() {
            let _ = runtime.shutdown.send(());
            let _ = runtime.task.await;
            // 只有真正持有 helper 的实例才删除听写凭据：复用了常驻 helper 的
            // 会话收尾时不能把常驻 helper 的凭据删掉。
            remove_dictation_helper_receipt_for_port(helper_port);
        }
        // 会话 helper 启动时会写凭据并覆盖掉常驻 helper 的；收尾后若常驻实例
        // 还在监听，把凭据补回常驻端口，避免听写路由因为凭据指向已关闭端口而失效。
        if let Some(port) = crate::resident_helper::resident_helper_port()
            && port != helper_port
        {
            write_dictation_helper_receipt(port);
        }
    }

    async fn terminate_codex(&self, launch: &CodexLaunch) {
        match launch {
            CodexLaunch::Process {
                wait_strategy: ProcessWaitStrategy::ExternalWaitCommand,
                command,
                macos_cleanup_policy,
            } => {
                if let Some(mut child) = self.child.lock().await.take() {
                    let _ = child.kill().await;
                }
                #[cfg(target_os = "macos")]
                if let (Some(policy), Some(debug_port)) = (macos_cleanup_policy, launch.debug_port())
                    && let Some(app_index) = command.iter().position(|part| part == "-a")
                    && let Some(app_dir) = command.get(app_index + 1).map(Path::new)
                    && let Some(args_index) = command.iter().position(|part| part == "--args")
                    && let Some(args) = command.get(args_index + 1..)
                    && let Ok(Some(main)) = crate::watcher::macos_main_process(app_dir, args)
                    && main.debug_port == Some(debug_port)
                    && policy.permits_quit(self.macos_launch_identity.lock().await.take(), (main.pid, main.birth_micros))
                {
                    let _ = main.request_quit(app_dir, args);
                }
                #[cfg(not(target_os = "macos"))]
                let _ = (command, macos_cleanup_policy);
            }
            CodexLaunch::Process { .. } => {
                if let Some(mut child) = self.child.lock().await.take() {
                    let _ = child.kill().await;
                }
            }
            CodexLaunch::PackagedActivation {
                process_id: Some(process_id),
                ..
            } => {
                let _ = terminate_windows_process_id(*process_id).await;
            }
            CodexLaunch::PackagedActivation {
                process_id: None, ..
            } => {}
        }
    }
}

/// 听写 helper 的凭据文件名。Claude 汉化的注入脚本按同一路径读取，
/// 两边改动必须同步（见 assets/claude-localization/hook.js）。
const DICTATION_HELPER_RECEIPT: &str = "dictation-helper.json";

/// helper 运行期间把端口与能力令牌写进用户态目录。
///
/// 为什么需要它：Claude 汉化的页面脚本没有 Codex 页面的特权桥，只能由主进程 hook
/// 转发听写请求，而 helper 的能力令牌只存在于 launcher 进程内存里。文件限当前用户
/// 可读（0600），helper 停止即删除；令牌也只在 loopback 的听写路由上有效。
fn dictation_helper_receipt_path() -> PathBuf {
    crate::paths::default_app_state_dir().join(DICTATION_HELPER_RECEIPT)
}

fn write_dictation_helper_receipt(helper_port: u16) {
    write_dictation_helper_receipt_at(
        &dictation_helper_receipt_path(),
        helper_port,
        crate::dictation::helper_token(),
    );
    // Claude 页面拓展的后台也由这个 helper 托管，凭据同写同删（见 claude_page_host）。
    write_dictation_helper_receipt_at(
        &crate::claude_page_host::receipt_path(),
        helper_port,
        crate::claude_page_host::token(),
    );
}

fn write_dictation_helper_receipt_at(path: &Path, helper_port: u16, token: &str) {
    let Ok(text) = serde_json::to_vec(&serde_json::json!({
        "port": helper_port,
        "token": token,
    })) else {
        return;
    };
    let Some(parent) = path.parent() else {
        return;
    };
    if std::fs::create_dir_all(parent).is_err() {
        return;
    }
    // 先写临时文件再改名：读到写了一半的凭据会让调用方白失败一轮。
    let temporary = path.with_extension("json.tmp");
    if std::fs::write(&temporary, &text).is_err() {
        return;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o600));
    }
    // Windows 上 rename 不覆盖已存在的目标，先删再加。
    let _ = std::fs::remove_file(path);
    let _ = std::fs::rename(&temporary, path);
}

/// 删除属于指定端口的听写 helper 凭据。
///
/// 同一进程里可能同时存在常驻 helper 与会话 helper（例如协议转换已关闭但
/// 常驻实例还没退出）：只删除端口匹配的凭据，避免一方收尾时把另一方的凭据
/// 误删。凭据整体只在 helper 停止时清理，与旧行为一致。
fn remove_dictation_helper_receipt_for_port(helper_port: u16) {
    remove_dictation_helper_receipt_at_for_port(&dictation_helper_receipt_path(), helper_port);
    remove_dictation_helper_receipt_at_for_port(&crate::claude_page_host::receipt_path(), helper_port);
}

fn remove_dictation_helper_receipt_at_for_port(path: &Path, helper_port: u16) {
    let matches = std::fs::read_to_string(path)
        .ok()
        .and_then(|contents| serde_json::from_str::<Value>(&contents).ok())
        .and_then(|value| value.get("port").and_then(Value::as_u64))
        .is_some_and(|port| port == u64::from(helper_port));
    if matches {
        let _ = std::fs::remove_file(path);
    }
}

/// `/claude-ext/v1/<op>`：只认带本进程令牌的 POST，不接受网页发来的请求（带 Origin 的一律拒绝）。
async fn handle_claude_page_host_connection(
    stream: &mut tokio::net::TcpStream,
    method: &str,
    op: &str,
    request_headers: &str,
    body: &[u8],
) -> anyhow::Result<()> {
    use crate::claude_page_host::{HostError, TOKEN_HEADER, handle, token_matches};
    let refused = |status: u16, message: &str| HostError {
        status,
        code: (status == 403).then_some("unauthorized"),
        message: message.to_string(),
    };
    let from_page = header_value_from_headers(request_headers, "origin").is_some_and(|origin| !origin.trim().is_empty());
    let authorized = header_value_from_headers(request_headers, TOKEN_HEADER).is_some_and(|given| token_matches(given.trim()));
    let outcome = if method != "POST" {
        Err(refused(405, "只接受 POST"))
    } else if from_page || !authorized {
        Err(refused(403, "令牌不对"))
    } else {
        match serde_json::from_slice::<Value>(body) {
            Ok(body) if body.is_object() => handle(op, &body).await,
            _ => Err(refused(400, "请求体必须是 JSON 对象")),
        }
    };
    let (status, reply) = match &outcome {
        Ok(result) => (200, serde_json::json!({ "ok": true, "result": result })),
        Err(error) => (error.status, error.reply()),
    };
    let status_line = match status {
        200 => "200 OK".to_string(),
        400 => "400 Bad Request".to_string(),
        403 => "403 Forbidden".to_string(),
        404 => "404 Not Found".to_string(),
        405 => "405 Method Not Allowed".to_string(),
        other => format!("{other} Error"),
    };
    write_http_response(stream, &status_line, "application/json; charset=utf-8", &serde_json::to_vec(&reply)?).await?;
    stream.shutdown().await?;
    Ok(())
}

/// helper 的连接来自哪个监听。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HelperListener {
    /// 本机回环（默认，原有行为）。
    Loopback,
    /// Windows 上 WSL 虚拟网卡的额外监听（#2773）：只放行网关路径，见 [`crate::wsl_network`]。
    Wsl,
    /// 局域网共享的监听（#4011）：只放行共享路径，见 [`crate::gateway::lan_share`]。
    Lan,
}

/// `/diagnostics/log` 单次上报正文上限（256 KiB），避免日志被异常大包撑爆。
const MAX_DIAGNOSTIC_LOG_BODY_BYTES: usize = 256 * 1024;
/// DreamSkin 图片通过 helper 返回给本地注入页，避免异常大的配置文件一次性撑爆 helper。
const MAX_DREAM_SKIN_IMAGE_BYTES: usize = 16 * 1024 * 1024;
/// 读取单个 HTTP 请求（头 + 正文）的超时上限，防止慢速连接占满 helper。
const HTTP_REQUEST_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

fn is_allowed_local_origin_value(origin: &str) -> bool {
    let trimmed = origin.trim();
    if trimmed.is_empty() {
        return true;
    }
    if trimmed.eq_ignore_ascii_case("app://-")
        || trimmed.eq_ignore_ascii_case("tauri://localhost")
        || trimmed.eq_ignore_ascii_case("http://tauri.localhost")
        || trimmed.eq_ignore_ascii_case("https://tauri.localhost")
    {
        return true;
    }
    let Ok(url) = reqwest::Url::parse(trimmed) else {
        return false;
    };
    if !matches!(url.scheme(), "http" | "https") {
        return false;
    }
    if !url.username().is_empty() || url.password().is_some() {
        return false;
    }
    matches!(
        url.host_str(),
        Some("127.0.0.1" | "localhost" | "[::1]" | "::1")
    )
}

fn has_disallowed_origin_header(request_headers: &str) -> bool {
    request_headers.lines().skip(1).any(|line| {
        line.split_once(':').is_some_and(|(name, value)| {
            name.trim().eq_ignore_ascii_case("origin") && !is_allowed_local_origin_value(value)
        })
    })
}

async fn handle_helper_connection(
    stream: tokio::net::TcpStream,
    remote_addr: Option<SocketAddr>,
) -> anyhow::Result<()> {
    let listener = if stream
        .local_addr()
        .is_ok_and(|addr| addr.ip().is_loopback())
    {
        HelperListener::Loopback
    } else {
        HelperListener::Wsl
    };
    handle_helper_connection_on(stream, remote_addr, listener).await
}

pub(crate) async fn handle_helper_connection_on(
    stream: tokio::net::TcpStream,
    remote_addr: Option<SocketAddr>,
    listener: HelperListener,
) -> anyhow::Result<()> {
    // 所有路由的状态加起来很大。把连接分派独立装箱，避免每层 spawn、select、跨线程
    // 调度时都在调用栈上移动整份请求状态（#3362）。正文继续按入站上限单独管理。
    Box::pin(dispatch_helper_connection(stream, remote_addr, listener)).await
}

async fn dispatch_helper_connection(
    mut stream: tokio::net::TcpStream,
    remote_addr: Option<SocketAddr>,
    listener: HelperListener,
) -> anyhow::Result<()> {
    // 即使上层传入 Loopback，若实际监听绑定到了非回环地址（如 CODEX_PLUS_HELPER_BIND=0.0.0.0
    // 上的局域网网卡），也降级为受限的非回环通道。
    let listener = if listener == HelperListener::Lan {
        HelperListener::Lan
    } else if listener == HelperListener::Loopback
        && stream
            .local_addr()
            .is_ok_and(|addr| addr.ip().is_loopback())
    {
        HelperListener::Loopback
    } else {
        HelperListener::Wsl
    };
    let request = match read_http_request(&mut stream).await {
        Ok(request) => request,
        // 读到请求头后发现提交余量不足，或接收缓冲分配失败：统一回 503 local_memory_pressure，
        // 带上标记头，本机双跳的第一跳不会在同一进程里重发（#3362）。
        Err(error) if error.is_memory_pressure() => {
            proxy_memory::write_pressure_response(&mut stream).await?;
            return Ok(());
        }
        Err(error) => {
            let body = serde_json::to_vec(&serde_json::json!({
                "status": "failed",
                "message": error.to_string()
            }))?;
            write_http_response(
                &mut stream,
                error.status(),
                "application/json; charset=utf-8",
                &body,
            )
            .await?;
            stream.shutdown().await?;
            return Ok(());
        }
    };
    let request_headers = String::from_utf8_lossy(&request.headers);
    let request_line = request_headers.lines().next().unwrap_or_default();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default();
    let raw_path = parts.next().unwrap_or_default();
    let path = raw_path.split('?').next().unwrap_or(raw_path);
    let request_user_agent = header_value_from_headers(&request_headers, "user-agent");
    let request_beta_features =
        header_value_from_headers(&request_headers, "x-codex-beta-features");
    let request_session_id = header_value_from_headers(&request_headers, "session-id");
    let request_thread_id = header_value_from_headers(&request_headers, "thread-id");
    let request_opencode_session =
        header_value_from_headers(&request_headers, "x-opencode-session");
    let request_content_type = header_value_from_headers(&request_headers, "content-type");
    let request_content_encoding = header_value_from_headers(&request_headers, "content-encoding");
    // Skydive 仅接受本机专用令牌。SDP、请求行里的查询串及会话标识均不进通用日志。
    if crate::gateway::skydive::is_path(path) {
        return crate::gateway::skydive::handle(
            &mut stream,
            listener == HelperListener::Loopback,
            method,
            raw_path,
            &request_headers,
            &request.body,
        )
        .await;
    }
    let remote_addr_text = remote_addr.map(|addr| addr.to_string());

    let _ = crate::diagnostic_log::append_diagnostic_log(
        "helper.request",
        serde_json::json!({
            "method": method,
            "path": path,
            // 局域网请求的查询串可能带设备密钥，不进日志。
            "request_line": if listener == HelperListener::Lan { "" } else { request_line },
            "remote_addr": remote_addr_text,
            "body_bytes": request.body.len()
        }),
    );

    // WSL 网卡上的监听只服务网关：网关逐个请求校验 token；helper 其它接口（状态、设置、听写、
    // 不带 token 的本地协议代理）都只给本机回环用，一律拒绝。
    let allowed = match listener {
        HelperListener::Loopback => true,
        HelperListener::Wsl => crate::wsl_network::wsl_listener_allows(path),
        HelperListener::Lan => crate::gateway::lan_share::listener_allows(path),
    };
    if !allowed {
        let body = serde_json::to_vec(&serde_json::json!({
            "status": "forbidden",
            "message": "WSL 网卡上只开放 Codex++ 本地服务接口。"
        }))?;
        write_http_response(&mut stream, "403 Forbidden", "application/json; charset=utf-8", &body)
            .await?;
        log_helper_response("helper.wsl_forbidden", method, path, "403 Forbidden", remote_addr_text);
        stream.shutdown().await?;
        return Ok(());
    }
    if path == "/dictation/claude-stream" {
        let settings = SettingsStore::default().load().unwrap_or_default();
        let settings = crate::dictation::effective_settings(&settings);
        return handle_local_dictation_websocket(
            stream,
            method,
            raw_path,
            &request_headers,
            request.read_ahead,
            &settings,
        )
        .await;
    }
    // 浏览器里的网页能对 127.0.0.1 发「简单请求」（不触发预检），读不到答复，但请求照样执行、照样计费。
    // Agent 都不带 Origin；WS 升级也在路由和鉴权前拦截，免得网页使用上游额度并读取输出。
    if (method == "POST"
        || (method == "GET"
            && header_value_from_headers(&request_headers, "upgrade")
                .is_some_and(|upgrade| upgrade.eq_ignore_ascii_case("websocket"))))
        && is_billable_proxy_path(path)
        && request_headers.lines().skip(1).any(|line| {
            line.split_once(':').is_some_and(|(name, value)| {
                name.trim().eq_ignore_ascii_case("origin") && !value.trim().is_empty()
            })
        })
    {
        let body = serde_json::to_vec(&serde_json::json!({
            "status": "forbidden",
            "message": "本地代理不接受来自网页的请求。"
        }))?;
        write_http_response(&mut stream, "403 Forbidden", "application/json; charset=utf-8", &body)
            .await?;
        stream.shutdown().await?;
        return Ok(());
    }
    // Claude 页面拓展的后台调用（claude-local 的本地服务、补丁副本的主进程 hook、Mods 的 MCP 进程转来的）。
    if let Some(op) = path.strip_prefix(crate::claude_page_host::ROUTE_PREFIX) {
        return handle_claude_page_host_connection(&mut stream, method, op, &request_headers, &request.body).await;
    }
    // 拓展挂的 HTTP 路由（webhook）：/ext/<拓展 id>/…，交给声明了 backend.http 的拓展后台处理。
    if path.starts_with("/ext/") {
        // 拒绝来自第三方网页的跨源请求（非本地非空 Origin），防止网页 CSRF 访问本地拓展后台。
        if has_disallowed_origin_header(&request_headers) {
            let body = serde_json::to_vec(&serde_json::json!({
                "status": "forbidden",
                "message": "拓展路由不接受来自跨源网页的请求。"
            }))?;
            write_http_response(&mut stream, "403 Forbidden", "application/json; charset=utf-8", &body)
                .await?;
            stream.shutdown().await?;
            return Ok(());
        }
        // WebSocket 升级（dsh 的 webServer.registerUpgrade）：交给拓展后台给出的本机 socket，之后字节对拷到连接结束。
        if crate::extension_backend::is_websocket_upgrade(&request_headers) {
            return crate::extension_backend::route_upgrade(&mut stream, raw_path, &request_headers, &request.headers).await;
        }
        let (status, content_type, body) = crate::extension_backend::route_http(method, raw_path, &request_headers, &request.body).await;
        let status_line = format!("{status} {}", if (200..300).contains(&status) { "OK" } else { "Error" });
        write_http_response(&mut stream, &status_line, &content_type, &body).await?;
        stream.shutdown().await?;
        return Ok(());
    }
    if path == "/dream-skin/image" && has_disallowed_origin_header(&request_headers) {
        let body = serde_json::to_vec(&serde_json::json!({
            "status": "forbidden",
            "message": "DreamSkin 图片接口不接受来自跨源网页的请求"
        }))?;
        let response = format!(
            "HTTP/1.1 403 Forbidden\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        stream.write_all(response.as_bytes()).await?;
        stream.write_all(&body).await?;
        stream.shutdown().await?;
        return Ok(());
    }
    if crate::gateway::subscriptions::server::is_subscription_path(path) {
        return crate::gateway::subscriptions::server::handle(
            &mut stream,
            method,
            path,
            &request_headers,
            &request.body,
        )
        .await;
    }
    if crate::gateway::is_gateway_path(path) {
        // 本机启动器转来的请求已经跑过拓展的网关中间件：网关这一层不再跑（见 EXTENSIONS_APPLIED_HEADER）。
        // 带上查询串：Gemini 客户端把 Key 放在 `?key=` 里；网关取出后自己去掉，不进日志。
        return crate::extension_gateway::with_inbound_gateway(
            method,
            path,
            &request_headers,
            Box::pin(crate::gateway::server::handle(
                &mut stream,
                method,
                raw_path,
                &request_headers,
                // 正文整份移交给网关，避免整个流式响应期间保留原文（#3362）。
                request.body,
                request.read_ahead,
                remote_addr_text,
            )),
        )
        .await;
    }
    if matches!(path, "/dictation/transcribe" | "/dictation/status") {
        return handle_dictation_connection(
            &mut stream,
            method,
            path,
            &request_headers,
            &request.body,
            request_content_type.as_deref().unwrap_or_default(),
        )
        .await;
    }
    if crate::protocol_proxy::is_audio_transcriptions_proxy_path(path) && method == "POST" {
        return handle_audio_transcriptions_proxy_connection(
            &mut stream,
            &request.body,
            request_content_type.as_deref(),
            request_user_agent.as_deref(),
            method,
            path,
            remote_addr_text,
        )
        .await;
    }
    if (crate::protocol_proxy::is_image_generations_proxy_path(path)
        || crate::protocol_proxy::is_image_edits_proxy_path(path))
        && method == "OPTIONS"
    {
        write_http_response(
            &mut stream,
            "204 No Content",
            "application/json; charset=utf-8",
            &[],
        )
        .await?;
        stream.shutdown().await?;
        return Ok(());
    }
    if (crate::protocol_proxy::is_image_generations_proxy_path(path)
        || crate::protocol_proxy::is_image_edits_proxy_path(path))
        && method == "POST"
    {
        return handle_image_proxy_connection(
            &mut stream,
            &request.body,
            request_content_type.as_deref(),
            request_user_agent.as_deref(),
            method,
            path,
            remote_addr_text,
        )
        .await;
    }
    if crate::protocol_proxy::is_responses_proxy_path(path) && method == "GET" {
        if !crate::protocol_proxy::is_responses_compact_proxy_path(path) {
            return crate::responses_websocket::handle(&mut stream, &request_headers, request.read_ahead, path, ProxyOpener::Legacy).await;
        }
        let body = serde_json::to_vec(&serde_json::json!({
            "status": "upgrade_required",
            "message": "WebSocket transport is not supported by the local protocol proxy; retry with HTTP."
        }))?;
        write_http_response(
            &mut stream,
            "426 Upgrade Required",
            "application/json; charset=utf-8",
            &body,
        )
        .await?;
        log_helper_response(
            "helper.responses_websocket_upgrade_required",
            method,
            path,
            "426 Upgrade Required",
            remote_addr_text,
        );
        stream.shutdown().await?;
        return Ok(());
    }
    if crate::protocol_proxy::is_responses_proxy_path(path) && method == "POST" {
        let request_body = match decode_proxy_body_limited(
            request.body,
            request_content_encoding.as_deref(),
            configured_http_body_bytes(),
        ) {
            Ok(body) => body,
            Err(error) if error.is::<proxy_memory::MemoryPressure>() => {
                proxy_memory::write_pressure_response(&mut stream).await?;
                log_helper_response(
                    "helper.protocol_proxy_decode_memory_pressure",
                    method,
                    path,
                    "503 Service Unavailable",
                    remote_addr_text,
                );
                return Ok(());
            }
            Err(error) => {
                let body = serde_json::to_vec(&serde_json::json!({
                    "status": "failed",
                    "message": error.to_string()
                }))?;
                write_http_response(
                    &mut stream,
                    "400 Bad Request",
                    "application/json; charset=utf-8",
                    &body,
                )
                .await?;
                log_helper_response(
                    "helper.protocol_proxy_decode_failed",
                    method,
                    path,
                    "400 Bad Request",
                    remote_addr_text,
                );
                stream.shutdown().await?;
                return Ok(());
            }
        };
        // 只有转给网关的那一跳才用得上（见 handle_protocol_proxy_connection），这里先取出来（#2783）。
        let request_client_identity =
            crate::protocol_proxy::codex_client_identity_headers(&request_headers);
        return handle_protocol_proxy_connection(
            &mut stream,
            &request_body,
            request_user_agent.as_deref(),
            request_beta_features.as_deref(),
            crate::protocol_proxy::ProxySessionHeaders {
                session_id: request_session_id.as_deref(),
                thread_id: request_thread_id.as_deref(),
                opencode_session: request_opencode_session.as_deref(),
                client_identity: &request_client_identity,
            },
            method,
            path,
            remote_addr_text,
            ProxyOpener::Legacy,
        )
        .await;
    }
    let request_body = String::from_utf8_lossy(&request.body);
    if crate::protocol_proxy::is_chat_completions_proxy_path(path) && method == "POST" {
        return handle_chat_completions_proxy_connection(
            &mut stream,
            &request_body,
            request_user_agent.as_deref(),
            method,
            path,
            remote_addr_text,
        )
        .await;
    }
    if crate::protocol_proxy::is_models_proxy_path(path) && matches!(method, "GET" | "OPTIONS") {
        return handle_models_proxy_connection(
            &mut stream,
            request_user_agent.as_deref(),
            method,
            path,
            remote_addr_text,
        )
        .await;
    }

    let (status, body, content_type, log_event) = if path == "/backend/status"
        && matches!(method, "GET" | "POST" | "OPTIONS")
    {
        (
            "200 OK".to_string(),
            serde_json::to_vec(&serde_json::json!({
                "status": "ok",
                "message": "后端已连接",
                "version": crate::version::VERSION,
                "hideOfficialUsageAlert": crate::assets::hide_official_usage_alert_config(
                    &crate::settings::SettingsStore::default().load().unwrap_or_default()
                ),
                "transport": "http-helper"
            }))?,
            "application/json; charset=utf-8".to_string(),
            "helper.backend_status_ok",
        )
    } else if path == "/proxy-status" && matches!(method, "GET" | "POST" | "OPTIONS") {
        (
            "200 OK".to_string(),
            serde_json::to_vec(&crate::request_log::proxy_status_snapshot())?,
            "application/json; charset=utf-8".to_string(),
            "",
        )
    } else if path == "/diagnostics/log" && matches!(method, "POST" | "OPTIONS") {
        if has_disallowed_origin_header(&request_headers) {
            (
                "403 Forbidden".to_string(),
                serde_json::to_vec(&serde_json::json!({
                    "status": "forbidden",
                    "message": "诊断日志接口不接受来自跨源网页的请求"
                }))?,
                "application/json; charset=utf-8".to_string(),
                "helper.diagnostics_log_forbidden",
            )
        } else if method == "POST" && request.body.len() > MAX_DIAGNOSTIC_LOG_BODY_BYTES {
            (
                "413 Payload Too Large".to_string(),
                serde_json::to_vec(&serde_json::json!({
                    "status": "failed",
                    "message": format!(
                        "诊断日志请求体超过 {} KiB 上限",
                        MAX_DIAGNOSTIC_LOG_BODY_BYTES / 1024
                    )
                }))?,
                "application/json; charset=utf-8".to_string(),
                "helper.diagnostics_log_too_large",
            )
        } else {
            if method == "POST" {
                let detail =
                    serde_json::from_str::<serde_json::Value>(&request_body).unwrap_or_else(|error| {
                        serde_json::json!({
                            "parse_error": error.to_string(),
                            "raw": request_body
                        })
                    });
                let event = detail
                    .get("event")
                    .and_then(serde_json::Value::as_str)
                    .map(sanitize_diagnostic_event)
                    .unwrap_or_else(|| "event".to_string());
                let _ = crate::diagnostic_log::append_diagnostic_log(
                    &format!("renderer.{event}"),
                    detail,
                );
            }
            (
                "200 OK".to_string(),
                serde_json::to_vec(&serde_json::json!({
                    "status": "ok",
                    "message": "日志已记录"
                }))?,
                "application/json; charset=utf-8".to_string(),
                "helper.diagnostics_log_ok",
            )
        }
    } else if path == "/dream-skin/image" && matches!(method, "GET" | "OPTIONS") {
        if method == "OPTIONS" {
            (
                "200 OK".to_string(),
                Vec::new(),
                "application/octet-stream".to_string(),
                "helper.dream_skin_image_options",
            )
        } else {
            dream_skin_image_response()
        }
    } else {
        (
            "404 Not Found".to_string(),
            serde_json::to_vec(&serde_json::json!({
                "status": "failed",
                "message": "未知后端路径"
            }))?,
            "application/json; charset=utf-8".to_string(),
            "helper.unknown_path",
        )
    };
    if !log_event.is_empty() {
        let _ = crate::diagnostic_log::append_diagnostic_log(
            log_event,
            serde_json::json!({
                "method": method,
                "path": path,
                "status": status,
                "remote_addr": remote_addr_text
            }),
        );
    }
    let response = if method == "OPTIONS" {
        format!(
            "HTTP/1.1 204 No Content\r\nAccess-Control-Allow-Origin: *\r\nAccess-Control-Allow-Methods: GET, POST, OPTIONS\r\nAccess-Control-Allow-Headers: Content-Type, Authorization\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )
    } else {
        format!(
            "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nAccess-Control-Allow-Origin: *\r\nAccess-Control-Allow-Methods: GET, POST, OPTIONS\r\nAccess-Control-Allow-Headers: Content-Type, Authorization\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
    };
    stream.write_all(response.as_bytes()).await?;
    if method != "OPTIONS" {
        stream.write_all(&body).await?;
    }
    stream.shutdown().await?;
    Ok(())
}

#[cfg(test)]
pub(crate) fn decode_protocol_proxy_request_body(
    body: &[u8],
    content_encoding: Option<&str>,
) -> anyhow::Result<String> {
    decode_proxy_body_limited(body, content_encoding, configured_http_body_bytes())
}

/// 同 [`decode_protocol_proxy_request_body`]，但接管正文：未压缩时直接把缓冲移交给 String，不再复制一份。
/// 分配失败时返回 [`proxy_memory::MemoryPressure`]（调用方回 503）。
pub(crate) fn decode_protocol_proxy_request_body_owned(
    body: Vec<u8>,
    content_encoding: Option<&str>,
) -> anyhow::Result<String> {
    decode_proxy_body_limited(body, content_encoding, configured_http_body_bytes())
}

/// zstd 解码允许的最大窗口（2^23 = 8 MiB）。正常客户端的压缩级别用不到更大的窗口；
/// 帧头声明超大窗口的「压缩炸弹」在分配之前就被拒绝。
const ZSTD_WINDOW_LOG_MAX: u32 = 23;
/// 解码时每次从解压器读取的块大小。
const ZSTD_READ_CHUNK: usize = 64 * 1024;
/// 解码缓冲每次至少增长这么多；之后按当前长度的一半增长，且不超过上限。
const ZSTD_GROW_MIN: usize = 1024 * 1024;

fn decode_memory_pressure() -> anyhow::Error {
    anyhow::Error::new(proxy_memory::MemoryPressure)
}

/// zstd 自己的分配失败（创建解压上下文、窗口缓冲）映射成内存压力；
/// 「帧需要过多内存」属于窗口超限，是请求本身的问题，照旧按 400 处理。
fn zstd_io_error(error: std::io::Error) -> anyhow::Error {
    if error.kind() == std::io::ErrorKind::OutOfMemory
        || error.to_string().to_ascii_lowercase().contains("allocation")
    {
        decode_memory_pressure()
    } else {
        error.into()
    }
}

fn decode_zstd_limited(body: &[u8], max_body_bytes: usize) -> anyhow::Result<Vec<u8>> {
    let mut decoder = zstd::stream::read::Decoder::new(std::io::Cursor::new(body)).map_err(zstd_io_error)?;
    decoder.window_log_max(ZSTD_WINDOW_LOG_MAX).map_err(zstd_io_error)?;
    let mut chunk = vec![0_u8; ZSTD_READ_CHUNK];
    let mut decoded: Vec<u8> = Vec::new();
    loop {
        let read = match decoder.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(zstd_io_error(error)),
        };
        if decoded.len().saturating_add(read) > max_body_bytes {
            anyhow::bail!("解压后的请求体超过大小限制");
        }
        // 不用 read_to_end 的翻倍增长：按 1.5 倍、封顶到上限地可失败扩容，
        // 分配失败时回 503，而不是让进程在堆分配里中止。
        if decoded.capacity() - decoded.len() < read {
            let grow = (decoded.len() / 2)
                .max(ZSTD_GROW_MIN)
                .max(read)
                .min(max_body_bytes - decoded.len());
            decoded.try_reserve_exact(grow).map_err(|_| decode_memory_pressure())?;
        }
        decoded.extend_from_slice(&chunk[..read]);
    }
    Ok(decoded)
}

fn decode_proxy_body_limited<'a>(
    body: impl Into<std::borrow::Cow<'a, [u8]>>,
    content_encoding: Option<&str>,
    max_body_bytes: usize,
) -> anyhow::Result<String> {
    let body = body.into();
    let encoding = content_encoding.unwrap_or_default().trim();
    let decoded = if encoding.is_empty() || encoding.eq_ignore_ascii_case("identity") {
        // 常驻 helper 已拥有正文，直接移交给 String。借用正文的网关调用仍可保留原文。
        body.into_owned()
    } else if encoding.eq_ignore_ascii_case("zstd") {
        decode_zstd_limited(body.as_ref(), max_body_bytes)?
    } else {
        anyhow::bail!("不支持的 Content-Encoding：{encoding}");
    };

    match String::from_utf8(decoded) {
        Ok(text) => Ok(text),
        // 请求体里混进非 UTF-8 字节（多半是工具输出被截断在多字节字符中间）时不再整单拒绝：
        // 原先这里直接 400，长会话里一个坏字节会让这个线程之后的每一轮都报同样的错（#2900）。
        // 坏字节换成 U+FFFD 照常转发（JSON 结构是 ASCII，不受影响），记一条诊断方便追来源。
        Err(error) => {
            let offset = error.utf8_error().valid_up_to();
            let text = String::from_utf8_lossy(error.as_bytes()).into_owned();
            let _ = crate::diagnostic_log::append_diagnostic_log(
                "protocol_proxy.request_body_invalid_utf8",
                serde_json::json!({ "firstInvalidOffset": offset, "bodyBytes": error.as_bytes().len() }),
            );
            Ok(text)
        }
    }
}

fn dream_skin_image_response() -> (String, Vec<u8>, String, &'static str) {
    let not_found = || {
        (
            "404 Not Found".to_string(),
            serde_json::to_vec(&serde_json::json!({
                "status": "failed",
                "message": "皮肤图片未启用或图片不可用"
            }))
            .unwrap_or_default(),
            "application/json; charset=utf-8".to_string(),
            "helper.dream_skin_image_not_found",
        )
    };
    let settings = SettingsStore::default().load().unwrap_or_default();
    if !settings.codex_app_dream_skin_enabled {
        return not_found();
    }
    let image_path = PathBuf::from(settings.codex_app_dream_skin_image_path.trim());
    if image_path.as_os_str().is_empty() || !image_path.is_file() {
        let (content_type, image) = crate::assets::dream_skin_default_image();
        return (
            "200 OK".to_string(),
            image,
            content_type.to_string(),
            "helper.dream_skin_default_image_ok",
        );
    }
    let Some(content_type) = overlay_image_content_type(&image_path) else {
        return not_found();
    };
    match read_dream_skin_image(&image_path) {
        Some(bytes) => (
            "200 OK".to_string(),
            bytes,
            content_type.to_string(),
            "helper.dream_skin_image_ok",
        ),
        None => not_found(),
    }
}

fn read_dream_skin_image(path: &Path) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    let file = std::fs::File::open(path).ok()?;
    file.take((MAX_DREAM_SKIN_IMAGE_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() <= MAX_DREAM_SKIN_IMAGE_BYTES).then_some(bytes)
}

/// 系统鼠标的逻辑坐标（与 Electron 的 window.screenX/screenY 同一坐标系）。拓展经 `/system/cursor-position` 读，
/// 用来写出与「桌宠跟随鼠标」等价的功能。只支持 Windows 与 macOS。
pub fn cursor_position() -> anyhow::Result<(i32, i32)> {
    logical_cursor_position()
}

fn logical_cursor_position() -> anyhow::Result<(i32, i32)> {
    #[cfg(windows)]
    {
        return windows_logical_cursor_position();
    }
    #[cfg(target_os = "macos")]
    {
        return macos_logical_cursor_position();
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        anyhow::bail!("logical cursor position is only available on Windows and macOS")
    }
}

/// CoreGraphics 全局坐标：主屏左上为原点、Y 向下、单位是点（DIP），
/// 与 Electron 的 window.screenX/screenY 一致。不要用 NSEvent.mouseLocation（左下原点）。
#[cfg(target_os = "macos")]
fn macos_logical_cursor_position() -> anyhow::Result<(i32, i32)> {
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CGPoint {
        x: f64,
        y: f64,
    }
    #[link(name = "CoreGraphics", kind = "framework")]
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CGEventCreate(source: *const std::ffi::c_void) -> *mut std::ffi::c_void;
        fn CGEventGetLocation(event: *mut std::ffi::c_void) -> CGPoint;
        fn CFRelease(cf: *mut std::ffi::c_void);
    }
    unsafe {
        let event = CGEventCreate(std::ptr::null());
        if event.is_null() {
            anyhow::bail!("CGEventCreate failed");
        }
        let point = CGEventGetLocation(event);
        CFRelease(event);
        Ok((point.x.round() as i32, point.y.round() as i32))
    }
}

#[cfg(all(test, target_os = "macos"))]
#[test]
fn macos_logical_cursor_position_uses_points_from_core_graphics() {
    let (x, y) = macos_logical_cursor_position().expect("CGEventGetLocation should succeed");
    let _ = (x, y);
}

#[cfg(windows)]
fn windows_logical_cursor_position() -> anyhow::Result<(i32, i32)> {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::UI::HiDpi::{
        DPI_AWARENESS_CONTEXT_UNAWARE_GDISCALED, SetThreadDpiAwarenessContext,
    };
    use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;

    let previous = unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_UNAWARE_GDISCALED) };
    if previous.0.is_null() {
        anyhow::bail!("SetThreadDpiAwarenessContext failed");
    }
    let mut point = POINT::default();
    let result = unsafe { GetCursorPos(&mut point) };
    unsafe {
        SetThreadDpiAwarenessContext(previous);
    }
    result.ok().context("GetCursorPos failed")?;
    Ok((point.x, point.y))
}

fn overlay_image_content_type(path: &Path) -> Option<&'static str> {
    match path
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("png") => Some("image/png"),
        Some("jpg") | Some("jpeg") => Some("image/jpeg"),
        Some("webp") => Some("image/webp"),
        Some("gif") => Some("image/gif"),
        Some("bmp") => Some("image/bmp"),
        _ => None,
    }
}

async fn handle_models_proxy_connection(
    stream: &mut tokio::net::TcpStream,
    request_user_agent: Option<&str>,
    method: &str,
    path: &str,
    remote_addr_text: Option<String>,
) -> anyhow::Result<()> {
    if method == "OPTIONS" {
        write_http_response(
            stream,
            "204 No Content",
            "application/json; charset=utf-8",
            &[],
        )
        .await?;
        stream.shutdown().await?;
        return Ok(());
    }
    let mut upstream = match crate::protocol_proxy::open_models_proxy_request(request_user_agent)
        .await
    {
        Ok(upstream) => upstream,
        Err(error) => {
            let body = serde_json::to_vec(
                &serde_json::json!({                 "status": "failed",                 "message": error.to_string()             }),
            )?;
            write_http_response(
                stream,
                "502 Bad Gateway",
                "application/json; charset=utf-8",
                &body,
            )
            .await?;
            log_helper_proxy_failure(
                "helper.models_proxy_failed",
                method,
                path,
                &error.to_string(),
                remote_addr_text,
            );
            stream.shutdown().await?;
            return Ok(());
        }
    };
    let status = upstream.status();
    let is_success = upstream.is_success();
    let content_type = if upstream.content_type.is_empty() {
        "application/json; charset=utf-8".to_string()
    } else {
        upstream.content_type.clone()
    };
    let body = upstream.read_body().await?;
    write_http_response(stream, &status, &content_type, &body).await?;
    log_helper_response(
        if is_success {
            "helper.models_proxy_ok"
        } else {
            "helper.models_proxy_upstream_error"
        },
        method,
        path,
        &status,
        remote_addr_text,
    );
    stream.shutdown().await?;
    Ok(())
}
/// 单次协议代理请求的日志草稿。
///
/// 用 Drop 兜底写盘：这个函数分支很多（错误、非 2xx、原生压缩、流式、协议转换），
/// 每个分支都手写一遍落盘容易漏；字段在分支里按需补齐，析构时统一写一条记录。
pub(crate) struct ProxyRequestLog {
    started: std::time::Instant,
    pub(crate) entry: crate::request_log::RequestLogEntry,
    /// 仅供本次下游交付使用。还原表含原文，不能进入请求日志及其序列化快照。
    pub(crate) redaction: Option<Box<crate::gateway::redaction::RedactionSession>>,
    written: bool,
    /// 不进请求日志：Codex 以官方身份接入网关时，本地代理这一跳只是转给网关，
    /// 网关那一跳会记一条带 Agent 与路由的，这里不重复记。
    silent: bool,
    final_response_eligible: bool,
}

impl ProxyRequestLog {
    pub(crate) fn begin(
        method: &str,
        path: &str,
        request: Option<&Value>,
        thread_id: Option<String>,
    ) -> Self {
        Self::begin_with(method, path, request, thread_id, false)
    }

    pub(crate) fn begin_with(
        method: &str,
        path: &str,
        request: Option<&Value>,
        thread_id: Option<String>,
        silent: bool,
    ) -> Self {
        // 拓展用 gateway.replaces 关掉 builtin:request-log：这次请求不进请求日志与用量统计，由拓展自己记。
        let silent = silent || crate::extension_gateway::builtin_replaced("builtin:request-log");
        let started_at_ms = current_time_ms();
        let model = request
            .and_then(|request| request.get("model"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let log = Self {
            started: std::time::Instant::now(),
            entry: crate::request_log::RequestLogEntry {
                route: None,
                purpose: request.and_then(crate::request_log::request_purpose),
                locally_rejected: false,
                context_summary: None,
                id: crate::request_log::RequestLogEntry::new_id(started_at_ms),
                timestamp_ms: started_at_ms,
                started_at_ms,
                duration_ms: 0,
                method: method.to_string(),
                path: path.to_string(),
                status_code: 0,
                success: false,
                stream: false,
                model,
                thread_id,
                upstream_model: String::new(),
                relay_id: String::new(),
                relay_name: String::new(),
                account_identity: None,
                wire_api: String::new(),
                attempts: 0,
                auto_retries: 0,
                retry_reasons: Vec::new(),
                attempt_details: Vec::new(),
                state: Some("running".to_string()),
                first_token_ms: None,
                upstream_started_at_ms: None,
                estimated_output_tokens: None,
                phase: Some("requesting".to_string()),
                error: None,
                stream_outcome: None,
                usage: None,
                cache_hit_ratio: None,
                final_response_evidence: None,
                final_response_id: None,
                agent: None,
                request_body_bytes: None,
                inline_image_count: None,
                inline_image_bytes: None,
                payload_shrunk: None,
            },
            written: false,
            silent,
            redaction: None,
            final_response_eligible: false,
        };
        if !silent {
            crate::request_log::start_request(&log.entry);
        }
        log
    }

    pub(crate) fn set_agent(&mut self, agent: &crate::tools::ToolId) {
        self.entry.agent = Some(agent.as_str().to_string());
        self.update_running();
    }

    /// 网关自己写出响应（不经 `UpstreamProxyResponse`）时记录路由痕迹。
    pub(crate) fn record_trace(
        &mut self,
        trace: &crate::request_log::RequestTrace,
        status_code: u16,
        stream: bool,
    ) {
        self.final_response_eligible = false;
        self.entry.final_response_evidence = None;
        self.entry.final_response_id = None;
        self.entry.status_code = status_code;
        self.entry.success = (200..300).contains(&status_code);
        self.entry.stream = stream;
        self.entry.relay_id = trace.relay_id.clone();
        self.entry.relay_name = trace.relay_name.clone();
        self.entry.upstream_model = trace.upstream_model.clone();
        self.entry.wire_api = trace.wire_api.clone();
        self.entry.attempts = trace.attempts;
        self.entry.auto_retries = trace.auto_retries;
        self.entry.retry_reasons = trace.retry_reasons.clone();
        self.entry.attempt_details = trace.attempt_details.clone();
        self.entry.upstream_started_at_ms = trace.attempt_started_at_ms;
        self.entry.apply_payload_stats(trace);
        if let Some(first_output_at_ms) = trace.first_output_at_ms {
            self.entry.first_token_ms =
                Some(first_output_at_ms.saturating_sub(self.entry.started_at_ms));
        }
        self.update_running();
    }

    pub(crate) fn record_upstream(&mut self, upstream: &crate::protocol_proxy::UpstreamProxyResponse) {
        self.entry.final_response_evidence = None;
        self.entry.final_response_id = None;
        self.final_response_eligible = matches!(upstream.wire_api,
            crate::protocol_proxy::UpstreamWireApi::Responses | crate::protocol_proxy::UpstreamWireApi::ChatCompletions)
            && !upstream.compaction
            && !upstream.native_compaction_passthrough
            && !upstream.exec_adapted
            && crate::extension_gateway::final_response_path_verified(
                self.entry.agent.as_deref() == Some("codex"),
            )
            && upstream.request_trace.as_ref().is_some_and(|trace| {
                trace.upstream_model_bound
                    && !trace.upstream_model.trim().is_empty()
                    && !trace.relay_id.trim().is_empty()
                    && trace.relay_id != crate::gateway::apply::CODEX_GATEWAY_RELAY_ID
            });
        self.entry.status_code = upstream.status_code;
        self.entry.success = upstream.is_success();
        self.entry.stream = upstream.is_stream;
        if let Some(trace) = &upstream.request_trace {
            self.entry.relay_id = trace.relay_id.clone();
            self.entry.relay_name = trace.relay_name.clone();
            self.entry.upstream_model = trace.upstream_model.clone();
            self.entry.wire_api = trace.wire_api.clone();
            self.entry.attempts = trace.attempts;
            self.entry.auto_retries = trace.auto_retries;
            self.entry.retry_reasons = trace.retry_reasons.clone();
            self.entry.attempt_details = trace.attempt_details.clone();
            self.entry.upstream_started_at_ms = trace.attempt_started_at_ms;
            self.entry.apply_payload_stats(trace);
            if let Some(first_output_at_ms) = trace.first_output_at_ms {
                self.entry.first_token_ms =
                    Some(first_output_at_ms.saturating_sub(self.entry.started_at_ms));
            }
        }
        self.update_running();
    }

    pub(crate) fn record_error(&mut self, status: &str, error: String) {
        self.entry.final_response_evidence = None;
        self.entry.final_response_id = None;
        self.entry.status_code = status
            .split_whitespace()
            .next()
            .and_then(|code| code.parse::<u16>().ok())
            .unwrap_or(0);
        self.entry.success = false;
        self.entry.error = Some(error);
    }

    /// 下游已可能收到部分字节，失败时只能结束本次交付，不能再写第二份 HTTP 状态行。
    pub(crate) async fn deliver<E>(
        &mut self,
        operation: impl std::future::Future<Output = Result<(), E>>,
    ) -> Result<(), E>
    where
        E: From<std::io::Error> + std::fmt::Display,
    {
        let mut operation = std::pin::pin!(operation);
        let result = crate::gateway::pipeline::cancellable(
            Some(&self.entry.id), None, operation.as_mut(),
        ).await;
        match result {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => {
                if self.entry.error.is_none() {
                    self.record_stream(Some("客户端提前断开"), None, Some(error.to_string()));
                }
                Err(error)
            }
            Err(cancelled) => {
                let finishing_failure = !self.entry.success && self.entry.stream_outcome.is_some();
                self.record_error("499 Client Closed Request", cancelled.to_string());
                // 取消上游后，流仍需交付 response.failed 并冲刷中间件尾部。
                // 只给已判失败的流短暂收尾时间，续写原 future，避免重复交付前缀。
                if finishing_failure
                    && let Ok(result) = tokio::time::timeout(
                        std::time::Duration::from_millis(500), operation,
                    ).await
                {
                    return result;
                }
                Err(std::io::Error::new(std::io::ErrorKind::Interrupted, cancelled).into())
            }
        }
    }

    pub(crate) fn restore_reply(&self, bytes: Vec<u8>) -> Vec<u8> {
        if let Some(session) = self.redaction.as_deref().filter(|session| session.has_replacements())
            && let Ok(text) = std::str::from_utf8(&bytes)
        {
            return session.restore_json_encoded_bytes(text).into_bytes();
        }
        bytes
    }

    pub(crate) fn record_usage_json(&mut self, body: &[u8]) {
        if self.entry.usage.is_none() {
            self.entry.usage = crate::request_log::usage_from_body_bytes(body);
        }
    }

    /// 仅在全部响应字节成功写出并正常关闭后调用；usage 必须来自最终终态。
    pub(crate) fn record_final_response(&mut self, terminal: Option<crate::request_log::FinalResponseUsage>) {
        self.entry.final_response_evidence = None;
        self.entry.final_response_id = None;
        let Some(terminal) = terminal else { return };
        if self.final_response_eligible
            && self.entry.success
            && (200..300).contains(&self.entry.status_code)
            && self.entry.error.is_none()
            && Some(&terminal.usage) == self.entry.usage.as_ref()
        {
            self.entry.final_response_evidence = if terminal.usage.cached_tokens_known {
                Some(crate::request_log::FINAL_RESPONSE_EVIDENCE_V1.to_string())
            } else {
                terminal.response_id.as_ref()
                    .map(|_| crate::request_log::FINAL_RESPONSE_SUPPLIER_EVIDENCE_V1.to_string())
            };
            self.entry.final_response_id = terminal.response_id;
        }
    }

    pub(crate) fn record_stream(
        &mut self,
        failure: Option<&str>,
        usage: Option<crate::request_log::RequestUsage>,
        failure_detail: Option<String>,
    ) {
        match failure {
            Some(reason) => {
                self.entry.final_response_evidence = None;
                self.entry.final_response_id = None;
                self.entry.success = false;
                self.entry.stream_outcome = Some(reason.to_string());
                if self.entry.error.is_none() {
                    self.entry.error = Some(failure_detail.unwrap_or_else(|| reason.to_string()));
                }
            }
            None => {
                self.entry.success = true;
                self.entry.stream_outcome = Some("ok".to_string());
            }
        }
        if usage.is_some() {
            self.entry.usage = usage;
        }
    }

    /// 记录首字耗时（从请求开始到第一段上游输出）。只记第一次。
    pub(crate) fn mark_first_token_at(&mut self, first_output_at_ms: u64) {
        if self.entry.first_token_ms.is_none() {
            self.entry.first_token_ms =
                Some(first_output_at_ms.saturating_sub(self.entry.started_at_ms));
            self.entry.phase = Some("generating".to_string());
            self.update_running();
        }
    }

    fn update_running(&self) {
        if !self.silent {
            crate::request_log::update_running(&self.entry);
        }
    }

    fn write(&mut self) {
        if self.written || self.silent {
            return;
        }
        if self.entry.stream && self.entry.success && self.entry.stream_outcome.is_none() {
            self.record_stream(Some("响应流未完成"), None, None);
        }
        self.written = true;
        let finished_at_ms = current_time_ms();
        self.entry.finish(finished_at_ms);
        // 非流式响应没有首字概念，用总耗时作为首字耗时展示。
        if !self.entry.stream && self.entry.first_token_ms.is_none() {
            self.entry.first_token_ms = Some(self.entry.duration_ms);
        }
        crate::request_log::finish_request(&self.entry);
        let _ = self.started; // 时长由 entry.finish 统一计算，保留 Instant 供调试断点。
    }
}

impl Drop for ProxyRequestLog {
    fn drop(&mut self) {
        self.write();
    }
}

pub(crate) fn current_time_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

/// 协议代理请求由谁选上游：Codex 直连代理读当前供应商；网关按 Agent 绑定选。
#[derive(Debug, Clone)]
pub(crate) enum ProxyOpener {
    Legacy,
    Gateway(crate::tools::ToolId),
}

pub(crate) const LARGE_REQUEST_BYTES: usize = 512 * 1024;
// 各平台都编译：非 Windows 取不到提交额度，预留只计数、不拦截。网关入口也用它做预留（#3362）。
pub(crate) mod proxy_memory;
mod proxy_stream;
pub(crate) mod ssh_relay;
mod web_search_stream;
pub(crate) use proxy_stream::{forward_upstream_stream, is_benign_shutdown_error};

fn protocol_proxy_memory_route(
    opener: &ProxyOpener,
    hops_through_gateway: bool,
) -> Option<proxy_memory::Route> {
    // 本机双跳（Codex 直连代理 → 同进程 /gw/codex/v1/responses）的第一跳不额外预留，
    // 由第二跳按 Route::Gateway 统一预留一次，避免单笔请求在同进程内被重复计成 6x + 10x。
    if hops_through_gateway {
        None
    } else if matches!(opener, ProxyOpener::Gateway(_)) {
        Some(proxy_memory::Route::Gateway)
    } else {
        Some(proxy_memory::Route::Direct)
    }
}

pub(crate) async fn handle_protocol_proxy_connection(
    stream: &mut tokio::net::TcpStream,
    request_body: &str,
    request_user_agent: Option<&str>,
    request_beta_features: Option<&str>,
    session_headers: crate::protocol_proxy::ProxySessionHeaders<'_>,
    method: &str,
    path: &str,
    remote_addr_text: Option<String>,
    opener: ProxyOpener,
) -> anyhow::Result<()> {
    let hops_through_gateway =
        matches!(opener, ProxyOpener::Legacy) && crate::gateway::apply::codex_hops_through_gateway();
    // 在解析、复制和发送上游之前判断。内存紧张时也不格式化整个请求或错误上下文。
    // 预留持有到这个函数返回（响应转发完、出错或客户端断开），期间计入进程级在途预留。
    let _memory = match protocol_proxy_memory_route(&opener, hops_through_gateway) {
        Some(memory_route) => {
            let Some(reservation) =
                proxy_memory::reserve_or_respond(stream, request_body.len(), memory_route).await?
            else {
                return Ok(());
            };
            reservation
        }
        None => proxy_memory::MemoryReservation::none(),
    };
    // 装箱：合并后的代理 future 很大，debug 构建下内联会把 helper task 栈撑爆。
    let future = Box::pin(handle_protocol_proxy_connection_inner(
        stream, request_body, request_user_agent, request_beta_features, session_headers,
        method, path, remote_addr_text, opener, hops_through_gateway,
    ));
    if hops_through_gateway {
        crate::extension_gateway::with_codex_response_plan(future).await
    } else {
        crate::extension_gateway::with_gateway_snapshot(future).await
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_protocol_proxy_connection_inner(
    stream: &mut tokio::net::TcpStream,
    request_body: &str,
    request_user_agent: Option<&str>,
    request_beta_features: Option<&str>,
    mut session_headers: crate::protocol_proxy::ProxySessionHeaders<'_>,
    method: &str,
    path: &str,
    remote_addr_text: Option<String>,
    opener: ProxyOpener,
    hops_through_gateway: bool,
) -> anyhow::Result<()> {
    let codex_usage_policy = codex_reported_usage_policy(&opener, session_headers.client_identity);
    // 直连代理只在「本地代理 → 网关」这一跳带 Codex 的身份头，让网关再转给上游（#2783）；
    // 直连普通供应商的代理路径保持原样，不额外透传。
    if matches!(opener, ProxyOpener::Legacy) && !hops_through_gateway {
        session_headers.client_identity = &[];
    }
    let mut request_json = serde_json::from_str::<serde_json::Value>(request_body).ok();
    let request_thread_id = session_headers
        .thread_id
        .or(session_headers.session_id)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    let quiet = hops_through_gateway;
    let mut request_log = ProxyRequestLog::begin_with(
        method,
        path,
        request_json.as_ref(),
        request_thread_id,
        quiet,
    );
    if request_body.len() >= LARGE_REQUEST_BYTES && let Some(context) = &mut request_json {
        crate::protocol_proxy::trim_response_context(context);
    }
    let live_request_id = request_log.entry.id.clone();
    // 经网关的非 Codex 客户端（Grok 等）不认识 ChatGPT 订阅后端的私有事件。
    let foreign_client =
        matches!(&opener, ProxyOpener::Gateway(agent) if *agent != crate::tools::ToolId::Codex);
    let opened = match &opener {
        ProxyOpener::Legacy => {
            let settings = SettingsStore::default().load_for_proxy().await?;
            // 整段缓冲期间还没有向客户端写数据。提前监听断开，避免退出后再次发起工具请求。
            let watch_disconnect = settings.protocol_proxy_auto_retry
                && settings.protocol_proxy_auto_retry_mode == "buffered"
                && request_json.as_ref().is_some_and(|request| {
                    request["stream"] == true
                        && (request["tools"].as_array().is_some_and(|tools| !tools.is_empty())
                            || crate::protocol_proxy::search_output_namespaces(request).next().is_some())
                });
            let request_body = request_body.to_owned();
            let request_user_agent = request_user_agent.map(str::to_owned);
            let request_path = path.to_owned();
            let request_beta_features = request_beta_features.map(str::to_owned);
            let session_id = session_headers.session_id.map(str::to_owned);
            let thread_id = session_headers.thread_id.map(str::to_owned);
            let opencode_session = session_headers.opencode_session.map(str::to_owned);
            let client_identity = session_headers.client_identity.to_vec();
            let live_id = live_request_id.clone();
            let open = crate::gateway::pipeline::spawn_with_current_attempt(async move {
                let session_headers = crate::protocol_proxy::ProxySessionHeaders {
                    session_id: session_id.as_deref(),
                    thread_id: thread_id.as_deref(),
                    opencode_session: opencode_session.as_deref(),
                    client_identity: &client_identity,
                };
                crate::protocol_proxy::open_responses_proxy_request_with_settings_and_user_agent(
                    &request_body,
                    settings,
                    request_user_agent.as_deref(),
                    &request_path,
                    request_beta_features.as_deref(),
                    session_headers,
                    Some(live_id.as_str()),
                    None,
                )
                .await
            });
            tokio::select! {
                biased;
                _ = crate::gateway::pipeline::client_gone(Some(stream)), if watch_disconnect => {
                    request_log.record_stream(Some("客户端提前断开"), None, None);
                    return Ok(());
                }
                result = open => match result {
                    Ok(result) => result.map(|upstream| (upstream, None)),
                    Err(error) => Err(anyhow::anyhow!("协议代理任务失败：{error}")),
                },
            }
        }
        ProxyOpener::Gateway(agent) => {
            request_log.set_agent(agent);
            crate::gateway::server::open_responses_for_agent(
                agent,
                path,
                request_body,
                request_user_agent,
                session_headers,
                Some(live_request_id.as_str()),
                Some(&*stream),
                &mut request_log.redaction,
            )
            .await
        }
    };
    // `_key_slot`：网关的限速名额，持有到这个函数返回（响应转发完、出错或客户端断开）才释放。
    let (mut upstream, _key_slot) =
        match opened
        {
            Ok(opened) => opened,
            Err(error) => {
                let unsupported =
                    error.downcast_ref::<crate::protocol_proxy::UnsupportedEncryptedAgentContent>();
                let search_unsupported =
                    error.downcast_ref::<crate::protocol_proxy::UnsupportedNativeWebSearch>();
                let file_unsupported = error.downcast_ref::<crate::protocol_proxy::UnsupportedInputFile>();
                let tool_unsupported = error.downcast_ref::<crate::protocol_proxy::UnsupportedToolChoice>();
                let vlm_failure = error.downcast_ref::<crate::vision::VlmPreprocessError>();
                let local_limited = error.downcast_ref::<crate::gateway::pipeline::LocalRateLimited>();
                let subscription_block = error.downcast_ref::<crate::gateway::quota::SubscriptionBlocked>();
                let subscription_status = subscription_block
                    .map(|blocked| crate::protocol_proxy::http_status_line(blocked.status));
                let retired_model = error.downcast_ref::<crate::gateway::server::RetiredCodexModel>();
                if let Some(mem_err) = error.downcast_ref::<crate::protocol_proxy::LocalMemoryPressure>() {
                    request_log.entry.locally_rejected = true;
                    let error_chain = mem_err.to_string();
                    let body = serde_json::to_vec(&serde_json::json!({
                        "error": {
                            "message": error_chain.clone(),
                            "type": "server_error",
                            "code": crate::protocol_proxy::LOCAL_MEMORY_PRESSURE_CODE,
                        }
                    }))?;
                    crate::launcher::proxy_memory::write_pressure_response_with_body(
                        stream,
                        "application/json; charset=utf-8",
                        &body,
                    )
                    .await?;
                    log_helper_proxy_failure(
                        "helper.protocol_proxy_memory_pressure",
                        method,
                        path,
                        &error_chain,
                        remote_addr_text,
                    );
                    request_log.record_error("503 Service Unavailable", error_chain);
                    return Ok(());
                }
                let status = if error.is::<crate::gateway::pipeline::Cancelled>() {
                    "499 Client Closed Request"
                } else if unsupported.is_some() || search_unsupported.is_some() || file_unsupported.is_some()
                    || tool_unsupported.is_some()
                    || retired_model.is_some()
                    || vlm_failure.is_some_and(crate::vision::VlmPreprocessError::is_client_rejection) {
                    "400 Bad Request"
                } else if let Some(status) = subscription_status.as_deref() {
                    request_log.entry.locally_rejected = true;
                    status
                } else if local_limited.is_some() {
                    request_log.entry.locally_rejected = true;
                    // 网关本地限速排队超时：按限流回给客户端，不当成上游故障。
                    "429 Too Many Requests"
                } else {
                    "502 Bad Gateway"
                };
                // 502 响应与诊断日志都带上完整错误链，便于直接看到真实失败原因。
                let error_chain = crate::protocol_proxy::error_chain(&error);
                let body = serde_json::to_vec(
                    &subscription_block
                        .map(|blocked| {
                            // Codex 按 usage_limit_reached 识别额度耗尽，避免把本地拒绝当成可重试故障。
                            let code = match blocked.status {
                                429 => "usage_limit_reached",
                                403 => "subscription_fallback_forbidden",
                                _ => "subscription_usage_unavailable",
                            };
                            serde_json::json!({
                                "error": { "type": code, "code": code, "message": blocked.message }
                            })
                        })
                        .or_else(|| unsupported.map(|error| error.response_body()))
                        .or_else(|| search_unsupported.map(|error| error.response_body()))
                        .or_else(|| file_unsupported.map(|error| error.response_body()))
                        .or_else(|| tool_unsupported.map(|error| serde_json::json!({
                            "error": {"message":error.to_string(),"type":"invalid_request_error","code":"unsupported_tool_choice"}
                        })))
                        .or_else(|| vlm_failure.map(|error| error.response_body()))
                        .or_else(|| retired_model.map(|error| serde_json::json!({
                            "error": { "message": error.to_string(), "type": "invalid_request_error", "code": "model_not_found" }
                        })))
                        .unwrap_or_else(
                            || serde_json::json!({"status":"failed","message":error_chain.clone()}),
                        ),
                )?;
                request_log.record_error(status, error_chain.clone());
                write_http_response(stream, status, "application/json; charset=utf-8", &body)
                    .await?;
                log_helper_proxy_failure(
                    "helper.protocol_proxy_failed",
                    method,
                    path,
                    &error_chain,
                    remote_addr_text,
                );
                stream.shutdown().await?;
                return Ok(());
            }
        };
    request_log.record_upstream(&upstream);
    if !upstream.is_success() {
        let status = upstream.status();
        let upstream_content_type = upstream.content_type.clone();
        let retry_after = upstream.response.as_ref()
            .and_then(|response| response.headers().get(reqwest::header::RETRY_AFTER))
            .and_then(|header| header.to_str().ok())
            .map(|value| format!("Retry-After: {value}\r\n"))
            .unwrap_or_default();
        let Some(upstream_body) = read_proxy_body(stream, &mut upstream, &mut request_log).await? else {
            return Ok(());
        };
        // 与成功分支一致：请求检查器也要能看到上游的错误原文（413 等）。
        if crate::gateway::capture::is_enabled() {
            crate::gateway::capture::set_upstream_response(&live_request_id, upstream.status_code, &upstream_body);
        }
        request_log.record_usage_json(&upstream_body);
        let mut error = crate::protocol_proxy::responses_error_from_upstream(
            upstream.status_code,
            &upstream_content_type,
            &upstream_body,
        );
        // 上游的错误原文记进请求日志（#2741）：之前只转给了 Agent，日志里错误一栏是空的，没法排查。
        // 日志里带上状态码、类型 / code 和响应体原文预览，提取出的消息丢掉的细节也能看到。
        request_log.record_error(
            &status,
            crate::protocol_proxy::upstream_error_log_text(
                upstream.status_code,
                &error,
                &upstream_body,
            ),
        );
        // 413 附带请求体大小、图片统计与可操作的缩小建议（#3879），保留原 code 与 type。
        if upstream.status_code == 413 {
            if let Some(trace) = upstream.request_trace.as_ref() {
                crate::protocol_proxy::annotate_payload_too_large(&mut error, trace);
            }
        }
        // 网关池里有好几家：Agent 看到的错误补上是哪一家、哪个模型、什么状态码（#2741）。
        if matches!(opener, ProxyOpener::Gateway(_)) {
            crate::protocol_proxy::annotate_gateway_upstream_error(
                &mut error,
                upstream.status_code,
                upstream.request_trace.as_ref(),
            );
        }
        let body = request_log.restore_reply(serde_json::to_vec(&error)?);
        request_log.deliver(write_http_response_with_usage(
            stream, &status, "application/json; charset=utf-8", &body, &retry_after,
        )).await?;
        log_helper_response(
            "helper.protocol_proxy_upstream_error",
            method,
            path,
            &status,
            remote_addr_text,
        );
        stream.shutdown().await?;
        return Ok(());
    }
    let usage_headers = response_usage_headers(upstream.upstream_reasoning_included, codex_usage_policy);
    if codex_usage_policy && !upstream.upstream_reasoning_included {
        let _ = crate::diagnostic_log::append_diagnostic_log(
            "protocol_proxy.reported_usage_compaction",
            serde_json::json!({
                "source": "local_codex_policy",
                "upstreamReasoningIncluded": upstream.upstream_reasoning_included,
                "stream": upstream.is_stream,
                "wireApi": upstream.wire_api
            }),
        );
    }
    if upstream.native_compaction_passthrough {
        let Some(body) = read_proxy_body(stream, &mut upstream, &mut request_log).await? else {
            return Ok(());
        };
        let body = request_log.restore_reply(body);
        request_log.record_usage_json(&body);
        let content_type = if upstream.content_type.is_empty() {
            if upstream.is_stream {
                "text/event-stream; charset=utf-8"
            } else {
                "application/json; charset=utf-8"
            }
        } else {
            &upstream.content_type
        };
        request_log.deliver(write_http_response_with_usage(stream, "200 OK", content_type, &body, usage_headers)).await?;
        log_helper_response(
            "helper.protocol_proxy_compaction_native",
            method,
            path,
            "200 OK",
            remote_addr_text,
        );
        stream.shutdown().await?;
        request_log.record_stream(None, None, None);
        return Ok(());
    }
    let wants_stream = request_json.as_ref().is_some_and(crate::protocol_proxy::request_wants_stream);
    request_log.entry.stream = wants_stream || upstream.compaction;
    if upstream.is_stream && request_log.entry.stream {
        write_http_stream_headers_with_usage(stream, "200 OK", "text/event-stream; charset=utf-8", usage_headers).await?;
        if upstream.buffered_body.is_none() && upstream.compaction {
            // v2 远程压缩：无论上游协议都重组为恰好一个 compaction 输出项，
            // 压缩无增量展示诉求，收齐上游文本后一次性下发。
            // SSE 事件可能跨网络 chunk 拆开，converter 内部按事件边界缓冲。
            let mut converter = crate::protocol_proxy::CompactionSseConverter::new(
                request_json
                    .as_ref()
                    .and_then(|request| request.get("model"))
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or(""),
            );
            let is_anthropic_upstream =
                upstream.wire_api == crate::protocol_proxy::UpstreamWireApi::AnthropicMessages;
            let is_gemini_upstream =
                upstream.wire_api == crate::protocol_proxy::UpstreamWireApi::Gemini;
            if upstream.wire_api != crate::protocol_proxy::UpstreamWireApi::Responses {
                converter = converter.with_chat_upstream();
            }
            // Anthropic / Gemini 事件流先落成 chat 事件流，再进既有的 chat 压缩聚合器。
            let mut anthropic_bridge = is_anthropic_upstream
                .then(crate::anthropic_bridge::AnthropicSseToChatSse::default);
            let mut gemini_bridge = is_gemini_upstream
                .then(crate::gemini_bridge::GeminiSseToChatSse::default);
            let mut bytes_stream = upstream.take_response()?.bytes_stream();
            let idle_timeout = upstream_stream_idle_timeout();
            let mut stream_error = None;
            while let Some(chunk) = next_upstream_chunk_cancellable(
                &mut bytes_stream,
                idle_timeout,
                Some(&live_request_id),
            )
            .await
            {
                match chunk {
                    Ok(bytes) => {
                        let payload = if let Some(bridge) = anthropic_bridge.as_mut() {
                            bridge.push_bytes(&bytes)
                        } else if let Some(bridge) = gemini_bridge.as_mut() {
                            bridge.push_bytes(&bytes)
                        } else {
                            bytes.to_vec()
                        };
                        if !payload.is_empty() {
                            converter.push_upstream_bytes(&payload);
                        }
                    }
                    Err(reason) => {
                        stream_error = Some(reason.clone());
                        converter.fail(reason, Some("stream_error".to_string()));
                        break;
                    }
                }
            }
            if let Some(bridge) = anthropic_bridge.as_mut() {
                let tail = bridge.finish();
                converter.push_upstream_bytes(&tail);
                if !bridge.has_successful_compaction_completion() {
                    converter.fail("Anthropic 压缩流缺少正常 message_stop".to_string(), Some("compaction_incomplete".to_string()));
                }
            }
            if let Some(bridge) = gemini_bridge.as_mut() {
                let tail = bridge.finish();
                converter.push_upstream_bytes(&tail);
                if !bridge.has_successful_compaction_completion() {
                    let reason = bridge.stream_error().unwrap_or("Gemini 压缩流缺少正常 STOP 结束标记");
                    converter.fail(reason.to_string(), Some("compaction_incomplete".to_string()));
                }
            }
            // bridge.finish() may report a generic missing-terminal-event failure. Keep the
            // actionable transport/idle-timeout/cancellation reason as the final outcome.
            if let Some(reason) = stream_error.as_ref() {
                converter.fail(reason.clone(), Some("stream_error".to_string()));
            }
            let outcome = converter.finish_with_outcome();
            if !outcome.succeeded {
                request_log.record_stream(
                    Some(stream_error.as_deref().unwrap_or("compaction stream failed")),
                    None,
                    None,
                );
            }
            let payload = request_log.restore_reply(outcome.payload);
            request_log.deliver(stream.write_all(&payload)).await?;
            log_helper_response(
                if outcome.succeeded { "helper.protocol_proxy_compaction_ok" } else { "helper.protocol_proxy_compaction_failed" },
                method,
                path,
                "200 OK",
                remote_addr_text,
            );
            stream.shutdown().await?;
            if outcome.succeeded {
                request_log.record_stream(None, None, None);
            }
            return Ok(());
        }
        if upstream.buffered_body.is_none()
            && upstream.wire_api == crate::protocol_proxy::UpstreamWireApi::Responses
            && upstream.exec_adapted
        {
            let mut converter =
                crate::responses_exec_sse::ExecSseAdapter::for_adaptation(upstream.tool_adaptation());
            // exec 兼容链路不经过 ResponsesSseTransformer，阶段标记要在它的输出上单独补（#2761）。
            let fill = crate::protocol_proxy::message_phase_fill_enabled() && !foreign_client;
            let normalize_inline = crate::protocol_proxy::inline_reasoning::should_normalize_model(
                request_json.as_ref().and_then(|v| v.get("model")),
            );
            let mut phase = (fill || normalize_inline).then(|| {
                crate::protocol_proxy::ResponsesSseTransformer::for_adapted_stream(request_json.as_ref(), fill)
            });
            let mut bytes_stream = upstream.take_response()?.bytes_stream();
            let idle_timeout = upstream_stream_idle_timeout();
            let mut stream_error = None;
            // exec 兼容链路同样过拓展的网关响应流中间件。
            let mut extension_filter =
                crate::extension_gateway::ResponseFilter::start(path, request_json.as_ref()).await;
            while let Some(chunk) = next_upstream_chunk_cancellable(
                &mut bytes_stream,
                idle_timeout,
                Some(&live_request_id),
            )
            .await
            {
                let converted = match chunk {
                    Ok(bytes) => match converter.push_bytes(&bytes) {
                        Ok(converted) => converted,
                        Err(_) => converter.fail(),
                    },
                    Err(reason) => {
                        stream_error = Some(reason);
                        converter.fail()
                    }
                };
                if converter.is_complete() && !converter.succeeded() {
                    request_log.record_stream(
                        Some(stream_error.as_deref().unwrap_or("exec stream failed")),
                        None,
                        None,
                    );
                }
                let converted = match phase.as_mut() {
                    Some(phase) => phase.push_bytes(&converted),
                    None => converted,
                };
                let converted = match extension_filter.as_mut() {
                    Some(filter) => filter.push(&converted).await,
                    None => converted,
                };
                let converted = request_log.restore_reply(converted);
                request_log.deliver(stream.write_all(&converted)).await?;
                if converter.is_complete() || stream_error.is_some() {
                    break;
                }
            }
            let mut tail = converter.finish()?;
            let exec_succeeded = converter.succeeded();
            if !exec_succeeded && request_log.entry.stream_outcome.is_none() {
                request_log.record_stream(
                    Some(stream_error.as_deref().unwrap_or("exec stream failed")),
                    None,
                    None,
                );
            }
            if let Some(phase) = phase.as_mut() {
                tail = phase.push_bytes(&tail);
                tail.extend(phase.flush_pending());
            }
            if let Some(filter) = extension_filter.as_mut() {
                tail = filter.push(&tail).await;
                tail.extend(filter.finish().await);
            }
            let tail = request_log.restore_reply(tail);
            request_log.deliver(stream.write_all(&tail)).await?;
            if let Some(outcome) = upstream.exec_outcome.as_mut() {
                outcome.finish(exec_succeeded);
            }
            if exec_succeeded {
                request_log.record_stream(None, converter.take_usage(), None);
            }
            if let Err(error) = stream.shutdown().await
                && !(exec_succeeded && proxy_stream::is_benign_shutdown_error(&error))
            {
                return Err(error.into());
            }
            return Ok(());
        }
        let (failure, failure_detail) = proxy_stream::deliver_http_stream(
            stream, &mut upstream, path, request_json.as_ref(), session_headers,
            foreign_client, &mut request_log,
        ).await?;
        if let Some(reason) = failure.as_deref() {
            let _ = crate::diagnostic_log::append_diagnostic_log(
                "helper.protocol_proxy_stream_failed",
                serde_json::json!({
                    "method": method,
                    "path": path,
                    "status": "200 OK",
                    "stream_outcome": "failed",
                    "wireApi": upstream.wire_api,
                    "compactV2": request_json.as_ref().is_some_and(crate::protocol_proxy::request_has_compaction_trigger),
                    "error": reason,
                    "detail": failure_detail.as_deref(),
                    "remote_addr": remote_addr_text
                }),
            );
        } else {
            log_helper_response(
                "helper.protocol_proxy_stream_ok",
                method,
                path,
                "200 OK",
                remote_addr_text,
            );
        }
        return Ok(());
    }
    let chat_tool_scope = upstream.chat_tool_scope();
    let Some(upstream_body) = read_proxy_body(stream, &mut upstream, &mut request_log).await? else {
        return Ok(());
    };
    if crate::gateway::capture::is_enabled() {
        crate::gateway::capture::set_upstream_response(&live_request_id, upstream.status_code, &upstream_body);
    }
    request_log.record_usage_json(&upstream_body);
    if upstream.compaction {
        // v2 远程压缩非流式路径：同样重组为单个 compaction 输出项。
        let outcome = crate::protocol_proxy::non_stream_compaction_outcome(
            upstream.wire_api,
            &upstream_body,
            request_json
                .as_ref()
                .and_then(|request| request.get("model"))
                .and_then(serde_json::Value::as_str)
                .unwrap_or(""),
        );
        if !outcome.succeeded {
            request_log.record_stream(Some("compaction failed"), None, None);
        }
        let body = request_log.restore_reply(outcome.payload);
        request_log.deliver(write_http_response_with_usage(stream, "200 OK", "text/event-stream; charset=utf-8", &body, usage_headers)).await?;
        log_helper_response(
            if outcome.succeeded { "helper.protocol_proxy_compaction_ok" } else { "helper.protocol_proxy_compaction_failed" },
            method,
            path,
            "200 OK",
            remote_addr_text,
        );
        stream.shutdown().await?;
        if outcome.succeeded {
            request_log.record_stream(None, None, None);
        }
        return Ok(());
    }
    if upstream.wire_api == crate::protocol_proxy::UpstreamWireApi::Responses
        && !upstream.is_stream
        && !wants_stream
    {
        let (body, valid) = if upstream.exec_adapted {
            crate::responses_exec_transport::adapted_json(
                &upstream_body,
                &upstream.tool_adaptation(),
            )
        } else {
            (upstream_body, true)
        };
        let body = request_log.restore_reply(crate::protocol_proxy::inline_reasoning::normalize_bytes(body));
        request_log.record_usage_json(&body);
        let response_json = serde_json::from_slice::<Value>(&body).ok();
        if let Some(message) = response_json
            .as_ref()
            .and_then(crate::gateway::chat_outbound::response_failure)
        {
            request_log.record_error("200 OK", message);
        } else if response_json.as_ref().is_some_and(|value| value["status"] == "incomplete") {
            request_log.record_stream(Some("response.incomplete"), None, None);
        }
        let final_usage = response_json
            .as_ref()
            .and_then(crate::request_log::final_response_usage);
        if crate::gateway::capture::is_enabled() {
            crate::gateway::capture::set_downstream_response(&live_request_id, 200, &body);
        }
        request_log.deliver(write_http_response_with_usage(
            stream,
            "200 OK",
            if upstream.exec_adapted || upstream.content_type.is_empty() {
                "application/json; charset=utf-8"
            } else {
                &upstream.content_type
            },
            &body,
            usage_headers,
        ))
        .await?;
        if upstream.exec_adapted
            && let Some(outcome) = upstream.exec_outcome.as_mut()
        {
            outcome.finish(valid && request_log.entry.success);
        }
        log_helper_response(
            if request_log.entry.success {
                "helper.protocol_proxy_ok"
            } else {
                "helper.protocol_proxy_upstream_error"
            },
            method,
            path,
            "200 OK",
            remote_addr_text,
        );
        stream.shutdown().await?;
        request_log.record_final_response(final_usage);
        return Ok(());
    }
    let (response_json, usage) = match upstream.decoded_response(
        &upstream_body,
        request_json.as_ref(),
        chat_tool_scope,
    ) {
        Ok(response) => response,
        Err(error) => {
            let message = format!("上游答复异常：{error:#}");
            request_log.record_error("502 Bad Gateway", message.clone());
            if let Some(outcome) = upstream.exec_outcome.as_mut() {
                outcome.finish(false);
            }
            let body = serde_json::to_vec(
                &serde_json::json!({"error":{"type":"upstream_error","message":message}}),
            )?;
            request_log.deliver(write_http_response_with_usage(
                stream,
                "502 Bad Gateway",
                "application/json; charset=utf-8",
                &body,
                usage_headers,
            ))
            .await?;
            stream.shutdown().await?;
            return Ok(());
        }
    };
    request_log.entry.usage = request_log.entry.usage.take().or(usage);
    if wants_stream {
        // 上游返回的是整段 JSON。用已有的流式传输链交付，保留响应中间件、脱敏还原和取消。
        upstream.buffered_body = Some(crate::protocol_proxy::response_encoding::replay_response(&response_json));
        write_http_stream_headers_with_usage(stream, "200 OK", "text/event-stream; charset=utf-8", usage_headers).await?;
        let (failure, _) = proxy_stream::deliver_http_stream(
            stream, &mut upstream, path, request_json.as_ref(), session_headers,
            foreign_client, &mut request_log,
        ).await?;
        if let Some(outcome) = upstream.exec_outcome.as_mut() {
            outcome.finish(failure.is_none());
        }
        log_helper_response(
            if failure.is_none() { "helper.protocol_proxy_stream_ok" } else { "helper.protocol_proxy_stream_failed" },
            method,
            path,
            "200 OK",
            remote_addr_text,
        );
        return Ok(());
    }
    if let Some(message) = crate::gateway::chat_outbound::response_failure(&response_json) {
        request_log.record_error("200 OK", message);
    } else if response_json["status"] == "incomplete" {
        request_log.record_stream(Some("response.incomplete"), None, None);
    }
    let body = request_log.restore_reply(serde_json::to_vec(&response_json)?);
    if crate::gateway::capture::is_enabled() {
        crate::gateway::capture::set_downstream_response(&live_request_id, 200, &body);
    }
    let final_usage = match upstream.wire_api {
        crate::protocol_proxy::UpstreamWireApi::ChatCompletions =>
            crate::request_log::converted_final_response_usage(&response_json, request_log.entry.usage.clone()),
        crate::protocol_proxy::UpstreamWireApi::Responses =>
            crate::request_log::final_response_usage(&response_json),
        _ => None,
    };
    request_log.deliver(write_http_response_with_usage(stream, "200 OK", "application/json; charset=utf-8", &body, usage_headers)).await?;
    log_helper_response(
        if request_log.entry.success {
            "helper.protocol_proxy_ok"
        } else {
            "helper.protocol_proxy_upstream_error"
        },
        method,
        path,
        "200 OK",
        remote_addr_text,
    );
    stream.shutdown().await?;
    if let Some(outcome) = upstream.exec_outcome.as_mut() {
        outcome.finish(request_log.entry.success);
    }
    request_log.record_final_response(final_usage);
    Ok(())
}

/// 仍未写下游响应头。读取被取消或上游正文截断时，给客户端和日志相同的终态。
async fn read_proxy_body(
    stream: &mut tokio::net::TcpStream,
    upstream: &mut crate::protocol_proxy::UpstreamProxyResponse,
    log: &mut ProxyRequestLog,
) -> anyhow::Result<Option<Vec<u8>>> {
    let result = crate::gateway::pipeline::cancellable(
        Some(&log.entry.id), Some(stream), upstream.read_body(),
    ).await;
    let (status, reason) = match result {
        Ok(Ok(body)) => return Ok(Some(body)),
        Ok(Err(error)) => ("502 Bad Gateway", format!("上游正文读取失败：{error}")),
        Err(cancelled) => ("499 Client Closed Request", cancelled.to_string()),
    };
    if let Some(outcome) = upstream.exec_outcome.as_mut() {
        outcome.finish(false);
    }
    log.record_error(status, reason.clone());
    let body = serde_json::to_vec(&serde_json::json!({"error":{"message":reason}}))?;
    write_http_response(stream, status, "application/json; charset=utf-8", &body).await?;
    stream.shutdown().await?;
    Ok(None)
}

#[cfg(test)]
#[path = "launcher/final_response_tests.rs"]
mod final_response_gateway_tests;

#[cfg(test)]
#[path = "launcher/reported_usage_tests.rs"]
mod reported_usage_tests;
/// 转换非流式响应。Chat 转换会拆出缓存命中，日志直接从上游读取总输入与显式零值。
pub(crate) fn non_stream_body_to_responses(
    wire_api: crate::protocol_proxy::UpstreamWireApi,
    upstream_body: &[u8],
    request_json: Option<&Value>,
) -> anyhow::Result<(Value, Option<crate::request_log::RequestUsage>)> {
    non_stream_body_to_responses_scoped(wire_api, upstream_body, request_json, None)
}

pub(crate) fn non_stream_body_to_responses_scoped(
    wire_api: crate::protocol_proxy::UpstreamWireApi,
    upstream_body: &[u8],
    request_json: Option<&Value>,
    chat_tool_scope: Option<crate::protocol_proxy::ChatToolScope>,
) -> anyhow::Result<(Value, Option<crate::request_log::RequestUsage>)> {
    if wire_api == crate::protocol_proxy::UpstreamWireApi::Responses {
        // ChatGPT 订阅后端只回流式结果：客户端要非流式时，从 response.completed 里取完整响应。
        if let Ok(mut upstream_json) = serde_json::from_slice::<serde_json::Value>(upstream_body) {
            crate::protocol_proxy::inline_reasoning::normalize(&mut upstream_json);
            let usage = crate::request_log::usage_from_body_json(&upstream_json);
            return Ok((upstream_json, usage));
        }
        if let Some(mut response) =
            crate::gateway::chatgpt_backend::responses_json_from_sse(upstream_body)
        {
            crate::protocol_proxy::inline_reasoning::normalize(&mut response);
            let usage = crate::request_log::usage_from_body_json(&response);
            return Ok((response, usage));
        }
    }
    let upstream_json: serde_json::Value = serde_json::from_slice(upstream_body)?;
    if let Some(message) = crate::gateway::chat_outbound::response_failure(&upstream_json) {
        anyhow::bail!("{message}");
    }
    // Anthropic 上游先落成 chat 响应体，再复用同一份 chat → Responses 映射；
    // 签名思考块要挂回 Responses 的 reasoning item，下一轮才能原样回放。
    let (chat_json, thinking_blocks) =
        if wire_api == crate::protocol_proxy::UpstreamWireApi::AnthropicMessages {
            let blocks =
                crate::anthropic_bridge::thinking_blocks_from_anthropic_message(&upstream_json);
            (
                crate::anthropic_bridge::anthropic_message_to_chat_completion(upstream_json)?,
                blocks,
            )
        } else if wire_api == crate::protocol_proxy::UpstreamWireApi::Gemini {
            (
                crate::gemini_bridge::gemini_response_to_chat_completion(upstream_json)?,
                Vec::new(),
            )
        } else {
            (upstream_json, Vec::new())
        };
    // Gemini 的 prompt_tokens 已含缓存。中间 Responses 格式会扣除命中数，先保留原始计量。
    let chat_usage = crate::request_log::usage_from_body_json(&chat_json);
    let mut response_json = crate::protocol_proxy::chat_completion_to_response_scoped(
        chat_json, request_json, chat_tool_scope,
    )?;
    if !thinking_blocks.is_empty() {
        crate::anthropic_bridge::attach_thinking_to_responses(&mut response_json, &thinking_blocks);
    }
    let usage = chat_usage.or_else(|| crate::request_log::usage_from_response_json(&response_json));
    Ok((response_json, usage))
}

async fn handle_dictation_connection(
    stream: &mut tokio::net::TcpStream,
    method: &str,
    path: &str,
    headers: &str,
    body: &[u8],
    content_type: &str,
) -> anyhow::Result<()> {
    let (status, response) = if method == "OPTIONS" {
        ("204 No Content".to_string(), Vec::new())
    } else if path == "/dictation/status" && method == "GET" {
        let settings = SettingsStore::default().load().unwrap_or_default();
        (
            "200 OK".to_string(),
            serde_json::to_vec(&crate::dictation::public_status(
                &crate::dictation::effective_settings(&settings),
            ))?,
        )
    } else if path == "/dictation/transcribe" && method == "POST" {
        let token = header_value_from_headers(headers, crate::dictation::TOKEN_HEADER);
        let result = if !crate::dictation::valid_helper_token(token.as_deref()) {
            Err(crate::dictation::DictationError {
                status: 403,
                message: "语音请求未授权，请从 Codex++ 重新发起".to_string(),
            })
        } else {
            let settings = SettingsStore::default().load().unwrap_or_default();
            let effective = crate::dictation::effective_settings(&settings);
            match transcribe_until_disconnect(stream, &effective, body, content_type).await {
                Some(result) => result,
                None => return Ok(()),
            }
        };
        match result {
            Ok(value) => ("200 OK".to_string(), serde_json::to_vec(&value)?),
            Err(error) => {
                let reason = match error.status {
                    400 => "Bad Request",
                    403 => "Forbidden",
                    413 => "Payload Too Large",
                    429 => "Too Many Requests",
                    504 => "Gateway Timeout",
                    _ => "Bad Gateway",
                };
                (
                    format!("{} {reason}", error.status),
                    serde_json::to_vec(
                        &serde_json::json!({ "status": "failed", "message": error.message }),
                    )?,
                )
            }
        }
    } else {
        (
            "405 Method Not Allowed".to_string(),
            serde_json::to_vec(
                &serde_json::json!({ "status": "failed", "message": "语音接口不支持此请求方法" }),
            )?,
        )
    };
    let response_headers = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json; charset=utf-8\r\nCache-Control: no-store\r\nAccess-Control-Allow-Origin: *\r\nAccess-Control-Allow-Methods: GET, POST, OPTIONS\r\nAccess-Control-Allow-Headers: Content-Type, X-Codex-Plus-Dictation-Token\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        response.len()
    );
    stream.write_all(response_headers.as_bytes()).await?;
    stream.write_all(&response).await?;
    stream.shutdown().await?;
    Ok(())
}

fn dictation_stream_language(raw_path: &str) -> Result<Option<String>, &'static str> {
    let Some((path, query)) = raw_path.split_once('?') else {
        return Ok(None);
    };
    if path != "/dictation/claude-stream" {
        return Err("invalid path");
    }
    let Some(language) = query.strip_prefix("language=") else {
        return Err("unsupported query");
    };
    if language.contains('&') || !matches!(language, "auto" | "zh" | "en" | "yue" | "ja" | "ko") {
        return Err("unsupported language");
    }
    Ok(Some(language.to_string()))
}

fn websocket_request_for_helper(
    raw_path: &str,
    raw_headers: &str,
) -> anyhow::Result<WebSocketRequest> {
    let mut request = WebSocketRequest::builder()
        .method("GET")
        .uri(raw_path)
        .version(http::Version::HTTP_11);
    for line in raw_headers.lines().skip(1) {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        request = request.header(name.trim(), value.trim());
    }
    Ok(request.body(())?)
}

async fn reject_dictation_websocket(
    stream: &mut tokio::net::TcpStream,
    status: &str,
    message: &str,
) -> anyhow::Result<()> {
    let body = serde_json::to_vec(&serde_json::json!({ "message": message }))?;
    write_http_response(stream, status, "application/json; charset=utf-8", &body).await?;
    stream.shutdown().await?;
    Ok(())
}

async fn handle_local_dictation_websocket(
    mut stream: tokio::net::TcpStream,
    method: &str,
    raw_path: &str,
    headers: &str,
    read_ahead: Vec<u8>,
    settings: &crate::settings::DictationSettings,
) -> anyhow::Result<()> {
    if method != "GET" || !crate::extension_backend::is_websocket_upgrade(headers) {
        return reject_dictation_websocket(
            &mut stream,
            "426 Upgrade Required",
            "语音接口需要 WebSocket 连接",
        )
        .await;
    }
    if header_value_from_headers(headers, "content-length").is_some_and(|value| value != "0")
        || header_value_from_headers(headers, "transfer-encoding").is_some()
    {
        return reject_dictation_websocket(
            &mut stream,
            "400 Bad Request",
            "WebSocket 握手不能包含 HTTP 请求体",
        )
        .await;
    }
    let token = header_value_from_headers(headers, crate::dictation::TOKEN_HEADER);
    if !crate::dictation::valid_helper_token(token.as_deref()) {
        return reject_dictation_websocket(&mut stream, "403 Forbidden", "语音请求未授权").await;
    }
    let language = match dictation_stream_language(raw_path) {
        Ok(language) => language,
        Err(_) => {
            return reject_dictation_websocket(&mut stream, "400 Bad Request", "语音语言参数无效")
                .await;
        }
    };
    if let Err(error) = crate::dictation::ensure_local_sensevoice_available(settings) {
        let status = match error.status {
            403 => "403 Forbidden",
            503 => "503 Service Unavailable",
            _ => "400 Bad Request",
        };
        return reject_dictation_websocket(&mut stream, status, &error.message).await;
    }
    let stream_guard = match try_acquire_dictation_ws_slot(DICTATION_WS_SESSION_SLOTS.clone()) {
        Ok(guard) => guard,
        Err(_) => {
            return reject_dictation_websocket(
                &mut stream,
                "429 Too Many Requests",
                "本地语音识别正在忙，请稍后重试",
            )
            .await;
        }
    };

    let request = match websocket_request_for_helper(raw_path, headers) {
        Ok(request) => request,
        Err(_) => {
            return reject_dictation_websocket(
                &mut stream,
                "400 Bad Request",
                "WebSocket 握手无效",
            )
            .await;
        }
    };
    let response = match create_response(&request) {
        Ok(response) => response,
        Err(_) => {
            return reject_dictation_websocket(
                &mut stream,
                "400 Bad Request",
                "WebSocket 握手无效",
            )
            .await;
        }
    };
    let mut response_bytes = Vec::new();
    write_response(&mut response_bytes, &response)?;
    stream.write_all(&response_bytes).await?;

    let mut config = WebSocketConfig::default();
    config.max_message_size = Some(DICTATION_WS_MAX_FRAME_BYTES);
    config.max_frame_size = Some(DICTATION_WS_MAX_FRAME_BYTES);
    let socket = tokio_tungstenite::WebSocketStream::from_partially_read(
        stream,
        read_ahead,
        Role::Server,
        Some(config),
    )
    .await;
    let settings = settings.clone();
    let stream_guard = Arc::new(stream_guard);
    run_local_dictation_stream(socket, language, move |pcm, language| {
        let stream_guard = stream_guard.clone();
        let settings = settings.clone();
        async move {
            crate::dictation::transcribe_local_pcm16_with_guard(
                &settings,
                &pcm,
                language.as_deref(),
                Some(stream_guard),
            )
            .await
            .map_err(|error| error.status)
        }
    })
    .await
}

#[derive(Debug)]
struct DictationWebSocketFailure {
    code: u16,
    reason: &'static str,
}

#[derive(Default)]
struct DictationWebSocketBudget {
    input_bytes: usize,
    output_bytes: usize,
    frames: usize,
}

impl DictationWebSocketBudget {
    fn record_input(&mut self, bytes: usize) -> Result<(), DictationWebSocketFailure> {
        self.frames = self.frames.saturating_add(1);
        self.input_bytes = self.input_bytes.saturating_add(bytes);
        if self.input_bytes > DICTATION_WS_MAX_INPUT_BYTES || self.frames > DICTATION_WS_MAX_FRAMES
        {
            return Err(DictationWebSocketFailure {
                code: 1009,
                reason: "WebSocket input budget exceeded",
            });
        }
        Ok(())
    }

    fn record_output(&mut self, bytes: usize) -> Result<(), DictationWebSocketFailure> {
        self.output_bytes = self.output_bytes.saturating_add(bytes);
        if self.output_bytes > DICTATION_WS_MAX_OUTPUT_BYTES {
            return Err(DictationWebSocketFailure {
                code: 1009,
                reason: "WebSocket output budget exceeded",
            });
        }
        Ok(())
    }
}

fn append_local_dictation_pcm(
    pcm: &mut Vec<u8>,
    chunk: &[u8],
    max_pcm_bytes: usize,
) -> Result<(), DictationWebSocketFailure> {
    if chunk.is_empty() {
        return Err(DictationWebSocketFailure {
            code: 1007,
            reason: "empty PCM chunk",
        });
    }
    if pcm.len().saturating_add(chunk.len()) > max_pcm_bytes {
        return Err(DictationWebSocketFailure {
            code: 1009,
            reason: "PCM stream is too large",
        });
    }
    pcm.extend_from_slice(chunk);
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LocalDictationDecodeKind {
    Interim,
    Final,
}

struct LocalDictationDecode {
    kind: LocalDictationDecodeKind,
    pcm: Vec<u8>,
}

#[derive(Default)]
struct LocalDictationAudio {
    pending: Vec<u8>,
    pending_start: usize,
    input_bytes: usize,
    segment: Vec<u8>,
    has_voice: bool,
    silent_bytes: usize,
    interim_at: usize,
    ready: Option<Vec<u8>>,
    finished: bool,
}

impl LocalDictationAudio {
    fn append(&mut self, chunk: &[u8]) -> Result<(), DictationWebSocketFailure> {
        if self.finished {
            return Err(DictationWebSocketFailure {
                code: 1008,
                reason: "audio received after CloseStream",
            });
        }
        if self.input_bytes.saturating_add(chunk.len())
            > crate::dictation::MAX_AUDIO_BODY_BYTES - 44
        {
            return Err(DictationWebSocketFailure {
                code: 1009,
                reason: "PCM stream is too large",
            });
        }
        if self.pending_start > 0 {
            self.pending.drain(..self.pending_start);
            self.pending_start = 0;
        }
        append_local_dictation_pcm(
            &mut self.pending,
            chunk,
            crate::dictation::MAX_AUDIO_BODY_BYTES - 44,
        )?;
        self.input_bytes += chunk.len();
        Ok(())
    }

    fn finish(&mut self) -> Result<(), DictationWebSocketFailure> {
        if self.input_bytes == 0 || self.input_bytes % 2 != 0 {
            return Err(DictationWebSocketFailure {
                code: 1007,
                reason: "PCM stream is empty or misaligned",
            });
        }
        self.finished = true;
        Ok(())
    }

    fn finish_segment(&mut self) {
        if self.has_voice {
            self.ready = Some(std::mem::take(&mut self.segment));
        } else {
            self.segment.clear();
        }
        self.has_voice = false;
        self.silent_bytes = 0;
        self.interim_at = DICTATION_PCM_INTERIM_BYTES;
    }

    fn advance(&mut self) {
        // 至多保留一个待解码段；解码较慢时其余 PCM 留在受总输入预算约束的队列中。
        while self.ready.is_none() {
            let remaining = self.pending.len() - self.pending_start;
            if remaining < DICTATION_PCM_FRAME_BYTES && !(self.finished && remaining > 0) {
                break;
            }
            let frame_bytes = remaining.min(DICTATION_PCM_FRAME_BYTES);
            let frame = &self.pending[self.pending_start..self.pending_start + frame_bytes];
            let energy: i64 = frame
                .chunks_exact(2)
                .map(|pair| {
                    let sample = i64::from(i16::from_le_bytes([pair[0], pair[1]]));
                    sample * sample
                })
                .sum();
            let voiced = energy
                > (frame_bytes / 2) as i64 * DICTATION_PCM_VOICE_RMS * DICTATION_PCM_VOICE_RMS;
            self.segment.extend_from_slice(frame);
            self.pending_start += frame_bytes;
            self.has_voice |= voiced;
            if voiced {
                self.silent_bytes = 0;
            } else {
                self.silent_bytes += frame_bytes;
            }
            if !self.has_voice {
                // 只丢弃未检出语音的静音，保留短预卷以免削掉第一个字。
                if self.segment.len() > DICTATION_PCM_PREROLL_BYTES {
                    self.segment
                        .drain(..self.segment.len() - DICTATION_PCM_PREROLL_BYTES);
                }
            } else if self.silent_bytes >= DICTATION_PCM_SILENCE_BYTES
                || self.segment.len() >= DICTATION_PCM_MAX_SEGMENT_BYTES
            {
                self.finish_segment();
            }
        }
        if self.finished && self.pending_start == self.pending.len() && self.ready.is_none() {
            self.finish_segment();
        }
    }

    fn take_decode(&mut self, allow_interim: bool) -> Option<LocalDictationDecode> {
        self.advance();
        if let Some(pcm) = self.ready.take() {
            return Some(LocalDictationDecode {
                kind: LocalDictationDecodeKind::Final,
                pcm,
            });
        }
        let interim_at = self.interim_at.max(DICTATION_PCM_INTERIM_BYTES);
        if allow_interim && !self.finished && self.has_voice && self.segment.len() >= interim_at {
            self.interim_at = self.segment.len() + DICTATION_PCM_INTERIM_BYTES;
            return Some(LocalDictationDecode {
                kind: LocalDictationDecodeKind::Interim,
                pcm: self.segment.clone(),
            });
        }
        None
    }

    fn drained(&self) -> bool {
        self.finished
            && self.ready.is_none()
            && self.pending_start == self.pending.len()
            && self.segment.is_empty()
    }
}

fn dictation_websocket_control(text: &str) -> Result<&str, DictationWebSocketFailure> {
    if text.len() > DICTATION_WS_MAX_CONTROL_BYTES {
        return Err(DictationWebSocketFailure {
            code: 1009,
            reason: "control message is too large",
        });
    }
    let command: Value = serde_json::from_str(text).map_err(|_| DictationWebSocketFailure {
        code: 1007,
        reason: "invalid control message",
    })?;
    if !command
        .as_object()
        .is_some_and(|object| object.len() == 1 && object.contains_key("type"))
    {
        return Err(DictationWebSocketFailure {
            code: 1008,
            reason: "unsupported control message",
        });
    }
    match command.get("type").and_then(Value::as_str) {
        Some("KeepAlive") => Ok("KeepAlive"),
        Some("CloseStream") => Ok("CloseStream"),
        _ => Err(DictationWebSocketFailure {
            code: 1008,
            reason: "unsupported control message",
        }),
    }
}

async fn send_dictation_websocket_message<S>(
    socket: &mut tokio_tungstenite::WebSocketStream<S>,
    message: Message,
    deadline: tokio::time::Instant,
    budget: &mut DictationWebSocketBudget,
) -> Result<(), DictationWebSocketFailure>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    budget.record_output(message.len())?;
    match tokio::time::timeout_at(deadline, socket.send(message)).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(_)) => Err(DictationWebSocketFailure {
            code: 1002,
            reason: "WebSocket send failed",
        }),
        Err(_) => Err(DictationWebSocketFailure {
            code: 1008,
            reason: "stream timed out",
        }),
    }
}

async fn close_dictation_websocket<S>(
    socket: &mut tokio_tungstenite::WebSocketStream<S>,
    code: u16,
    reason: &'static str,
) -> anyhow::Result<()>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    socket
        .send(Message::Close(Some(CloseFrame {
            code: code.into(),
            reason: reason.into(),
        })))
        .await?;
    socket.flush().await?;
    Ok(())
}

async fn run_local_dictation_stream<S, F, Fut>(
    mut socket: tokio_tungstenite::WebSocketStream<S>,
    language: Option<String>,
    mut transcribe: F,
) -> anyhow::Result<()>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    F: FnMut(Vec<u8>, Option<String>) -> Fut,
    Fut: std::future::Future<Output = Result<String, u16>>,
{
    run_local_dictation_stream_with_timeouts(
        &mut socket,
        language,
        &mut transcribe,
        DICTATION_WS_SESSION_TIMEOUT,
        DICTATION_WS_IDLE_TIMEOUT,
    )
    .await
}

async fn run_local_dictation_stream_with_timeouts<S, F, Fut>(
    socket: &mut tokio_tungstenite::WebSocketStream<S>,
    language: Option<String>,
    transcribe: &mut F,
    session_timeout: std::time::Duration,
    idle_timeout: std::time::Duration,
) -> anyhow::Result<()>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    F: FnMut(Vec<u8>, Option<String>) -> Fut,
    Fut: std::future::Future<Output = Result<String, u16>>,
{
    let deadline = tokio::time::Instant::now() + session_timeout;
    let mut idle_deadline = tokio::time::Instant::now() + idle_timeout;
    let mut budget = DictationWebSocketBudget::default();
    let mut audio = LocalDictationAudio::default();
    let mut decoding: Option<(LocalDictationDecodeKind, Pin<Box<Fut>>)> = None;
    loop {
        audio.advance();
        if decoding.is_none() {
            if let Some(decode) = audio.take_decode(true) {
                decoding = Some((
                    decode.kind,
                    Box::pin(transcribe(decode.pcm, language.clone())),
                ));
            } else if audio.drained() {
                return close_dictation_websocket(socket, 1000, "").await;
            }
        }
        let receive_deadline = if audio.finished {
            deadline
        } else {
            idle_deadline.min(deadline)
        };
        let has_decode = decoding.is_some();
        let result: Result<(), DictationWebSocketFailure> = tokio::select! {
            _ = tokio::time::sleep_until(receive_deadline) => {
                Err(DictationWebSocketFailure {
                    code: if audio.finished { 1011 } else { 1008 },
                    reason: "stream timed out",
                })
            }
            result = async { decoding.as_mut().unwrap().1.as_mut().await }, if has_decode => {
                let (kind, _) = decoding.take().unwrap();
                match result {
                    Err(status) => Err(DictationWebSocketFailure {
                        code: if status == 429 { 1013 } else { 1011 },
                        reason: if status == 429 {
                            "local transcription busy"
                        } else {
                            "local transcription failed"
                        },
                    }),
                    Ok(text) => {
                        let transcript = serde_json::to_string(&serde_json::json!({
                            "type": if kind == LocalDictationDecodeKind::Interim {
                                "TranscriptInterim"
                            } else {
                                "TranscriptText"
                            },
                            "data": text,
                        }))?;
                        let sent = if kind == LocalDictationDecodeKind::Interim && text.is_empty() {
                            Ok(())
                        } else {
                            send_dictation_websocket_message(
                                socket, Message::Text(transcript.into()), deadline, &mut budget,
                            ).await
                        };
                        if sent.is_ok() && kind == LocalDictationDecodeKind::Final {
                            send_dictation_websocket_message(
                                socket,
                                Message::Text(r#"{"type":"TranscriptEndpoint"}"#.into()),
                                deadline,
                                &mut budget,
                            ).await
                        } else {
                            sent
                        }
                    }
                }
            }
            message = socket.next() => {
                idle_deadline = tokio::time::Instant::now() + idle_timeout;
                match message {
                    None => return Ok(()),
                    Some(Err(error)) => Err(DictationWebSocketFailure {
                        code: if matches!(error, tokio_tungstenite::tungstenite::Error::Capacity(_)) {
                            1009
                        } else {
                            1002
                        },
                        reason: "invalid WebSocket message",
                    }),
                    Some(Ok(message)) => {
                        let recorded = budget.record_input(message.len());
                        if let Err(failure) = recorded {
                            Err(failure)
                        } else {
                            match message {
                                Message::Binary(chunk) => audio.append(&chunk),
                                Message::Text(text) => match dictation_websocket_control(&text) {
                                    Ok("KeepAlive") => send_dictation_websocket_message(
                                        socket,
                                        Message::Text(r#"{"type":"KeepAliveAck"}"#.into()),
                                        deadline,
                                        &mut budget,
                                    ).await,
                                    Ok("CloseStream") => audio.finish(),
                                    Ok(_) => unreachable!(),
                                    Err(failure) => Err(failure),
                                },
                                Message::Ping(payload) => send_dictation_websocket_message(
                                    socket, Message::Pong(payload), deadline, &mut budget,
                                ).await,
                                Message::Pong(_) => Ok(()),
                                Message::Close(_) => {
                                    socket.flush().await?;
                                    return Ok(());
                                }
                                Message::Frame(_) => Err(DictationWebSocketFailure {
                                    code: 1003,
                                    reason: "unsupported WebSocket frame",
                                }),
                            }
                        }
                    }
                }
            }
        };
        if let Err(failure) = result {
            return close_dictation_websocket(socket, failure.code, failure.reason).await;
        }
    }
}

async fn transcribe_until_disconnect(
    stream: &mut tokio::net::TcpStream,
    settings: &crate::settings::DictationSettings,
    body: &[u8],
    content_type: &str,
) -> Option<Result<Value, crate::dictation::DictationError>> {
    // 浏览器取消请求、关闭连接时释放 reqwest future，停止上游上传或等待。
    tokio::select! {
        result = crate::dictation::transcribe(settings, body, content_type) => Some(result),
        _ = async {
            let mut buffer = [0u8; 64];
            loop {
                match stream.read(&mut buffer).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {},
                }
            }
        } => None,
    }
}

#[cfg(test)]
mod dictation_receipt_tests {
    use super::*;

    /// Claude 页面拓展的后台接口只认带本进程令牌的 POST；网页（带 Origin）发来的一律拒绝。
    #[tokio::test]
    async fn claude_page_host_route_requires_the_token_and_refuses_web_pages() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((stream, remote)) = listener.accept().await {
                tokio::spawn(async move {
                    let _ = handle_helper_connection_on(stream, Some(remote), HelperListener::Loopback).await;
                });
            }
        });
        let token = crate::claude_page_host::token();
        let send = |method: &'static str, headers: String, body: &'static str| async move {
            let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
            let request = format!(
                "{method} /claude-ext/v1/nope HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{headers}\r\n{body}",
                body.len()
            );
            client.write_all(request.as_bytes()).await.unwrap();
            let mut response = String::new();
            client.read_to_string(&mut response).await.unwrap();
            let status: u16 = response.split_whitespace().nth(1).unwrap().parse().unwrap();
            let reply: Value = serde_json::from_str(response.split("\r\n\r\n").nth(1).unwrap()).unwrap();
            (status, reply)
        };
        let good = format!("X-Codex-Plus-Claude-Ext: {token}\r\n");
        for (label, method, headers, body, status, code) in [
            ("没有令牌", "POST", String::new(), "{}", 403, Some("unauthorized")),
            ("令牌不对", "POST", "X-Codex-Plus-Claude-Ext: wrong\r\n".to_string(), "{}", 403, Some("unauthorized")),
            ("网页发来的", "POST", format!("{good}Origin: https://claude.ai\r\n"), "{}", 403, Some("unauthorized")),
            ("不是 POST", "GET", good.clone(), "", 405, None),
            ("请求体不是对象", "POST", good.clone(), "[]", 400, None),
            ("没有这个接口", "POST", good.clone(), "{}", 404, None),
        ] {
            let (got, reply) = send(method, headers, body).await;
            assert_eq!(got, status, "{label}: {reply}");
            assert_eq!(reply["ok"], false, "{label}");
            assert_eq!(reply.get("code").and_then(Value::as_str), code, "{label}");
        }
        assert!(crate::claude_page_host::token_matches(token));
        assert!(!crate::claude_page_host::token_matches(&token[..token.len() - 1]));
    }

    #[test]
    fn receipt_round_trip_keeps_port_token_and_owner_only_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dictation-helper.json");
        write_dictation_helper_receipt_at(&path, 57321, "token-abc");
        let value: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(value["port"], 57321);
        assert_eq!(value["token"], "token-abc");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "凭据文件必须只对当前用户可读");
        }
        // 覆盖写不能失败：Windows 上 rename 到已存在的目标会报错。
        write_dictation_helper_receipt_at(&path, 57322, "token-def");
        let again: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(again["port"], 57322);
        assert_eq!(again["token"], "token-def");
        assert!(!path.with_extension("json.tmp").exists(), "临时文件必须被改名走");
        // 端口不匹配时不能误删：常驻 helper 与会话 helper 可能同时在跑。
        remove_dictation_helper_receipt_at_for_port(&path, 57321);
        assert!(path.exists(), "非本端口的凭据必须保留");
        remove_dictation_helper_receipt_at_for_port(&path, 57322);
        assert!(!path.exists());
    }
}

/// #2773：WSL 网卡上的额外监听只服务网关，网关照常校验 token。
#[cfg(test)]
mod wsl_listener_http_tests {
    use super::*;

    async fn send_on_wsl_listener(request: String) -> String {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, remote) = listener.accept().await.unwrap();
            handle_helper_connection_on(stream, Some(remote), HelperListener::Wsl)
                .await
                .unwrap();
        });
        let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
        client
            .write_all(request.replace("{addr}", &addr.to_string()).as_bytes())
            .await
            .unwrap();
        let mut response = Vec::new();
        client.read_to_end(&mut response).await.unwrap();
        server.await.unwrap();
        String::from_utf8_lossy(&response).into_owned()
    }

    #[tokio::test]
    async fn wsl_listener_rejects_non_gateway_endpoints() {
        for request in [
            "GET /backend/status HTTP/1.1\r\nHost: {addr}\r\n\r\n",
            "GET /proxy-status HTTP/1.1\r\nHost: {addr}\r\n\r\n",
            "POST /settings/set HTTP/1.1\r\nHost: {addr}\r\nContent-Length: 2\r\n\r\n{}",
            "GET /dictation/status HTTP/1.1\r\nHost: {addr}\r\n\r\n",
            "POST /v1/responses HTTP/1.1\r\nHost: {addr}\r\nContent-Length: 2\r\n\r\n{}",
            "GET /v1/models HTTP/1.1\r\nHost: {addr}\r\n\r\n",
            "POST /gw/../v1/responses HTTP/1.1\r\nHost: {addr}\r\nContent-Length: 2\r\n\r\n{}",
        ] {
            let response = send_on_wsl_listener(request.to_string()).await;
            assert!(
                response.starts_with("HTTP/1.1 403 Forbidden"),
                "{request}\n{response}"
            );
        }
    }

    #[tokio::test]
    async fn wsl_listener_passes_gateway_paths_to_token_checked_gateway() {
        // 预检直接放行（与回环一致），说明网关路径确实交给了网关处理。
        let response = send_on_wsl_listener(
            "OPTIONS /gw/codex/v1/responses HTTP/1.1\r\nHost: {addr}\r\n\r\n".to_string(),
        )
        .await;
        assert!(response.starts_with("HTTP/1.1 204"), "{response}");
        // 不带 token 的模型请求：网关没开是 503，开着是 401，绝不会被放行。
        let response = send_on_wsl_listener(
            "POST /gw/codex/v1/responses HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{}"
                .to_string(),
        )
        .await;
        assert!(
            response.starts_with("HTTP/1.1 401") || response.starts_with("HTTP/1.1 503"),
            "{response}"
        );
    }
}

#[cfg(test)]
mod dictation_http_tests {
    use super::*;

    #[tokio::test]
    async fn dictation_helper_rejects_requests_without_capability() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, remote) = listener.accept().await.unwrap();
            handle_helper_connection(stream, Some(remote))
                .await
                .unwrap();
        });
        let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
        client.write_all(format!("POST /dictation/transcribe HTTP/1.1\r\nHost: {addr}\r\nContent-Type: multipart/form-data; boundary=test\r\nContent-Length: 0\r\n\r\n").as_bytes()).await.unwrap();
        let mut response = Vec::new();
        client.read_to_end(&mut response).await.unwrap();
        let response = String::from_utf8(response).unwrap();
        assert!(response.starts_with("HTTP/1.1 403 Forbidden"));
        assert!(!response.contains(crate::dictation::helper_token()));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn dictation_helper_preflight_allows_capability_header() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, remote) = listener.accept().await.unwrap();
            handle_helper_connection(stream, Some(remote))
                .await
                .unwrap();
        });
        let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
        client
            .write_all(
                format!("OPTIONS /dictation/transcribe HTTP/1.1\r\nHost: {addr}\r\n\r\n")
                    .as_bytes(),
            )
            .await
            .unwrap();
        let mut response = Vec::new();
        client.read_to_end(&mut response).await.unwrap();
        let response = String::from_utf8(response).unwrap();
        assert!(response.starts_with("HTTP/1.1 204 No Content"));
        assert!(response.contains(crate::dictation::TOKEN_HEADER));
        assert!(!response.contains(crate::dictation::helper_token()));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn dictation_disconnect_stops_waiting_for_upstream() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let upstream = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_delay(std::time::Duration::from_secs(10)))
            .mount(&upstream)
            .await;
        let settings = crate::settings::DictationSettings {
            enabled: true,
            base_url: format!("{}/v1", upstream.uri()),
            ..Default::default()
        };
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let client = tokio::net::TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (mut stream, _) = listener.accept().await.unwrap();
        let task = tokio::spawn(async move {
            transcribe_until_disconnect(&mut stream, &settings,
                b"--test\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.webm\"\r\n\r\naudio\r\n--test--\r\n",
                "multipart/form-data; boundary=test").await
        });
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                if !upstream.received_requests().await.unwrap().is_empty() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        drop(client);
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(1), task)
                .await
                .unwrap()
                .unwrap()
                .is_none()
        );
    }
}

#[cfg(test)]
mod dictation_websocket_tests {
    use super::*;
    use tokio_tungstenite::{accept_async, connect_async};

    fn pcm(sample: i16, milliseconds: usize) -> Vec<u8> {
        sample
            .to_le_bytes()
            .into_iter()
            .cycle()
            .take(milliseconds * 32)
            .collect()
    }

    async fn next_json<S>(socket: &mut tokio_tungstenite::WebSocketStream<S>) -> Value
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    {
        let message = tokio::time::timeout(std::time::Duration::from_secs(2), socket.next())
            .await
            .expect("the stream must respond while capture is still open")
            .unwrap()
            .unwrap();
        let Message::Text(text) = message else {
            panic!("expected JSON message");
        };
        serde_json::from_str(&text).unwrap()
    }

    fn mask_client_frame(opcode: u8, payload: &[u8]) -> Vec<u8> {
        assert!(payload.len() < 126);
        let mask = [0x13, 0x37, 0x42, 0x91];
        let mut frame = vec![0x80 | opcode, 0x80 | payload.len() as u8];
        frame.extend_from_slice(&mask);
        frame.extend(
            payload
                .iter()
                .enumerate()
                .map(|(index, byte)| byte ^ mask[index % mask.len()]),
        );
        frame
    }

    #[test]
    fn dictation_stream_language_accepts_only_the_local_allowlist() {
        assert_eq!(
            dictation_stream_language("/dictation/claude-stream?language=zh").unwrap(),
            Some("zh".to_string())
        );
        assert_eq!(
            dictation_stream_language("/dictation/claude-stream").unwrap(),
            None
        );
        for path in [
            "/dictation/claude-stream?language=zh%2Fen",
            "/dictation/claude-stream?language=zh&language=en",
            "/dictation/claude-stream?token=secret",
        ] {
            assert!(dictation_stream_language(path).is_err());
        }
    }

    #[test]
    fn dictation_stream_slot_rejects_an_excess_session() {
        let slots = Arc::new(tokio::sync::Semaphore::new(1));
        let guard = try_acquire_dictation_ws_slot(slots.clone()).unwrap();
        assert!(try_acquire_dictation_ws_slot(slots.clone()).is_err());
        drop(guard);
        assert!(try_acquire_dictation_ws_slot(slots).is_ok());
    }

    #[test]
    fn dictation_pcm_buffer_enforces_empty_and_total_byte_limits() {
        let mut pcm = Vec::new();
        assert_eq!(
            append_local_dictation_pcm(&mut pcm, &[], 4)
                .unwrap_err()
                .code,
            1007
        );
        append_local_dictation_pcm(&mut pcm, &[1, 2], 4).unwrap();
        append_local_dictation_pcm(&mut pcm, &[3, 4], 4).unwrap();
        assert_eq!(pcm, vec![1, 2, 3, 4]);
        assert_eq!(
            append_local_dictation_pcm(&mut pcm, &[5, 6], 4)
                .unwrap_err()
                .code,
            1009
        );
    }

    #[test]
    fn dictation_audio_interims_replace_the_current_segment_and_silence_commits_it() {
        let mut audio = LocalDictationAudio::default();
        let first = pcm(1000, 4000);
        audio.append(&first).unwrap();
        let interim = audio.take_decode(true).unwrap();
        assert_eq!(interim.kind, LocalDictationDecodeKind::Interim);
        assert_eq!(interim.pcm, first);
        assert!(audio.take_decode(true).is_none());

        let rest = pcm(2000, 4000);
        audio.append(&rest).unwrap();
        let interim = audio.take_decode(true).unwrap();
        assert_eq!(interim.kind, LocalDictationDecodeKind::Interim);
        assert_eq!(interim.pcm, [first.clone(), rest.clone()].concat());
        let silence = pcm(0, 600);
        audio.append(&silence).unwrap();
        let final_segment = audio.take_decode(true).unwrap();
        assert_eq!(final_segment.kind, LocalDictationDecodeKind::Final);
        assert_eq!(final_segment.pcm, [first, rest, silence].concat());
        audio.finish().unwrap();
        assert!(audio.take_decode(true).is_none());
        assert!(audio.drained());
    }

    #[test]
    fn dictation_audio_preserves_samples_across_odd_chunks_and_maximum_segments() {
        let input = pcm(1000, 13_000);
        let mut audio = LocalDictationAudio::default();
        for chunk in input.chunks(511) {
            audio.append(chunk).unwrap();
            audio.advance();
        }
        audio.finish().unwrap();
        let first = audio.take_decode(true).unwrap();
        assert_eq!(first.kind, LocalDictationDecodeKind::Final);
        assert_eq!(first.pcm.len(), DICTATION_PCM_MAX_SEGMENT_BYTES);
        let last = audio.take_decode(true).unwrap();
        assert_eq!(last.kind, LocalDictationDecodeKind::Final);
        assert_eq!([first.pcm, last.pcm].concat(), input);
        assert!(audio.take_decode(true).is_none());
        assert!(audio.drained());
    }

    #[test]
    fn dictation_audio_silence_never_schedules_recognition() {
        let mut audio = LocalDictationAudio::default();
        audio.append(&pcm(0, 13_000)).unwrap();
        assert!(audio.take_decode(true).is_none());
        assert!(audio.segment.len() <= DICTATION_PCM_PREROLL_BYTES);
        audio.finish().unwrap();
        assert!(audio.take_decode(true).is_none());
        assert!(audio.drained());
        assert_eq!(audio.append(&[0, 0]).unwrap_err().code, 1008);

        let mut empty = LocalDictationAudio::default();
        assert_eq!(empty.finish().unwrap_err().code, 1007);
        empty.append(&[1]).unwrap();
        assert_eq!(empty.finish().unwrap_err().code, 1007);
    }

    #[test]
    fn dictation_websocket_budget_caps_both_directions_and_frame_count() {
        let mut budget = DictationWebSocketBudget::default();
        budget.record_input(DICTATION_WS_MAX_INPUT_BYTES).unwrap();
        assert_eq!(budget.record_input(1).unwrap_err().code, 1009);

        let mut budget = DictationWebSocketBudget::default();
        budget.record_output(DICTATION_WS_MAX_OUTPUT_BYTES).unwrap();
        assert_eq!(budget.record_output(1).unwrap_err().code, 1009);

        let mut budget = DictationWebSocketBudget::default();
        for _ in 0..DICTATION_WS_MAX_FRAMES {
            budget.record_input(0).unwrap();
        }
        assert_eq!(budget.record_input(0).unwrap_err().code, 1009);
    }

    #[tokio::test]
    async fn dictation_upgrade_preserves_pipelined_pcm_and_control_frames() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let request = read_http_request(&mut stream).await.unwrap();
            assert!(request.body.is_empty());
            let read_ahead = request.read_ahead;
            let headers = String::from_utf8(request.headers).unwrap();
            let request =
                websocket_request_for_helper("/dictation/claude-stream", &headers).unwrap();
            let response = create_response(&request).unwrap();
            let mut response_bytes = Vec::new();
            write_response(&mut response_bytes, &response).unwrap();
            stream.write_all(&response_bytes).await.unwrap();
            let mut socket = tokio_tungstenite::WebSocketStream::from_partially_read(
                stream,
                read_ahead,
                Role::Server,
                None,
            )
            .await;
            let mut captured = Vec::new();
            run_local_dictation_stream_with_timeouts(
                &mut socket,
                None,
                &mut |pcm, _| {
                    captured.push(pcm);
                    async { Ok("本地识别".to_string()) }
                },
                std::time::Duration::from_secs(5),
                std::time::Duration::from_secs(5),
            )
            .await
            .unwrap();
            captured
        });

        let key = "dGhlIHNhbXBsZSBub25jZQ==";
        let mut request = format!(
            "GET /dictation/claude-stream HTTP/1.1\r\nHost: {address}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: {key}\r\n\r\n"
        )
        .into_bytes();
        request.extend(mask_client_frame(0x2, &[0xe8, 0x03]));
        request.extend(mask_client_frame(0x1, br#"{"type":"KeepAlive"}"#));
        request.extend(mask_client_frame(0x2, &[0xd0, 0x07]));
        request.extend(mask_client_frame(0x1, br#"{"type":"CloseStream"}"#));

        let mut client = tokio::net::TcpStream::connect(address).await.unwrap();
        client.write_all(&request).await.unwrap();
        let mut status = [0; 12];
        client.read_exact(&mut status).await.unwrap();
        assert_eq!(&status, b"HTTP/1.1 101");
        assert_eq!(server.await.unwrap(), vec![vec![0xe8, 0x03, 0xd0, 0x07]]);
    }

    #[tokio::test]
    async fn dictation_stream_idle_and_absolute_deadlines_stop_open_connections() {
        for (absolute_timeout, idle_timeout) in [
            (
                std::time::Duration::from_millis(20),
                std::time::Duration::from_millis(100),
            ),
            (
                std::time::Duration::from_secs(1),
                std::time::Duration::from_millis(20),
            ),
        ] {
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
                .await
                .unwrap();
            let address = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let mut socket = accept_async(stream).await.unwrap();
                run_local_dictation_stream_with_timeouts(
                    &mut socket,
                    None,
                    &mut |_, _| async { panic!("an idle connection must not invoke recognition") },
                    absolute_timeout,
                    idle_timeout,
                )
                .await
                .unwrap();
            });
            let (mut client, _) = connect_async(format!("ws://{address}/dictation/claude-stream"))
                .await
                .unwrap();
            let Message::Close(Some(close)) = client.next().await.unwrap().unwrap() else {
                panic!("expected timed out close");
            };
            assert_eq!(u16::from(close.code), 1008);
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn dictation_stream_emits_text_endpoint_and_normal_close() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let socket = accept_async(stream).await.unwrap();
            run_local_dictation_stream(
                socket,
                Some("zh".to_string()),
                |pcm, language| async move {
                    assert_eq!(pcm, vec![0xe8, 0x03, 0xd0, 0x07]);
                    assert_eq!(language.as_deref(), Some("zh"));
                    Ok("本地识别".to_string())
                },
            )
            .await
            .unwrap();
        });
        let (mut client, _) = connect_async(format!("ws://{address}/dictation/claude-stream"))
            .await
            .unwrap();
        client
            .send(Message::Binary(vec![0xe8, 0x03, 0xd0, 0x07].into()))
            .await
            .unwrap();
        client
            .send(Message::Text(r#"{"type":"CloseStream"}"#.into()))
            .await
            .unwrap();
        let transcript = client.next().await.unwrap().unwrap();
        let Message::Text(transcript) = transcript else {
            panic!("expected TranscriptText");
        };
        let transcript: Value = serde_json::from_str(&transcript).unwrap();
        assert_eq!(transcript["type"], "TranscriptText");
        assert_eq!(transcript["data"], "本地识别");
        let endpoint = client.next().await.unwrap().unwrap();
        let Message::Text(endpoint) = endpoint else {
            panic!("expected TranscriptEndpoint");
        };
        let endpoint: Value = serde_json::from_str(&endpoint).unwrap();
        assert_eq!(
            endpoint,
            serde_json::json!({ "type": "TranscriptEndpoint" })
        );
        let close = client.next().await.unwrap().unwrap();
        let Message::Close(Some(close)) = close else {
            panic!("expected normal close");
        };
        assert_eq!(u16::from(close.code), 1000);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn dictation_stream_emits_interim_and_endpoint_before_close_stream() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let socket = accept_async(stream).await.unwrap();
            let mut calls = 0;
            run_local_dictation_stream(socket, None, |_, _| {
                calls += 1;
                async { Ok("测试语音".to_string()) }
            })
            .await
            .unwrap();
            calls
        });
        let (mut client, _) = connect_async(format!("ws://{address}/dictation/claude-stream"))
            .await
            .unwrap();
        client
            .send(Message::Binary(pcm(1000, 4000).into()))
            .await
            .unwrap();
        assert_eq!(next_json(&mut client).await["type"], "TranscriptInterim");
        client
            .send(Message::Binary(pcm(0, 600).into()))
            .await
            .unwrap();
        assert_eq!(next_json(&mut client).await["type"], "TranscriptText");
        assert_eq!(next_json(&mut client).await["type"], "TranscriptEndpoint");
        client
            .send(Message::Text(r#"{"type":"KeepAlive"}"#.into()))
            .await
            .unwrap();
        assert_eq!(next_json(&mut client).await["type"], "KeepAliveAck");
        client
            .send(Message::Text(r#"{"type":"CloseStream"}"#.into()))
            .await
            .unwrap();
        let Message::Close(Some(close)) = client.next().await.unwrap().unwrap() else {
            panic!("expected normal close without replayed transcripts");
        };
        assert_eq!(u16::from(close.code), 1000);
        assert_eq!(server.await.unwrap(), 2);
    }

    #[tokio::test]
    async fn dictation_stream_reads_and_preserves_later_pcm_while_recognition_is_running() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let (started, started_rx) = tokio::sync::oneshot::channel();
        let (release, release_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let socket = accept_async(stream).await.unwrap();
            let mut gate = Some((started, release_rx));
            let mut captured = Vec::new();
            run_local_dictation_stream(socket, None, |pcm, _| {
                captured.push(pcm);
                let gate = gate.take();
                async move {
                    if let Some((started, release)) = gate {
                        started.send(()).unwrap();
                        release.await.unwrap();
                    }
                    Ok("测试语音".to_string())
                }
            })
            .await
            .unwrap();
            captured
        });
        let (mut client, _) = connect_async(format!("ws://{address}/dictation/claude-stream"))
            .await
            .unwrap();
        let first = pcm(1000, 4000);
        client
            .send(Message::Binary(first.clone().into()))
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), started_rx)
            .await
            .unwrap()
            .unwrap();
        let rest = [pcm(2000, 1000), pcm(0, 600)].concat();
        let second = [pcm(3000, 1000), pcm(0, 600)].concat();
        client
            .send(Message::Binary(
                [rest.clone(), second.clone()].concat().into(),
            ))
            .await
            .unwrap();
        client
            .send(Message::Text(r#"{"type":"KeepAlive"}"#.into()))
            .await
            .unwrap();
        assert_eq!(next_json(&mut client).await["type"], "KeepAliveAck");
        client
            .send(Message::Text(r#"{"type":"CloseStream"}"#.into()))
            .await
            .unwrap();
        release.send(()).unwrap();
        for expected in [
            "TranscriptInterim",
            "TranscriptText",
            "TranscriptEndpoint",
            "TranscriptText",
            "TranscriptEndpoint",
        ] {
            assert_eq!(next_json(&mut client).await["type"], expected);
        }
        let Message::Close(Some(close)) = client.next().await.unwrap().unwrap() else {
            panic!("expected normal close after all queued segments");
        };
        assert_eq!(u16::from(close.code), 1000);
        assert_eq!(
            server.await.unwrap(),
            vec![first.clone(), [first, rest].concat(), second],
        );
    }

    #[tokio::test]
    async fn dictation_stream_does_not_create_transcripts_from_silence() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let socket = accept_async(stream).await.unwrap();
            run_local_dictation_stream(socket, None, |_, _| async {
                panic!("silence must not invoke recognition")
            })
            .await
            .unwrap();
        });
        let (mut client, _) = connect_async(format!("ws://{address}/dictation/claude-stream"))
            .await
            .unwrap();
        client
            .send(Message::Binary(pcm(0, 5000).into()))
            .await
            .unwrap();
        client
            .send(Message::Text(r#"{"type":"KeepAlive"}"#.into()))
            .await
            .unwrap();
        assert_eq!(next_json(&mut client).await["type"], "KeepAliveAck");
        client
            .send(Message::Text(r#"{"type":"CloseStream"}"#.into()))
            .await
            .unwrap();
        let Message::Close(Some(close)) = client.next().await.unwrap().unwrap() else {
            panic!("silence must close without invented transcripts");
        };
        assert_eq!(u16::from(close.code), 1000);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn dictation_disconnect_cancels_the_pending_recognition_future() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let (started, started_rx) = tokio::sync::oneshot::channel();
        let (dropped, dropped_rx) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let socket = accept_async(stream).await.unwrap();
            let mut guard = Some((started, dropped));
            run_local_dictation_stream(socket, None, |_, _| {
                let guard = guard.take();
                async move {
                    let (started, _drop_guard) = guard.unwrap();
                    started.send(()).unwrap();
                    std::future::pending::<Result<String, u16>>().await
                }
            })
            .await
            .unwrap();
        });
        let (mut client, _) = connect_async(format!("ws://{address}/dictation/claude-stream"))
            .await
            .unwrap();
        client
            .send(Message::Binary(pcm(1000, 4000).into()))
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), started_rx)
            .await
            .unwrap()
            .unwrap();
        client.close(None).await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap();
        assert!(dropped_rx.await.is_err());
    }

    #[tokio::test]
    async fn dictation_stream_rejects_unsupported_controls() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let socket = accept_async(stream).await.unwrap();
            run_local_dictation_stream(socket, None, |_, _| async {
                panic!("unsupported control must not reach transcription")
            })
            .await
            .unwrap();
        });
        let (mut client, _) = connect_async(format!("ws://{address}/dictation/claude-stream"))
            .await
            .unwrap();
        client
            .send(Message::Text(
                r#"{"type":"CloseStream","extra":true}"#.into(),
            ))
            .await
            .unwrap();
        let close = client.next().await.unwrap().unwrap();
        let Message::Close(Some(close)) = close else {
            panic!("expected policy close");
        };
        assert_eq!(u16::from(close.code), 1008);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn dictation_stream_rejects_remote_provider_before_upgrade() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let settings = crate::settings::DictationSettings {
            enabled: true,
            base_url: "https://example.invalid/v1".to_string(),
            api_key: "not-a-real-key".to_string(),
            ..Default::default()
        };
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let headers = format!(
                "GET /dictation/claude-stream HTTP/1.1\r\nHost: {address}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n{}: {}\r\n\r\n",
                crate::dictation::TOKEN_HEADER,
                crate::dictation::helper_token()
            );
            handle_local_dictation_websocket(
                stream,
                "GET",
                "/dictation/claude-stream",
                &headers,
                Vec::new(),
                &settings,
            )
            .await
            .unwrap();
        });
        let mut client = tokio::net::TcpStream::connect(address).await.unwrap();
        let mut response = Vec::new();
        client.read_to_end(&mut response).await.unwrap();
        assert!(String::from_utf8_lossy(&response).starts_with("HTTP/1.1 403 Forbidden"));
        assert!(
            !response
                .windows(crate::dictation::helper_token().len())
                .any(|window| window == crate::dictation::helper_token().as_bytes())
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn dictation_stream_rejects_missing_capability_before_upgrade() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let settings = crate::settings::DictationSettings {
            enabled: true,
            provider: crate::settings::DictationProvider::SenseVoice,
            base_url: "local://sensevoice".to_string(),
            ..Default::default()
        };
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let headers = format!(
                "GET /dictation/claude-stream HTTP/1.1\r\nHost: {address}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n"
            );
            handle_local_dictation_websocket(
                stream,
                "GET",
                "/dictation/claude-stream",
                &headers,
                Vec::new(),
                &settings,
            )
            .await
            .unwrap();
        });
        let mut client = tokio::net::TcpStream::connect(address).await.unwrap();
        let mut response = Vec::new();
        client.read_to_end(&mut response).await.unwrap();
        assert!(String::from_utf8_lossy(&response).starts_with("HTTP/1.1 403 Forbidden"));
        assert!(
            !response
                .windows(crate::dictation::helper_token().len())
                .any(|window| window == crate::dictation::helper_token().as_bytes())
        );
        server.await.unwrap();
    }
}

async fn handle_audio_transcriptions_proxy_connection(
    stream: &mut tokio::net::TcpStream,
    request_body: &[u8],
    request_content_type: Option<&str>,
    request_user_agent: Option<&str>,
    method: &str,
    path: &str,
    remote_addr_text: Option<String>,
) -> anyhow::Result<()> {
    let mut upstream = match crate::protocol_proxy::open_audio_transcriptions_proxy_request(
        request_body,
        request_content_type.unwrap_or_default(),
        request_user_agent,
    )
    .await
    {
        Ok(upstream) => upstream,
        Err(error) => {
            let body = serde_json::to_vec(&serde_json::json!({
                "status": "failed",
                "message": error.to_string()
            }))?;
            write_http_response(
                stream,
                "502 Bad Gateway",
                "application/json; charset=utf-8",
                &body,
            )
            .await?;
            log_helper_proxy_failure(
                "helper.audio_transcriptions_proxy_failed",
                method,
                path,
                &error.to_string(),
                remote_addr_text,
            );
            stream.shutdown().await?;
            return Ok(());
        }
    };
    let status = upstream.status();
    let is_success = upstream.is_success();
    let content_type = if upstream.content_type.is_empty() {
        "application/json; charset=utf-8".to_string()
    } else {
        upstream.content_type.clone()
    };
    let body = upstream.read_body().await?;
    write_http_response(stream, &status, &content_type, &body).await?;
    log_helper_response(
        if is_success {
            "helper.audio_transcriptions_proxy_ok"
        } else {
            "helper.audio_transcriptions_proxy_upstream_error"
        },
        method,
        path,
        &status,
        remote_addr_text,
    );
    stream.shutdown().await?;
    Ok(())
}

/// 会花上游额度的本地代理接口（模型、生图、转写；网关路径 `/gw/...` 也算）。
fn is_billable_proxy_path(path: &str) -> bool {
    crate::gateway::is_gateway_path(path)
        || crate::protocol_proxy::is_responses_proxy_path(path)
        || crate::protocol_proxy::is_chat_completions_proxy_path(path)
        || crate::protocol_proxy::is_image_generations_proxy_path(path)
        || crate::protocol_proxy::is_image_edits_proxy_path(path)
        || crate::protocol_proxy::is_audio_transcriptions_proxy_path(path)
}

async fn handle_image_proxy_connection(
    stream: &mut tokio::net::TcpStream,
    request_body: &[u8],
    request_content_type: Option<&str>,
    request_user_agent: Option<&str>,
    method: &str,
    path: &str,
    remote_addr_text: Option<String>,
) -> anyhow::Result<()> {
    // Codex 接在网关上（以 ChatGPT 身份经本地代理）：生图交给网关按 Codex 的生图模型处理。
    if crate::gateway::apply::codex_hops_through_gateway() {
        return crate::gateway::server::handle_codex_images_from_helper(
            stream,
            crate::gateway::server::ImageRequest {
                edits: !crate::protocol_proxy::is_image_generations_proxy_path(path),
                body: request_body,
                content_type: request_content_type.unwrap_or_default(),
                user_agent: request_user_agent,
            },
            method,
            path,
            remote_addr_text,
        )
        .await;
    }
    let upstream = if crate::protocol_proxy::is_image_generations_proxy_path(path) {
        crate::protocol_proxy::open_image_generations_proxy_request(
            request_body,
            request_user_agent,
        )
        .await
    } else {
        crate::protocol_proxy::open_image_edits_proxy_request(
            request_body,
            request_content_type.unwrap_or_default(),
            request_user_agent,
        )
        .await
    };
    let mut upstream = match upstream {
        Ok(upstream) => upstream,
        Err(error) => {
            let body = serde_json::to_vec(&serde_json::json!({
                "status": "failed",
                "message": error.to_string()
            }))?;
            write_http_response(
                stream,
                "502 Bad Gateway",
                "application/json; charset=utf-8",
                &body,
            )
            .await?;
            log_helper_proxy_failure(
                "helper.image_proxy_failed",
                method,
                path,
                &error.to_string(),
                remote_addr_text,
            );
            stream.shutdown().await?;
            return Ok(());
        }
    };
    let content_type = if upstream.content_type.is_empty() {
        "application/json; charset=utf-8".to_string()
    } else {
        upstream.content_type.clone()
    };
    let mut body = upstream.read_body().await?;
    let business_error = upstream.is_success()
        && crate::gateway::images::normalize_image_response(&mut body).is_some();
    let is_success = upstream.is_success() && !business_error;
    let status = if business_error { "502 Bad Gateway".to_string() } else { upstream.status() };
    write_http_response(stream, &status, &content_type, &body).await?;
    log_helper_response(
        if is_success {
            "helper.image_proxy_ok"
        } else {
            "helper.image_proxy_upstream_error"
        },
        method,
        path,
        &status,
        remote_addr_text,
    );
    stream.shutdown().await?;
    Ok(())
}

async fn handle_chat_completions_proxy_connection(
    stream: &mut tokio::net::TcpStream,
    request_body: &str,
    request_user_agent: Option<&str>,
    method: &str,
    path: &str,
    remote_addr_text: Option<String>,
) -> anyhow::Result<()> {
    // 与 Responses 直连同一套大请求保护：预留持有到响应转发结束（#3362）。
    let Some(_memory) = proxy_memory::reserve_or_respond(
        stream,
        request_body.len(),
        proxy_memory::Route::Direct,
    )
    .await?
    else {
        return Ok(());
    };
    let mut upstream = match crate::protocol_proxy::open_chat_completions_proxy_request(
        request_body,
        request_user_agent,
    )
    .await
    {
        Ok(upstream) => upstream,
        Err(error) => {
            let body = serde_json::to_vec(
                &serde_json::json!({                 "status": "failed",                 "message": error.to_string()             }),
            )?;
            write_http_response(
                stream,
                "502 Bad Gateway",
                "application/json; charset=utf-8",
                &body,
            )
            .await?;
            log_helper_proxy_failure(
                "helper.chat_completions_proxy_failed",
                method,
                path,
                &error.to_string(),
                remote_addr_text,
            );
            stream.shutdown().await?;
            return Ok(());
        }
    };
    let status = upstream.status();
    let is_success = upstream.is_success();
    let content_type = if upstream.content_type.is_empty() {
        "application/json; charset=utf-8".to_string()
    } else {
        upstream.content_type.clone()
    };
    if upstream.is_stream && is_success {
        write_http_stream_headers(stream, &status, &content_type).await?;
        let mut bytes_stream = upstream.take_response()?.bytes_stream();
        let idle_timeout = upstream_stream_idle_timeout();
        while let Some(chunk) = next_upstream_chunk(&mut bytes_stream, idle_timeout).await {
            match chunk {
                Ok(bytes) => stream.write_all(&bytes).await?,
                Err(reason) => {
                    log_helper_proxy_failure(
                        "helper.chat_completions_proxy_stream_failed",
                        method,
                        path,
                        &reason,
                        remote_addr_text,
                    );
                    stream.shutdown().await?;
                    return Ok(());
                }
            }
        }
        log_helper_response(
            "helper.chat_completions_proxy_stream_ok",
            method,
            path,
            &status,
            remote_addr_text,
        );
        stream.shutdown().await?;
        return Ok(());
    }
    let body = upstream.read_body().await?;
    write_http_response(stream, &status, &content_type, &body).await?;
    log_helper_response(
        if is_success {
            "helper.chat_completions_proxy_ok"
        } else {
            "helper.chat_completions_proxy_upstream_error"
        },
        method,
        path,
        &status,
        remote_addr_text,
    );
    stream.shutdown().await?;
    Ok(())
}

/// 「按上报用量判断压缩（实验）」对这个请求是否生效：原生 Codex 客户端（看 originator），
/// 增强总开关和实验开关都开着，内置拓展没被替换；经网关的其他 Agent 不算。
/// HTTP 和 Responses WebSocket 两条路径共用（#3333）。
pub(crate) fn codex_reported_usage_policy(opener: &ProxyOpener, client_identity: &[(String, String)]) -> bool {
    !matches!(opener, ProxyOpener::Gateway(agent) if *agent != crate::tools::ToolId::Codex)
        && client_identity.iter().any(|(name, value)| {
            name.eq_ignore_ascii_case("originator")
                && matches!(
                    value.as_str(),
                    "Codex Desktop" | "codex_work_desktop" | "codex_cli_rs" | "codex_exec"
                )
        })
        && crate::builtin_takeover::load_effective_settings().is_ok_and(|settings| {
            settings.enhancements_enabled && settings.codex_app_reported_usage_compaction
        })
        && !crate::extension_gateway::builtin_replaced("builtin:reported-usage-compaction")
}

// 第二个标记区分用户主动选择的本地口径，不能把它记成上游原本提供的事实。
pub(crate) fn response_usage_headers(upstream_reasoning_included: bool, codex_usage_policy: bool) -> &'static str {
    if upstream_reasoning_included {
        "X-Reasoning-Included: true\r\n"
    } else if codex_usage_policy {
        "X-Reasoning-Included: true\r\nX-CodexPlus-Compaction-Usage: reported\r\n"
    } else {
        ""
    }
}

pub(crate) async fn write_http_response(
    stream: &mut tokio::net::TcpStream,
    status: &str,
    content_type: &str,
    body: &[u8],
) -> anyhow::Result<()> {
    write_http_response_with_usage(stream, status, content_type, body, "").await
}

async fn write_http_response_with_usage(
    stream: &mut tokio::net::TcpStream,
    status: &str,
    content_type: &str,
    body: &[u8],
    usage_headers: &str,
) -> anyhow::Result<()> {
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\n{usage_headers}Access-Control-Allow-Origin: *\r\nAccess-Control-Allow-Methods: GET, POST, OPTIONS\r\nAccess-Control-Allow-Headers: Content-Type, Authorization\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(response.as_bytes()).await?;
    stream.write_all(body).await?;
    Ok(())
}

pub(crate) async fn write_http_stream_headers(
    stream: &mut tokio::net::TcpStream,
    status: &str,
    content_type: &str,
) -> anyhow::Result<()> {
    write_http_stream_headers_with_usage(stream, status, content_type, "").await
}

async fn write_http_stream_headers_with_usage(
    stream: &mut tokio::net::TcpStream,
    status: &str,
    content_type: &str,
    usage_headers: &str,
) -> anyhow::Result<()> {
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\n{usage_headers}Cache-Control: no-cache\r\nAccess-Control-Allow-Origin: *\r\nAccess-Control-Allow-Methods: GET, POST, OPTIONS\r\nAccess-Control-Allow-Headers: Content-Type, Authorization\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(response.as_bytes()).await?;
    Ok(())
}

/// 协议代理流式输出的落点。
///
/// 默认直接写 TCP 连接；网关模式把它换成「Responses SSE → 客户端协议 SSE」的转换器，
/// 上游 → Responses 的整条归一化链路（Chat / Anthropic / 原生 Responses）因此只有一份。
pub(crate) trait SseSink {
    async fn send(&mut self, bytes: &[u8]) -> std::io::Result<()>;
}

/// 向下游写出流式数据块；如果下游提前断开且尚未记录上游失败，
/// 标记为「客户端提前断开」而不是在 Drop 时落入模糊的「响应流未完成」（#3952）。
pub(crate) async fn send_downstream_chunk<S: SseSink>(
    sink: &mut S,
    bytes: &[u8],
    request_log: &mut ProxyRequestLog,
) -> std::io::Result<()> {
    if bytes.is_empty() {
        return Ok(());
    }
    request_log.deliver(sink.send(bytes)).await
}

impl SseSink for tokio::net::TcpStream {
    async fn send(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        self.write_all(bytes).await
    }
}

/// 仅在主动开启抓包时记录经过中间件后实际发送的响应。
struct DownstreamCaptureSink<'a> {
    inner: &'a mut tokio::net::TcpStream,
    live_request_id: &'a str,
    restorer: Option<crate::gateway::redaction::StreamRestorer<'a>>,
    utf8_pending: Vec<u8>,
}

impl DownstreamCaptureSink<'_> {
    async fn write(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        if !bytes.is_empty() && crate::gateway::capture::is_enabled() {
            crate::gateway::capture::append_downstream_response(self.live_request_id, Some(200), bytes);
        }
        self.inner.write_all(bytes).await
    }

    async fn finish(&mut self) -> std::io::Result<()> {
        if let Some(restorer) = self.restorer.as_mut() {
            let mut tail = restorer.finish().into_bytes();
            tail.append(&mut self.utf8_pending);
            self.write(&tail).await?;
        }
        Ok(())
    }
}

impl SseSink for DownstreamCaptureSink<'_> {
    async fn send(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        if let Some(restorer) = self.restorer.as_mut() {
            let restored = crate::gateway::server::restore_stream_chunk(
                restorer, &mut self.utf8_pending, bytes,
            );
            self.write(&restored).await
        } else {
            self.write(bytes).await
        }
    }
}

/// 在任意 SseSink 外面套上拓展的网关响应流中间件；没有中间件时直通。
pub(crate) struct ExtensionResponseSink<'a, S> {
    pub(crate) inner: &'a mut S,
    filter: Option<crate::extension_gateway::ResponseFilter>,
}

impl<'a, S: SseSink> ExtensionResponseSink<'a, S> {
    pub(crate) async fn new(inner: &'a mut S, request_path: &str, request: Option<&Value>) -> Self {
        let filter = crate::extension_gateway::ResponseFilter::start(request_path, request).await;
        Self { inner, filter }
    }

    pub(crate) fn is_unmodified(&self) -> bool {
        self.filter.is_none()
    }

    /// 上游结束后调用：交出残余字节与中间件在流尾追加的事件。
    pub(crate) async fn finish(&mut self) -> std::io::Result<()> {
        if let Some(filter) = self.filter.as_mut() {
            let tail = filter.finish().await;
            if !tail.is_empty() {
                self.inner.send(&tail).await?;
            }
        }
        Ok(())
    }
}

impl<S: SseSink> SseSink for ExtensionResponseSink<'_, S> {
    async fn send(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        match self.filter.as_mut() {
            Some(filter) => {
                let out = filter.push(bytes).await;
                if out.is_empty() {
                    return Ok(());
                }
                self.inner.send(&out).await
            }
            None => self.inner.send(bytes).await,
        }
    }
}

// 上游流空闲超时：这么久一个字节都没收到就放弃这次转发。挂住的上游流会让网关请求
// 处理函数永远不结束，InFlight 标记和本地限速名额一起泄漏（#3265）。
pub(crate) fn upstream_stream_idle_timeout() -> std::time::Duration {
    let settings = crate::settings::SettingsStore::default()
        .load()
        .unwrap_or_default();
    upstream_stream_idle_timeout_for_settings(&settings)
}

fn upstream_stream_idle_timeout_for_settings(
    settings: &crate::settings::BackendSettings,
) -> std::time::Duration {
    std::time::Duration::from_secs(
        crate::settings::clamp_upstream_stream_idle_timeout_secs(
            settings.upstream_stream_idle_timeout_secs,
        ),
    )
}

/// 读上游流的下一段：正常返回 `Some(Ok(bytes))`，EOF 返回 `None`；
/// 读取出错或超过 `idle` 没有任何数据时返回 `Some(Err(原因))`（空闲超时按断流处理）。
pub(crate) async fn next_upstream_chunk<T, S>(
    chunks: &mut S,
    idle: std::time::Duration,
) -> Option<Result<T, String>>
where
    S: futures_util::Stream<Item = std::result::Result<T, reqwest::Error>> + Unpin,
{
    next_upstream_chunk_cancellable(chunks, idle, None).await
}

/// 上游在完成事件前断流时写给客户端的错误文案。带上英文原句：不少客户端按
/// 「stream ended before …」识别可重试的传输错误（#3563），纯中文会被当成未知错误不重试。
pub(crate) const STREAM_CUT_MESSAGE: &str =
    "上游在完成事件前结束了响应流（stream ended before completion event）";

/// 读上游正文失败的完整原因。reqwest 的 `Display` 只有一句「error decoding response body」，
/// 连接重置、分块截断、HTTP/2 重置这些真正的原因都在 source 链里（#4005）。
pub(crate) fn upstream_read_error(error: reqwest::Error) -> String {
    crate::protocol_proxy::error_chain(&anyhow::Error::new(error.without_url()))
}

pub(crate) async fn next_upstream_chunk_cancellable<T, S>(
    chunks: &mut S,
    idle: std::time::Duration,
    live_request_id: Option<&str>,
) -> Option<Result<T, String>>
where
    S: futures_util::Stream<Item = std::result::Result<T, reqwest::Error>> + Unpin,
{
    match (UpstreamWait { live_request_id, idle }).run(chunks.next()).await {
        Ok(chunk) => chunk.map(|result| result.map_err(upstream_read_error)),
        Err(error) => Some(Err(error.to_string())),
    }
}

/// 每次真正收到上游数据后才开始下一次等待。保活只写下游，不重置空闲期限。
#[derive(Clone, Copy)]
pub(crate) struct UpstreamWait<'a> {
    live_request_id: Option<&'a str>,
    idle: std::time::Duration,
}

impl<'a> UpstreamWait<'a> {
    #[cfg(test)]
    pub(crate) fn with_test_idle(idle: std::time::Duration) -> Self {
        Self { live_request_id: None, idle }
    }

    pub(crate) fn new(live_request_id: Option<&'a str>, settings: &crate::settings::BackendSettings) -> Self {
        Self { live_request_id, idle: upstream_stream_idle_timeout_for_settings(settings) }
    }

    pub(crate) async fn run<T>(&self, future: impl std::future::Future<Output = T>) -> anyhow::Result<T> {
        tokio::select! {
            biased;
            _ = crate::request_log::wait_cancelled(self.live_request_id) => {
                anyhow::bail!("请求已在请求日志中手动取消")
            }
            result = future => Ok(result),
            _ = tokio::time::sleep(self.idle) => {
                anyhow::bail!("上游响应流空闲超时（{} 秒没有任何数据），放弃这次转发", self.idle.as_secs())
            }
        }
    }
}

// 返回流失败原因与（可选的）usage；HTTP 响应头已经发送，不能再把失败伪装成第二个 HTTP 502。
#[cfg(test)]
pub(crate) async fn forward_protocol_proxy_stream<S: SseSink>(
    stream: &mut S,
    prefix: &[u8],
    response: reqwest::Response,
    wire_api: crate::protocol_proxy::UpstreamWireApi,
    request: Option<&Value>,
    thread_id: Option<&str>,
) -> anyhow::Result<(
    Option<String>,
    Option<crate::request_log::RequestUsage>,
    Option<String>,
    Option<u64>,
)> {
    forward_protocol_proxy_stream_for_client(
        stream, prefix, response, wire_api, request, thread_id, false,
    )
    .await
}

/// 同 `forward_protocol_proxy_stream`；`foreign_client` 为真时下游不是 Codex，
/// Responses 流里去掉 ChatGPT 订阅后端的私有事件。
#[cfg(test)]
pub(crate) async fn forward_protocol_proxy_stream_for_client<S: SseSink>(
    stream: &mut S,
    prefix: &[u8],
    response: reqwest::Response,
    wire_api: crate::protocol_proxy::UpstreamWireApi,
    request: Option<&Value>,
    thread_id: Option<&str>,
    foreign_client: bool,
) -> anyhow::Result<(
    Option<String>,
    Option<crate::request_log::RequestUsage>,
    Option<String>,
    Option<u64>,
)> {
    let mut log = ProxyRequestLog::begin_with("POST", "/responses", request, None, true);
    let (failure, detail, first_output_at_ms) =
        forward_protocol_proxy_stream_for_client_with_live_request(
            stream, prefix, response, wire_api, request, thread_id, foreign_client, None,
            &mut None, &mut log,
        )
        .await?;
    Ok((failure, log.entry.usage.take(), detail, first_output_at_ms))
}

// 只约束已经交付明确终态之后的传输收尾，不影响模型思考或生成期间的空闲时限。
const STREAM_TERMINAL_GRACE: std::time::Duration = std::time::Duration::from_millis(250);

// 无独立消息边界的 HTTP/1 流由 [DONE] 结束；分块、定长或 HTTP/2 还有独立的
// 传输完成信号。短暂核验尾部，只决定是否登记回执，不追发失败或重试已交付的内容。
pub(crate) fn needs_chat_body_end(response: &reqwest::Response) -> bool {
    response.headers().contains_key(reqwest::header::TRANSFER_ENCODING)
        || response.headers().contains_key(reqwest::header::CONTENT_LENGTH)
        || !matches!(response.version(), reqwest::Version::HTTP_10 | reqwest::Version::HTTP_11)
}

pub(crate) async fn chat_body_end_verified<T: AsRef<[u8]>>(
    chunks: &mut (impl futures_util::Stream<Item = Result<T, reqwest::Error>> + Unpin),
) -> bool {
    tokio::time::timeout(STREAM_TERMINAL_GRACE, async {
        while let Some(chunk) = chunks.next().await {
            if !chunk.is_ok_and(|bytes| bytes.as_ref().iter().all(u8::is_ascii_whitespace)) {
                return false;
            }
        }
        true
    }).await.unwrap_or(false)
}

// 先登记已观察到的计量与失败；下游断开不能抹去上游的真实结果。
async fn forward_protocol_proxy_stream_for_client_with_live_request<S: SseSink>(
    stream: &mut S,
    prefix: &[u8],
    response: reqwest::Response,
    wire_api: crate::protocol_proxy::UpstreamWireApi,
    request: Option<&Value>,
    thread_id: Option<&str>,
    foreign_client: bool,
    live_request_id: Option<&str>,
    final_response_usage: &mut Option<crate::request_log::FinalResponseUsage>,
    request_log: &mut ProxyRequestLog,
) -> anyhow::Result<(
    Option<String>,
    Option<String>,
    Option<u64>,
)> {
    *final_response_usage = None;
    let idle_timeout = upstream_stream_idle_timeout();
    let check_body_end = needs_chat_body_end(&response);
    let chat_tool_scope = response.extensions().get::<crate::protocol_proxy::ChatToolScope>().copied();
    let mut chunks = response.bytes_stream();
    let mut first_output_at_ms = None;
    if wire_api == crate::protocol_proxy::UpstreamWireApi::Responses {
        let mut transformer = crate::protocol_proxy::ResponsesSseTransformer::for_request(request)
            .filling_message_phase(crate::protocol_proxy::message_phase_fill_enabled())
            .stripping_backend_events(foreign_client);
        // 代理预读过的开头必须先原样补写，否则 Codex 会丢掉 response.created 等事件。
        if !prefix.is_empty() {
            if crate::gateway::capture::is_enabled()
                && let Some(id) = live_request_id
            {
                crate::gateway::capture::append_upstream_response(id, Some(200), prefix);
            }
            let out = transformer.push_bytes(prefix);
            if let Some(usage) = transformer.take_usage() {
                request_log.entry.usage = Some(usage);
            }
            if transformer.has_failed() {
                let detail = transformer.take_failure_detail();
                let failure = transformer.finish().expect("failed stream has a reason");
                request_log.record_stream(Some(&failure), None, detail.clone());
                send_downstream_chunk(stream, &out, request_log).await?;
                return Ok((Some(failure), detail, first_output_at_ms));
            }
            send_downstream_chunk(stream, &out, request_log).await?;
        }
        // 预读前缀也可能已经包含完成帧。部分中转在 response.completed 后仍发心跳或不关流，
        // 不应一直占住会话。短暂接收尾部的失败和 HTTP 结束信号，心跳不能重置这个截止点。
        let mut terminal_deadline = None;
        loop {
            let read = next_upstream_chunk_cancellable(&mut chunks, idle_timeout, live_request_id);
            let next = if transformer.has_completed() {
                let deadline = *terminal_deadline.get_or_insert_with(|| tokio::time::Instant::now() + STREAM_TERMINAL_GRACE);
                if tokio::time::Instant::now() >= deadline {
                    return Ok((None, None, first_output_at_ms));
                }
                let Ok(chunk) = tokio::time::timeout_at(deadline, read).await else {
                    // 已传出完成事件，不追加失败、不重发。缺少传输结束证据，保留用量但不登记回执。
                    return Ok((None, None, first_output_at_ms));
                };
                chunk
            } else {
                read.await
            };
            let Some(next) = next else { break };
            match next {
                Ok(bytes) => {
                    observe_protocol_proxy_output(
                        &bytes, &mut first_output_at_ms, live_request_id,
                    );
                    let out = transformer.push_bytes(&bytes);
                    // 先保留上游计量：下游可能在写出终态事件时断开。
                    if let Some(usage) = transformer.take_usage() {
                        request_log.entry.usage = Some(usage);
                    }
                    // 超限等终态失败要立即结束流，不能等上游 EOF；
                    // 否则上游保持连接时失败迟迟不上报，残片也会继续被转发。
                    if transformer.has_failed() {
                        let detail = transformer.take_failure_detail();
                        let failure = transformer.finish().expect("failed stream has a reason");
                        request_log.record_stream(Some(&failure), None, detail.clone());
                        send_downstream_chunk(stream, &out, request_log).await?;
                        return Ok((Some(failure), detail, first_output_at_ms));
                    }
                    send_downstream_chunk(stream, &out, request_log).await?;
                }
                Err(reason) => {
                    // 断流（含空闲超时）时仍在暂存的消息原样补写，不丢事件。
                    let pending = transformer.flush_pending();
                    let detail = transformer.take_failure_detail();
                    request_log.record_stream(Some(&reason), None, detail.clone());
                    if !pending.is_empty() {
                        send_downstream_chunk(stream, &pending, request_log).await?;
                    }
                    // 尚未送出终态事件时补发合成 response.failed（stream_error），
                    // 与 Chat / Anthropic / Gemini 保持一致，避免客户端误把断流当成正常截断（#3952）。
                    if !transformer.has_completed() && !transformer.has_failed() {
                        let failed = crate::protocol_proxy::synthetic_responses_stream_error_event(
                            "上游响应流读取失败",
                            "stream_error",
                        );
                        send_downstream_chunk(stream, &failed, request_log).await?;
                    }
                    return Ok((
                        Some(reason),
                        detail,
                        first_output_at_ms,
                    ));
                }
            }
        }
        let pending = transformer.flush_eof();
        if let Some(usage) = transformer.take_usage() {
            request_log.entry.usage = Some(usage);
        }
        let detail = transformer.take_failure_detail();
        let terminal = transformer.final_response_usage();
        let failure = transformer.finish();
        if let Some(reason) = failure.as_deref() {
            request_log.record_stream(Some(reason), None, detail.clone());
        }
        if !pending.is_empty() {
            send_downstream_chunk(stream, &pending, request_log).await?;
        }
        *final_response_usage = terminal;
        return Ok((failure, detail, first_output_at_ms));
    }
    if wire_api == crate::protocol_proxy::UpstreamWireApi::AnthropicMessages {
        // Anthropic SSE → Chat SSE → Responses SSE。以原始 message_stop 判定完成。
        let mut converter = request
            .map(crate::anthropic_bridge::AnthropicSseToResponsesConverter::with_request)
            .unwrap_or_default();
        if !prefix.is_empty() {
            observe_protocol_proxy_output(prefix, &mut first_output_at_ms, live_request_id);
            let converted = converter.push_bytes(prefix);
            request_log.entry.usage = converter.request_usage();
            send_downstream_chunk(stream, &converted, request_log).await?;
        }
        while !converter.has_terminal_event() && !converter.has_failed()
            && let Some(next) = next_upstream_chunk_cancellable(&mut chunks, idle_timeout, live_request_id).await
        {
            match next {
                Ok(bytes) => {
                    observe_protocol_proxy_output(
                        &bytes, &mut first_output_at_ms, live_request_id,
                    );
                    let converted = converter.push_bytes(&bytes);
                    request_log.entry.usage = converter.request_usage();
                    if converter.has_failed() {
                        request_log.record_stream(Some("上游返回了流式错误事件"), None, None);
                    }
                    if !converted.is_empty() {
                        send_downstream_chunk(stream, &converted, request_log).await?;
                    }
                    if converter.has_failed() {
                        return Ok((
                            Some("上游返回了流式错误事件".to_string()),
                            None,
                            first_output_at_ms,
                        ));
                    }
                }
                Err(reason) => {
                    let failed = converter.fail(
                        "上游响应流读取失败".to_string(),
                        Some("stream_error".to_string()),
                    );
                    request_log.record_stream(Some(&reason), converter.request_usage(), None);
                    send_downstream_chunk(stream, &failed, request_log).await?;
                    return Ok((
                        Some(reason),
                        None,
                        first_output_at_ms,
                    ));
                }
            }
        }
        // 末帧可能直接以 EOF 结束，先排空再判断 message_stop、错误或截断。
        let tail = converter.finish();
        request_log.entry.usage = converter.request_usage();
        let failure = if !converter.has_terminal_event() {
            Some("上游缺少完成事件")
        } else if converter.has_failed() {
            Some("上游返回了流式错误事件")
        } else if converter.is_truncated() {
            Some("Anthropic 上游返回截断的响应")
        } else {
            None
        };
        if failure.is_some() {
            request_log.record_stream(failure, None, None);
        }
        send_downstream_chunk(stream, &tail, request_log).await?;
        return Ok((failure.map(str::to_string), None, first_output_at_ms));
    }
    if wire_api == crate::protocol_proxy::UpstreamWireApi::Gemini {
        // Gemini SSE → chat SSE → Responses SSE，终端事件语义与 Anthropic / chat 一致。
        let mut converter = request
            .map(crate::gemini_bridge::GeminiSseToResponsesConverter::with_request)
            .unwrap_or_default();
        if !prefix.is_empty() {
            observe_protocol_proxy_output(prefix, &mut first_output_at_ms, live_request_id);
            let converted = converter.push_bytes(prefix);
            request_log.entry.usage = converter.request_usage();
            if converter.has_failed() {
                let reason = converter.stream_error().unwrap_or("上游返回了流式错误事件");
                request_log.record_stream(Some(reason), None, None);
                send_downstream_chunk(stream, &converted, request_log).await?;
                return Ok((Some(reason.to_string()), None, first_output_at_ms));
            }
            send_downstream_chunk(stream, &converted, request_log).await?;
        }
        while let Some(chunk) = next_upstream_chunk_cancellable(
            &mut chunks,
            idle_timeout,
            live_request_id,
        )
        .await
        {
            match chunk {
                Ok(bytes) => {
                    observe_protocol_proxy_output(
                        &bytes, &mut first_output_at_ms, live_request_id,
                    );
                    let converted = converter.push_bytes(&bytes);
                    request_log.entry.usage = converter.request_usage();
                    if converter.has_failed() {
                        let reason = converter.stream_error().unwrap_or("上游返回了流式错误事件");
                        request_log.record_stream(Some(reason), None, None);
                        send_downstream_chunk(stream, &converted, request_log).await?;
                        return Ok((Some(reason.to_string()), None, first_output_at_ms));
                    }
                    send_downstream_chunk(stream, &converted, request_log).await?;
                }
                Err(reason) => {
                    let failed = converter.fail(
                        "上游响应流读取失败".to_string(),
                        Some("stream_error".to_string()),
                    );
                    request_log.record_stream(Some(&reason), converter.request_usage(), None);
                    send_downstream_chunk(stream, &failed, request_log).await?;
                    return Ok((
                        Some(reason),
                        None,
                        first_output_at_ms,
                    ));
                }
            }
        }
        // 正常 EOF 也能结束最后一帧。先消费缓冲区，再判断 STOP、用量和业务错误。
        let tail = converter.finish();
        request_log.entry.usage = converter.request_usage();
        if converter.has_failed() || !converter.has_terminal_event() {
            let reason = converter
                .stream_error()
                .unwrap_or(if converter.has_terminal_event() {
                    "上游返回了流式错误事件"
                } else {
                    "上游缺少完成事件"
                });
            request_log.record_stream(Some(reason), None, None);
            send_downstream_chunk(stream, &tail, request_log).await?;
            return Ok((Some(reason.to_string()), None, first_output_at_ms));
        }
        send_downstream_chunk(stream, &tail, request_log).await?;
        return Ok((None, None, first_output_at_ms));
    }
    let mut converter = request
        .map(crate::protocol_proxy::ChatSseToResponsesConverter::with_request)
        .unwrap_or_default();
    converter.set_chat_tool_scope(chat_tool_scope);
    // 代理预读过的 Chat SSE 开头必须先送入转换器，再继续读后续 chunk（#3952）。
    if !prefix.is_empty() {
        observe_protocol_proxy_output(prefix, &mut first_output_at_ms, live_request_id);
        let converted = converter.push_bytes(prefix);
        request_log.entry.usage = converter.request_usage();
        if converter.has_failed() {
            request_log.record_stream(Some(converter.failure_reason()), None, None);
        }
        send_downstream_chunk(stream, &converted, request_log).await?;
        if converter.has_failed() {
            return Ok((
                Some(converter.failure_reason().to_string()),
                None,
                first_output_at_ms,
            ));
        }
    }
    if converter.saw_done() {
        if check_body_end && !chat_body_end_verified(&mut chunks).await {
            record_chat_converter_usage(thread_id, &converter);
            return Ok((None, None, first_output_at_ms));
        }
    } else {
        while let Some(next) = next_upstream_chunk_cancellable(&mut chunks, idle_timeout, live_request_id).await {
            match next {
                Ok(bytes) => {
                    observe_protocol_proxy_output(
                        &bytes, &mut first_output_at_ms, live_request_id,
                    );
                    let converted = converter.push_bytes(&bytes);
                    request_log.entry.usage = converter.request_usage();
                    if converter.has_failed() {
                        request_log.record_stream(Some(converter.failure_reason()), None, None);
                    }
                    send_downstream_chunk(stream, &converted, request_log).await?;
                    if converter.has_failed() {
                        return Ok((
                            Some(converter.failure_reason().to_string()),
                            None,
                            first_output_at_ms,
                        ));
                    }
                    if converter.saw_done() {
                        if check_body_end && !chat_body_end_verified(&mut chunks).await {
                            record_chat_converter_usage(thread_id, &converter);
                            return Ok((None, None, first_output_at_ms));
                        }
                        break;
                    }
                }
                Err(reason) => {
                    let failed = converter.fail(
                        "上游响应流读取失败".to_string(),
                        Some("stream_error".to_string()),
                    );
                    request_log.record_stream(Some(&reason), converter.request_usage(), None);
                    send_downstream_chunk(stream, &failed, request_log).await?;
                    return Ok((
                        Some(reason),
                        None,
                        first_output_at_ms,
                    ));
                }
            }
        }
    }
    // 正常 EOF 可能紧跟在最后一个 data 行后，先接收真实终态、用量或错误。
    let last = converter.flush_eof();
    request_log.entry.usage = converter.request_usage();
    if converter.has_failed() {
        let reason = converter.failure_reason();
        request_log.record_stream(Some(reason), None, None);
        send_downstream_chunk(stream, &last, request_log).await?;
        return Ok((Some(reason.to_string()), None, first_output_at_ms));
    }
    if !last.is_empty() {
        send_downstream_chunk(stream, &last, request_log).await?;
    }
    // EOF 不是 Chat 协议的完成事件；已发出的文本和工具增量不能自动重放。
    if !converter.has_terminal_event() {
        let failed = converter.fail(
            STREAM_CUT_MESSAGE.to_string(),
            Some("stream_incomplete".to_string()),
        );
        request_log.record_stream(Some("上游缺少完成事件"), converter.request_usage(), None);
        send_downstream_chunk(stream, &failed, request_log).await?;
        return Ok((
            Some("上游缺少完成事件".to_string()),
            None,
            first_output_at_ms,
        ));
    }
    let tail = converter.finish();
    request_log.entry.usage = converter.request_usage();
    if converter.has_failed() {
        let reason = converter.failure_reason();
        request_log.record_stream(Some(reason), None, None);
        send_downstream_chunk(stream, &tail, request_log).await?;
        return Ok((Some(reason.to_string()), None, first_output_at_ms));
    }
    send_downstream_chunk(stream, &tail, request_log).await?;
    record_chat_converter_usage(thread_id, &converter);
    *final_response_usage = converter.final_response_usage();
    // 流式 Chat 上游的用量也要进请求日志和网关用量统计（#2803）。
    Ok((None, None, first_output_at_ms))
}



// 沿用普通转发的首字口径：第一段非空上游 body；HTTP 头和空块不算。
// 在写给下游之前发布，避免下游背压或长流让实时状态一直停在等待。
fn observe_protocol_proxy_output(
    bytes: &[u8],
    first_output_at_ms: &mut Option<u64>,
    live_request_id: Option<&str>,
) {
    if !bytes.is_empty() && crate::gateway::capture::is_enabled()
        && let Some(id) = live_request_id
    {
        crate::gateway::capture::append_upstream_response(id, Some(200), bytes);
    }
    if !bytes.is_empty() && first_output_at_ms.is_none() {
        *first_output_at_ms = Some(current_time_ms());
        if let Some(id) = live_request_id {
            crate::request_log::update_running_first_token(id);
        }
    }
}

fn record_chat_converter_usage(
    thread_id: Option<&str>,
    converter: &crate::protocol_proxy::ChatSseToResponsesConverter,
) {
    if let Some(usage) = converter.latest_usage() {
        crate::context_usage::record_usage(thread_id, converter.model(), usage);
    }
}

pub(crate) fn log_helper_response(
    event: &str,
    method: &str,
    path: &str,
    status: &str,
    remote_addr_text: Option<String>,
) {
    let _ = crate::diagnostic_log::append_diagnostic_log(
        event,
        serde_json::json!({
            "method": method,
            "path": path,
            "status": status,
            "remote_addr": remote_addr_text
        }),
    );
}

/// 代理失败（502）专用日志：在通用字段之外带上**失败原因**。
///
/// 这些分支把 error 写进了响应体，旧实现却只记 method/path/status，于是
/// 客户端只看到「unexpected status 502 Bad Gateway: Unknown error」，
/// 日志里也查不到为什么（issue #2385）。原因必须落进日志，否则
/// 「上游不可达 / 没配可用中转 / 请求体解析失败」这几种完全不同的故障
/// 在现场长得一模一样。
pub(crate) fn log_helper_proxy_failure(
    event: &str,
    method: &str,
    path: &str,
    error: &str,
    remote_addr_text: Option<String>,
) {
    let _ = crate::diagnostic_log::append_diagnostic_log(
        event,
        serde_json::json!({
            "method": method,
            "path": path,
            "status": "502 Bad Gateway",
            "error": error,
            "remote_addr": remote_addr_text
        }),
    );
}

#[cfg(test)]
mod computer_use_tests {
    use super::{header_value_from_headers, overlay_image_content_type};
    use std::path::Path;

    #[test]
    fn overlay_image_content_type_accepts_common_images_only() {
        assert_eq!(
            overlay_image_content_type(Path::new("overlay.PNG")),
            Some("image/png")
        );
        assert_eq!(
            overlay_image_content_type(Path::new("overlay.jpeg")),
            Some("image/jpeg")
        );
        assert_eq!(
            overlay_image_content_type(Path::new("overlay.webp")),
            Some("image/webp")
        );
        assert_eq!(overlay_image_content_type(Path::new("overlay.txt")), None);
    }

    #[test]
    fn header_value_from_request_reads_user_agent_case_insensitively() {
        let request = "POST /v1/chat/completions HTTP/1.1\r\nHost: 127.0.0.1\r\nUser-Agent: Codex/26.614\r\nContent-Length: 2\r\n\r\n{}";

        assert_eq!(
            header_value_from_headers(request, "user-agent").as_deref(),
            Some("Codex/26.614")
        );
    }
}

const MAX_HTTP_HEADER_BYTES: usize = 64 * 1024;
/// 默认请求体上限 128 MiB；与设置项默认值共用同一组常量，避免两处漂移。
const DEFAULT_HTTP_BODY_BYTES: usize =
    crate::settings::DEFAULT_HELPER_MAX_REQUEST_BODY_MIB as usize * 1024 * 1024;
/// 允许的最低请求体上限 32 MiB；更低会误伤正常请求。
const MIN_HTTP_BODY_BYTES: usize =
    crate::settings::MIN_HELPER_MAX_REQUEST_BODY_MIB as usize * 1024 * 1024;
/// 允许的最高请求体上限 512 MiB；helper 会整段缓冲，再高内存开销不可控。
const MAX_HTTP_BODY_BYTES: usize =
    crate::settings::MAX_HELPER_MAX_REQUEST_BODY_MIB as usize * 1024 * 1024;

/// 运行期生效的请求体上限（字节）。0 表示设置尚未应用，回落到默认值。
static CONFIGURED_HTTP_BODY_BYTES: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// 把设置里的请求体上限应用给正在运行的 helper。
///
/// 启动流程在 helper 绑定端口前调用；管理器保存设置后也会调用，这样调大上限
/// 不必重启 Codex++/Codex 就能让下一次请求生效。超出 32~512 MiB 的值会被夹取。
pub fn set_http_body_limit_bytes(bytes: usize) {
    CONFIGURED_HTTP_BODY_BYTES.store(
        normalize_http_body_bytes(bytes),
        std::sync::atomic::Ordering::Relaxed,
    );
}

fn normalize_http_body_bytes(bytes: usize) -> usize {
    bytes.clamp(MIN_HTTP_BODY_BYTES, MAX_HTTP_BODY_BYTES)
}

/// 解析环境变量里的字节数：低于下限视为无效（打错不缩小上限），高于上限则夹取。
fn parse_env_http_body_bytes(value: &str) -> Option<usize> {
    value
        .trim()
        .parse::<usize>()
        .ok()
        .filter(|bytes| *bytes >= MIN_HTTP_BODY_BYTES)
        .map(normalize_http_body_bytes)
}

/// 解析最终生效的请求体上限：环境变量优先，其次设置，最后默认值。
fn resolve_http_body_bytes(env_value: Option<&str>, setting_bytes: usize) -> usize {
    env_value
        .and_then(parse_env_http_body_bytes)
        .unwrap_or_else(|| normalize_http_body_bytes(setting_bytes))
}

pub(crate) fn configured_http_body_bytes() -> usize {
    let stored = CONFIGURED_HTTP_BODY_BYTES.load(std::sync::atomic::Ordering::Relaxed);
    let setting_bytes = if stored == 0 {
        DEFAULT_HTTP_BODY_BYTES
    } else {
        stored
    };
    resolve_http_body_bytes(
        std::env::var("CODEX_PLUS_MAX_HTTP_BODY_BYTES")
            .ok()
            .as_deref(),
        setting_bytes,
    )
}

#[derive(Debug, Clone, Copy)]
struct HttpBodyLimits {
    decoded: usize,
    encoded: usize,
}

fn http_body_limits() -> HttpBodyLimits {
    http_body_limits_from(configured_http_body_bytes())
}

fn http_body_limits_from(decoded: usize) -> HttpBodyLimits {
    let decoded = normalize_http_body_bytes(decoded);
    HttpBodyLimits {
        decoded,
        // 请求体可能带压缩（zstd 等），编码后允许到解码上限的 2 倍，封顶最高上限。
        encoded: decoded.saturating_mul(2).min(MAX_HTTP_BODY_BYTES),
    }
}

struct HttpRequest {
    headers: Vec<u8>,
    body: Vec<u8>,
    read_ahead: Vec<u8>,
}

#[derive(Debug)]
struct HttpRequestReadError {
    status: &'static str,
    message: String,
}

impl HttpRequestReadError {
    fn bad_request(message: impl Into<String>) -> Self {
        Self {
            status: "400 Bad Request",
            message: message.into(),
        }
    }

    fn request_timeout() -> Self {
        Self {
            status: "408 Request Timeout",
            message: "读取 HTTP 请求超时".to_string(),
        }
    }

    fn payload_too_large_with_limit(limit: usize) -> Self {
        let limit_mib = limit / (1024 * 1024);
        Self {
            status: "413 Payload Too Large",
            message: format!(
                "HTTP 请求体超过 {limit_mib} MiB（{limit} 字节）上限：请在 Codex++「代理设置」调大「请求体上限」，或设置环境变量 CODEX_PLUS_MAX_HTTP_BODY_BYTES"
            ),
        }
    }

    fn status(&self) -> &'static str {
        self.status
    }

    /// 读到请求头后提交余量不足，正文还没开始接收（#3362）。
    fn memory_pressure() -> Self {
        Self {
            status: "503 Service Unavailable",
            message: proxy_memory::PRESSURE_MESSAGE.to_string(),
        }
    }

    /// 503 只用于本机内存压力（提交余量不足或接收缓冲分配失败），调用方据此回 local_memory_pressure。
    fn is_memory_pressure(&self) -> bool {
        self.status.starts_with("503")
    }
}

impl std::fmt::Display for HttpRequestReadError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for HttpRequestReadError {}

impl From<std::io::Error> for HttpRequestReadError {
    fn from(error: std::io::Error) -> Self {
        Self::bad_request(format!("读取 HTTP 请求失败: {error}"))
    }
}

#[derive(Debug)]
enum HttpBodyFraming {
    Empty,
    ContentLength(usize),
    Chunked,
}

#[derive(Debug)]
enum ChunkedBodyScan {
    Incomplete,
    Complete,
}

#[derive(Default)]
struct ChunkedScanState {
    position: usize,
    decoded_len: usize,
    complete: bool,
}

impl ChunkedScanState {
    // position 指向下一个未解析块，前 decoded_len 个字节始终为已校验的正文。
    // 只在收到整块及其 CRLF 后移动数据。下一次读到的字节仍追加在原缓冲末尾。
    fn advance_with_limit(
        &mut self,
        encoded: &mut [u8],
        max_body_bytes: usize,
    ) -> Result<ChunkedBodyScan, HttpRequestReadError> {
        if self.complete {
            return Ok(ChunkedBodyScan::Complete);
        }
        loop {
            let chunk_start = self.position;
            let Some(line_end_offset) = encoded[chunk_start..]
                .windows(2)
                .position(|window| window == b"\r\n")
            else {
                if encoded.len().saturating_sub(chunk_start) > MAX_HTTP_HEADER_BYTES {
                    return Err(HttpRequestReadError::bad_request("chunk size 行过大"));
                }
                return Ok(ChunkedBodyScan::Incomplete);
            };
            if line_end_offset > MAX_HTTP_HEADER_BYTES {
                return Err(HttpRequestReadError::bad_request("chunk size 行过大"));
            }
            let line_end = chunk_start + line_end_offset;
            let size_text = std::str::from_utf8(&encoded[chunk_start..line_end])
                .map_err(|_| HttpRequestReadError::bad_request("chunk size 不是有效 ASCII"))?;
            let size_token = size_text.split(';').next().unwrap_or_default().trim();
            let chunk_size = usize::from_str_radix(size_token, 16)
                .map_err(|_| HttpRequestReadError::bad_request("chunk size 无效"))?;
            let data_start = line_end + 2;

            if chunk_size == 0 {
                let mut trailer_start = data_start;
                loop {
                    let Some(trailer_end_offset) = encoded[trailer_start..]
                        .windows(2)
                        .position(|window| window == b"\r\n")
                    else {
                        if encoded.len().saturating_sub(data_start) > MAX_HTTP_HEADER_BYTES {
                            return Err(HttpRequestReadError::bad_request("chunk trailer 过大"));
                        }
                        return Ok(ChunkedBodyScan::Incomplete);
                    };
                    if trailer_start + trailer_end_offset - data_start > MAX_HTTP_HEADER_BYTES {
                        return Err(HttpRequestReadError::bad_request("chunk trailer 过大"));
                    }
                    if trailer_end_offset == 0 {
                        self.position = trailer_start + 2;
                        self.complete = true;
                        return Ok(ChunkedBodyScan::Complete);
                    }
                    trailer_start += trailer_end_offset + 2;
                }
            }
            let next_decoded_len = self
                .decoded_len
                .checked_add(chunk_size)
                .ok_or_else(|| HttpRequestReadError::payload_too_large_with_limit(max_body_bytes))?;
            if next_decoded_len > max_body_bytes {
                return Err(HttpRequestReadError::payload_too_large_with_limit(max_body_bytes));
            }
            let chunk_end = data_start
                .checked_add(chunk_size)
                .ok_or_else(|| HttpRequestReadError::payload_too_large_with_limit(max_body_bytes))?;
            if encoded.len().saturating_sub(chunk_end) < 2 {
                return Ok(ChunkedBodyScan::Incomplete);
            }
            if &encoded[chunk_end..chunk_end + 2] != b"\r\n" {
                return Err(HttpRequestReadError::bad_request("chunk 数据后缺少 CRLF"));
            }
            encoded.copy_within(data_start..chunk_end, self.decoded_len);
            self.decoded_len = next_decoded_len;
            self.position = chunk_end + 2;
        }
    }
}

async fn read_http_request(
    stream: &mut tokio::net::TcpStream,
) -> Result<HttpRequest, HttpRequestReadError> {
    read_http_request_with_limits(stream, http_body_limits()).await
}

async fn read_http_request_with_limits(
    stream: &mut tokio::net::TcpStream,
    limits: HttpBodyLimits,
) -> Result<HttpRequest, HttpRequestReadError> {
    tokio::time::timeout(
        HTTP_REQUEST_READ_TIMEOUT,
        read_http_request_with_limits_inner(stream, limits),
    )
    .await
    .map_err(|_| HttpRequestReadError::request_timeout())?
}

async fn read_http_request_with_limits_inner(
    stream: &mut tokio::net::TcpStream,
    limits: HttpBodyLimits,
) -> Result<HttpRequest, HttpRequestReadError> {
    let mut buffer = Vec::new();
    let mut chunk = vec![0_u8; 4096];
    let mut header_end = None;
    let mut framing = HttpBodyFraming::Empty;
    let mut chunked_scan = ChunkedScanState::default();
    let mut local_dictation_upgrade = false;

    loop {
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            break;
        }
        if read > buffer.capacity() - buffer.len() {
            // 只为已经抵达的分块增长，不依据未兑现的 Content-Length 一次性分配。
            // 接近正文末尾时按真实剩余量封顶，避免多几字节就把整个缓冲翻倍。
            let reserve = match (&framing, header_end) {
                (HttpBodyFraming::ContentLength(length), Some(end)) => {
                    let remaining = length.saturating_sub(buffer.len() - (end + 4));
                    buffer.try_reserve_exact(remaining.min(buffer.capacity()).max(read))
                }
                _ => buffer.try_reserve(read),
            };
            reserve.map_err(|_| HttpRequestReadError {
                status: "503 Service Unavailable",
                message: "内存不足，无法接收本次请求体".into(),
            })?;
        }
        buffer.extend_from_slice(&chunk[..read]);
        if header_end.is_none() {
            header_end = find_header_end(&buffer);
            if let Some(end) = header_end {
                if end > MAX_HTTP_HEADER_BYTES {
                    return Err(HttpRequestReadError::bad_request("HTTP 请求头过大"));
                }
                if is_local_dictation_ws_upgrade(&buffer[..end]) || is_responses_ws_upgrade(&buffer[..end]) {
                    // The first WebSocket frame can arrive in the same TCP read as the
                    // upgrade headers. Do not consume it as an HTTP body.
                    local_dictation_upgrade = true;
                    framing = HttpBodyFraming::Empty;
                    break;
                }
                framing = http_body_framing(&buffer[..end])?;
                // 声明的大正文先查提交余量，再开始接收（也在回 100 Continue 之前）：
                // 余量不够就不为正文分配接收缓冲，直接回 503（#3362）。超限的照旧走 413。
                if let HttpBodyFraming::ContentLength(declared) = framing
                    && declared >= LARGE_REQUEST_BYTES
                    && declared <= limits.decoded
                    && proxy_memory::admit_declared_body(declared).await.is_err()
                {
                    return Err(HttpRequestReadError::memory_pressure());
                }
                // 部分客户端在长上下文请求上会等 100 才上传正文。先验证分帧和长度，
                // 避免双方互等；已发送正文、升级请求和超限请求均不回临时响应。
                if buffer.len() == end + 4
                    && match framing {
                        HttpBodyFraming::ContentLength(n) => n > 0 && n <= limits.decoded,
                        HttpBodyFraming::Chunked => true,
                        HttpBodyFraming::Empty => false,
                    }
                {
                    let head = String::from_utf8_lossy(&buffer[..end]);
                    if head.lines().next().is_some_and(|line| line.ends_with(" HTTP/1.1"))
                        && header_value_from_headers(&head, "expect")
                            .is_some_and(|value| value.eq_ignore_ascii_case("100-continue"))
                    {
                        stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n").await?;
                    }
                }
            } else if buffer.len() > MAX_HTTP_HEADER_BYTES {
                return Err(HttpRequestReadError::bad_request("HTTP 请求头过大"));
            }
        }
        if let Some(end) = header_end {
            let body = &mut buffer[end + 4..];
            if body.len() > limits.encoded {
                return Err(HttpRequestReadError::payload_too_large_with_limit(limits.decoded));
            }
            match framing {
                HttpBodyFraming::Empty => break,
                HttpBodyFraming::ContentLength(content_length) => {
                    if content_length > limits.decoded {
                        return Err(HttpRequestReadError::payload_too_large_with_limit(limits.decoded));
                    }
                    if body.len() >= content_length {
                        break;
                    }
                }
                HttpBodyFraming::Chunked => match chunked_scan.advance_with_limit(body, limits.decoded)? {
                    ChunkedBodyScan::Incomplete => {}
                    ChunkedBodyScan::Complete => break,
                },
            }
        }
    }

    let header_end =
        header_end.ok_or_else(|| HttpRequestReadError::bad_request("HTTP 请求头不完整"))?;
    let headers = buffer[..header_end].to_vec();
    let body_start = header_end + 4;
    let read_ahead = if local_dictation_upgrade {
        buffer[body_start..].to_vec()
    } else {
        Vec::new()
    };
    let body = match framing {
        HttpBodyFraming::Empty => Vec::new(),
        HttpBodyFraming::ContentLength(content_length) => {
            content_length_body_with_limit(buffer, body_start, content_length, limits.decoded)?
        }
        HttpBodyFraming::Chunked => {
            if !chunked_scan.complete {
                return Err(HttpRequestReadError::bad_request("chunked HTTP 请求体不完整"));
            }
            content_length_body_with_limit(buffer, body_start, chunked_scan.decoded_len, limits.decoded)?
        }
    };
    Ok(HttpRequest {
        headers,
        body,
        read_ahead,
    })
}

fn find_header_end(buffer: &[u8]) -> Option<usize> {
    buffer.windows(4).position(|window| window == b"\r\n\r\n")
}

fn is_local_dictation_ws_upgrade(headers: &[u8]) -> bool {
    let headers = String::from_utf8_lossy(headers);
    let request_line = headers.lines().next().unwrap_or_default();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default();
    let raw_path = parts.next().unwrap_or_default();
    method == "GET"
        && raw_path.split('?').next() == Some("/dictation/claude-stream")
        && crate::extension_backend::is_websocket_upgrade(&headers)
}

fn is_responses_ws_upgrade(headers: &[u8]) -> bool {
    let headers = String::from_utf8_lossy(headers);
    let line = headers.lines().next().unwrap_or_default();
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or_default();
    let path = parts.next().unwrap_or_default().split('?').next().unwrap_or_default();
    method == "GET" && crate::extension_backend::is_websocket_upgrade(&headers)
        && ((crate::protocol_proxy::is_responses_proxy_path(path) && !crate::protocol_proxy::is_responses_compact_proxy_path(path))
            || (crate::gateway::is_gateway_path(path) && path.ends_with("/responses")))
}

fn http_body_framing(headers: &[u8]) -> Result<HttpBodyFraming, HttpRequestReadError> {
    let text = String::from_utf8_lossy(headers);
    let mut content_length = None;
    let mut transfer_encoding: Option<String> = None;
    for line in text.lines().skip(1) {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if name.trim().eq_ignore_ascii_case("content-length") {
            let parsed = value
                .trim()
                .parse::<usize>()
                .map_err(|_| HttpRequestReadError::bad_request("Content-Length 无效"))?;
            if content_length
                .replace(parsed)
                .is_some_and(|existing| existing != parsed)
            {
                return Err(HttpRequestReadError::bad_request(
                    "存在冲突的 Content-Length 请求头",
                ));
            }
        } else if name.trim().eq_ignore_ascii_case("transfer-encoding") {
            let value = value.trim().to_ascii_lowercase();
            if let Some(existing) = transfer_encoding.as_mut() {
                existing.push(',');
                existing.push_str(&value);
            } else {
                transfer_encoding = Some(value);
            }
        }
    }

    if transfer_encoding.is_some() && content_length.is_some() {
        return Err(HttpRequestReadError::bad_request(
            "Transfer-Encoding 与 Content-Length 不能同时使用",
        ));
    }
    match transfer_encoding.as_deref() {
        Some("chunked") => Ok(HttpBodyFraming::Chunked),
        Some(_) => Err(HttpRequestReadError::bad_request(
            "仅支持 Transfer-Encoding: chunked",
        )),
        None => Ok(content_length
            .map(HttpBodyFraming::ContentLength)
            .unwrap_or(HttpBodyFraming::Empty)),
    }
}

fn content_length_body_with_limit(
    mut buffer: Vec<u8>,
    body_start: usize,
    content_length: usize,
    max_body_bytes: usize,
) -> Result<Vec<u8>, HttpRequestReadError> {
    if content_length > max_body_bytes {
        return Err(HttpRequestReadError::payload_too_large_with_limit(max_body_bytes));
    }
    let Some(end) = body_start.checked_add(content_length).filter(|&end| end <= buffer.len()) else {
        return Err(HttpRequestReadError::bad_request("HTTP 请求体不完整"));
    };
    buffer.copy_within(body_start..end, 0);
    buffer.truncate(content_length);
    Ok(buffer)
}

#[cfg(test)]
fn scan_chunked_body(encoded: &[u8]) -> Result<ChunkedBodyScan, HttpRequestReadError> {
    ChunkedScanState::default().advance_with_limit(&mut encoded.to_vec(), DEFAULT_HTTP_BODY_BYTES)
}

pub(crate) fn header_value_from_headers(headers: &str, header_name: &str) -> Option<String> {
    headers
        .lines()
        .skip(1)
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.trim()
                .eq_ignore_ascii_case(header_name)
                .then(|| value.trim().to_string())
        })
        .filter(|value| !value.is_empty())
}

fn sanitize_diagnostic_event(event: &str) -> String {
    let sanitized = event
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.') {
                ch
            } else {
                '_'
            }
        })
        .collect::<String>();
    if sanitized.is_empty() {
        "event".to_string()
    } else {
        sanitized
    }
}

pub fn build_codex_arguments(debug_port: u16, extra_args: &[String]) -> Vec<String> {
    let mut args = vec![
        format!("--remote-debugging-port={debug_port}"),
        format!("--remote-allow-origins=http://127.0.0.1:{debug_port}"),
    ];
    args.extend(normalize_codex_extra_args(extra_args));
    args
}

fn apply_codex_launch_proxy(args: &mut Vec<String>, proxy: &str) {
    if proxy.is_empty() {
        return;
    }
    // 专用设置优先，避免 Electron 与 app-server 使用不同代理。留空时保留原有参数。
    args.retain(|arg| !matches!(
        arg.split('=').next(),
        Some("--proxy-server" | "--no-proxy-server" | "--proxy-pac-url" | "--proxy-auto-detect")
    ));
    args.push(format!("--proxy-server={proxy}"));
}

pub fn build_codex_arguments_for_settings(
    debug_port: u16,
    settings: &BackendSettings,
) -> Vec<String> {
    let mut args = build_codex_arguments(debug_port, &settings.codex_extra_args);
    if let Ok(proxy) = crate::proxy::codex_launch_proxy(&settings.codex_launch_proxy) {
        apply_codex_launch_proxy(&mut args, proxy);
    }
    args
}

pub fn build_codex_command(app_dir: &Path, debug_port: u16, extra_args: &[String]) -> Vec<String> {
    let mut command = vec![
        crate::app_paths::build_codex_executable(app_dir)
            .to_string_lossy()
            .to_string(),
    ];
    command.extend(build_codex_arguments(debug_port, extra_args));
    command
}

/// 用已解析好的 AUMID 拼出打包激活命令。
///
/// AUMID 的解析（含「包是否已注册」这一查询，#2140）留在调用点，这里只做纯拼接。
/// 早先本函数直接吃 `app_dir` 并自行解析，导致它在 Windows 上依赖 Store 注册表状态、
/// 无法被测试驱动——测试机上的临时目录永远不算已注册，断言只能拿到 None。
pub fn build_packaged_activation(
    app_user_model_id: &str,
    debug_port: u16,
    extra_args: &[String],
) -> CodexLaunch {
    CodexLaunch::PackagedActivation {
        app_user_model_id: app_user_model_id.to_string(),
        arguments: command_line_arguments(&build_codex_arguments(debug_port, extra_args)),
        process_id: None,
    }
}

/// 打包版（MSIX/Store）多开：在包上下文里拉起一个带独立数据目录的 Codex 实例。
///
/// 返回 `Ok(None)` 表示「这次不该走包上下文」（例如 app_dir 根本不是已注册包、
/// 或缺少可用的状态目录），调用方按原路径继续；返回 `Err` 表示包上下文这条路
/// 试过但失败了，调用方记录诊断后同样退回按路径启动。
///
/// 成功返回的 `CodexLaunch::Process` 里带的 `debug_port` 是**脚本实际使用**的端口：
/// wrapper 里重新校验过一次端口可用性，极端竞争下可能与入参不同，注入必须打到
/// 真正监听的那个端口上。
async fn launch_packaged_multi_instance(
    app_dir: &Path,
    debug_port: u16,
    extra_args: &[String],
    extra_env: &[(&str, String)],
    state_dir: Option<&Path>,
    codex_home: Option<&Path>,
    sqlite_home: Option<&Path>,
) -> anyhow::Result<Option<CodexLaunch>> {
    let executable = crate::app_paths::build_codex_executable(app_dir);
    // 只有「目录确实对应一个已注册的 MSIX 包」时才认为需要包上下文：
    // 非打包安装（免安装/自解包）本来就能按路径直接启动，别把它拖进来。
    let Some(app_user_model_id) = crate::app_paths::packaged_app_user_model_id(app_dir) else {
        return Ok(None);
    };
    let Some(state_dir) = state_dir.filter(|dir| !dir.as_os_str().is_empty()) else {
        anyhow::bail!("多开实例缺少状态目录，无法准备包上下文 wrapper");
    };

    let arguments = build_codex_arguments(debug_port, extra_args);
    let user_data_dir = multi_instance_user_data_dir_from_args(&arguments)
        .map(PathBuf::from)
        .unwrap_or_else(|| state_dir.join("user-data"));
    let resolved_codex_home = codex_home
        .map(Path::to_path_buf)
        .unwrap_or_else(|| codex_plus_default_codex_home());
    let resolved_sqlite_home = sqlite_home
        .map(Path::to_path_buf)
        .unwrap_or_else(|| resolved_codex_home.clone());

    // 端口选择在写脚本之前定：脚本里的端口就是实例身份的一部分，必须能让调用方
    // 知道（否则注入会打到旧端口）。
    let known_ports = [debug_port, crate::ports::find_available_loopback_port()];
    let wrapper = crate::packaged_launch::prepare_wrapper_script_with_port_args_and_env(
        state_dir,
        &executable,
        &resolved_codex_home,
        &resolved_sqlite_home,
        &user_data_dir,
        debug_port,
        &known_ports,
        extra_args,
        extra_env,
    )?;
    let actual_port = wrapper.debug_port;
    let wrapper_path = wrapper.path;
    match crate::packaged_launch::activate_in_package_context(&app_user_model_id, &wrapper_path)
        .await
    {
        Ok(process_id) => {
            let process_id =
                (process_id != crate::packaged_launch::UNKNOWN_PROCESS_ID).then_some(process_id);
            let _ = crate::diagnostic_log::append_diagnostic_log(
                "launcher.packaged_multi_instance_activated",
                serde_json::json!({
                    "app_user_model_id": app_user_model_id,
                    "wrapper_path": wrapper_path,
                    "debug_port": actual_port,
                    "process_id": process_id,
                }),
            );
            Ok(Some(CodexLaunch::Process {
                command: std::iter::once(executable.to_string_lossy().to_string())
                    .chain(build_codex_arguments(actual_port, extra_args))
                    .collect(),
                wait_strategy: ProcessWaitStrategy::ExternalWaitCommand,
                macos_cleanup_policy: None,
            }))
        }
        Err(error) => {
            // 包上下文不可用时退回按路径启动：打包版上它很可能仍会失败，
            // 但至少不比改动前更差，而且失败会由多开 worker 的就绪校验如实报出。
            match crate::packaged_launch::fallback_direct_launch_with_env(
                &executable,
                &build_codex_arguments(actual_port, extra_args),
                state_dir,
                extra_env,
            ) {
                Ok(pid) => {
                    let _ = crate::diagnostic_log::append_diagnostic_log(
                        "launcher.packaged_multi_instance_direct_fallback",
                        serde_json::json!({
                            "process_id": pid,
                            "debug_port": actual_port,
                            "message": format!("{error:#}"),
                        }),
                    );
                    Ok(Some(CodexLaunch::Process {
                        command: std::iter::once(executable.to_string_lossy().to_string())
                            .chain(build_codex_arguments(actual_port, extra_args))
                            .collect(),
                        wait_strategy: ProcessWaitStrategy::ExternalWaitCommand,
                        macos_cleanup_policy: None,
                    }))
                }
                Err(fallback_error) => Err(error.context(format!(
                    "包上下文激活失败，按路径兜底启动也失败：{fallback_error:#}"
                ))),
            }
        }
    }
}

/// 包上下文兜底启动后等待调试端口就绪的上限。超过即报错，不再进入 90 秒注入预算。
#[cfg_attr(not(windows), allow(dead_code))]
const PACKAGED_CONTEXT_READY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
/// 宿主已确认 `PORT_READY=1` 时，Electron 渲染主页面冷启动在慢机上可达 35–45 秒（#3559），给 60 秒宽限。
#[cfg_attr(not(windows), allow(dead_code))]
const PACKAGED_CONTEXT_READY_PORT_CONFIRMED_TIMEOUT: std::time::Duration =
    std::time::Duration::from_secs(60);

/// AUMID 激活后的观察：直到调试端口就绪、确认激活进程秒退、或验证窗口耗尽（issue #2700）。
///
/// 判定逻辑在 `packaged_launch::AumidActivationWatch`（纯函数，有单测）；这里只负责采样。
#[cfg(windows)]
async fn verify_packaged_activation(
    process_id: u32,
    process: Option<&crate::windows_integration::TrackedWindowsProcess>,
    debug_port: u16,
) -> crate::packaged_launch::AumidActivationVerdict {
    use crate::packaged_launch::{AumidActivationVerdict, AumidActivationWatch};
    let mut watch = AumidActivationWatch::new(std::time::Instant::now());
    loop {
        let cdp_ready =
            tokio::task::spawn_blocking(move || crate::cdp::endpoint_available(debug_port))
                .await
                .unwrap_or(false);
        let process_alive = match process {
            Some(process) => process.is_alive().ok(),
            // 激活后进程秒退时 OpenProcess 往往已经失败，拿不到句柄；
            // 退回按进程快照判断该 PID 是否还在。
            None => tokio::task::spawn_blocking(move || {
                crate::windows_integration::enumerate_processes()
                    .iter()
                    .any(|info| info.process_id == process_id)
            })
            .await
            .ok(),
        };
        let verdict = watch.observe(std::time::Instant::now(), cdp_ready, process_alive);
        if verdict != AumidActivationVerdict::Pending {
            return verdict;
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
}

/// 宿主已经等过端口时，`wait_for_instance_ready` 至少再等这么久（判 CDP 页面是否就绪）。
#[cfg_attr(not(windows), allow(dead_code))]
const PACKAGED_CONTEXT_READY_MIN_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// 与 Codex 主程序同名的进程 PID（仅诊断用：判断 Codex 是「没起来 / 起来又退了」
/// 还是「活着但没开调试端口」，以及回退前 AUMID 激活是否有残留进程）。
#[cfg(windows)]
fn codex_process_ids_for_diagnostics(executable: &Path) -> Vec<u32> {
    let Some(file_name) = executable.file_name().map(|name| name.to_string_lossy()) else {
        return Vec::new();
    };
    crate::windows_integration::enumerate_processes()
        .into_iter()
        .filter(|info| info.exe_file.eq_ignore_ascii_case(&file_name))
        .map(|info| info.process_id)
        .collect()
}

/// 找出会挡住本次带调试端口启动的主 Codex 进程（issue #2764 / #3840）。
///
/// 涵盖两类场景：
/// - 调试端口当前没有 Codex 在应答且确有没带本次端口的主进程；
/// - 已有主进程虽带本次调试端口，但虚拟账号 SPKI 参数与本次启动不一致（即使 CDP 端口可连，
///   也不能静默复用旧进程，否则旧进程缺少 `CODEX_CA_CERTIFICATE` / `CODEX_API_BASE_URL`）。
///
/// 归类逻辑见 `packaged_launch::blocking_main_instances_for_debug_launch`（纯函数，有单测）。
#[cfg(windows)]
async fn existing_main_instances_blocking_debug_launch(
    executable: &Path,
    debug_port: u16,
    launch_args: &[String],
) -> Option<crate::packaged_launch::BlockingMainInstances> {
    let executable = executable.to_path_buf();
    let launch_args = launch_args.to_vec();
    tokio::task::spawn_blocking(move || {
        let candidates = same_package_codex_process_ids(
            &crate::windows_integration::enumerate_processes(),
            &executable,
        );
        if candidates.is_empty() {
            return None;
        }
        crate::packaged_launch::blocking_main_instances_for_debug_launch(
            candidates,
            debug_port,
            &launch_args,
            crate::cdp::endpoint_available(debug_port),
            crate::windows_integration::process_command_line,
        )
    })
    .await
    .ok()
    .flatten()
}

/// 快照里与 `executable` 同名、且属于同一 MSIX 包族的进程 `(PID, 可执行文件路径)`。
///
/// 只认同一包族：另装的 ChatGPT 桌面版也叫 ChatGPT.exe，单实例锁互不相干。
#[cfg(windows)]
fn same_package_codex_process_candidates(
    processes: &[crate::windows_integration::WindowsProcessInfo],
    executable: &Path,
) -> Vec<(u32, String)> {
    let Some(file_name) = executable.file_name().map(|name| name.to_string_lossy()) else {
        return Vec::new();
    };
    let executable_text = executable.to_string_lossy();
    processes
        .iter()
        .filter(|info| info.exe_file.eq_ignore_ascii_case(&file_name))
        .filter_map(|info| {
            let path = info.executable_path.as_deref()?;
            let path_text = path.to_string_lossy().into_owned();
            crate::packaged_launch::same_windows_apps_package_family(&path_text, &executable_text)
                .then_some((info.process_id, path_text))
        })
        .collect()
}

/// 快照里与 `executable` 同名、且属于同一 MSIX 包族的进程 PID。
#[cfg(windows)]
fn same_package_codex_process_ids(
    processes: &[crate::windows_integration::WindowsProcessInfo],
    executable: &Path,
) -> Vec<u32> {
    same_package_codex_process_candidates(processes, executable)
        .into_iter()
        .map(|(pid, _)| pid)
        .collect()
}

/// 向挡路主进程发 `WM_CLOSE` 后，等它自己退出的宽限期。
///
/// Codex 关窗口可能只是缩到托盘，此时等满宽限期再强制结束；没有可见窗口（只在托盘）时
/// 投递不成功，直接跳过等待。
#[cfg(windows)]
const BLOCKING_MAIN_INSTANCE_GRACEFUL_TIMEOUT_MS: u64 = 5_000;

/// 强制结束挡路主进程后等它退出的上限。`TerminateProcess` 是立即终止，正常一两秒内就退完。
#[cfg(windows)]
const BLOCKING_MAIN_INSTANCE_STOP_TIMEOUT_MS: u64 = 10_000;

/// 主进程退出后，等同包残留进程（Electron 子进程、包内 codex.exe）自行退出的时间。
#[cfg(windows)]
const BLOCKING_MAIN_INSTANCE_LEFTOVER_TIMEOUT_MS: u64 = 2_000;

/// 「重启 Codex」路径：结束挡住本次带调试端口启动的主 Codex（issue #2764 后续）。
///
/// 只结束 [`existing_main_instances_blocking_debug_launch`] 认定的主进程本身，**不按进程树**：
/// 从 Codex 里打开的 VS Code、浏览器、Agent 起的 dev server 都挂在它的树下，不能一起杀。
/// 动手前用新快照再核对一遍（期间进程可能已退出、PID 被复用），然后：
///
/// 1. 先发 `WM_CLOSE`（与自动接管的优雅退出同一做法），给 Codex 落盘的机会，等宽限期；
/// 2. 仍未退出的再 `TerminateProcess`，只结束主进程，Electron 子进程会随它退出；
/// 3. 主进程退出后若还有残留，只清理 `packaged_launch::blocking_main_instance_leftovers`
///    认定的同一 MSIX 包内的 Codex 进程（`ChatGPT.exe` 子进程 / 包内 `codex.exe`）。
#[cfg(windows)]
async fn stop_main_instances_blocking_debug_launch(
    executable: &Path,
    debug_port: u16,
    launch_args: &[String],
    targets: Vec<u32>,
) -> anyhow::Result<()> {
    let executable = executable.to_path_buf();
    let launch_args = launch_args.to_vec();
    tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
        use crate::windows_integration::{process_birth_id, terminate_process};

        let processes = crate::windows_integration::enumerate_processes();
        let still_blocking = crate::packaged_launch::main_instances_blocking_debug_launch(
            same_package_codex_process_ids(&processes, &executable),
            debug_port,
            &launch_args,
            crate::windows_integration::process_command_line,
        );
        let self_process_id = std::process::id();
        let targets = targets
            .into_iter()
            .filter(|process_id| *process_id != self_process_id)
            .filter(|process_id| still_blocking.contains(process_id))
            .collect::<Vec<_>>();
        let target_births = targets
            .iter()
            .map(|process_id| (*process_id, process_birth_id(*process_id)))
            .collect::<Vec<_>>();
        // 残留候选要在主进程退出前记下：Windows 不会给孤儿进程改父 PID，但主进程退出后
        // 它的创建时间就读不到了，父子边无法再证实。
        let executable_text = executable.to_string_lossy().into_owned();
        let by_id = processes
            .iter()
            .map(|info| (info.process_id, info))
            .collect::<std::collections::HashMap<_, _>>();
        let edges = processes
            .iter()
            .map(|info| (info.process_id, info.parent_process_id))
            .collect::<Vec<_>>();
        let may_clean = |process_id: u32| -> bool {
            if process_id == self_process_id {
                return false;
            }
            let Some(info) = by_id.get(&process_id) else {
                return false;
            };
            let executable_path = info
                .executable_path
                .as_deref()
                .map(|path| path.to_string_lossy().into_owned());
            crate::packaged_launch::may_clean_up_after_blocking_main_instance(
                &info.exe_file,
                executable_path.as_deref(),
                crate::windows_integration::process_command_line(process_id).as_deref(),
                &executable_text,
            )
        };
        let mut leftover_ids = Vec::new();
        for process_id in &targets {
            leftover_ids.extend(crate::packaged_launch::blocking_main_instance_leftovers(
                *process_id,
                &edges,
                process_birth_id,
                &may_clean,
            ));
        }
        leftover_ids.sort_unstable();
        leftover_ids.dedup();
        leftover_ids.retain(|process_id| !targets.contains(process_id));
        let leftover_births = leftover_ids
            .iter()
            .map(|process_id| (*process_id, process_birth_id(*process_id)))
            .collect::<Vec<_>>();
        let _ = crate::diagnostic_log::append_diagnostic_log(
            "launcher.packaged_existing_main_instance_stopping",
            serde_json::json!({
                "debug_port": debug_port,
                "process_ids": targets,
                "leftover_candidates": leftover_ids,
            }),
        );

        // 1. 优雅退出：WM_CLOSE，等宽限期。
        let close_requested = targets
            .iter()
            .copied()
            .filter(|process_id| crate::windows_integration::request_process_close(*process_id))
            .collect::<Vec<_>>();
        if !close_requested.is_empty() {
            let _ = crate::watcher::wait_for_processes_to_exit(
                &close_requested,
                BLOCKING_MAIN_INSTANCE_GRACEFUL_TIMEOUT_MS,
                crate::watcher::RESTART_STOP_WAIT_INTERVAL_MS,
            );
        }

        // 2. 仍在运行（且确认还是同一个进程）的主进程：只结束它本身，不连树。
        let running = crate::watcher::process_ids_still_running(
            &targets,
            crate::windows_integration::enumerate_processes()
                .into_iter()
                .map(|process| process.process_id),
        );
        let to_force = crate::packaged_launch::processes_still_to_force_stop(
            &target_births
                .iter()
                .copied()
                .filter(|(process_id, _)| running.contains(process_id))
                .collect::<Vec<_>>(),
            process_birth_id,
        );
        let forced = to_force
            .iter()
            .map(|process_id| {
                serde_json::json!({
                    "pid": process_id,
                    "accepted": terminate_process(*process_id),
                })
            })
            .collect::<Vec<_>>();
        let remaining = crate::watcher::wait_for_processes_to_exit(
            &to_force,
            BLOCKING_MAIN_INSTANCE_STOP_TIMEOUT_MS,
            crate::watcher::RESTART_STOP_WAIT_INTERVAL_MS,
        );

        // 3. 主进程都退了：同包残留先等它们自己退，仍在的（同一进程）逐个结束，不连树。
        let mut cleaned = Vec::new();
        if remaining.is_empty() && !leftover_ids.is_empty() {
            let still_running = crate::watcher::wait_for_processes_to_exit(
                &leftover_ids,
                BLOCKING_MAIN_INSTANCE_LEFTOVER_TIMEOUT_MS,
                crate::watcher::RESTART_STOP_WAIT_INTERVAL_MS,
            );
            let recorded = leftover_births
                .iter()
                .copied()
                .filter(|(process_id, _)| still_running.contains(process_id))
                .collect::<Vec<_>>();
            for process_id in
                crate::packaged_launch::processes_still_to_force_stop(&recorded, process_birth_id)
            {
                cleaned.push(serde_json::json!({
                    "pid": process_id,
                    "accepted": terminate_process(process_id),
                }));
            }
        }
        let _ = crate::diagnostic_log::append_diagnostic_log(
            "launcher.packaged_existing_main_instance_stopped",
            serde_json::json!({
                "debug_port": debug_port,
                "process_ids": targets,
                "close_requested": close_requested,
                "forced": forced,
                "leftovers_cleaned": cleaned,
                "remaining_process_ids": remaining,
                "exited": remaining.is_empty(),
            }),
        );
        if !remaining.is_empty() {
            let ids = remaining
                .iter()
                .map(u32::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            anyhow::bail!(
                "已尝试结束没有开启调试端口 {debug_port} 的 Codex 主进程，但 PID {ids} 在 {} 秒内\
                 仍未退出。请在任务管理器里结束所有 Codex 进程后再点「重启 Codex」。",
                BLOCKING_MAIN_INSTANCE_STOP_TIMEOUT_MS / 1000
            );
        }
        Ok(())
    })
    .await
    .map_err(|error| anyhow::anyhow!("结束已运行的 Codex 主进程时后台任务失败：{error}"))?
}

/// 包上下文兜底启动后等待调试端口 CDP 就绪的预算（纯函数，全平台可单测）。
///
/// 宿主已确认端口可连接（`PORT_READY=1`）时不能把激活耗时从预算里扣掉：宿主等的
/// 只是 TCP 可连接，CDP `/json` 返回 Codex 页面目标可能滞后数十秒（Electron 冷启动
/// 时渲染进程要等 `app://-/` 主页面），两者是不同的就绪判据。此时给满额预算，避免
/// 宿主等待耗时较长把 CDP 等待窗口压缩，把「已经带端口起来了、只差 CDP 就绪」的实例
/// 误判成启动失败（issue #3559）。
#[cfg_attr(not(windows), allow(dead_code))]
fn packaged_context_ready_timeout(
    activation_elapsed: std::time::Duration,
    port_ready_in_host: Option<bool>,
    configured_secs: Option<&str>,
) -> std::time::Duration {
    let floor = PACKAGED_CONTEXT_READY_MIN_WAIT.max(std::time::Duration::from_secs(15));
    if port_ready_in_host == Some(true) {
        // 仅允许慢机放宽已确认端口后的目标等待，不延长未监听、单次注入或重试的预算。
        let default_secs = PACKAGED_CONTEXT_READY_PORT_CONFIRMED_TIMEOUT.as_secs();
        let secs = configured_secs
            .and_then(|value| value.trim().parse::<u64>().ok())
            .unwrap_or(default_secs)
            .clamp(default_secs, 120);
        return std::time::Duration::from_secs(secs);
    }
    PACKAGED_CONTEXT_READY_TIMEOUT
        .saturating_sub(activation_elapsed)
        .max(floor)
}

/// 解析超时后的 `/json` 目标列表：若已存在可注入的 Codex / ChatGPT 主页面且 WebSocket 合法，
/// 仍认定就绪（避免压线超时或探针差异造成假失败，#3559）；同时生成脱敏诊断摘要。
#[cfg_attr(not(windows), allow(dead_code))]
fn packaged_context_cdp_probe_outcome(
    targets: &[crate::cdp::CdpTarget],
    debug_port: u16,
) -> (bool, serde_json::Value) {
    let recovered = targets
        .iter()
        .any(|target| crate::cdp::is_ready_codex_app_target(target, debug_port));
    let items: Vec<serde_json::Value> = targets
        .iter()
        .take(8)
        .map(|target| {
            // data: 的 path 可能就是整份页面，普通 URL 路径也可能带会话标识。只写固定分类。
            let target_type = match target.target_type.as_str() {
                "page" | "worker" | "service_worker" | "iframe" => target.target_type.as_str(),
                _ => "other",
            };
            serde_json::json!({
                "type": target_type,
                "kind": crate::cdp::extension_cdp_kind(target).unwrap_or("other"),
                "has_query": reqwest::Url::parse(target.url.trim()).is_ok_and(|u| u.query().is_some()),
                "has_ws": target.web_socket_debugger_url.as_deref().is_some_and(|u| !u.is_empty()),
                "matched": crate::cdp::is_ready_codex_app_target(target, debug_port),
            })
        })
        .collect();
    (
        recovered,
        serde_json::json!({ "ok": true, "matched": recovered, "targets": items }),
    )
}

/// 超时后做一次轻量脱敏 `/json` 探查（只记目标分类与匹配标记），
/// 若已发现合法可注入页面则直接回收为就绪（issue #3559）。
#[cfg(windows)]
async fn packaged_context_timeout_cdp_probe(debug_port: u16) -> (bool, serde_json::Value) {
    match crate::cdp::list_targets(debug_port).await {
        Ok(targets) => packaged_context_cdp_probe_outcome(&targets, debug_port),
        Err(_) => (
            false,
            serde_json::json!({ "ok": false, "matched": false, "error": "target_query_failed" }),
        ),
    }
}

#[cfg(windows)]
struct PackagedMainReadiness {
    ready: bool,
    timeout: std::time::Duration,
    probe_after_timeout: Option<Value>,
    listener_confirmed_before_wait: bool,
    listener_query_failed: bool,
    process: Option<crate::windows_integration::TrackedWindowsProcess>,
}

// 宿主只探 IPv4，输出被占用时也可能丢失 PORT_READY。此时以本机验证过映像的监听者
// 补足等待预算，仍须等到可注入的主页面。两次查询间端口可能换主，交付时重新取稳定句柄。
#[cfg(windows)]
async fn wait_for_packaged_main_cdp(
    debug_port: u16,
    executable: &Path,
    activation: &crate::packaged_launch::PackageContextActivation,
    configured_secs: Option<&str>,
) -> anyhow::Result<PackagedMainReadiness> {
    use crate::windows_integration::capture_debug_listener;
    let host_confirmed = activation.port_ready_in_host == Some(true);
    let elapsed = std::time::Duration::from_millis(activation.elapsed_ms);
    let path = executable.to_path_buf();
    let configured = configured_secs.map(str::to_owned);
    let (ready, timeout, listener_confirmed_before_wait) = tokio::task::spawn_blocking(move || {
        let listener_confirmed = !host_confirmed
            && matches!(capture_debug_listener(debug_port, &path), Ok(Some(_)));
        let timeout = packaged_context_ready_timeout(
            elapsed,
            Some(host_confirmed || listener_confirmed),
            configured.as_deref(),
        );
        let ready = crate::packaged_launch::wait_for_instance_ready(debug_port, timeout);
        (ready, timeout, listener_confirmed)
    })
    .await
    .context("包上下文 CDP 等待任务异常退出")?;
    let (ready, probe_after_timeout) = if ready {
        (true, None)
    } else {
        let (matched, summary) = packaged_context_timeout_cdp_probe(debug_port).await;
        (matched, Some(summary))
    };
    // 不能按排序随便取第一个 PID，更不能将映像不符的 PID 存入失败清理路径。
    let listener = if ready {
        let path = executable.to_path_buf();
        tokio::task::spawn_blocking(move || capture_debug_listener(debug_port, &path))
            .await
            .context("包上下文监听进程查询任务异常退出")?
    } else {
        Ok(None)
    };
    Ok(PackagedMainReadiness {
        ready,
        timeout,
        probe_after_timeout,
        listener_confirmed_before_wait,
        listener_query_failed: listener.is_err(),
        process: listener.ok().flatten(),
    })
}

/// 主实例的包上下文兜底启动（issue #2700）：AUMID 激活后进程秒退时，改用
/// `Invoke-CommandInDesktopPackage` wrapper 带同一份参数拉起 exe，并等待调试端口就绪。
///
/// issue #2764：同一份 wrapper 在用户的交互式 PowerShell 里能拉起 Codex，从 Codex++ 里却
/// 不行。对照差异做了三处收敛：PowerShell 宿主激活后继续存活到端口可连（不再立刻退出）、
/// 去掉会经 powershell → cmd 继承给 Codex 的 Electron/Node 运行时开关、按系统路径调用
/// powershell.exe；并把激活的退出码、输出、命令形状与前后的 Codex 进程写进诊断日志。
///
/// 任一步失败都直接返回 Err，让用户立即看到错误，而不是空等注入预算耗尽。
#[cfg(windows)]
async fn launch_packaged_main_in_package_context(
    app_dir: &Path,
    app_user_model_id: &str,
    debug_port: u16,
    extra_args: &[String],
    extra_env: &[(&str, String)],
    direct_for_env: bool,
) -> anyhow::Result<Option<crate::windows_integration::TrackedWindowsProcess>> {
    let executable = crate::app_paths::build_codex_executable(app_dir);
    let arguments = build_codex_arguments(debug_port, extra_args);
    let wrapper_path = crate::packaged_launch::prepare_main_instance_wrapper_with_env(
        &crate::paths::default_app_state_dir(),
        &executable,
        &arguments,
        extra_env,
    )?;
    // 只记变量名，不记值。
    let scrubbed_env =
        crate::packaged_launch::present_scrubbed_env_vars(|name| std::env::var_os(name).is_some());
    let elevated = crate::windows_integration::current_process_is_elevated();
    let codex_pids_before = codex_process_ids_for_diagnostics(&executable);
    // 宿主等端口期间顺带观察同名进程：区分「Codex 根本没起来」与「起来后又退了」。
    let watch_process = executable
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned());
    // wrapper 轨迹只认这之后写下的，避免把上一次的当成这次执行过。
    let activation_started_at = std::time::SystemTime::now();
    let activation = match crate::packaged_launch::activate_in_package_context_with_report(
        app_user_model_id,
        &wrapper_path,
        Some(debug_port),
        watch_process.as_deref(),
    )
    .await
    {
        Ok(activation) => activation,
        Err(error) => {
            let _ = crate::diagnostic_log::append_diagnostic_log(
                "launcher.packaged_context_main_launch",
                serde_json::json!({
                    "app_user_model_id": app_user_model_id,
                    "wrapper_path": wrapper_path,
                    "debug_port": debug_port,
                    "ready": false,
                    "error": format!("{error:#}"),
                    "elevated": elevated,
                    "scrubbed_env": scrubbed_env,
                    "codex_pids_before": codex_pids_before,
                    "wrapper_trace": crate::packaged_launch::read_main_wrapper_trace(
                        &wrapper_path,
                        activation_started_at,
                    ),
                }),
            );
            // 带上完整错误链：issue #2747 只看到外层一句话，根因被吞掉了。
            if direct_for_env {
                anyhow::bail!("通过包上下文启动 Codex（以注入「解锁更多入口」/启动环境变量）失败：{error:#}");
            }
            anyhow::bail!("Codex 通过 AUMID 激活后立即退出，改用包上下文启动也失败：{error:#}");
        }
    };
    let wait_started = std::time::Instant::now();
    let PackagedMainReadiness {
        ready,
        timeout: ready_timeout,
        probe_after_timeout: cdp_probe_after_timeout,
        listener_confirmed_before_wait,
        listener_query_failed,
        process,
    } = wait_for_packaged_main_cdp(
        debug_port,
        &executable,
        &activation,
        std::env::var("CODEX_PLUS_PACKAGED_CDP_WAIT_SECS").ok().as_deref(),
    )
    .await?;
    let cdp_wait_ms = wait_started.elapsed().as_millis();
    let discovered_pid = process.as_ref().map(|tracked| tracked.process_id);
    let codex_pids_after = codex_process_ids_for_diagnostics(&executable);
    // 宿主观察期间新出现过的进程（不在回退前的快照里）。
    let codex_pids_new_in_host = activation.seen_process_ids.as_ref().map(|seen| {
        seen.iter()
            .copied()
            .filter(|id| !codex_pids_before.contains(id))
            .collect::<Vec<_>>()
    });
    let wrapper_trace =
        crate::packaged_launch::read_main_wrapper_trace(&wrapper_path, activation_started_at);
    let _ = crate::diagnostic_log::append_diagnostic_log(
        "launcher.packaged_context_main_launch",
        serde_json::json!({
            "app_user_model_id": app_user_model_id,
            "wrapper_path": wrapper_path,
            "debug_port": debug_port,
            "ready": ready,
            "discovered_pid": discovered_pid,
            "direct_for_env": direct_for_env,
            "cmd_pid": (activation.process_id != crate::packaged_launch::UNKNOWN_PROCESS_ID)
                .then_some(activation.process_id),
            "port_ready_in_host": activation.port_ready_in_host,
            "host": activation.host,
            "exit_code": activation.exit_code,
            "activation_elapsed_ms": activation.elapsed_ms,
            "activation_report_present": !activation.output.is_empty(),
            "listener_confirmed_before_wait": listener_confirmed_before_wait,
            "listener_query_failed": listener_query_failed,
            "elevated": elevated,
            "scrubbed_env": scrubbed_env,
            "codex_pids_before": codex_pids_before,
            "codex_pids_after": codex_pids_after,
            "codex_pids_seen_in_host": activation.seen_process_ids,
            "codex_pids_new_in_host": codex_pids_new_in_host,
            "wrapper_trace": wrapper_trace,
            "ready_timeout_secs": ready_timeout.as_secs(),
            "cdp_wait_ms": cdp_wait_ms,
            "recovered_after_timeout": ready && cdp_probe_after_timeout.is_some(),
            "cdp_probe_after_timeout": cdp_probe_after_timeout,
        }),
    );
    if !ready {
        let prefix = if direct_for_env {
            "通过包上下文启动 Codex 后"
        } else {
            "Codex 通过 AUMID 激活后立即退出，改用包上下文启动后"
        };
        anyhow::bail!(
            "{prefix} {} 秒内调试端口 {debug_port} 仍未就绪\
             （宿主内端口{}，{}，当前 Codex 进程 {} 个；详见 codex-plus.log 的 launcher.packaged_context_main_launch）",
            ready_timeout.as_secs(),
            match activation.port_ready_in_host {
                Some(true) => "曾可连接",
                Some(false) => "始终不可连接",
                None => "状态未知",
            },
            crate::packaged_launch::package_context_launch_observation(
                codex_pids_new_in_host.as_deref(),
                wrapper_trace.is_some(),
            ),
            codex_pids_after.len()
        );
    }
    Ok(process)
}

/// 从启动参数里取出实例自己的 `--user-data-dir`（多开由管理器注入）。
fn multi_instance_user_data_dir_from_args(args: &[String]) -> Option<String> {
    args.iter()
        .find_map(|arg| arg.strip_prefix("--user-data-dir="))
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn codex_plus_default_codex_home() -> PathBuf {
    crate::codex_home::default_codex_home_dir()
}

async fn retry_injection(debug_port: u16, helper_port: u16) -> anyhow::Result<()> {
    let mut last_error = None;
    for _ in 0..20 {
        match try_inject(debug_port, helper_port).await {
            Ok(()) => return Ok(()),
            Err(error) => {
                last_error = Some(error);
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            }
        }
    }
    Err(last_error.unwrap_or_else(|| anyhow::anyhow!("Codex injection failed")))
}

pub async fn check_and_reinject_bridge(debug_port: u16, helper_port: u16) -> bool {
    // This one-shot entry point preserves its historical immediate-repair behavior.
    let mut health_failures = BRIDGE_HEALTH_FAILURE_THRESHOLD.saturating_sub(1);
    let mut backoff = BridgeReinjectBackoff::default();
    check_and_reinject_bridge_inner(
        debug_port,
        helper_port,
        false,
        None,
        &mut health_failures,
        &mut backoff,
    )
    .await
}

pub fn browser_identity_changed(previous: Option<&str>, current: &str) -> bool {
    previous.is_some_and(|previous| previous != current)
}

fn owned_launcher_target_alive(owned_process_alive: bool, debug_port_open: bool) -> bool {
    owned_process_alive || debug_port_open
}

#[cfg(any(windows, test))]
async fn validated_codex_browser_id(debug_port: u16) -> Option<String> {
    let targets = crate::cdp::list_targets(debug_port).await.ok()?;
    crate::cdp::pick_injectable_codex_page_target(&targets).ok()?;
    crate::cdp::browser_identity(debug_port)
        .await
        .ok()?
        .browser_id()
        .ok()
}

/// 目标「探不到」时的宽限：连续不足 3 次探测失败、或距首次失败不足 10 秒，
/// 都仍继续等待。
///
/// 起初只给 Windows 打包版用（AUMID 返回的中转进程会让探测闪断）。macOS 的
/// 退出判定原先对单次失败零容忍，代价是：`ps` 恰好在进程换代空档里采样、
/// 或者 `/json` 因监听重建短暂拒连，都会被判成「Codex 已退出」，而
/// `wait_for_codex_exit` 一旦返回就会 `shutdown_helper`——57321 随之关闭，
/// 可 Codex 还开着。此时 `config.toml` 里写死的
/// `base_url = "http://127.0.0.1:57321/v1"` 就没了对端，页面停在启动壳上、
/// 注入层还在但什么都发不出去。所以 macOS 的退出等待也走同一套宽限。
///
/// 「同端口的新实例不能为旧 launcher 续命」这条约束仍然成立：宽限是有限次的，
/// 真退出只是晚约 10 秒被发现。
#[derive(Default)]
struct PackagedExitGrace {
    missing_since: Option<std::time::Instant>,
    missed_probes: u32,
}

impl PackagedExitGrace {
    fn keep_waiting(
        &mut self,
        process_alive: Option<bool>,
        cdp_available: bool,
        now: std::time::Instant,
    ) -> bool {
        // 已捕获进程退出后，同端口的新实例不能为旧 launcher 续命。
        if process_alive.unwrap_or(cdp_available) {
            self.missing_since = None;
            self.missed_probes = 0;
            return true;
        }
        self.missed_probes = self.missed_probes.saturating_add(1);
        let since = *self.missing_since.get_or_insert(now);
        self.missed_probes < 3
            || now.saturating_duration_since(since) < std::time::Duration::from_secs(10)
    }
}

#[cfg(any(windows, test))]
fn activation_process_is_startup_evidence(alive: bool, elapsed: std::time::Duration) -> bool {
    // AUMID 有时返回仍存活的中转进程；它只能给实际调试进程有限的出现时间。
    alive && elapsed < std::time::Duration::from_secs(30)
}

#[cfg(any(windows, test))]
struct PackagedBrowserBinding {
    initial_id: Option<String>,
    replaced: bool,
}

#[cfg(any(windows, test))]
impl PackagedBrowserBinding {
    fn owns(&mut self, current_id: Option<&str>) -> bool {
        if self.replaced {
            return false;
        }
        match (self.initial_id.as_deref(), current_id) {
            (Some(initial), Some(current)) if initial == current => true,
            (Some(_), Some(_)) => {
                self.replaced = true;
                false
            }
            _ => false,
        }
    }
}

#[cfg(any(windows, test))]
fn windows_exit_code_hex(code: u32) -> String {
    format!("0x{code:08X}")
}

#[cfg(windows)]
fn log_windows_codex_exit(debug_port: u16, process_id: Option<u32>, source: &str, code: Option<u32>) {
    let _ = crate::diagnostic_log::append_diagnostic_log(
        "launcher.windows_codex_process_exited",
        serde_json::json!({
            "debug_port": debug_port,
            "process_id": process_id,
            "source": source,
            "exit_code_hex": code.map(windows_exit_code_hex),
        }),
    );
}

#[cfg(windows)]
async fn wait_for_windows_packaged_exit(
    executable: &Path,
    activation_pid: Option<u32>,
    activation: Option<crate::windows_integration::TrackedWindowsProcess>,
    identity: PackagedLaunchIdentity,
    debug_port: u16,
) -> anyhow::Result<CodexExitKind> {
    use crate::windows_integration::{TrackedWindowsProcess, capture_debug_listener};
    let listener = identity.process;
    let mut exit_logged = false;
    let mut tracked_exit_code: Option<u32> = None;
    let mut browser = PackagedBrowserBinding {
        initial_id: identity.browser_id,
        replaced: false,
    };
    let mut grace = PackagedExitGrace::default();
    let mut last_discovery_error: Option<String> = None;
    let started_waiting = std::time::Instant::now();
    loop {
        let mut owned_browser = false;
        if listener.get().is_none() {
            let current_browser_id = if browser.initial_id.is_some() && !browser.replaced {
                crate::cdp::browser_identity(debug_port)
                    .await
                    .ok()
                    .and_then(|identity| identity.browser_id().ok())
            } else {
                None
            };
            owned_browser = browser.owns(current_browser_id.as_deref());
            let discovery = if browser.replaced {
                Ok(None)
            } else {
                capture_debug_listener(debug_port, executable).map(|process| {
                    process.filter(|process| {
                        // 重新查询只能沿用初始 browser，或启动时已持有的同一个内核进程。
                        owned_browser
                            || activation.as_ref().is_some_and(|activation| {
                                activation.process_id == process.process_id
                                    && activation.birth_id == process.birth_id
                            })
                    })
                })
            };
            let discovery = match discovery {
                Ok(Some(process)) => {
                    let activation_matches = activation.as_ref().is_some_and(|activation| {
                        activation.process_id == process.process_id
                            && activation.birth_id == process.birth_id
                    });
                    if !activation_matches {
                        let confirmation = crate::cdp::browser_identity(debug_port)
                            .await
                            .ok()
                            .and_then(|identity| identity.browser_id().ok());
                        owned_browser = browser.owns(confirmation.as_deref());
                    }
                    Ok((activation_matches || owned_browser).then_some(process))
                }
                other => other,
            };
            match discovery {
                Ok(Some(process)) => {
                    let _ = crate::diagnostic_log::append_diagnostic_log(
                        "launcher.packaged_process_tracked",
                        serde_json::json!({ "debug_port": debug_port, "process_id": process.process_id, "birth_id": process.birth_id, "activation_pid": activation_pid }),
                    );
                    listener.get_or_init(|| process);
                }
                Ok(None) => {}
                Err(error) => {
                    let message = format!("{error:#}");
                    if last_discovery_error.as_deref() != Some(&message) {
                        let _ = crate::diagnostic_log::append_diagnostic_log(
                            "launcher.packaged_process_identity_unavailable",
                            serde_json::json!({ "debug_port": debug_port, "message": message }),
                        );
                    }
                    last_discovery_error = Some(message);
                }
            }
        }
        let tracked = listener.get();
        let process_alive = if let Some(process) = tracked {
            let alive = process.is_alive()?;
            // 确认实际监听进程退出就留证，不等 10 秒宽限，也不用中转进程的退出码代替（#3362）。
            if !alive && !exit_logged {
                tracked_exit_code = process.exit_code().ok().flatten();
                log_windows_codex_exit(
                    debug_port,
                    Some(process.process_id),
                    "packaged_listener",
                    tracked_exit_code,
                );
                exit_logged = true;
            }
            Some(alive)
        } else if browser.replaced {
            Some(false)
        } else {
            // AUMID PID 只作等待实际 listener 出现期间的退路，不能替换已捕获主进程。
            activation
                .as_ref()
                .map(TrackedWindowsProcess::is_alive)
                .transpose()?
                .filter(|alive| {
                    activation_process_is_startup_evidence(*alive, started_waiting.elapsed())
                })
        };
        if !grace.keep_waiting(process_alive, owned_browser, std::time::Instant::now()) {
            let exited_pid = tracked.map(|process| process.process_id);
            let executable_for_probe = executable.to_path_buf();
            let replacement_pids = tokio::task::spawn_blocking(move || {
                let candidates = same_package_codex_process_candidates(
                    &crate::windows_integration::enumerate_processes(),
                    &executable_for_probe,
                );
                crate::packaged_launch::replacement_packaged_codex_main_pids(
                    candidates,
                    &executable_for_probe.to_string_lossy(),
                    exited_pid,
                    debug_port,
                    crate::windows_integration::process_command_line,
                )
            })
            .await
            .unwrap_or_default();
            let exit_kind = classify_codex_exit(tracked_exit_code, !replacement_pids.is_empty());
            let _ = crate::diagnostic_log::append_diagnostic_log(
                "launcher.packaged_target_exited",
                serde_json::json!({
                    "debug_port": debug_port,
                    "activation_pid": activation_pid,
                    "process_id": exited_pid,
                    "exit_code_hex": tracked_exit_code.map(windows_exit_code_hex),
                    "replacement_pids": replacement_pids,
                    "exit_kind": match exit_kind {
                        CodexExitKind::Stopped => "stopped",
                        CodexExitKind::UpdatedHandover => UPDATED_HANDOVER_PHASE,
                    },
                    "process_alive": process_alive,
                    "owned_browser_available": owned_browser,
                    "browser_identity_bound": browser.initial_id.is_some(),
                    "browser_replaced": browser.replaced,
                    "missed_probes": grace.missed_probes,
                    "grace_ms": 10000,
                    "identity_error": last_discovery_error,
                    "activation_grace_ms": 30000,
                }),
            );
            return Ok(exit_kind);
        }
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    }
}

/// macOS `open` is not the app's parent, so its tracked child exits immediately.
/// Match the exact debug port in the app process command line instead.
#[cfg(target_os = "macos")]
fn launcher_owned_process_alive(launch: &CodexLaunch, debug_port: u16) -> bool {
    matches!(
        launch,
        CodexLaunch::Process {
            wait_strategy: ProcessWaitStrategy::ExternalWaitCommand,
            ..
        }
    ) && !crate::watcher::find_macos_codex_processes_for_debug_port(debug_port).is_empty()
}

#[cfg(target_os = "linux")]
fn launcher_owned_process_alive(launch: &CodexLaunch, debug_port: u16) -> bool {
    matches!(
        launch,
        CodexLaunch::Process {
            wait_strategy: ProcessWaitStrategy::ExternalWaitCommand,
            ..
        }
    ) && !crate::watcher::find_codex_processes_for_debug_port(debug_port).is_empty()
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn launcher_owned_process_alive(_launch: &CodexLaunch, _debug_port: u16) -> bool {
    false
}

fn should_reinject_after_health_result(
    healthy: Option<bool>,
    browser_identity_changed: bool,
    health_failures: &mut u8,
) -> bool {
    let Some(healthy) = healthy else {
        *health_failures = 0;
        return false;
    };
    if healthy {
        *health_failures = 0;
        return false;
    }
    if browser_identity_changed {
        *health_failures = BRIDGE_HEALTH_FAILURE_THRESHOLD;
    } else {
        *health_failures = health_failures.saturating_add(1);
    }
    *health_failures >= BRIDGE_HEALTH_FAILURE_THRESHOLD
}

async fn check_and_reinject_bridge_inner(
    debug_port: u16,
    helper_port: u16,
    browser_identity_changed: bool,
    bridge_reinjector: Option<BridgeReinjector>,
    health_failures: &mut u8,
    backoff: &mut BridgeReinjectBackoff,
) -> bool {
    let healthy = if browser_identity_changed {
        Some(false)
    } else {
        match bridge_health_ok(debug_port).await {
            Ok(healthy) => Some(healthy),
            Err(error) => {
                let _ = crate::diagnostic_log::append_diagnostic_log(
                    "bridge.health_check_failed",
                    serde_json::json!({
                        "debug_port": debug_port,
                        "helper_port": helper_port,
                        "message": error.to_string()
                    }),
                );
                // A CDP timeout only means that the renderer did not answer
                // this probe in time. The bridge heartbeat is the source of
                // truth for actual availability; do not reinject on an
                // indeterminate CDP result or a busy page will cause churn.
                None
            }
        }
    };
    match healthy {
        // 持续健康一段时间才清掉退避（见 BRIDGE_REINJECT_BACKOFF_RESET_AFTER_SECS）；
        // 探测不确定时不改变退避状态。失效计数由 should_reinject_* 统一管理。
        Some(true) => backoff.observe_healthy(std::time::Instant::now()),
        None => {}
        Some(false) => backoff.observe_unhealthy(),
    }
    if !should_reinject_after_health_result(healthy, browser_identity_changed, health_failures) {
        return false;
    }
    if browser_identity_changed {
        // 应用实例更换：旧退避针对的是旧页面，新页面需要立即注入。
        backoff.reset();
    }
    let now = std::time::Instant::now();
    if !backoff.ready(now) {
        let _ = crate::diagnostic_log::append_diagnostic_log(
            "bridge.reinject_backoff_skipped",
            serde_json::json!({
                "debug_port": debug_port,
                "helper_port": helper_port,
                "consecutive_reinjections": backoff.consecutive_attempts,
                "next_reinject_allowed_in_ms": backoff
                    .next_allowed_at
                    .map(|deadline| deadline.saturating_duration_since(now).as_millis() as u64),
            }),
        );
        return false;
    }
    backoff.record_attempt(now);

    let _ = crate::diagnostic_log::append_diagnostic_log(
        "bridge.reinject_start",
        serde_json::json!({
            "debug_port": debug_port,
            "helper_port": helper_port,
            "browser_identity_changed": browser_identity_changed,
            "consecutive_health_failures": *health_failures
        }),
    );
    let default_reinjector: BridgeReinjector =
        Arc::new(move || Box::pin(async move { retry_injection(debug_port, helper_port).await }));
    let reinject_result = run_bridge_reinjector(bridge_reinjector, default_reinjector).await;
    match reinject_result {
        Ok(()) => {
            let _ = crate::diagnostic_log::append_diagnostic_log(
                "bridge.reinject_ok",
                serde_json::json!({
                    "debug_port": debug_port,
                    "helper_port": helper_port
                }),
            );
            *health_failures = 0;
            true
        }
        Err(error) => {
            let _ = crate::diagnostic_log::append_diagnostic_log(
                "bridge.reinject_failed",
                serde_json::json!({
                    "debug_port": debug_port,
                    "helper_port": helper_port,
                    "message": error.to_string()
                }),
            );
            false
        }
    }
}

async fn run_bridge_reinjector(
    bridge_reinjector: Option<BridgeReinjector>,
    default_reinjector: BridgeReinjector,
) -> anyhow::Result<()> {
    match bridge_reinjector {
        Some(reinject) => reinject().await,
        None => default_reinjector().await,
    }
}

pub async fn bridge_health_ok(debug_port: u16) -> anyhow::Result<bool> {
    let targets = crate::cdp::list_targets(debug_port).await?;
    let target = crate::cdp::pick_injectable_codex_page_target(&targets)?;
    let websocket_url = target
        .web_socket_debugger_url
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("selected CDP target has no websocket URL"))?;
    let result = crate::bridge::evaluate_script_with_await_promise(
        websocket_url,
        crate::bridge::bridge_health_check_script(),
        true,
    )
    .await?;
    Ok(runtime_evaluate_result_is_true(&result))
}

fn runtime_evaluate_result_is_true(result: &Value) -> bool {
    result
        .get("result")
        .and_then(|result| result.get("result"))
        .and_then(|result| result.get("value"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// 这次启动要用的拓展启动声明。增强总开关关着时一个也不用：启动前脚本不跑、不加启动参数、退出后脚本也不跑，
/// 和页面里的拓展、preload 一致（增强关着时都不加载）。总开关是出问题时的急救手段，关了就不该还有拓展代码在跑。
fn extension_launches_for_this_start<T>(settings: &BackendSettings, launches: Vec<T>) -> Vec<T> {
    if settings.enhancements_enabled { launches } else { Vec::new() }
}

#[cfg(test)]
mod extension_launch_gate_tests {
    use super::*;

    #[test]
    fn renderer_only_predictions_skip_reload_without_marking_fast_as_compiled() {
        for (renderer, failed, complete) in [
            (true, false, true),
            (false, false, false),
            (true, true, false),
        ] {
            let state = serde_json::json!({"rendererOnly": renderer, "failed": failed});
            let result = serde_json::json!({"result":{"result":{"value":state.to_string()}}});
            assert_eq!(
                native_module_launch_state(&result),
                (false, complete, failed)
            );
        }
    }

    /// 增强总开关关着时拓展的启动声明一个也不用（启动前后脚本不跑、不加启动参数）；开着时原样交给启动流程。
    #[test]
    fn extension_launches_follow_the_enhancements_switch() {
        let mut settings = BackendSettings::default();
        settings.enhancements_enabled = true;
        assert_eq!(extension_launches_for_this_start(&settings, vec!["a", "b"]), ["a", "b"]);
        settings.enhancements_enabled = false;
        assert!(extension_launches_for_this_start(&settings, vec!["a", "b"]).is_empty());
    }
}

/// 注入时登记的新文档脚本：Codex++ 的页面脚本，后面跟着启用中拓展的页面最早期脚本（codexpp.json 的 `preload`，
/// 增强开着时才有），都在 Codex 自己的脚本之前执行。被拓展顶替的内置功能在这里按「关」处理。
///
/// 这里的注入和启动器自己的注入（`apps/codex-plus-launcher`，带用户脚本服务的那条，发布版走的就是它）共用这一份：
/// 以前两边各拼各的，启动器那边漏了 preload 和顶替，清单里声明了也不生效。
pub fn injection_document_scripts(helper_port: u16) -> Vec<String> {
    let settings = crate::builtin_takeover::mask_settings(SettingsStore::default().load().unwrap_or_default());
    let mut scripts = vec![crate::assets::injection_script_with_settings(helper_port, &settings)];
    if settings.enhancements_enabled
        && let Ok((entries, _)) = crate::user_scripts::default_user_script_manager().enabled_preloads()
    {
        scripts.extend(crate::extension_launch::preload_document_scripts(&entries));
    }
    scripts
}

async fn try_inject(debug_port: u16, helper_port: u16) -> anyhow::Result<()> {
    let targets = crate::cdp::list_targets(debug_port).await?;
    let target = crate::cdp::pick_injectable_codex_page_target(&targets)?;
    let websocket_url = target
        .web_socket_debugger_url
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("selected CDP target has no websocket URL"))?;
    let mut scripts = injection_document_scripts(helper_port);
    // 与 `apps/codex-plus-launcher` 对齐：core 侧重注入也挂上用户脚本启动器，
    // 避免页面重注入后缺失 `__codexPlusUserScriptsBootstrap` 导致热重载报错（#3559）。
    scripts.push(crate::user_scripts::BOOTSTRAP_SCRIPT.to_string());
    let runtime = crate::routes::CoreRuntimeService::new(debug_port, StatusStore::default())
        .with_user_scripts(crate::user_scripts::default_user_script_manager())
        .with_websocket_url(websocket_url);
    let ctx = crate::routes::BridgeContext::core(Arc::new(runtime)).with_helper_port(helper_port);
    crate::bridge::install_bridge(
        websocket_url,
        crate::bridge::BRIDGE_BINDING_NAME,
        Arc::new(move |path, payload| {
            let ctx = ctx.clone();
            Box::pin(
                async move { Ok(crate::routes::handle_bridge_request(ctx, &path, payload).await) },
            )
        }),
        &scripts,
    )
    .await
}

/// 拓展的页面最早期脚本要赶在第一份文档的 Codex 脚本之前：启动后整页重载一次，等页面就绪。
async fn reload_page_for_extension_preloads(debug_port: u16) -> anyhow::Result<()> {
    let targets = crate::cdp::list_targets(debug_port).await?;
    let target = crate::cdp::pick_injectable_codex_page_target(&targets)?;
    let websocket_url = target
        .web_socket_debugger_url
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("selected CDP target has no websocket URL"))?;
    crate::bridge::send_cdp_command(websocket_url, "Page.reload", serde_json::json!({})).await?;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    while tokio::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        if let Ok(result) = crate::bridge::evaluate_script(websocket_url, "document.readyState").await
            && result.pointer("/result/result/value").and_then(Value::as_str) == Some("complete")
        {
            let _ = crate::diagnostic_log::append_diagnostic_log(
                "launcher.extension_preload_reloaded",
                serde_json::json!({ "debug_port": debug_port }),
            );
            return Ok(());
        }
    }
    anyhow::bail!("拓展 preload 重载后页面 30 秒内没有就绪")
}

// 仅在用户启动 Codex 的流程里重载一次；心跳重注入不重载正在使用的页面。
async fn apply_native_module_patches_on_launch(debug_port: u16) -> anyhow::Result<()> {
    let targets = crate::cdp::list_targets(debug_port).await?;
    let target = crate::cdp::pick_injectable_codex_page_target(&targets)?;
    let websocket_url = target
        .web_socket_debugger_url
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("selected CDP target has no websocket URL"))?;
    let probe = "JSON.stringify({ready:window.__codexPlusNativeFastAssetPatchReady===true,compiled:window.__codexPlusNativeFastCompiled==='v1',rendererOnly:window.__codexPlusNativeFastPatchState==='renderer-only',failed:['unsupported','failed'].includes(window.__codexPlusNativeFastPatchState)})";
    let state = crate::bridge::evaluate_script(websocket_url, probe).await?;
    let state = native_module_launch_state(&state);
    if state.1 {
        return Ok(());
    }
    anyhow::ensure!(
        !state.2,
        "当前 Codex 资产不支持原生模块补丁，保留原生界面"
    );
    anyhow::ensure!(state.0, "原生模块补丁未就绪，保留原生界面");
    crate::bridge::send_cdp_command(
        websocket_url,
        "Page.reload",
        serde_json::json!({ "ignoreCache": true }),
    )
    .await?;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    while tokio::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        if let Ok(result) = crate::bridge::evaluate_script(websocket_url, probe).await {
            let state = native_module_launch_state(&result);
            anyhow::ensure!(
                !state.2,
                "当前 Codex 资产不支持原生模块补丁，保留原生界面"
            );
            if state.1 {
                let _ = crate::diagnostic_log::append_diagnostic_log(
                    "launcher.native_module_patch_ready",
                    serde_json::json!({ "debug_port": debug_port }),
                );
                return Ok(());
            }
        }
    }
    anyhow::bail!("当前 Codex 版本未完成原生模块补丁加载，保留原生界面")
}

fn native_module_launch_state(result: &Value) -> (bool, bool, bool) {
    let Some(text) = result.pointer("/result/result/value").and_then(Value::as_str) else {
        return (false, false, false);
    };
    let Ok(value) = serde_json::from_str::<Value>(text) else {
        return (false, false, false);
    };
    let failed = value["failed"] == true;
    let complete = value["compiled"] == true || (value["rendererOnly"] == true && !failed);
    (value["ready"] == true, complete, failed)
}

async fn confirmed_pet_overlay_targets(
    debug_port: u16,
) -> anyhow::Result<Vec<crate::cdp::CdpTarget>> {
    let targets = crate::cdp::list_targets(debug_port).await?;
    let mut confirmed = Vec::new();
    for target in targets
        .into_iter()
        .filter(crate::cdp::is_avatar_overlay_page_target)
    {
        let Some(websocket_url) = target.web_socket_debugger_url.as_deref() else {
            continue;
        };
        // 推点只要求 overlay 上已经有 updateScreenPoint。
        // V2 精灵图 + vscode-api dispatcher 探针经常失败（modulepreload），
        // 用户脚本的 stub 也会让官方 inject skip，但不能因此停止推坐标。
        if pet_overlay_has_screen_point_hook(websocket_url)
            .await
            .unwrap_or(false)
        {
            confirmed.push(target);
        }
    }
    Ok(confirmed)
}

async fn pet_overlay_has_screen_point_hook(websocket_url: &str) -> anyhow::Result<bool> {
    let result = crate::bridge::evaluate_script(
        websocket_url,
        crate::assets::pet_real_mouse_hook_probe_script(),
    )
    .await?;
    Ok(runtime_evaluate_result_is_true(&result))
}

/// 桌宠跟随鼠标：增强总开关、功能开关、内置拓展「pet-real-mouse」三者都开着才驱动。
/// 设置关着时短路，不去扫拓展目录。
fn pet_real_mouse_enabled() -> bool {
    let settings = SettingsStore::default().load().unwrap_or_default();
    settings.enhancements_enabled
        && settings.codex_app_pet_real_mouse_look
        && !crate::builtin_takeover::replaced("pet-real-mouse")
}

async fn sync_pet_real_mouse_overlay(debug_port: u16, _helper_port: u16) -> anyhow::Result<()> {
    let enabled = pet_real_mouse_enabled();
    let targets = crate::cdp::list_targets(debug_port).await?;
    for target in targets
        .iter()
        .filter(|target| crate::cdp::is_avatar_overlay_page_target(target))
    {
        let Some(websocket_url) = target.web_socket_debugger_url.as_deref() else {
            continue;
        };
        let script = if !enabled {
            Some(crate::assets::pet_real_mouse_stop_script())
        } else if pet_overlay_has_screen_point_hook(websocket_url)
            .await
            .unwrap_or(false)
        {
            // 已有官方 runtime 或用户脚本 stub 时保留它，避免重置其 dispatcher。
            None
        } else {
            // 旧的 V2 dispatcher 探针可能因 modulepreload 时序失败；先安装 runtime，
            // 后续 driver 会再次确认 hook，runtime 自己负责判断 dispatcher 是否可用。
            Some(crate::assets::pet_real_mouse_script())
        };
        let Some(script) = script else {
            continue;
        };
        crate::bridge::evaluate_script(websocket_url, script)
            .await
            .with_context(|| {
                format!(
                    "failed to evaluate pet overlay script in target {} ({})",
                    target.id, target.url
                )
            })?;
    }
    Ok(())
}

#[cfg(any(windows, target_os = "macos"))]
async fn run_pet_real_mouse_cursor_driver(debug_port: u16) {
    loop {
        if !pet_real_mouse_enabled() {
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            continue;
        }

        let targets = confirmed_pet_overlay_targets(debug_port)
            .await
            .unwrap_or_default();
        if targets.is_empty() {
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            continue;
        }
        let mut drivers = tokio::task::JoinSet::new();
        for target in targets.iter().cloned() {
            drivers.spawn(run_pet_real_mouse_target_driver(debug_port, target));
        }
        if let Some(result) = drivers.join_next().await {
            if let Err(error) = result {
                let _ = crate::diagnostic_log::append_diagnostic_log(
                    "pet.real_mouse_cursor_driver_join_failed",
                    serde_json::json!({
                        "debug_port": debug_port,
                        "message": error.to_string()
                    }),
                );
            }
        }
        drivers.abort_all();
        while drivers.join_next().await.is_some() {}
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
    }
}

#[cfg(any(windows, target_os = "macos"))]
async fn run_pet_real_mouse_target_driver(debug_port: u16, target: crate::cdp::CdpTarget) {
    let Some(websocket_url) = target.web_socket_debugger_url.as_deref() else {
        return;
    };
    // 官方 inject 失败或被用户脚本 stub skip 都不能阻止后续推点。
    if let Err(error) =
        crate::bridge::evaluate_script(websocket_url, crate::assets::pet_real_mouse_script()).await
    {
        record_pet_cursor_driver_failure(debug_port, &target, error);
    }

    let mut ticks_until_settings_check = 10_u8;
    let result = crate::bridge::run_periodic_evaluations(
        websocket_url,
        std::time::Duration::from_millis(100),
        || {
            if ticks_until_settings_check == 0 {
                let settings = SettingsStore::default().load().unwrap_or_default();
                if !settings.enhancements_enabled || !settings.codex_app_pet_real_mouse_look {
                    return Ok(None);
                }
                ticks_until_settings_check = 10;
            }
            ticks_until_settings_check -= 1;
            let (x, y) = logical_cursor_position()?;
            Ok(Some(crate::assets::pet_real_mouse_update_script(x, y)))
        },
    )
    .await;

    if result.is_ok() {
        let _ = crate::bridge::evaluate_script(
            websocket_url,
            crate::assets::pet_real_mouse_stop_script(),
        )
        .await;
    }
    match result {
        Ok(()) => {
            PET_CURSOR_DRIVER_FAILED.store(false, Ordering::Relaxed);
        }
        Err(error) => record_pet_cursor_driver_failure(debug_port, &target, error),
    }
}

#[cfg(any(windows, target_os = "macos"))]
fn record_pet_cursor_driver_failure(
    debug_port: u16,
    target: &crate::cdp::CdpTarget,
    error: anyhow::Error,
) {
    if !PET_CURSOR_DRIVER_FAILED.swap(true, Ordering::Relaxed) {
        let _ = crate::diagnostic_log::append_diagnostic_log(
            "pet.real_mouse_cursor_driver_disconnected",
            serde_json::json!({
                "debug_port": debug_port,
                "target_id": target.id,
                "target_url": target.url,
                "message": format!("{error:#}")
            }),
        );
    }
}

fn record_pet_overlay_sync_result(debug_port: u16, helper_port: u16, result: anyhow::Result<()>) {
    match result {
        Ok(()) => {
            if PET_OVERLAY_SYNC_FAILED.swap(false, Ordering::Relaxed) {
                let _ = crate::diagnostic_log::append_diagnostic_log(
                    "pet.real_mouse_overlay_sync_recovered",
                    serde_json::json!({
                        "debug_port": debug_port,
                        "helper_port": helper_port
                    }),
                );
            }
        }
        Err(error) => {
            if !PET_OVERLAY_SYNC_FAILED.swap(true, Ordering::Relaxed) {
                let _ = crate::diagnostic_log::append_diagnostic_log(
                    "pet.real_mouse_overlay_sync_failed",
                    serde_json::json!({
                        "debug_port": debug_port,
                        "helper_port": helper_port,
                        "message": format!("{error:#}")
                    }),
                );
            }
        }
    }
}

pub fn build_macos_open_command(
    app_dir: &Path,
    debug_port: u16,
    extra_args: &[String],
) -> Vec<String> {
    let mut command = vec![
        "open".to_string(),
        "-n".to_string(),
        "-W".to_string(),
        "-a".to_string(),
        app_dir.to_string_lossy().to_string(),
        "--args".to_string(),
    ];
    command.extend(build_codex_arguments(debug_port, extra_args));
    command
}

/// 组装传给 macOS `open --env` 的环境变量参数（#3618）：
/// 兼容服务与回环直连 `NO_PROXY` / `no_proxy` 都要走 `--env`，避免系统代理拦截 `localhost:8000`。
#[cfg(any(target_os = "macos", test))]
pub(crate) fn macos_open_env_args(
    launch_extra_env: &[(&str, String)],
    no_proxy_env: &[(&str, String)],
) -> Vec<String> {
    let mut args = Vec::with_capacity((launch_extra_env.len() + no_proxy_env.len()) * 2);
    for (key, value) in launch_extra_env {
        args.push("--env".to_string());
        args.push(format!("{key}={value}"));
    }
    for (key, value) in no_proxy_env {
        if launch_extra_env.iter().any(|(existing, _)| existing == key) {
            continue;
        }
        args.push("--env".to_string());
        args.push(format!("{key}={value}"));
    }
    args
}

#[cfg(target_os = "macos")]
fn macos_listener_identity(debug_port: u16) -> Option<(u32, u64)> {
    let owners = crate::multi_worker::macos_listener_process_ids(debug_port).ok()?;
    let [pid] = owners.as_slice() else { return None };
    let info = crate::watcher::macos_process_identity(*pid).ok()??;
    Some((*pid, info.birth_micros))
}

#[cfg(target_os = "macos")]
use crate::packaged_launch::CHATGPT_COMPAT_SPKI_ARG_PREFIX;

pub fn select_macos_debug_launch_action(
    app_running: bool,
    codex_cdp_available: bool,
) -> MacosDebugLaunchAction {
    select_macos_debug_launch_action_with_compat(app_running, codex_cdp_available, true)
}

/// 考虑虚拟登录（ChatGPT 兼容服务）环境一致性后的 macOS 启动决策：
/// 即使旧实例已开着调试端口，只要虚拟登录开关或证书指纹与当前预期不一致，
/// `open -W -a` 不会把新的 `--env` / `--args` 注入运行中进程，必须先退出再重启。
pub(crate) fn select_macos_debug_launch_action_with_compat(
    app_running: bool,
    codex_cdp_available: bool,
    compat_args_match: bool,
) -> MacosDebugLaunchAction {
    match (app_running, codex_cdp_available, compat_args_match) {
        (false, _, _) => MacosDebugLaunchAction::LaunchNew,
        (true, true, true) => MacosDebugLaunchAction::ReuseRunningDebugApp,
        (true, _, _) => MacosDebugLaunchAction::RestartRunningApp,
    }
}

#[cfg(windows)]
async fn terminate_windows_process_id(process_id: u32) -> anyhow::Result<()> {
    tokio::task::spawn_blocking(move || terminate_windows_process_id_blocking(process_id))
        .await
        .context("Windows process termination task failed")?
}

#[cfg(windows)]
fn terminate_windows_process_id_blocking(process_id: u32) -> anyhow::Result<()> {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{
        OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE, TerminateProcess,
    };

    unsafe {
        let handle = OpenProcess(
            PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION,
            false,
            process_id,
        )
        .with_context(|| format!("failed to open Windows process id {process_id}"))?;
        let terminate_result = TerminateProcess(handle, 1);
        let _ = CloseHandle(handle);
        terminate_result
            .with_context(|| format!("failed to terminate Windows process id {process_id}"))?;
    }
    Ok(())
}

#[cfg(not(windows))]
async fn wait_for_windows_process_id(process_id: u32) -> anyhow::Result<()> {
    anyhow::bail!("cannot wait for Windows process id {process_id} on this platform")
}

#[cfg(not(windows))]
async fn terminate_windows_process_id(process_id: u32) -> anyhow::Result<()> {
    anyhow::bail!("cannot terminate Windows process id {process_id} on this platform")
}

fn launch_status(
    status: &str,
    message: &str,
    debug_port: u16,
    helper_port: u16,
    app_dir: &Path,
) -> LaunchStatus {
    LaunchStatus {
        status: status.to_string(),
        message: message.to_string(),
        started_at_ms: now_ms(),
        debug_port: Some(debug_port),
        helper_port: Some(helper_port),
        codex_app: Some(app_dir.to_string_lossy().to_string()),
        aumid: crate::app_paths::packaged_app_user_model_id(app_dir),
        // 终态不再是「某个进行中的阶段」；进度固定 100 便于 manager 判断已结束。
        phase: None,
        progress: Some(100),
    }
}

/// 启动阶段埋点（issue #2244）。
///
/// 把每个前置步骤写进 `latest-status.json` 的 `phase`/`progress`，同时往
/// `codex-plus.log` 记一条带「距启动开始多少毫秒」的日志。冷启动慢的时候，
/// 用户与维护者由此能直接指出卡在哪一步，而不用靠进程采样反推。
struct LaunchTimeline {
    status_store: StatusStore,
    started: std::time::Instant,
}

impl LaunchTimeline {
    fn new(status_store: StatusStore) -> Self {
        Self {
            status_store,
            started: std::time::Instant::now(),
        }
    }

    /// 进入某个阶段。状态写入与日志写入都是 best-effort：埋点失败绝不能
    /// 影响启动本身。
    fn mark(&self, phase: &str, progress: u8) {
        let elapsed_ms = self.started.elapsed().as_millis() as u64;
        let _ = self.status_store.save_phase(phase, progress);
        let _ = crate::diagnostic_log::append_diagnostic_log(
            "launcher.phase",
            serde_json::json!({
                "phase": phase,
                "progress": progress,
                "elapsed_ms": elapsed_ms,
            }),
        );
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn command_line_arguments(args: &[String]) -> String {
    args.iter()
        .map(|arg| quote_windows_argument(arg))
        .collect::<Vec<_>>()
        .join(" ")
}

fn quote_windows_argument(arg: &str) -> String {
    if !arg.is_empty() && !arg.bytes().any(|byte| matches!(byte, b' ' | b'\t' | b'"')) {
        return arg.to_string();
    }
    let mut output = String::from("\"");
    let mut backslashes = 0;
    for ch in arg.chars() {
        match ch {
            '\\' => backslashes += 1,
            '"' => {
                output.push_str(&"\\".repeat(backslashes * 2 + 1));
                output.push('"');
                backslashes = 0;
            }
            _ => {
                output.push_str(&"\\".repeat(backslashes));
                output.push(ch);
                backslashes = 0;
            }
        }
    }
    output.push_str(&"\\".repeat(backslashes * 2));
    output.push('"');
    output
}

#[cfg(not(windows))]
pub async fn activate_packaged_app(
    _app_user_model_id: &str,
    _arguments: &str,
) -> anyhow::Result<u32> {
    anyhow::bail!("Packaged app activation is only supported on Windows")
}

#[cfg(not(windows))]
pub async fn activate_packaged_app_via_desktop_shell(
    app_user_model_id: &str,
) -> anyhow::Result<()> {
    let _ = crate::windows_integration::build_shell_apps_folder_target(app_user_model_id)?;
    anyhow::bail!("Packaged app desktop shell activation is only supported on Windows")
}

/// 提权运行时禁止「AUMID 激活失败 → 按路径直接启动」回退的原因；
/// 非提权返回 None 以保留回退（兜底清单 Application Id 变化等场景）。
///
/// 提权进程无法激活 MSIX 打包应用，按路径启动的进程会因缺少包身份
/// （APPMODEL_ERROR_NO_PACKAGE）立即退出，注入也必然失败；此时必须如实失败
/// 并给出指引，而不是静默回退导致 latest-status.json 误报 running（issue #2351）。
///
/// 不加 `#[cfg(windows)]`：调用点在 `if cfg!(windows)` 的运行时分支里，
/// 全平台都要编译到这个函数（纯逻辑，无平台依赖）。
fn packaged_activation_fallback_block_reason(is_elevated: bool) -> Option<&'static str> {
    if is_elevated {
        Some(
            "Codex 打包应用激活失败，且 Codex++ 当前以管理员（提权）身份运行：\
             Windows 不允许提权进程激活 MSIX 打包应用，按路径启动的进程会因缺少\
             包身份立即退出。请取消可执行文件「属性 → 兼容性 → 以管理员身份运行\
             此程序」的勾选（或清除 AppCompatFlags\\Layers 中的 RUNASADMIN 标记），\
             然后以普通权限重新启动 Codex++",
        )
    } else {
        None
    }
}

#[cfg(windows)]
pub async fn activate_packaged_app(
    app_user_model_id: &str,
    arguments: &str,
) -> anyhow::Result<u32> {
    let app_user_model_id = app_user_model_id.to_string();
    let arguments = arguments.to_string();
    let activation = tokio::task::spawn_blocking(move || {
        activate_packaged_app_blocking(&app_user_model_id, &arguments)
    });
    // issue #2795：ActivateApplication 可能一直不返回，必须有上限；超时后阻塞线程留给系统，
    // 启动流程如实报错，不再无声地停在「启动 Codex」。
    let timeout = crate::packaged_launch::AUMID_ACTIVATION_CALL_TIMEOUT;
    match tokio::time::timeout(timeout, activation).await {
        Ok(result) => result.context("packaged app activation task failed")?,
        Err(_) => Err(anyhow::Error::new(
            crate::packaged_launch::AumidActivationTimedOut {
                seconds: timeout.as_secs(),
            },
        )),
    }
}

#[cfg(windows)]
pub async fn activate_packaged_app_via_desktop_shell(
    app_user_model_id: &str,
) -> anyhow::Result<()> {
    let app_user_model_id = app_user_model_id.to_string();
    let activation = tokio::task::spawn_blocking(move || {
        crate::windows_integration::activate_packaged_app_via_desktop_shell(&app_user_model_id)
    });
    let timeout = crate::packaged_launch::AUMID_ACTIVATION_CALL_TIMEOUT;
    match tokio::time::timeout(timeout, activation).await {
        Ok(result) => result.context("desktop shell packaged app activation task failed")?,
        Err(_) => Err(anyhow::Error::new(
            crate::packaged_launch::AumidActivationTimedOut {
                seconds: timeout.as_secs(),
            },
        )),
    }
}

#[cfg(windows)]
fn activate_packaged_app_blocking(app_user_model_id: &str, arguments: &str) -> anyhow::Result<u32> {
    use windows::Win32::System::Com::{
        CLSCTX_ALL, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
    };
    use windows::Win32::UI::Shell::{ApplicationActivationManager, IApplicationActivationManager};
    use windows::core::HSTRING;

    unsafe {
        let coinit = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let should_uninitialize = coinit.is_ok();
        coinit.ok().or_else(|error| {
            const RPC_E_CHANGED_MODE: i32 = -2147417850;
            if error.code().0 == RPC_E_CHANGED_MODE {
                Ok(())
            } else {
                Err(error)
            }
        })?;

        let result: windows::core::Result<u32> = (|| {
            let manager: IApplicationActivationManager =
                CoCreateInstance(&ApplicationActivationManager, None, CLSCTX_ALL)?;
            let process_id = manager.ActivateApplication(
                &HSTRING::from(app_user_model_id),
                &HSTRING::from(arguments),
                windows::Win32::UI::Shell::ACTIVATEOPTIONS(0),
            )?;
            Ok(process_id)
        })();

        if should_uninitialize {
            CoUninitialize();
        }
        result.map_err(Into::into)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn codex_launch_proxy_applies_to_electron_and_app_server_only_when_configured() {
        let mut settings = crate::settings::BackendSettings {
            codex_extra_args: vec!["--lang=zh-CN".into(), "--no-proxy-server".into(), "--proxy-server=http://old:80".into()],
            ..Default::default()
        };
        let dir = std::path::Path::new(".");
        assert!(super::codex_launch_env(&settings, dir, dir).is_empty());
        assert!(super::build_codex_arguments_for_settings(9229, &settings).ends_with(&settings.codex_extra_args));

        settings.codex_launch_proxy = "http://proxy.example:8080".into();
        settings.codex_app_skip_cloud_session = true;
        let args = super::build_codex_arguments_for_settings(9229, &settings);
        assert_eq!(&args[2..], ["--lang=zh-CN", "--proxy-server=http://proxy.example:8080"]);
        let env = super::codex_launch_env(&settings, dir, dir);
        for key in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY"] {
            assert!(env.contains(&(key, settings.codex_launch_proxy.clone())));
        }
        assert!(env.contains(&("CODEX_APP_SERVER_FORCE_CLI", "1".into())));
        assert_eq!(env.len(), if cfg!(windows) { 4 } else { 7 });
    }

    #[tokio::test]
    async fn stopping_bridge_watchdog_waits_for_its_cleanup_and_is_idempotent() {
        let hooks = super::DefaultLaunchHooks::default();
        let cleaned = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (shutdown, stopped) = tokio::sync::oneshot::channel();
        let done = cleaned.clone();
        let task = tokio::spawn(async move {
            let _ = stopped.await;
            tokio::task::yield_now().await;
            done.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        *hooks.bridge_watchdog.lock().await = Some(super::BridgeWatchdogRuntime { shutdown: Some(shutdown), task });
        hooks.stop_bridge_watchdog().await;
        assert!(cleaned.load(std::sync::atomic::Ordering::SeqCst));
        assert!(hooks.bridge_watchdog.lock().await.is_none());
        hooks.stop_bridge_watchdog().await;
    }

    #[tokio::test]
    async fn interrupted_watchdog_stop_keeps_the_join_handle_for_outer_cleanup() {
        let hooks = std::sync::Arc::new(super::DefaultLaunchHooks::default());
        let (shutdown, stopped) = tokio::sync::oneshot::channel();
        let (entered, waiting) = tokio::sync::oneshot::channel();
        let (finish, finished) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            stopped.await.unwrap();
            entered.send(()).unwrap();
            finished.await.unwrap();
        });
        *hooks.bridge_watchdog.lock().await = Some(super::BridgeWatchdogRuntime { shutdown: Some(shutdown), task });
        let stopping = hooks.clone();
        let stop = tokio::spawn(async move { stopping.stop_bridge_watchdog().await });
        waiting.await.unwrap();
        stop.abort();
        let _ = stop.await;
        assert!(hooks.bridge_watchdog.lock().await.is_some());
        finish.send(()).unwrap();
        hooks.stop_bridge_watchdog().await;
        assert!(hooks.bridge_watchdog.lock().await.is_none());
    }

    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[cfg(windows)]
    #[tokio::test]
    async fn packaged_listener_probe_tracks_exit_during_handover_grace() {
        use std::os::windows::process::CommandExt;
        use std::process::{Command, Stdio};

        let hooks = DefaultLaunchHooks::default();
        *hooks.packaged_launch_identity.lock().await = Some(PackagedLaunchIdentity::default());
        let exited = hooks.packaged_listener_exit_probe().await.unwrap();
        let identity = hooks.packaged_launch_identity.lock().await.take().unwrap();
        assert!(!exited().unwrap());

        let exe = std::env::current_exe().unwrap();
        let mut child = Command::new(&exe)
            .args(["--exact", "windows_integration::tests::stop_identity_child_process", "--ignored"])
            .env("CODEX_PLUS_STOP_IDENTITY_TEST_CHILD", "owned-helper")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .creation_flags(crate::windows_create_no_window())
            .spawn()
            .unwrap();
        let process = crate::windows_integration::TrackedWindowsProcess::capture(child.id(), &exe)
            .unwrap()
            .unwrap();
        assert!(identity.process.set(process).is_ok());
        assert!(!exited().unwrap());
        drop(child.stdin.take());
        assert!(child.wait().unwrap().success());
        assert!(exited().unwrap());
    }

    #[cfg(windows)]
    #[tokio::test(flavor = "current_thread")]
    async fn attached_exit_probe_leaves_session_runtime_responsive() {
        use std::io::Read;
        use std::net::TcpListener;
        use std::sync::mpsc;
        use std::time::Duration;

        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let (arrived, observed) = tokio::sync::oneshot::channel();
        let (release, wait) = mpsc::channel();
        let peer = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            assert_ne!(socket.read(&mut [0; 512]).unwrap(), 0);
            arrived.send(()).unwrap();
            wait.recv_timeout(Duration::from_millis(220)).is_ok()
        });
        let hooks = DefaultLaunchHooks::default();
        let attached = CodexLaunch::Process {
            command: Vec::new(),
            wait_strategy: ProcessWaitStrategy::ExternalWaitCommand,
            macos_cleanup_policy: None,
        };
        tokio::select! {
            biased;
            result = hooks.wait_for_codex_exit(&attached, port) => panic!("monitor exited: {result:?}"),
            result = observed => result.unwrap(),
        }
        let released = release.send(()).is_ok();
        assert!(peer.join().unwrap() && released, "CDP probe stalled the session runtime");
    }

    #[test]
    fn final_response_evidence_binds_returned_trace_and_rejects_unverified_paths() {
        // 不注册 live 日志，不读写正式配置，不启动测试实例。
        let mut log = ProxyRequestLog {
            redaction: None,
            started: std::time::Instant::now(),
            entry: serde_json::from_value(serde_json::json!({
                "id":"fixture","timestampMs":0,"startedAtMs":0,"durationMs":0,
                "method":"POST","path":"/v1/responses","statusCode":0,
                "success":false,"stream":false,"model":"group/model",
                "upstreamModel":"","relayId":"","relayName":"","wireApi":"",
                "attempts":0,"autoRetries":0
            })).unwrap(),
            written: true,
            silent: true,
            final_response_eligible: false,
        };
        let mut trace = crate::request_log::RequestTrace {
            relay_id: "final-supplier".to_string(),
            relay_name: "Final supplier".to_string(),
            attempts: 2,
            auto_retries: 1,
            ..Default::default()
        };
        trace.bind_upstream_model(&serde_json::json!({"model":"after-middleware"}));
        let mut upstream = crate::protocol_proxy::UpstreamProxyResponse {
            web_search_context: None,
            status_code: 200,
            is_stream: true,
            content_type: "text/event-stream".to_string(),
            wire_api: crate::protocol_proxy::UpstreamWireApi::Responses,
            compaction: false,
            native_compaction_passthrough: false,
            upstream_reasoning_included: false,
            buffered_body: None,
            stream_prefix: Vec::new(),
            request_trace: Some(trace),
            exec_adapted: false,
            exec_outcome: None,
            websocket: None,
            response: None,
        };
        let usage = crate::request_log::final_response_usage(&serde_json::json!({
            "id":"resp_returned","status":"completed","usage":{"input_tokens":12,"output_tokens":3,
                "input_tokens_details":{"cached_tokens":0}}
        })).unwrap();
        log.record_upstream(&upstream);
        assert!(log.entry.final_response_evidence.is_none(), "HTTP 200 is insufficient");
        log.record_stream(None, Some(usage.usage.clone()), None);
        log.record_final_response(Some(usage.clone()));
        assert_eq!(log.entry.final_response_id.as_deref(), Some("resp_returned"));
        assert_eq!(log.entry.final_response_evidence.as_deref(), Some("final-response-v1"));
        assert_eq!(log.entry.relay_id, "final-supplier");
        assert_eq!(log.entry.upstream_model, "after-middleware");
        assert_eq!(log.entry.attempts, 2);
        log.record_stream(Some("incomplete"), Some(usage.usage.clone()), None);
        log.record_final_response(Some(usage.clone()));
        assert!(log.entry.final_response_id.is_none());
        assert!(log.entry.final_response_evidence.is_none());
        log.entry.error = None;

        for case in ["unbound", "missing-model", "missing-relay", "exec", "compaction", "native", "anthropic", "http-error"] {
            let saved_trace = upstream.request_trace.clone();
            match case {
                "unbound" => upstream.request_trace.as_mut().unwrap().upstream_model_bound = false,
                "missing-model" => upstream.request_trace.as_mut().unwrap().upstream_model.clear(),
                "missing-relay" => upstream.request_trace.as_mut().unwrap().relay_id.clear(),
                "exec" => upstream.exec_adapted = true,
                "compaction" => upstream.compaction = true,
                "native" => upstream.native_compaction_passthrough = true,
                "anthropic" => upstream.wire_api = crate::protocol_proxy::UpstreamWireApi::AnthropicMessages,
                "http-error" => upstream.status_code = 502,
                _ => unreachable!(),
            }
            log.record_upstream(&upstream);
            log.record_stream(None, Some(usage.usage.clone()), None);
            log.record_final_response(Some(usage.clone()));
            assert!(log.entry.final_response_evidence.is_none(), "{case}");
            upstream.request_trace = saved_trace;
            upstream.exec_adapted = false;
            upstream.compaction = false;
            upstream.native_compaction_passthrough = false;
            upstream.wire_api = crate::protocol_proxy::UpstreamWireApi::Responses;
            upstream.status_code = 200;
        }
        log.record_upstream(&upstream);
        log.record_final_response(None);
        assert!(log.entry.final_response_evidence.is_none(), "unverified response middleware / counts");
        let mut discarded = usage;
        discarded.usage.input_tokens = 999;
        log.record_final_response(Some(discarded));
        assert!(log.entry.final_response_evidence.is_none(), "counts from a discarded attempt");
    }

    #[test]
    fn billable_paths_cover_model_image_and_gateway_endpoints() {
        for path in ["/v1/responses", "/v1/chat/completions", "/v1/images/generations", "/v1/images/edits", "/v1/audio/transcriptions", "/gw/claude/v1/messages"] {
            assert!(is_billable_proxy_path(path), "{path}");
        }
        for path in ["/dictation/status", "/v1/models", "/health"] {
            assert!(!is_billable_proxy_path(path), "{path}");
        }
    }

    #[test]
    fn standalone_quota_unlock_starts_the_gate_regardless_of_enhancements() {
        let mut settings = BackendSettings::default();
        for enhancements in [false, true] {
            for standalone in [false, true] {
                settings.enhancements_enabled = enhancements;
                settings.codex_app_standalone_quota_unlock = standalone;
                assert_eq!(
                    should_start_isolated_quota_gate(&settings),
                    standalone
                );
            }
        }
    }

    #[tokio::test]
    async fn isolated_quota_runtime_stops_and_joins_before_restart() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let runtime = IsolatedQuotaGateRuntime::start(listener.local_addr().unwrap().port());
        let clone = Arc::clone(&runtime);
        runtime.stop().await;
        assert!(*runtime.shutdown.borrow());
        assert!(runtime.task.lock().await.is_none());
        clone.stop().await;
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), listener.accept())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn isolated_quota_runtime_cancels_only_when_last_owner_is_dropped() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let runtime = IsolatedQuotaGateRuntime::start(listener.local_addr().unwrap().port());
        let mut receiver = runtime.shutdown.subscribe();
        let task = runtime.task.lock().await.take().unwrap();
        let clone = Arc::clone(&runtime);
        drop(runtime);
        assert!(!*receiver.borrow());
        drop(clone);
        let _ = receiver.wait_for(|stop| *stop).await;
        tokio::time::timeout(std::time::Duration::from_secs(3), task)
            .await
            .unwrap()
            .unwrap();
    }

    // 提权分支依赖 issue #2351 的手动复现步骤验收（勾选兼容性「以管理员身份运行」
    // 后应得到指引错误）。这里不断言当前进程的提权状态：GitHub 的 Windows runner
    // 本身就以提权令牌运行，断言「CI shell 非提权」必然失败。
    #[test]
    fn elevated_activation_failure_blocks_path_fallback_with_guidance() {
        let reason = packaged_activation_fallback_block_reason(true)
            .expect("elevated activation failure must block the path fallback");
        assert!(reason.contains("管理员"));
        assert!(reason.contains("以普通权限"));
    }

    #[test]
    fn unelevated_activation_failure_keeps_path_fallback() {
        assert!(packaged_activation_fallback_block_reason(false).is_none());
    }

    fn counted_reinjector(calls: Arc<AtomicUsize>) -> BridgeReinjector {
        Arc::new(move || {
            let calls = calls.clone();
            Box::pin(async move {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
        })
    }

    #[test]
    fn owned_launcher_exit_follows_its_debug_port_not_other_codex_processes() {
        assert!(owned_launcher_target_alive(false, true));
        assert!(!owned_launcher_target_alive(false, false));
    }

    #[test]
    fn owned_launcher_waits_for_its_codex_process_when_cdp_is_unavailable() {
        assert!(owned_launcher_target_alive(true, false));
    }

    /// macOS 退出等待的回归护栏：一次探测瞬断不能判成「Codex 已退出」。
    ///
    /// 这里决定的是 `wait_for_codex_exit` 何时返回，而它一返回就会
    /// `shutdown_helper`——57321 关闭后，写死在 config.toml 里的 base_url
    /// 失去对端，页面停在启动壳上。所以「一次失败仍继续等」必须是硬保证。
    #[test]
    fn exit_wait_survives_a_single_transient_probe_miss() {
        let now = std::time::Instant::now();
        let mut grace = PackagedExitGrace::default();
        // 探到目标：正常续命。
        assert!(grace.keep_waiting(Some(true), false, now));
        // 瞬断一次：仍在等待。
        assert!(grace.keep_waiting(Some(false), false, now + std::time::Duration::from_secs(2)));
        // 恢复：计数复位，之后再有瞬断也照样给宽限。
        assert!(grace.keep_waiting(Some(true), false, now + std::time::Duration::from_secs(4)));
        assert!(grace.keep_waiting(Some(false), false, now + std::time::Duration::from_secs(6)));
    }

    /// 与上一条互补：真退出必须被有限次探测判出，不能因为宽限而永久续命。
    ///
    /// 宽限条件是「不足 3 次探测失败 **或** 距首次失败不足 10 秒」，两者取宽，
    /// 所以持续探不到时约 10 秒才结束等待——晚一点，但一定会结束。
    #[test]
    fn exit_wait_still_ends_after_sustained_misses() {
        let now = std::time::Instant::now();
        let mut grace = PackagedExitGrace::default();
        assert!(grace.keep_waiting(Some(false), false, now));
        assert!(grace.keep_waiting(Some(false), false, now + std::time::Duration::from_secs(2)));
        // 4 秒：探测次数已超，但仍在 10 秒窗口内，继续等。
        assert!(grace.keep_waiting(Some(false), false, now + std::time::Duration::from_secs(4)));
        // 越过 10 秒窗口：结束等待。
        assert!(!grace.keep_waiting(Some(false), false, now + std::time::Duration::from_secs(12)));
    }

    /// cdp_available 仍要能独立续命：进程身份没捕获到时靠它兜底。
    #[test]
    fn exit_wait_keeps_alive_on_cdp_alone() {
        let now = std::time::Instant::now();
        let mut grace = PackagedExitGrace::default();
        assert!(grace.keep_waiting(None, true, now));
        assert!(grace.keep_waiting(None, true, now + std::time::Duration::from_secs(60)));
    }

    #[test]
    fn packaged_launcher_survives_one_failed_cdp_probe_after_activation_pid_disappears() {
        let now = std::time::Instant::now();
        let mut grace = PackagedExitGrace::default();
        assert!(grace.keep_waiting(None, false, now));
        assert!(grace.keep_waiting(None, true, now + std::time::Duration::from_secs(2)));
    }

    #[test]
    fn packaged_launcher_waits_for_exact_process_without_cdp() {
        let now = std::time::Instant::now();
        let mut grace = PackagedExitGrace::default();
        for seconds in [0, 10, 60, 3600] {
            assert!(grace.keep_waiting(
                Some(true),
                false,
                now + std::time::Duration::from_secs(seconds)
            ));
        }
        assert_eq!(grace.missed_probes, 0);
    }

    #[test]
    fn windows_exit_code_matches_event_viewer_even_for_signed_child_status() {
        let child_status = 0xc000_0409_u32 as i32;
        assert_eq!(windows_exit_code_hex(child_status as u32), "0xC0000409");
        assert_eq!(windows_exit_code_hex(0), "0x00000000");
    }

    #[test]
    fn packaged_launcher_exits_after_bounded_continuous_absence() {
        let now = std::time::Instant::now();
        let mut grace = PackagedExitGrace::default();
        for seconds in [0, 2, 4, 6, 8] {
            assert!(grace.keep_waiting(None, false, now + std::time::Duration::from_secs(seconds)));
        }
        assert!(!grace.keep_waiting(None, false, now + std::time::Duration::from_secs(10)));
    }

    #[test]
    fn packaged_launcher_does_not_follow_another_instance_after_its_process_exits() {
        let now = std::time::Instant::now();
        let mut grace = PackagedExitGrace::default();
        assert!(grace.keep_waiting(Some(true), true, now));
        assert!(grace.keep_waiting(Some(false), true, now));
        assert!(grace.keep_waiting(Some(false), true, now + std::time::Duration::from_secs(2)));
        assert!(!grace.keep_waiting(Some(false), true, now + std::time::Duration::from_secs(10)));
    }

    #[test]
    fn packaged_launcher_recovery_resets_exit_grace() {
        let now = std::time::Instant::now();
        let mut grace = PackagedExitGrace::default();
        assert!(grace.keep_waiting(None, false, now));
        assert!(grace.keep_waiting(None, true, now + std::time::Duration::from_secs(8)));
        assert!(grace.keep_waiting(None, false, now + std::time::Duration::from_secs(20)));
        assert_eq!(grace.missed_probes, 1);
    }

    #[test]
    fn packaged_activation_pid_alone_cannot_keep_launcher_alive_indefinitely() {
        assert!(activation_process_is_startup_evidence(
            true,
            std::time::Duration::from_secs(29)
        ));
        assert!(!activation_process_is_startup_evidence(
            true,
            std::time::Duration::from_secs(30)
        ));
        assert!(!activation_process_is_startup_evidence(
            false,
            std::time::Duration::ZERO
        ));
    }

    #[test]
    fn packaged_browser_fallback_after_discovery_error_and_dead_activation_rejects_replacement() {
        let now = std::time::Instant::now();
        let mut binding = PackagedBrowserBinding {
            initial_id: Some("original".to_string()),
            replaced: false,
        };
        let mut grace = PackagedExitGrace::default();
        // discovery 失败，没有真实句柄，activation 已退出后原路径降级为 None。
        let process_alive = Some(false).filter(|alive| *alive);
        for seconds in [0, 2, 4, 6, 8] {
            assert!(grace.keep_waiting(
                process_alive,
                binding.owns(Some("replacement")),
                now + std::time::Duration::from_secs(seconds)
            ));
        }
        assert!(!grace.keep_waiting(
            process_alive,
            binding.owns(Some("replacement")),
            now + std::time::Duration::from_secs(10)
        ));
    }

    #[test]
    fn packaged_browser_fallback_without_initial_identity_is_bounded() {
        let now = std::time::Instant::now();
        let mut binding = PackagedBrowserBinding {
            initial_id: None,
            replaced: false,
        };
        let mut grace = PackagedExitGrace::default();
        assert!(grace.keep_waiting(None, binding.owns(Some("unbound")), now));
        assert!(grace.keep_waiting(
            None,
            binding.owns(Some("unbound")),
            now + std::time::Duration::from_secs(2)
        ));
        assert!(!grace.keep_waiting(
            None,
            binding.owns(Some("unbound")),
            now + std::time::Duration::from_secs(10)
        ));
    }

    #[tokio::test]
    async fn packaged_browser_capture_rejects_other_browsers_before_reading_their_identity() {
        for (url, accepted) in [("chrome://newtab", false), ("app://-/index.html", true)] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let recorded = requests.clone();
            let server = tokio::spawn(async move {
                for _ in 0..if accepted { 2 } else { 1 } {
                    let (mut stream, _) = listener.accept().await.unwrap();
                    let mut request = [0; 4096];
                    let count = stream.read(&mut request).await.unwrap();
                    let request = String::from_utf8_lossy(&request[..count]);
                    let path = request.split_whitespace().nth(1).unwrap().to_string();
                    recorded.lock().unwrap().push(path.clone());
                    let body = if path == "/json/version" {
                        serde_json::json!({ "Browser":"Chrome/fixture", "webSocketDebuggerUrl":format!("ws://127.0.0.1:{port}/devtools/browser/fixture-browser") })
                    } else {
                        serde_json::json!([{ "id":"page", "type":"page", "title":"fixture", "url":url,
                            "webSocketDebuggerUrl":format!("ws://127.0.0.1:{port}/devtools/page/fixture-page") }])
                    }.to_string();
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    stream.write_all(response.as_bytes()).await.unwrap();
                }
            });
            let identity = validated_codex_browser_id(port).await;
            server.await.unwrap();
            assert_eq!(identity.as_deref(), accepted.then_some("fixture-browser"));
            assert_eq!(
                requests.lock().unwrap().as_slice(),
                if accepted {
                    &["/json", "/json/version"][..]
                } else {
                    &["/json"][..]
                }
            );
        }
    }

    #[test]
    fn packaged_browser_fallback_after_discovery_error_keeps_only_same_initial_browser() {
        let now = std::time::Instant::now();
        let mut binding = PackagedBrowserBinding {
            initial_id: Some("original".to_string()),
            replaced: false,
        };
        let mut grace = PackagedExitGrace::default();
        let process_alive = Some(false).filter(|alive| *alive);
        for seconds in [0, 10, 60, 3600] {
            assert!(grace.keep_waiting(
                process_alive,
                binding.owns(Some("original")),
                now + std::time::Duration::from_secs(seconds)
            ));
        }
        assert!(!binding.owns(None));
        assert!(binding.owns(Some("original")));
        assert!(!binding.owns(Some("replacement")));
        assert!(
            !binding.owns(Some("original")),
            "实例替换后不能重新绑定旧 ID"
        );
    }

    #[test]
    fn packaged_context_ready_timeout_gives_full_budget_when_host_confirmed_port() {
        // 宿主确认端口可连接（PORT_READY=1）时不扣激活耗时且给足 60 秒渲染宽限：
        // CDP 页面就绪与 TCP 可连接是不同判据，慢机冷启动可能超过 30 秒（issue #3559）。
        let timeout = packaged_context_ready_timeout(
            PACKAGED_CONTEXT_READY_TIMEOUT - std::time::Duration::from_secs(1),
            Some(true),
            None,
        );
        assert_eq!(timeout, PACKAGED_CONTEXT_READY_PORT_CONFIRMED_TIMEOUT);

        let long_host_wait = packaged_context_ready_timeout(
            PACKAGED_CONTEXT_READY_TIMEOUT + std::time::Duration::from_secs(30),
            Some(true),
            None,
        );
        assert_eq!(long_host_wait, PACKAGED_CONTEXT_READY_PORT_CONFIRMED_TIMEOUT);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn packaged_cdp_wait_recovers_missing_host_report_and_tracks_verified_listener() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let mut requests = 0;
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                // 完整读掉请求头，避免 Windows 在仍有未读数据时关闭套接字造成连接重置。
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    assert!(request.len() < 4096);
                    request.push(socket.read_u8().await.unwrap());
                }
                requests += 1;
                let mut targets = serde_json::json!([{"type":"worker", "id":"w", "url":""}]);
                if requests > 1 {
                    targets.as_array_mut().unwrap().push(serde_json::json!({
                        "type":"page", "id":"p", "title":"当前会话", "url":"app://-/index.html?hostId=local",
                        "webSocketDebuggerUrl":format!("ws://127.0.0.1:{port}/devtools/page/p"),
                    }));
                }
                let body = targets.to_string();
                let response = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        });
        let activation = crate::packaged_launch::PackageContextActivation {
            elapsed_ms: 20_000,
            ..Default::default()
        };
        let executable = std::env::current_exe().unwrap();
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            wait_for_packaged_main_cdp(port, &executable, &activation, Some("91")),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(result.listener_confirmed_before_wait && result.ready);
        assert_eq!(result.timeout.as_secs(), 91);
        assert!(result.probe_after_timeout.is_none());
        assert_eq!(result.process.unwrap().process_id, std::process::id());
        let other = executable.with_file_name("not-the-listener.exe");
        let foreign = wait_for_packaged_main_cdp(port, &other, &activation, Some("91")).await.unwrap();
        assert_eq!(foreign.timeout.as_secs(), 15);
        assert!(foreign.process.is_none());
        server.abort();
    }

    #[test]
    fn packaged_cdp_wait_override_is_bounded_and_requires_host_confirmation() {
        use std::time::Duration;
        let elapsed = Duration::from_secs(5);
        for (value, expected) in [("invalid", 60), ("0", 60), (" 95 ", 95), ("9999", 120)] {
            assert_eq!(
                packaged_context_ready_timeout(elapsed, Some(true), Some(value)),
                Duration::from_secs(expected),
            );
            for host in [None, Some(false)] {
                assert_eq!(
                    packaged_context_ready_timeout(elapsed, host, Some(value)),
                    Duration::from_secs(25),
                );
            }
        }
    }

    #[test]
    fn packaged_cdp_recovery_rejects_non_main_targets_and_redacts_details() {
        let targets: Vec<_> = [
            ("worker", "app://-/index.html", 9229),
            ("page", "https://chatgpt.com/c/private-thread", 9229),
            ("page", "data:text/html,private-content", 9229),
            ("page", "app://-/index.html?initialRoute=/avatar-overlay", 9229),
            ("page", "app://-/index.html?initialRoute=/chatgpt/quick-chat", 9229),
            ("page", "app://-/index.html?private-query#private-fragment", 9230),
            ("private-type", "private-invalid-url", 9229),
        ]
        .into_iter()
        .map(|(kind, url, port)| crate::cdp::CdpTarget {
            id: "private-id".into(),
            target_type: kind.into(),
            title: "ChatGPT".into(),
            url: url.into(),
            web_socket_debugger_url: Some(format!("ws://127.0.0.1:{port}/devtools/page/private-id")),
        })
        .collect();
        let (ready, summary) = packaged_context_cdp_probe_outcome(&targets, 9229);
        assert!(!ready);
        assert_eq!(summary["matched"], false);
        assert_eq!(summary["targets"][3]["kind"], "avatar-overlay");
        let text = summary.to_string();
        assert!(!text.contains("private") && !text.contains("ChatGPT") && !text.contains("ws://"));
    }

    #[test]
    fn packaged_context_cdp_probe_recovers_when_injectable_target_is_present() {
        let targets = vec![crate::cdp::CdpTarget {
            id: "main".to_string(),
            target_type: "page".to_string(),
            title: "ChatGPT".to_string(),
            url: "app://-/index.html?hostId=local".to_string(),
            web_socket_debugger_url: Some("ws://127.0.0.1:9229/devtools/page/main".to_string()),
        }];
        let (recovered, summary) = packaged_context_cdp_probe_outcome(&targets, 9229);
        assert!(recovered);
        assert_eq!(summary["matched"], true);
        assert_eq!(summary["targets"][0]["has_query"], true);
    }

    #[test]
    fn packaged_context_ready_timeout_still_subtracts_without_host_confirmation() {
        let timeout = packaged_context_ready_timeout(
            std::time::Duration::from_secs(20), Some(false), Some("120"),
        );
        assert_eq!(timeout, std::time::Duration::from_secs(15));

        let unknown = packaged_context_ready_timeout(std::time::Duration::from_secs(20), None, None);
        assert_eq!(unknown, std::time::Duration::from_secs(15));
    }

    #[test]
    fn degraded_packaged_launch_keeps_its_captured_browser_after_activation_grace_expires() {
        let now = std::time::Instant::now();
        let mut binding = PackagedBrowserBinding {
            initial_id: Some("captured-degraded-browser".to_string()),
            replaced: false,
        };
        let mut grace = PackagedExitGrace::default();
        for seconds in [0, 10, 30, 60, 3600] {
            let elapsed = std::time::Duration::from_secs(seconds);
            let activation_alive =
                Some(false).filter(|alive| activation_process_is_startup_evidence(*alive, elapsed));
            assert!(grace.keep_waiting(
                activation_alive,
                binding.owns(Some("captured-degraded-browser")),
                now + elapsed,
            ));
        }
        assert_eq!(grace.missed_probes, 0);
    }

    #[test]
    fn packaged_tracked_process_remains_authoritative_when_browser_probe_fails() {
        let now = std::time::Instant::now();
        let mut binding = PackagedBrowserBinding {
            initial_id: Some("original".to_string()),
            replaced: false,
        };
        let mut grace = PackagedExitGrace::default();
        assert!(grace.keep_waiting(Some(true), binding.owns(None), now));
        assert!(grace.keep_waiting(Some(true), binding.owns(Some("replacement")), now));
        assert!(grace.keep_waiting(
            Some(true),
            false,
            now + std::time::Duration::from_secs(3600)
        ));
    }

    #[test]
    fn terminal_status_preserves_run_identity_and_clears_in_progress_phase() {
        let temp = tempfile::tempdir().unwrap();
        let store = StatusStore::new(temp.path().join("status.json"));
        store
            .save_latest(&LaunchStatus {
                status: "running".to_string(),
                started_at_ms: 10,
                phase: Some("ready".to_string()),
                debug_port: Some(9229),
                ..LaunchStatus::default()
            })
            .unwrap();
        save_terminal_launch_status(&store, 10, "stopped", None, "Codex exited").unwrap();
        let status = store.load_latest().unwrap().unwrap();
        assert_eq!(status.status, "stopped");
        assert_eq!(status.message, "Codex exited");
        assert_eq!(status.started_at_ms, 10);
        assert_eq!(status.debug_port, Some(9229));
        assert_eq!(status.phase, None);
    }

    #[test]
    fn old_launcher_terminal_status_cannot_overwrite_new_restart_request() {
        let temp = tempfile::tempdir().unwrap();
        let store = StatusStore::new(temp.path().join("status.json"));
        let next_request = LaunchStatus {
            status: "starting".to_string(),
            started_at_ms: 20,
            ..LaunchStatus::default()
        };
        store.save_latest(&next_request).unwrap();
        save_terminal_launch_status(&store, 10, "stopped", None, "old process exited").unwrap();
        assert_eq!(store.load_latest().unwrap(), Some(next_request));
    }

    #[test]
    fn terminal_status_records_updated_handover_phase_and_preserves_user_stopped() {
        let temp = tempfile::tempdir().unwrap();
        let store = StatusStore::new(temp.path().join("status.json"));
        store
            .save_latest(&LaunchStatus {
                status: "running".to_string(),
                started_at_ms: 10,
                phase: Some("ready".to_string()),
                debug_port: Some(9229),
                ..LaunchStatus::default()
            })
            .unwrap();
        save_terminal_launch_status(
            &store,
            10,
            "stopped",
            Some(UPDATED_HANDOVER_PHASE),
            "Codex updated",
        )
        .unwrap();
        let handed_over = store.load_latest().unwrap().unwrap();
        assert_eq!(handed_over.status, "stopped");
        assert_eq!(handed_over.phase.as_deref(), Some(UPDATED_HANDOVER_PHASE));

        // 管理器标记 user_stopped 后，旧 launcher 写终态不得覆盖掉 user_stopped。
        store
            .save_latest(&LaunchStatus {
                status: "stopped".to_string(),
                started_at_ms: 10,
                phase: Some("user_stopped".to_string()),
                message: "Codex 已停止。".to_string(),
                ..LaunchStatus::default()
            })
            .unwrap();
        save_terminal_launch_status(&store, 10, "stopped", None, "Codex exited").unwrap();
        let user_stopped = store.load_latest().unwrap().unwrap();
        assert_eq!(user_stopped.phase.as_deref(), Some("user_stopped"));
    }

    #[test]
    fn classify_codex_exit_requires_zero_exit_code_and_replacement_process() {
        assert_eq!(classify_codex_exit(Some(0), true), CodexExitKind::UpdatedHandover);
        assert_eq!(classify_codex_exit(Some(0), false), CodexExitKind::Stopped);
        assert_eq!(classify_codex_exit(Some(1), true), CodexExitKind::Stopped);
        assert_eq!(
            classify_codex_exit(Some(0xC000_0005), true),
            CodexExitKind::Stopped
        );
        assert_eq!(classify_codex_exit(None, true), CodexExitKind::Stopped);
    }

    #[test]
    fn bridge_health_failures_reinject_only_after_consecutive_unhealthy_results() {
        let mut failures = 0;
        assert!(!should_reinject_after_health_result(
            Some(false),
            false,
            &mut failures
        ));
        assert_eq!(failures, 1);
        assert!(should_reinject_after_health_result(
            Some(false),
            false,
            &mut failures
        ));
        assert_eq!(failures, BRIDGE_HEALTH_FAILURE_THRESHOLD);
        assert!(!should_reinject_after_health_result(
            Some(true),
            false,
            &mut failures
        ));
        assert_eq!(failures, 0);

        failures = 1;
        assert!(!should_reinject_after_health_result(
            None,
            false,
            &mut failures
        ));
        assert_eq!(failures, 0);
        assert!(should_reinject_after_health_result(
            Some(false),
            true,
            &mut failures
        ));
    }

    #[test]
    fn reinject_backoff_delay_doubles_and_caps() {
        assert_eq!(
            reinject_backoff_delay(0),
            std::time::Duration::from_secs(10)
        );
        assert_eq!(
            reinject_backoff_delay(1),
            std::time::Duration::from_secs(20)
        );
        assert_eq!(
            reinject_backoff_delay(2),
            std::time::Duration::from_secs(40)
        );
        assert_eq!(
            reinject_backoff_delay(4),
            std::time::Duration::from_secs(160)
        );
        assert_eq!(
            reinject_backoff_delay(5),
            std::time::Duration::from_secs(300)
        );
        assert_eq!(
            reinject_backoff_delay(32),
            std::time::Duration::from_secs(300)
        );
    }

    #[test]
    fn reinject_backoff_blocks_until_deadline_and_resets_on_recovery() {
        let now = std::time::Instant::now();
        let mut backoff = BridgeReinjectBackoff::default();
        assert!(backoff.ready(now), "首次重注入应立即允许");

        backoff.record_attempt(now);
        assert_eq!(backoff.consecutive_attempts, 1);
        assert!(!backoff.ready(now), "重注入后应进入退避窗口");
        assert!(backoff.ready(now + reinject_backoff_delay(0)));

        backoff.record_attempt(now + reinject_backoff_delay(0));
        assert_eq!(backoff.consecutive_attempts, 2);
        assert!(!backoff.ready(now + reinject_backoff_delay(0)));
        assert!(backoff.ready(now + reinject_backoff_delay(0) + reinject_backoff_delay(1)));

        backoff.reset();
        assert_eq!(backoff.consecutive_attempts, 0);
        assert!(backoff.ready(now), "健康恢复后应立即允许重注入");
    }

    #[test]
    fn reinject_backoff_resets_only_after_sustained_health() {
        let now = std::time::Instant::now();
        let reset_after = std::time::Duration::from_secs(BRIDGE_REINJECT_BACKOFF_RESET_AFTER_SECS);
        let mut backoff = BridgeReinjectBackoff::default();

        backoff.record_attempt(now);
        backoff.observe_healthy(now + std::time::Duration::from_secs(1));
        assert_eq!(
            backoff.consecutive_attempts, 1,
            "注入后立刻健康不应清零退避，否则退避永远停在第一档"
        );

        backoff.observe_healthy(now + std::time::Duration::from_secs(30));
        assert_eq!(backoff.consecutive_attempts, 1, "未满阈值不应清零");

        // 中途出现一次不健康，重新计时。
        backoff.observe_unhealthy();
        let restart = now + std::time::Duration::from_secs(40);
        backoff.observe_healthy(restart);
        backoff.observe_healthy(now + std::time::Duration::from_secs(1) + reset_after);
        assert_eq!(
            backoff.consecutive_attempts, 1,
            "不健康之后必须从新起点重新计时"
        );

        backoff.observe_healthy(restart + reset_after);
        assert_eq!(backoff.consecutive_attempts, 0, "持续健康满阈值后应清零");
        assert!(backoff.healthy_since.is_none());
        assert!(backoff.ready(restart + reset_after));
    }

    #[test]
    fn helper_bind_retry_covers_fixed_proxy_ports_and_macos_restarts() {
        assert_eq!(
            helper_bind_retry_timeout_ms(true, false),
            PROTOCOL_PROXY_BIND_RETRY_TIMEOUT_MS
        );
        assert_eq!(
            helper_bind_retry_timeout_ms(false, true),
            HELPER_BIND_RETRY_TIMEOUT_MS
        );
        assert_eq!(helper_bind_retry_timeout_ms(false, false), 0);
        assert_eq!(
            helper_bind_retry_timeout_ms(true, true),
            PROTOCOL_PROXY_BIND_RETRY_TIMEOUT_MS
        );
    }

    #[test]
    fn fixed_helper_port_is_required_only_when_protocol_proxy_is_used() {
        assert_eq!(
            required_fixed_helper_port(&BackendSettings::default()),
            None
        );

        let official_mix = BackendSettings {
            active_relay_id: "official-mix".to_string(),
            relay_profiles: vec![crate::settings::RelayProfile {
                id: "official-mix".to_string(),
                relay_mode: crate::settings::RelayMode::Official,
                official_mix_api_key: true,
                protocol: crate::settings::RelayProtocol::Responses,
                ..crate::settings::RelayProfile::default()
            }],
            ..BackendSettings::default()
        };
        assert_eq!(
            required_fixed_helper_port(&official_mix),
            Some(crate::protocol_proxy::protocol_proxy_port())
        );
    }

    #[test]
    fn fixed_port_wait_retries_transient_forbidden_and_stops_on_other_errors() {
        let temp = tempfile::tempdir().unwrap();
        let log_path = temp.path().join("diagnostic.log");
        crate::diagnostic_log::set_diagnostic_log_path_for_tests(Some(log_path));
        struct RestoreLog;
        impl Drop for RestoreLog {
            fn drop(&mut self) {
                crate::diagnostic_log::set_diagnostic_log_path_for_tests(None);
            }
        }
        let _restore = RestoreLog;

        let forbidden_attempts = std::cell::Cell::new(0u32);
        let sleeps = std::cell::Cell::new(0u32);
        wait_for_fixed_helper_port(
            57321,
            400,
            200,
            |_| {
                let attempt = forbidden_attempts.get();
                forbidden_attempts.set(attempt + 1);
                if attempt < 2 {
                    Err(std::io::Error::from_raw_os_error(10013))
                } else {
                    Ok(())
                }
            },
            |_| sleeps.set(sleeps.get() + 1),
        )
        .unwrap();
        assert_eq!(forbidden_attempts.get(), 3);
        assert_eq!(sleeps.get(), 2);

        let probes = std::cell::Cell::new(0u32);
        let other_sleeps = std::cell::Cell::new(0u32);
        let error = wait_for_fixed_helper_port(
            57321,
            10_000,
            200,
            |_| {
                probes.set(probes.get() + 1);
                Err(std::io::Error::other("simulated unrelated failure"))
            },
            |_| other_sleeps.set(other_sleeps.get() + 1),
        )
        .unwrap_err();
        let message = format!("{error:#}");
        assert_eq!(probes.get(), 1);
        assert_eq!(other_sleeps.get(), 0);
        assert!(message.contains("simulated unrelated failure"), "{message}");
        assert!(!message.contains("被其他进程占用"), "{message}");
        assert!(!message.contains("被 Windows 保留"), "{message}");

        let permanent_probes = std::cell::Cell::new(0u32);
        let permanent_sleeps = std::cell::Cell::new(0u32);
        let error = wait_for_fixed_helper_port(
            57321,
            400,
            200,
            |_| {
                permanent_probes.set(permanent_probes.get() + 1);
                Err(std::io::Error::from_raw_os_error(10013))
            },
            |_| permanent_sleeps.set(permanent_sleeps.get() + 1),
        )
        .unwrap_err();
        let message = format!("{error:#}");
        assert_eq!(permanent_probes.get(), 3);
        assert_eq!(permanent_sleeps.get(), 2);
        assert!(message.contains("os error 10013"), "{message}");
        assert!(!message.contains("被其他进程占用"), "{message}");
        if cfg!(windows) {
            assert!(message.contains("被 Windows 保留"), "{message}");
        }
    }

    #[tokio::test]
    async fn bridge_reinjector_prefers_launcher_callback() {
        let launcher_calls = Arc::new(AtomicUsize::new(0));
        let default_calls = Arc::new(AtomicUsize::new(0));

        run_bridge_reinjector(
            Some(counted_reinjector(launcher_calls.clone())),
            counted_reinjector(default_calls.clone()),
        )
        .await
        .unwrap();

        assert_eq!(launcher_calls.load(Ordering::SeqCst), 1);
        assert_eq!(default_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn bridge_reinjector_falls_back_to_core_callback() {
        let default_calls = Arc::new(AtomicUsize::new(0));

        run_bridge_reinjector(None, counted_reinjector(default_calls.clone()))
            .await
            .unwrap();

        assert_eq!(default_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn http_body_framing_rejects_ambiguous_or_unsupported_headers() {
        let conflict = http_body_framing(
            b"POST / HTTP/1.1\r\nContent-Length: 4\r\nTransfer-Encoding: chunked",
        )
        .unwrap_err();
        assert_eq!(conflict.status(), "400 Bad Request");

        let unsupported =
            http_body_framing(b"POST / HTTP/1.1\r\nTransfer-Encoding: gzip").unwrap_err();
        assert_eq!(unsupported.status(), "400 Bad Request");

        let multiple = http_body_framing(
            b"POST / HTTP/1.1\r\nTransfer-Encoding: gzip\r\nTransfer-Encoding: chunked",
        )
        .unwrap_err();
        assert_eq!(multiple.status(), "400 Bad Request");
    }

    /// 测试用的小上限，避免为了验证边界在测试里真的分配/扫描 128 MiB。
    const TEST_HTTP_BODY_BYTES: usize = 4 * 1024;

    #[test]
    fn chunked_decoder_accepts_exact_body_limit_and_rejects_one_byte_more() {
        let mut exact = format!("{:X}\r\n", TEST_HTTP_BODY_BYTES).into_bytes();
        exact.resize(exact.len() + TEST_HTTP_BODY_BYTES, b'a');
        exact.extend_from_slice(b"\r\n0\r\n\r\n");
        let mut scan = ChunkedScanState::default();
        assert!(matches!(
            scan.advance_with_limit(&mut exact, TEST_HTTP_BODY_BYTES).unwrap(),
            ChunkedBodyScan::Complete
        ));
        assert_eq!(scan.decoded_len, TEST_HTTP_BODY_BYTES);
        assert!(exact[..scan.decoded_len].iter().all(|&byte| byte == b'a'));

        let mut oversized = format!("{:X}\r\n", TEST_HTTP_BODY_BYTES + 1).into_bytes();
        let error = ChunkedScanState::default()
            .advance_with_limit(&mut oversized, TEST_HTTP_BODY_BYTES)
            .unwrap_err();
        assert_eq!(error.status(), "413 Payload Too Large");
    }

    #[test]
    fn chunked_decoder_handles_extensions_trailers_and_every_partial_prefix() {
        let encoded = b"3;name=value\r\n\x00\x80\xff\r\n2\r\nAB\r\n0\r\nX-Trace: yes\r\n\r\n";
        for prefix_len in 0..encoded.len() {
            assert!(matches!(
                scan_chunked_body(&encoded[..prefix_len]).unwrap(),
                ChunkedBodyScan::Incomplete
            ));
        }

        assert!(matches!(
            scan_chunked_body(encoded).unwrap(),
            ChunkedBodyScan::Complete
        ));
        // 同一缓冲逐字节到达。横跨 chunk 的二进制、扩展、尾部字段及多读字节都不能混入结果。
        let header = b"HEAD\r\n\r\n";
        let mut data = Vec::with_capacity(header.len() + encoded.len() + 4);
        let base = data.as_ptr();
        data.extend_from_slice(header);
        let mut scan = ChunkedScanState::default();
        for (pos, &byte) in encoded.iter().enumerate() {
            data.push(byte);
            let progress = scan.advance_with_limit(&mut data[header.len()..], 5).unwrap();
            assert_eq!(matches!(progress, ChunkedBodyScan::Complete), pos + 1 == encoded.len());
        }
        assert_eq!(&data[..header.len()], header);
        data.extend_from_slice(b"NEXT");
        let decoded = content_length_body_with_limit(data, header.len(), scan.decoded_len, 5).unwrap();
        assert_eq!(decoded.as_ptr(), base);
        assert_eq!(decoded, [0x00, 0x80, 0xff, b'A', b'B']);
    }

    #[test]
    fn chunked_decoder_rejects_oversized_size_lines_and_trailers() {
        let oversized_size_line = vec![b'f'; MAX_HTTP_HEADER_BYTES + 1];
        let error = scan_chunked_body(&oversized_size_line).unwrap_err();
        assert_eq!(error.status(), "400 Bad Request");

        let mut oversized_trailer = b"0\r\nX-Large: ".to_vec();
        oversized_trailer.resize(MAX_HTTP_HEADER_BYTES + 16, b'a');
        let error = scan_chunked_body(&oversized_trailer).unwrap_err();
        assert_eq!(error.status(), "400 Bad Request");
    }

    #[test]
    fn content_length_body_reuses_the_receive_buffer_without_trailing_bytes() {
        let buffer = b"head\r\n\r\nmessageNEXT".to_vec();
        let start = buffer.as_ptr();
        let body = content_length_body_with_limit(buffer, 8, 7, 7).unwrap();
        assert_eq!(body, b"message");
        let text = decode_proxy_body_limited(body, Some("identity"), 7).unwrap();
        assert_eq!(text.as_ptr(), start);
        assert_eq!(text, "message");
        for (offset, len) in [(2, 3), (usize::MAX, 2), (6, 0)] {
            let error = content_length_body_with_limit(vec![0; 4], offset, len, 8).unwrap_err();
            assert_eq!(error.status(), "400 Bad Request");
        }
    }

    #[test]
    fn content_length_body_accepts_exact_limit_and_rejects_one_byte_more() {
        let exact = vec![b'a'; TEST_HTTP_BODY_BYTES];
        assert_eq!(
            content_length_body_with_limit(exact, 0, TEST_HTTP_BODY_BYTES, TEST_HTTP_BODY_BYTES)
                .unwrap()
                .len(),
            TEST_HTTP_BODY_BYTES
        );

        let error =
            content_length_body_with_limit(Vec::new(), 0, TEST_HTTP_BODY_BYTES + 1, TEST_HTTP_BODY_BYTES)
                .unwrap_err();
        assert_eq!(error.status(), "413 Payload Too Large");
    }

    #[test]
    fn http_body_limit_defaults_to_128_mib_and_resolves_env_over_setting() {
        let mib = 1024 * 1024;
        assert_eq!(DEFAULT_HTTP_BODY_BYTES, 128 * mib);
        assert_eq!(MIN_HTTP_BODY_BYTES, 32 * mib);
        assert_eq!(MAX_HTTP_BODY_BYTES, 512 * mib);
        assert_eq!(
            resolve_http_body_bytes(None, DEFAULT_HTTP_BODY_BYTES),
            128 * mib
        );

        // 设置值生效；越界值夹取到 32~512 MiB。
        assert_eq!(resolve_http_body_bytes(None, 256 * mib), 256 * mib);
        assert_eq!(resolve_http_body_bytes(None, 8 * mib), 32 * mib);
        assert_eq!(resolve_http_body_bytes(None, 4096 * mib), 512 * mib);

        // 环境变量优先于设置；低于下限或非法值忽略，高于上限夹取。
        assert_eq!(resolve_http_body_bytes(Some(" 402653184 "), 64 * mib), 384 * mib);
        assert_eq!(resolve_http_body_bytes(Some("1048576"), 64 * mib), 64 * mib);
        assert_eq!(resolve_http_body_bytes(Some("not-a-number"), 64 * mib), 64 * mib);
        assert_eq!(resolve_http_body_bytes(Some("1073741824"), 64 * mib), 512 * mib);
    }

    #[test]
    fn http_body_limits_allow_double_encoded_body_and_cap_at_512_mib() {
        let mib = 1024 * 1024;
        let limits = http_body_limits_from(128 * mib);
        assert_eq!(limits.decoded, 128 * mib);
        assert_eq!(limits.encoded, 256 * mib);

        let limits = http_body_limits_from(MAX_HTTP_BODY_BYTES);
        assert_eq!(limits.decoded, MAX_HTTP_BODY_BYTES);
        assert_eq!(limits.encoded, MAX_HTTP_BODY_BYTES);

        // 低于下限的输入按 32 MiB 处理，避免配置错误把上限缩到不可用。
        assert_eq!(http_body_limits_from(1).decoded, 32 * mib);
    }

    #[tokio::test]
    async fn read_http_request_uses_injected_limit_instead_of_global_default() {
        let limits = HttpBodyLimits {
            decoded: TEST_HTTP_BODY_BYTES,
            encoded: TEST_HTTP_BODY_BYTES * 2,
        };

        // 超过注入上限：只发请求头，服务端必须在读正文前拒绝。
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let client = tokio::spawn(async move {
            let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
            stream
                .write_all(
                    format!(
                        "POST /v1/responses HTTP/1.1\r\nContent-Length: {}\r\n\r\n",
                        TEST_HTTP_BODY_BYTES + 1
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        });
        let (mut server, _) = listener.accept().await.unwrap();
        let error = read_http_request_with_limits(&mut server, limits)
            .await
            .err()
            .expect("oversized body should be rejected");
        assert_eq!(error.status(), "413 Payload Too Large");
        client.await.unwrap();

        // 正好等于注入上限：正常读入正文。
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let payload = "a".repeat(TEST_HTTP_BODY_BYTES);
        let request_text = format!(
            "POST /v1/responses HTTP/1.1\r\nContent-Length: {}\r\n\r\n{}",
            TEST_HTTP_BODY_BYTES, payload
        );
        let client = tokio::spawn(async move {
            let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
            stream.write_all(request_text.as_bytes()).await.unwrap();
        });
        let (mut server, _) = listener.accept().await.unwrap();
        let request = read_http_request_with_limits(&mut server, limits)
            .await
            .unwrap();
        assert_eq!(request.body.len(), TEST_HTTP_BODY_BYTES);
        client.await.unwrap();
    }

    #[tokio::test]
    async fn helper_returns_400_for_ambiguous_body_framing() {
        let response = send_raw_helper_request(
            b"POST /v1/audio/transcriptions HTTP/1.1\r\nContent-Type: multipart/form-data; boundary=x\r\nContent-Length: 4\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n",
        )
        .await;

        assert!(String::from_utf8_lossy(&response).starts_with("HTTP/1.1 400 Bad Request"));
    }

    #[tokio::test]
    async fn helper_accepts_expect_continue_without_waiting_for_body_and_preserves_limits() {
        for (framing, encoded) in [
            ("Content-Length: 2", "{}"),
            ("Transfer-Encoding: chunked", "2\r\n{}\r\n0\r\n\r\n"),
        ] {
            let listener = tokio::net::TcpListener::bind(("127.0.0.1",0)).await.unwrap();
            let address = listener.local_addr().unwrap();
            let client = tokio::spawn(async move {
                let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
                let header = format!("POST /v1/responses HTTP/1.1\r\n{framing}\r\neXpEcT: 100-Continue\r\n\r\n");
                stream.write_all(header.as_bytes()).await.unwrap();
                let mut ack = [0;25];
                tokio::time::timeout(std::time::Duration::from_secs(2),stream.read_exact(&mut ack))
                    .await.expect("代理需在客户端发送正文前确认 100 Continue").unwrap();
                assert_eq!(&ack,b"HTTP/1.1 100 Continue\r\n\r\n");
                stream.write_all(encoded.as_bytes()).await.unwrap();
            });
            let (mut stream, _) = listener.accept().await.unwrap();
            let result = read_http_request(&mut stream).await;
            client.await.unwrap();
            assert_eq!(result.unwrap().body,b"{}");
        }
        let oversized = format!("POST /v1/responses HTTP/1.1\r\nExpect: 100-continue\r\nContent-Length: {}\r\n\r\n", DEFAULT_HTTP_BODY_BYTES+1);
        assert!(send_raw_helper_request(oversized.as_bytes()).await.starts_with(b"HTTP/1.1 413"));
    }

    #[tokio::test]
    async fn helper_connection_task_stays_small_when_requests_overlap() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1",0)).await.unwrap();
        let _client = tokio::net::TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
        let (stream, addr) = listener.accept().await.unwrap();
        let task = handle_helper_connection(stream,Some(addr));
        let bytes = std::mem::size_of_val(&task);
        eprintln!("helper_connection_future_bytes={bytes}");
        assert!(bytes < 16 * 1024, "同一运行时不应内联整个代理任务: {bytes}");
    }

    #[tokio::test]
    async fn helper_returns_413_before_reading_oversized_content_length_body() {
        let request = format!(
            "POST /v1/audio/transcriptions HTTP/1.1\r\nContent-Type: multipart/form-data; boundary=x\r\nContent-Length: {}\r\n\r\n",
            DEFAULT_HTTP_BODY_BYTES + 1
        );
        let response = send_raw_helper_request(request.as_bytes()).await;

        assert!(String::from_utf8_lossy(&response).starts_with("HTTP/1.1 413 Payload Too Large"));
    }

    #[tokio::test]
    async fn helper_returns_400_for_oversized_headers() {
        let mut request = b"GET /backend/status HTTP/1.1\r\nX-Large: ".to_vec();
        request.resize(MAX_HTTP_HEADER_BYTES + 1, b'a');
        request.extend_from_slice(b"\r\n\r\n");
        let response = send_raw_helper_request(&request).await;

        assert!(String::from_utf8_lossy(&response).starts_with("HTTP/1.1 400 Bad Request"));
    }

    #[tokio::test]
    async fn helper_rejects_incomplete_responses_websocket_upgrade() {
        let response = send_raw_helper_request(
            b"GET /v1/responses HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n",
        )
        .await;

        assert!(String::from_utf8_lossy(&response).starts_with("HTTP/1.1 400 Bad Request"));
    }

    #[tokio::test]
    async fn helper_keeps_unknown_image_path_as_not_found() {
        let response = send_raw_helper_request(
            b"POST /v1/images/unknown HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
        )
        .await;

        let response = String::from_utf8_lossy(&response);
        assert!(response.starts_with("HTTP/1.1 404 Not Found"));
        assert!(response.contains("未知后端路径"));
    }

    #[tokio::test]
    async fn helper_proxies_image_generation_upstream_error_response() {
        let _settings_guard = crate::paths::settings_path_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let settings_path = temp.path().join("settings.json");
        let previous_settings_path =
            crate::paths::set_settings_path_for_tests(Some(settings_path.clone()));
        let upstream_listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let upstream_addr = upstream_listener.local_addr().unwrap();
        let settings = serde_json::json!({
            "relayProfiles": [{
                "id": "images",
                "name": "Images",
                "baseUrl": format!("http://{upstream_addr}/v1"),
                "upstreamBaseUrl": format!("http://{upstream_addr}/v1"),
                "apiKey": "sk-test",
                "protocol": "responses",
                "relayMode": "mixedApi"
            }],
            "activeRelayId": "images"
        });
        std::fs::write(settings_path, serde_json::to_vec_pretty(&settings).unwrap()).unwrap();
        let upstream = tokio::spawn(async move {
            let (mut stream, _) = upstream_listener.accept().await.unwrap();
            let request = read_http_request(&mut stream).await.unwrap();
            let body = br#"{"error":{"message":"rate limited"}}"#;
            let response = format!(
                "HTTP/1.1 429 Too Many Requests\r\nContent-Type: application/problem+json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            stream.write_all(response.as_bytes()).await.unwrap();
            stream.write_all(body).await.unwrap();
            request
        });
        let request_body = br#"{"model":"gpt-image-2","prompt":"draw a square"}"#;
        let headers = format!(
            "POST /v1/images/generations HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            request_body.len()
        );
        let mut request = headers.into_bytes();
        request.extend_from_slice(request_body);

        let response = send_raw_helper_request(&request).await;

        let response_text = String::from_utf8_lossy(&response);
        assert!(response_text.starts_with("HTTP/1.1 429 Too Many Requests"));
        assert!(response_text.contains("Content-Type: application/problem+json"));
        assert!(response.ends_with(br#"{"error":{"message":"rate limited"}}"#));
        let upstream_request = upstream.await.unwrap();
        let request_line = String::from_utf8_lossy(&upstream_request.headers);
        assert!(request_line.starts_with("POST /v1/images/generations HTTP/1.1"));
        assert_eq!(upstream_request.body, request_body);
        crate::paths::set_settings_path_for_tests(previous_settings_path);
    }

    #[tokio::test]
    async fn helper_backfills_missing_created_for_direct_image_generation_response() {
        let _settings_guard = crate::paths::settings_path_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let settings_path = temp.path().join("settings.json");
        let previous_settings_path =
            crate::paths::set_settings_path_for_tests(Some(settings_path.clone()));
        let upstream_listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let upstream_addr = upstream_listener.local_addr().unwrap();
        let settings = serde_json::json!({
            "relayProfiles": [{
                "id": "images",
                "name": "Images",
                "baseUrl": format!("http://{upstream_addr}/v1"),
                "upstreamBaseUrl": format!("http://{upstream_addr}/v1"),
                "apiKey": "sk-test",
                "protocol": "responses",
                "relayMode": "mixedApi"
            }],
            "activeRelayId": "images"
        });
        std::fs::write(settings_path, serde_json::to_vec_pretty(&settings).unwrap()).unwrap();
        let upstream = tokio::spawn(async move {
            let (mut stream, _) = upstream_listener.accept().await.unwrap();
            let request = read_http_request(&mut stream).await.unwrap();
            let body = br#"{"data":[{"b64_json":"EEEE"}],"usage":{"total_tokens":3}}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            stream.write_all(response.as_bytes()).await.unwrap();
            stream.write_all(body).await.unwrap();
            request
        });
        let request_body = br#"{"model":"grok-imagine-image","prompt":"draw a cat"}"#;
        let headers = format!(
            "POST /v1/images/generations HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            request_body.len()
        );
        let mut request = headers.into_bytes();
        request.extend_from_slice(request_body);

        let response = send_raw_helper_request(&request).await;
        let _ = upstream.await.unwrap();
        crate::paths::set_settings_path_for_tests(previous_settings_path);

        let response_text = String::from_utf8_lossy(&response);
        assert!(response_text.starts_with("HTTP/1.1 200 OK"), "{response_text}");
        let body_start = response
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .unwrap()
            + 4;
        let parsed: serde_json::Value = serde_json::from_slice(&response[body_start..]).unwrap();
        assert_eq!(parsed["data"][0]["b64_json"], "EEEE");
        assert!(
            parsed["created"].as_u64().is_some_and(|ts| ts > 0),
            "直连代理生图成功响应缺少 created 时应补齐 Unix 秒整数：{parsed}"
        );
    }

    #[test]
    fn protocol_proxy_request_body_decodes_zstd() {
        let body = br#"{"model":"gpt-5.6-sol","input":"probe","stream":false}"#;
        let compressed = zstd::stream::encode_all(std::io::Cursor::new(body), 3).unwrap();

        let decoded = decode_protocol_proxy_request_body(&compressed, Some("zstd")).unwrap();

        assert_eq!(decoded.as_bytes(), body);
        assert!(decode_protocol_proxy_request_body(body, Some("gzip")).is_err());
        // #2900：坏字节换成 U+FFFD 照常解出，不再整单拒绝。
        let mut broken = br#"{"input":"ab"#.to_vec();
        broken.extend_from_slice(&[0xE4, 0x41]);
        broken.extend_from_slice(br#"cd"}"#);
        let text = decode_protocol_proxy_request_body(&broken, None).unwrap();
        assert!(text.contains('\u{FFFD}'), "{text}");
        assert!(serde_json::from_str::<serde_json::Value>(&text).is_ok(), "JSON 结构不受影响：{text}");
    }

    #[tokio::test]
    async fn helper_replaces_chatgpt_auth_when_proxying_zstd_responses_request() {
        let _settings_guard = crate::paths::settings_path_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let settings_path = temp.path().join("settings.json");
        let previous_settings_path =
            crate::paths::set_settings_path_for_tests(Some(settings_path.clone()));
        let upstream_listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let upstream_addr = upstream_listener.local_addr().unwrap();
        let settings = serde_json::json!({
            "relayProfilesEnabled": true,
            "relayProfiles": [{
                "id": "remote-control",
                "name": "Remote Control Relay",
                "baseUrl": format!("http://{upstream_addr}/v1"),
                "upstreamBaseUrl": format!("http://{upstream_addr}/v1"),
                "apiKey": "sk-upstream",
                "protocol": "responses",
                "relayMode": "official",
                "officialMixApiKey": true
            }],
            "activeRelayId": "remote-control"
        });
        std::fs::write(settings_path, serde_json::to_vec_pretty(&settings).unwrap()).unwrap();

        let upstream = tokio::spawn(async move {
            let (mut stream, _) = upstream_listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut buffer = [0_u8; 4096];
            let mut expected_len = None;
            loop {
                let read = stream.read(&mut buffer).await.unwrap();
                assert!(read > 0, "upstream request ended before body completed");
                request.extend_from_slice(&buffer[..read]);
                if expected_len.is_none() {
                    if let Some(header_end) = find_header_end(&request) {
                        let headers = String::from_utf8_lossy(&request[..header_end]);
                        let content_length = header_value_from_headers(&headers, "content-length")
                            .unwrap()
                            .parse::<usize>()
                            .unwrap();
                        expected_len = Some(header_end + 4 + content_length);
                    }
                }
                if expected_len.is_some_and(|length| request.len() >= length) {
                    break;
                }
            }
            let response_body = br#"{"id":"resp_remote","object":"response"}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                response_body.len()
            );
            stream.write_all(response.as_bytes()).await.unwrap();
            stream.write_all(response_body).await.unwrap();
            request
        });

        let body = br#"{"model":"gpt-5.6-sol","input":"probe","stream":false}"#;
        let compressed = zstd::stream::encode_all(std::io::Cursor::new(body), 3).unwrap();
        let helper_listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let helper_addr = helper_listener.local_addr().unwrap();
        let helper = tokio::spawn(async move {
            let (stream, remote_addr) = helper_listener.accept().await.unwrap();
            handle_helper_connection(stream, Some(remote_addr))
                .await
                .unwrap();
        });
        let mut client = tokio::net::TcpStream::connect(helper_addr).await.unwrap();
        let headers = format!(
            "POST /v1/responses HTTP/1.1\r\nHost: {helper_addr}\r\nAuthorization: Bearer chatgpt-secret\r\nSeSsIoN-Id: conversation-123\r\nTHREAD-ID: thread-123\r\nX-OpenCode-Session: opencode-123\r\nCookie: private-cookie\r\nX-Unrelated: private-value\r\nContent-Type: application/json\r\nContent-Encoding: zstd\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            compressed.len()
        );
        client.write_all(headers.as_bytes()).await.unwrap();
        client.write_all(&compressed).await.unwrap();
        let mut response = Vec::new();
        client.read_to_end(&mut response).await.unwrap();
        assert!(String::from_utf8_lossy(&response).starts_with("HTTP/1.1 200 OK"));

        helper.await.unwrap();
        let upstream_request = upstream.await.unwrap();
        let header_end = find_header_end(&upstream_request).unwrap();
        let upstream_headers =
            String::from_utf8_lossy(&upstream_request[..header_end]).to_ascii_lowercase();
        assert!(upstream_headers.starts_with("post /v1/responses http/1.1"));
        assert!(upstream_headers.contains("authorization: bearer sk-upstream"));
        assert!(!upstream_headers.contains("chatgpt-secret"));
        assert!(upstream_headers.contains("session-id: conversation-123"));
        assert!(upstream_headers.contains("thread-id: thread-123"));
        assert!(upstream_headers.contains("x-opencode-session: opencode-123"));
        assert!(!upstream_headers.contains("private-cookie"));
        assert!(!upstream_headers.contains("private-value"));
        let upstream_body: serde_json::Value =
            serde_json::from_slice(&upstream_request[header_end + 4..]).unwrap();
        assert_eq!(upstream_body["model"], "gpt-5.6-sol");
        crate::paths::set_settings_path_for_tests(previous_settings_path);
    }

    #[tokio::test]
    async fn helper_writes_request_log_with_usage_and_trace() {
        let _log_guard = crate::request_log::request_log_test_guard();
        let _settings_guard = crate::paths::settings_path_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let settings_path = temp.path().join("settings.json");
        let log_path = temp.path().join("request-log.jsonl");
        let previous_settings_path =
            crate::paths::set_settings_path_for_tests(Some(settings_path.clone()));
        crate::request_log::set_request_log_path_for_tests(Some(log_path.clone()));

        let upstream_listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let upstream_addr = upstream_listener.local_addr().unwrap();
        let settings = serde_json::json!({
            "relayProfilesEnabled": true,
            "relayProfiles": [{
                "id": "request-log-relay",
                "name": "请求日志供应商",
                "baseUrl": format!("http://{upstream_addr}/v1"),
                "upstreamBaseUrl": format!("http://{upstream_addr}/v1"),
                "apiKey": "sk-upstream",
                "protocol": "responses",
                "relayMode": "pureApi"
            }],
            "activeRelayId": "request-log-relay"
        });
        std::fs::write(settings_path, serde_json::to_vec_pretty(&settings).unwrap()).unwrap();

        let upstream = tokio::spawn(async move {
            let (mut stream, _) = upstream_listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut buffer = [0_u8; 4096];
            let mut expected_len = None;
            loop {
                let read = stream.read(&mut buffer).await.unwrap();
                assert!(read > 0, "upstream request ended before body completed");
                request.extend_from_slice(&buffer[..read]);
                if expected_len.is_none() {
                    if let Some(header_end) = find_header_end(&request) {
                        let headers = String::from_utf8_lossy(&request[..header_end]);
                        let content_length = header_value_from_headers(&headers, "content-length")
                            .unwrap()
                            .parse::<usize>()
                            .unwrap();
                        expected_len = Some(header_end + 4 + content_length);
                    }
                }
                if expected_len.is_some_and(|length| request.len() >= length) {
                    break;
                }
            }
            // open 还在等待响应头时，实际选中的路由就必须已经可见。
            let running = crate::request_log::running_requests().into_iter()
                .find(|entry| entry.relay_id == "request-log-relay")
                .expect("不能等 record_upstream 才发布真实路由");
            assert_eq!(running.relay_name, "请求日志供应商");
            assert_eq!(running.upstream_model, "gpt-6.1-sol");
            assert_eq!(running.wire_api, "responses");
            assert_eq!(running.state.as_deref(), Some("running"));
            assert!(running.first_token_ms.is_none());
            let response_body = br#"{"id":"resp_logged","object":"response","status":"completed","usage":{"input_tokens":120,"output_tokens":30,"input_tokens_details":{"cached_tokens":100}}}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                response_body.len()
            );
            stream.write_all(response.as_bytes()).await.unwrap();
            stream.write_all(response_body).await.unwrap();
            request
        });

        let helper_listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let helper_addr = helper_listener.local_addr().unwrap();
        let helper = tokio::spawn(async move {
            let (stream, remote_addr) = helper_listener.accept().await.unwrap();
            handle_helper_connection(stream, Some(remote_addr))
                .await
                .unwrap();
        });
        let mut client = tokio::net::TcpStream::connect(helper_addr).await.unwrap();
        let body = br#"{"model":"gpt-6.1-sol","input":"probe","stream":false}"#;
        let headers = format!(
            "POST /v1/responses HTTP/1.1\r\nHost: {helper_addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        client.write_all(headers.as_bytes()).await.unwrap();
        client.write_all(body).await.unwrap();
        let mut response = Vec::new();
        client.read_to_end(&mut response).await.unwrap();
        assert!(String::from_utf8_lossy(&response).starts_with("HTTP/1.1 200 OK"));

        helper.await.unwrap();
        upstream.await.unwrap();

        let entries = crate::request_log::read_request_logs_at(&log_path, 10).unwrap();
        assert_eq!(entries.len(), 1, "每次代理请求写一条请求日志");
        let entry = &entries[0];
        assert_eq!(entry.status_code, 200);
        assert!(entry.success);
        assert_eq!(entry.model, "gpt-6.1-sol");
        assert_eq!(entry.upstream_model, "gpt-6.1-sol");
        assert_eq!(entry.relay_name, "请求日志供应商");
        assert_eq!(entry.attempts, 1);
        assert_eq!(entry.auto_retries, 0);
        assert_eq!(
            entry.first_token_ms,
            Some(entry.duration_ms),
            "非流式请求用总耗时作为首字耗时"
        );
        let usage = entry.usage.as_ref().expect("usage");
        assert_eq!(usage.input_tokens, 120);
        assert_eq!(usage.output_tokens, 30);
        assert_eq!(usage.cached_tokens, 100);
        assert_eq!(entry.cache_hit_ratio, Some(100.0 / 120.0));
        assert_eq!(entry.final_response_id.as_deref(), Some("resp_logged"));
        assert_eq!(entry.final_response_evidence.as_deref(), Some("final-response-v1"));

        crate::request_log::set_request_log_path_for_tests(None);
        crate::paths::set_settings_path_for_tests(previous_settings_path);
    }

    #[tokio::test]
    async fn helper_buffered_mode_retries_overload_and_hides_error() {
        let _log_guard = crate::request_log::request_log_test_guard();
        let _settings_guard = crate::paths::settings_path_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let settings_path = temp.path().join("settings.json");
        let log_path = temp.path().join("request-log.jsonl");
        let previous_settings_path =
            crate::paths::set_settings_path_for_tests(Some(settings_path.clone()));
        crate::request_log::set_request_log_path_for_tests(Some(log_path.clone()));

        let upstream_listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let upstream_addr = upstream_listener.local_addr().unwrap();
        let settings = serde_json::json!({
            "relayProfilesEnabled": true,
            "relayProfiles": [{
                "id": "buffered-overload-relay",
                "name": "缓冲重试供应商",
                "baseUrl": format!("http://{upstream_addr}/v1"),
                "upstreamBaseUrl": format!("http://{upstream_addr}/v1"),
                "apiKey": "sk-upstream",
                "protocol": "responses",
                "relayMode": "pureApi"
            }],
            "activeRelayId": "buffered-overload-relay",
            "protocolProxyAutoRetry": true,
            "protocolProxyAutoRetryMode": "buffered",
            "protocolProxyAutoRetryMaxAttempts": 2,
            "protocolProxyAutoRetryIntervalSeconds": 0
        });
        std::fs::write(settings_path, serde_json::to_vec_pretty(&settings).unwrap()).unwrap();

        let upstream = tokio::spawn(async move {
            let overloaded = concat!(
                "event: response.created\n",
                "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_bad\",\"status\":\"in_progress\"}}\n\n",
                "event: error\n",
                "data: {\"type\":\"error\",\"error\":{\"code\":\"server_is_overloaded\",\"message\":\"Our servers are currently overloaded. Please try again later.\"}}\n\n",
            );
            let ok = concat!(
                "event: response.created\n",
                "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_ok\",\"status\":\"in_progress\"}}\n\n",
                "event: response.output_text.delta\n",
                "data: {\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}\n\n",
                "event: response.completed\n",
                "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_ok\",\"status\":\"completed\",\"usage\":{\"input_tokens\":12,\"output_tokens\":3,\"input_tokens_details\":{\"cached_tokens\":0}}}}\n\n",
            );
            for body in [overloaded, ok] {
                let (mut stream, _) = upstream_listener.accept().await.unwrap();
                let mut request = Vec::new();
                let mut buffer = [0_u8; 4096];
                let mut expected_len = None;
                loop {
                    let read = stream.read(&mut buffer).await.unwrap();
                    assert!(read > 0);
                    request.extend_from_slice(&buffer[..read]);
                    if expected_len.is_none() {
                        if let Some(header_end) = find_header_end(&request) {
                            let headers = String::from_utf8_lossy(&request[..header_end]);
                            let content_length = header_value_from_headers(&headers, "content-length")
                                .unwrap()
                                .parse::<usize>()
                                .unwrap();
                            expected_len = Some(header_end + 4 + content_length);
                        }
                    }
                    if expected_len.is_some_and(|length| request.len() >= length) {
                        break;
                    }
                }
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                stream.write_all(response.as_bytes()).await.unwrap();
                stream.write_all(body.as_bytes()).await.unwrap();
            }
        });

        let helper_listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let helper_addr = helper_listener.local_addr().unwrap();
        let helper = tokio::spawn(async move {
            let (stream, remote_addr) = helper_listener.accept().await.unwrap();
            handle_helper_connection(stream, Some(remote_addr))
                .await
                .unwrap();
        });
        let mut client = tokio::net::TcpStream::connect(helper_addr).await.unwrap();
        let body = br#"{"model":"gpt-6.1-sol","input":"probe","stream":true}"#;
        let headers = format!(
            "POST /v1/responses HTTP/1.1\r\nHost: {helper_addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        client.write_all(headers.as_bytes()).await.unwrap();
        client.write_all(body).await.unwrap();
        let mut response = Vec::new();
        client.read_to_end(&mut response).await.unwrap();
        helper.await.unwrap();
        upstream.await.unwrap();

        let text = String::from_utf8_lossy(&response);
        assert!(text.contains("resp_ok"), "{text}");
        assert!(!text.contains("server_is_overloaded"), "buffered 模式不应把过载错误交给客户端");
        let entries = crate::request_log::read_request_logs_at(&log_path, 10).unwrap();
        assert_eq!(entries.len(), 1);
        assert!(entries[0].success);
        assert_eq!(entries[0].attempts, 2);
        assert_eq!(entries[0].auto_retries, 1);
        assert_eq!(entries[0].usage.as_ref().map(|u| u.input_tokens), Some(12));
        assert_eq!(entries[0].final_response_id.as_deref(), Some("resp_ok"));
        assert_eq!(entries[0].final_response_evidence.as_deref(), Some("final-response-v1"));

        crate::request_log::set_request_log_path_for_tests(None);
        crate::paths::set_settings_path_for_tests(previous_settings_path);
    }

    #[tokio::test]
    async fn helper_records_upstream_stream_error_detail_in_request_log() {
        let _log_guard = crate::request_log::request_log_test_guard();
        let _settings_guard = crate::paths::settings_path_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let settings_path = temp.path().join("settings.json");
        let log_path = temp.path().join("request-log.jsonl");
        let previous_settings_path =
            crate::paths::set_settings_path_for_tests(Some(settings_path.clone()));
        crate::request_log::set_request_log_path_for_tests(Some(log_path.clone()));

        let upstream_listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let upstream_addr = upstream_listener.local_addr().unwrap();
        let settings = serde_json::json!({
            "relayProfilesEnabled": true,
            "relayProfiles": [{
                "id": "stream-error-relay",
                "name": "流错误供应商",
                "baseUrl": format!("http://{upstream_addr}/v1"),
                "upstreamBaseUrl": format!("http://{upstream_addr}/v1"),
                "apiKey": "sk-upstream",
                "protocol": "responses",
                "relayMode": "pureApi"
            }],
            "activeRelayId": "stream-error-relay"
        });
        std::fs::write(settings_path, serde_json::to_vec_pretty(&settings).unwrap()).unwrap();

        let upstream = tokio::spawn(async move {
            let (mut stream, _) = upstream_listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut buffer = [0_u8; 4096];
            let mut expected_len = None;
            loop {
                let read = stream.read(&mut buffer).await.unwrap();
                assert!(read > 0);
                request.extend_from_slice(&buffer[..read]);
                if expected_len.is_none() {
                    if let Some(header_end) = find_header_end(&request) {
                        let headers = String::from_utf8_lossy(&request[..header_end]);
                        let content_length = header_value_from_headers(&headers, "content-length")
                            .unwrap()
                            .parse::<usize>()
                            .unwrap();
                        expected_len = Some(header_end + 4 + content_length);
                    }
                }
                if expected_len.is_some_and(|length| request.len() >= length) {
                    break;
                }
            }
            let body = concat!(
                "event: response.created\n",
                "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_error\"}}\n\n",
                "event: error\n",
                "data: {\"type\":\"error\",\"error\":{\"code\":\"server_error\",\"message\":\"upstream exploded\"}}\n\n",
            );
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            stream.write_all(response.as_bytes()).await.unwrap();
            stream.write_all(body.as_bytes()).await.unwrap();
        });

        let helper_listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let helper_addr = helper_listener.local_addr().unwrap();
        let helper = tokio::spawn(async move {
            let (stream, remote_addr) = helper_listener.accept().await.unwrap();
            handle_helper_connection(stream, Some(remote_addr))
                .await
                .unwrap();
        });
        let mut client = tokio::net::TcpStream::connect(helper_addr).await.unwrap();
        let body = br#"{"model":"gpt-6.1-sol","input":"probe","stream":true}"#;
        let headers = format!(
            "POST /v1/responses HTTP/1.1\r\nHost: {helper_addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        client.write_all(headers.as_bytes()).await.unwrap();
        client.write_all(body).await.unwrap();
        let mut response = Vec::new();
        client.read_to_end(&mut response).await.unwrap();
        helper.await.unwrap();
        upstream.await.unwrap();

        let entries = crate::request_log::read_request_logs_at(&log_path, 10).unwrap();
        assert_eq!(entries.len(), 1);
        let entry = &entries[0];
        assert_eq!(entry.status_code, 200);
        assert!(!entry.success, "流内 error 事件应记为失败");
        assert!(entry.final_response_evidence.is_none());
        assert_eq!(
            entry.stream_outcome.as_deref(),
            Some("原生 Responses 上游返回 error 事件"),
            "客户端可见的原因保持泛化，不泄露 payload"
        );
        let error = entry.error.as_deref().unwrap_or("");
        assert!(error.contains("server_error"), "{error}");
        assert!(error.contains("upstream exploded"), "{error}");

        crate::request_log::set_request_log_path_for_tests(None);
        crate::paths::set_settings_path_for_tests(previous_settings_path);
    }

    #[tokio::test]
    async fn helper_protocol_safety_rejects_files_before_upstream_and_checks_original_compaction_wire()
     {
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};
        let _settings_guard = crate::paths::settings_path_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("settings.json");
        struct Restore(Option<PathBuf>);
        impl Drop for Restore {
            fn drop(&mut self) {
                crate::paths::set_settings_path_for_tests(self.0.take());
            }
        }
        let _restore = Restore(crate::paths::set_settings_path_for_tests(Some(
            path.clone(),
        )));
        async fn request(body: serde_json::Value) -> String {
            let body = body.to_string();
            let raw = format!(
                "POST /v1/responses HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            String::from_utf8(send_raw_helper_request(raw.as_bytes()).await).unwrap()
        }
        let write_profile = |protocol: &str, url: &str| {
            std::fs::write(&path, serde_json::to_vec(&serde_json::json!({"relayProfilesEnabled":true,
                "activeRelayId":"safety", "relayProfiles":[{"id":"safety","name":"Safety fixture","baseUrl":format!("{url}/v1"),
                "apiKey":"fixture-only","protocol":protocol,"relayMode":"pureApi"}]})).unwrap()).unwrap();
        };
        for protocol in ["chatCompletions", "anthropicMessages"] {
            let upstream = MockServer::start().await;
            write_profile(protocol, &upstream.uri());
            let response = request(
                serde_json::json!({"model":"fixture","input":[{"role":"user","content":[
                {"type":"input_file","file_data":"private-file-payload"}]}]}),
            )
            .await;
            assert!(
                response.starts_with("HTTP/1.1 400 Bad Request"),
                "{response}"
            );
            assert!(response.contains("unsupported_input_file"));
            assert!(response.contains("input[0].content[0]"));
            assert!(!response.contains("private-file-payload"));
            assert!(upstream.received_requests().await.unwrap().is_empty());
        }
        let anthropic_prefix = concat!(
            "data: {\"type\":\"message_start\",\"message\":{\"id\":\"fixture\",\"model\":\"fixture\",\"usage\":{}}}\n\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"summary\"}}\n\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{}}\n\n"
        );
        for (protocol, stream, payload, complete) in [
            ("chatCompletions",false,serde_json::json!({"choices":[{"message":{"content":"summary"},"finish_reason":"stop"}]}).to_string(),true),
            ("chatCompletions",false,serde_json::json!({"choices":[{"message":{"content":"partial"},"finish_reason":"length"}]}).to_string(),false),
            ("anthropicMessages",false,serde_json::json!({"type":"message","content":[{"type":"text","text":"summary"}],"stop_reason":"end_turn"}).to_string(),true),
            ("anthropicMessages",false,serde_json::json!({"type":"message","content":[{"type":"text","text":"partial"}],"stop_reason":null}).to_string(),false),
            ("chatCompletions",true,"data: {\"choices\":[{\"delta\":{\"content\":\"summary\"},\"finish_reason\":\"stop\"}]}\n\n".to_string(),true),
            ("chatCompletions",true,"data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\ndata: [DONE]\n\n".to_string(),false),
            ("anthropicMessages",true,format!("{anthropic_prefix}data: {{\"type\":\"message_stop\"}}\n\n"),true),
            ("anthropicMessages",true,anthropic_prefix.to_string(),false),
            ("anthropicMessages",true,format!("{anthropic_prefix}data: [DONE]\n\n"),false),
        ] {
            let upstream = MockServer::start().await;
            Mock::given(method("POST")).respond_with(ResponseTemplate::new(200)
                .set_body_string(payload).insert_header("Content-Type", if stream {"text/event-stream"} else {"application/json"}))
                .mount(&upstream).await;
            write_profile(protocol, &upstream.uri());
            let response = request(serde_json::json!({"model":"fixture","stream":stream,"input":[{"type":"compaction_trigger"}]})).await;
            assert!(response.starts_with("HTTP/1.1 200 OK"), "{response}");
            assert_eq!(response.contains("event: response.completed"), complete, "{protocol}: {response}");
            assert_eq!(response.contains("event: response.output_item.done"), complete, "{protocol}: {response}");
            assert_eq!(response.contains("event: response.failed"), !complete, "{protocol}: {response}");
            assert_eq!(upstream.received_requests().await.unwrap().len(), 1);
        }
    }

    #[tokio::test]
    async fn helper_degrades_encrypted_agent_content_to_placeholder_for_chat_upstream() {
        let _settings_guard = crate::paths::settings_path_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let settings_path = temp.path().join("settings.json");
        struct RestoreSettingsPath(Option<PathBuf>);
        impl Drop for RestoreSettingsPath {
            fn drop(&mut self) {
                crate::paths::set_settings_path_for_tests(self.0.take());
            }
        }
        let _restore = RestoreSettingsPath(crate::paths::set_settings_path_for_tests(Some(
            settings_path.clone(),
        )));
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        std::fs::write(
            settings_path,
            serde_json::to_vec(&serde_json::json!({
                "activeRelayId":"encrypted-agent-test",
                "relayProfiles":[{"id":"encrypted-agent-test","name":"Encrypted agent test",
                    "baseUrl":format!("http://{address}/v1"),"apiKey":"fixture-api-key",
                    "protocol":"chatCompletions","relayMode":"mixedApi"}]
            }))
            .unwrap(),
        )
        .unwrap();
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let upstream = tokio::spawn(async move {
            tokio::select! {
                accepted = listener.accept() => {
                    let (mut socket, _) = accepted.unwrap();
                    let _ = read_http_request(&mut socket).await.unwrap();
                    let body = br#"{"choices":[{"message":{"role":"assistant","content":"wrong"},"finish_reason":"stop"}]}"#;
                    socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).as_bytes()).await.unwrap();
                    socket.write_all(body).await.unwrap();
                    true
                },
                _ = stopped => false,
            }
        });
        let body = br#"{"model":"custom-model","stream":false,"input":[{"type":"encrypted_content","encrypted_content":"fixture-private-payload"}]}"#;
        let mut request = format!("POST /v1/responses HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).into_bytes();
        request.extend_from_slice(body);
        let response = send_raw_helper_request(&request).await;
        let _ = stop.send(());
        let contacted = upstream.await.unwrap();
        let response = String::from_utf8(response).unwrap();
        assert!(
            response.starts_with("HTTP/1.1 200 OK"),
            "{response}"
        );
        let body = response.split_once("\r\n\r\n").unwrap().1;
        assert!(body.contains("\"wrong\""), "{body}");
        assert!(!response.contains("fixture-private-payload"));
        assert!(!response.contains("fixture-api-key"));
        assert!(contacted, "降级后的请求应照常发给 Chat 上游");

        // 只有新增的 typed unsupported 错误映射为 400，其余请求错误沿用 502。
        let response = send_raw_helper_request(b"POST /v1/responses HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 1\r\nConnection: close\r\n\r\n{").await;
        let response = String::from_utf8(response).unwrap();
        assert!(response.starts_with("HTTP/1.1 502 Bad Gateway"));
        let body: serde_json::Value =
            serde_json::from_str(response.split_once("\r\n\r\n").unwrap().1).unwrap();
        assert_eq!(body["status"], "failed");
        assert!(!response.contains("unsupported_encrypted_agent_content"));
    }

    #[tokio::test]
    async fn completed_exec_stream_does_not_wait_for_upstream_eof() {
        let _settings_guard = crate::paths::settings_path_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("settings.json");
        let upstream_listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let upstream_addr = upstream_listener.local_addr().unwrap();
        let settings = BackendSettings {
            active_relay_id: "terminal-stream".into(),
            relay_profiles: vec![crate::settings::RelayProfile {
                id: "terminal-stream".into(),
                base_url: format!("http://{upstream_addr}/v1"),
                protocol: crate::settings::RelayProtocol::Responses,
                relay_mode: crate::settings::RelayMode::PureApi,
                api_key: "fixture-only".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        crate::settings::SettingsStore::new(path.clone())
            .save(&settings)
            .unwrap();
        let previous = crate::paths::set_settings_path_for_tests(Some(path));
        let upstream = tokio::spawn(async move {
            for attempt in 0..2 {
                let (mut socket, _) = upstream_listener.accept().await.unwrap();
                let mut buffer = Vec::new();
                loop {
                    let mut chunk = [0; 4096];
                    let read = socket.read(&mut chunk).await.unwrap();
                    assert!(read > 0);
                    buffer.extend_from_slice(&chunk[..read]);
                    if let Some(end) = find_header_end(&buffer) {
                        let headers = String::from_utf8_lossy(&buffer[..end]);
                        let length = header_value_from_headers(&headers, "content-length")
                            .unwrap()
                            .parse::<usize>()
                            .unwrap();
                        if buffer.len() >= end + 4 + length {
                            break;
                        }
                    }
                }
                if attempt == 0 {
                    let rejection = serde_json::json!({
                        "error": {
                            "type": "invalid_request_error",
                            "message": crate::responses_exec::EXEC_REJECTION_MESSAGE
                        }
                    })
                    .to_string();
                    write_http_response(
                        &mut socket,
                        "400 Bad Request",
                        "application/json",
                        rejection.as_bytes(),
                    )
                    .await
                    .unwrap();
                } else {
                    let event = serde_json::json!({
                        "type": "response.completed",
                        "response": {
                            "object": "response",
                            "status": "completed",
                            "output": [{
                                "type": "function_call",
                                "name": "exec",
                                "id": "fc_review",
                                "call_id": "review",
                                "arguments": "{\"input\":\"text('ok')\"}"
                            }]
                        }
                    });
                    let payload =
                        format!("event: response.completed\ndata: {event}\n\ndata: [DONE]\n\n");
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{payload}\r\n",
                        payload.len()
                    );
                    socket.write_all(response.as_bytes()).await.unwrap();
                    std::future::pending::<()>().await;
                }
            }
        });
        let helper_listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let helper_addr = helper_listener.local_addr().unwrap();
        let helper = tokio::spawn(async move {
            let (socket, address) = helper_listener.accept().await.unwrap();
            handle_helper_connection(socket, Some(address)).await
        });
        let body = serde_json::json!({
            "model": "terminal-stream",
            "stream": true,
            "store": false,
            "input": "fixture",
            "tools": [{"type": "custom", "name": "exec", "format": {"type": "text"}}]
        })
        .to_string();
        let request = format!(
            "POST /v1/responses HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let mut client = tokio::net::TcpStream::connect(helper_addr).await.unwrap();
        client.write_all(request.as_bytes()).await.unwrap();
        let mut response = Vec::new();
        // 先等待终态事件，再计时关闭，隔离并行测试的启动延迟。
        let terminal_seen = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let read = client.read_buf(&mut response).await?;
                if read == 0
                    || String::from_utf8_lossy(&response).contains("event: response.completed")
                {
                    return Ok::<_, std::io::Error>(());
                }
            }
        })
        .await;
        let completed = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            client.read_to_end(&mut response),
        )
        .await;
        upstream.abort();
        helper.abort();
        let _ = upstream.await;
        let _ = helper.await;
        crate::paths::set_settings_path_for_tests(previous);
        drop(_settings_guard);
        let response = String::from_utf8(response).unwrap();
        assert!(
            matches!(terminal_seen, Ok(Ok(()))),
            "{terminal_seen:?}: {response}"
        );
        assert!(response.contains("event: response.completed"), "{response}");
        assert!(response.contains("data: [DONE]"), "{response}");
        assert!(
            matches!(completed, Ok(Ok(_))),
            "completed exec SSE waits for upstream EOF: {response}"
        );
    }

    async fn send_raw_helper_request(request: &[u8]) -> Vec<u8> {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let helper = tokio::spawn(async move {
            let (stream, remote_addr) = listener.accept().await.unwrap();
            handle_helper_connection(stream, Some(remote_addr))
                .await
                .unwrap();
        });
        let mut client = tokio::net::TcpStream::connect(address).await.unwrap();
        client.write_all(request).await.unwrap();
        let mut response = Vec::new();
        client.read_to_end(&mut response).await.unwrap();
        helper.await.unwrap();
        response
    }

    #[tokio::test]
    async fn helper_serves_adapted_exec_json_and_sse_without_exposing_the_wrapper() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let _settings_guard = crate::paths::settings_path_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("settings.json");
        let server = MockServer::start().await;
        let settings = BackendSettings {
            active_relay_id: "served-exec".to_string(),
            relay_profiles: vec![crate::settings::RelayProfile {
                id: "served-exec".to_string(),
                base_url: format!("{}/v1", server.uri()),
                protocol: crate::settings::RelayProtocol::Responses,
                relay_mode: crate::settings::RelayMode::PureApi,
                api_key: "fixture-only".to_string(),
                ..Default::default()
            }],
            ..Default::default()
        };
        crate::settings::SettingsStore::new(path.clone())
            .save(&settings)
            .unwrap();
        let previous = crate::paths::set_settings_path_for_tests(Some(path));
        let program = "text(\"served exec\");";
        let arguments = serde_json::json!({"input":program}).to_string();
        let item = serde_json::json!({
            "type":"function_call", "id":"fc_served", "call_id":"call_served",
            "name":"exec", "arguments":arguments, "status":"completed"
        });
        let response = serde_json::json!({
            "object":"response", "status":"completed", "output":[item]
        });
        Mock::given(method("POST"))
            .respond_with(move |incoming: &wiremock::Request| {
                let body: serde_json::Value = incoming.body_json().unwrap();
                if body["tools"][0]["type"] == "custom" {
                    return ResponseTemplate::new(400).set_body_json(serde_json::json!({
                        "error":{"type":"invalid_request_error",
                                 "message":crate::responses_exec::EXEC_REJECTION_MESSAGE,
                                 "param":"tools[0]"}
                    }));
                }
                if body["stream"] == true {
                    let event =
                        serde_json::json!({"type":"response.completed","response":response});
                    ResponseTemplate::new(200)
                        .insert_header("content-type", "text/event-stream")
                        .set_body_string(format!(
                            "event: response.completed\ndata: {event}\n\ndata: [DONE]\n\n"
                        ))
                } else {
                    ResponseTemplate::new(200).set_body_json(&response)
                }
            })
            .mount(&server)
            .await;
        for is_stream in [false, true] {
            let body = serde_json::json!({
                "model": if is_stream {"stream-model"} else {"json-model"},
                "stream":is_stream, "store":false, "input":"fixture",
                "tools":[{"type":"custom","name":"exec","format":{"type":"text"}}]
            })
            .to_string();
            let request = format!(
                "POST /v1/responses HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let bytes = tokio::time::timeout(
                std::time::Duration::from_secs(10),
                send_raw_helper_request(request.as_bytes()),
            )
            .await
            .unwrap();
            let headers_end = find_header_end(&bytes).unwrap();
            let body = String::from_utf8(bytes[headers_end + 4..].to_vec()).unwrap();
            assert!(body.contains("custom_tool_call"), "{body}");
            assert!(!body.contains("function_call"), "{body}");
            assert!(!body.contains("\"arguments\""), "{body}");
            if is_stream {
                assert!(body.contains("response.custom_tool_call_input.delta"));
                assert!(body.contains("data: [DONE]"));
            } else {
                let value: serde_json::Value = serde_json::from_str(&body).unwrap();
                assert_eq!(value["output"][0]["input"], program);
            }
        }
        assert_eq!(server.received_requests().await.unwrap().len(), 4);
        crate::paths::set_settings_path_for_tests(previous);
    }

    /// #4025：上游把 namespace 拆成顶层函数后撞名 400，换成唯一名字重发，返回时还原分组；
    /// 之后的请求直接展开，不再先挨一次 400。上游不认 custom exec 时一并转换。
    #[tokio::test]
    async fn helper_flattens_namespaces_after_upstream_reports_tool_conflict() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let _settings_guard = crate::paths::settings_path_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let previous = crate::paths::set_settings_path_for_tests(None);
        for rejects_exec in [false, true] {
            let path = temp.path().join(format!("settings-{rejects_exec}.json"));
            let server = MockServer::start().await;
            // wiremock 会复用端口，按供应商 ID 区分才不会用上前一轮的拒收记忆。
            let relay_id = format!("namespace-conflict-{rejects_exec}");
            let settings = BackendSettings {
                active_relay_id: relay_id.clone(),
                relay_profiles: vec![crate::settings::RelayProfile {
                    id: relay_id,
                    base_url: format!("{}/v1", server.uri()),
                    protocol: crate::settings::RelayProtocol::Responses,
                    relay_mode: crate::settings::RelayMode::PureApi,
                    api_key: "fixture-only".to_string(),
                    ..Default::default()
                }],
                ..Default::default()
            };
            crate::settings::SettingsStore::new(path.clone()).save(&settings).unwrap();
            crate::paths::set_settings_path_for_tests(Some(path));
            Mock::given(method("POST"))
                .respond_with(move |incoming: &wiremock::Request| {
                    let body: serde_json::Value = incoming.body_json().unwrap();
                    let tools = body["tools"].as_array().unwrap();
                    if tools.iter().any(|tool| tool["type"] == "namespace") {
                        return ResponseTemplate::new(400).set_body_json(serde_json::json!({
                            "error":{"type":"invalid_request_error","code":"tool_namespace_conflict",
                                     "message":"The tool 'js' is declared in both 'mcp__artifact_session' and 'mcp__cua_repl'."}
                        }));
                    }
                    if rejects_exec && tools.iter().any(|tool| tool["type"] == "custom") {
                        return ResponseTemplate::new(400).set_body_json(serde_json::json!({
                            "error":{"type":"invalid_request_error",
                                     "message":crate::responses_exec::EXEC_REJECTION_MESSAGE}
                        }));
                    }
                    let response = serde_json::json!({
                        "object":"response", "status":"completed", "output":[{
                            "type":"function_call", "id":"fc_js", "call_id":"call_js",
                            "name":"mcp__cua_repl__js", "arguments":"{}", "status":"completed"
                        }]
                    });
                    if body["stream"] == true {
                        let event = serde_json::json!({"type":"response.completed","response":response});
                        ResponseTemplate::new(200)
                            .insert_header("content-type", "text/event-stream")
                            .set_body_string(format!("event: response.completed\ndata: {event}\n\ndata: [DONE]\n\n"))
                    } else {
                        ResponseTemplate::new(200).set_body_json(response)
                    }
                })
                .mount(&server)
                .await;
            for is_stream in [false, true] {
                let body = serde_json::json!({
                    "model":"fixture", "stream":is_stream, "store":false, "input":"go",
                    "tools":[
                        {"type":"custom","name":"exec","format":{"type":"text"}},
                        {"type":"namespace","name":"mcp__artifact_session","tools":[{"type":"function","name":"js"}]},
                        {"type":"namespace","name":"mcp__cua_repl","tools":[{"type":"function","name":"js"}]}
                    ]
                })
                .to_string();
                let request = format!(
                    "POST /v1/responses HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let bytes = tokio::time::timeout(
                    std::time::Duration::from_secs(10),
                    send_raw_helper_request(request.as_bytes()),
                )
                .await
                .unwrap();
                let text = String::from_utf8(bytes).unwrap();
                assert!(text.starts_with("HTTP/1.1 200"), "{text}");
                assert!(text.contains("\"namespace\":\"mcp__cua_repl\""), "{text}");
                assert!(text.contains("\"name\":\"js\""), "{text}");
                assert!(!text.contains("mcp__cua_repl__js"), "{text}");
            }
            // 第一次请求：重名 400 →（可能再加一次 exec 400）→ 成功；第二次直接成功。
            let expected = if rejects_exec { 4 } else { 3 };
            assert_eq!(server.received_requests().await.unwrap().len(), expected);
        }
        crate::paths::set_settings_path_for_tests(previous);
    }

    #[tokio::test]
    async fn helper_decodes_fragmented_chunked_binary_multipart_body() {
        let _settings_guard = crate::paths::settings_path_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let settings_path = temp.path().join("settings.json");
        let previous_settings_path =
            crate::paths::set_settings_path_for_tests(Some(settings_path.clone()));
        let upstream_listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let upstream_addr = upstream_listener.local_addr().unwrap();
        let settings = serde_json::json!({
            "relayProfiles": [{
                "id": "audio",
                "name": "Audio",
                "baseUrl": format!("http://{upstream_addr}/v1"),
                "upstreamBaseUrl": format!("http://{upstream_addr}/v1"),
                "apiKey": "sk-test",
                "protocol": "chatCompletions",
                "relayMode": "mixedApi"
            }],
            "activeRelayId": "audio"
        });
        std::fs::write(settings_path, serde_json::to_vec_pretty(&settings).unwrap()).unwrap();

        let boundary = "codex-binary-boundary";
        let mut multipart = format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\ngpt-4o-mini-transcribe\r\n--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"binary.wav\"\r\nContent-Type: audio/wav\r\n\r\n"
        )
        .into_bytes();
        multipart.extend_from_slice(&[0x00, 0x80, 0xff, b'A', b'B']);
        multipart.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
        let expected_body = multipart.clone();

        let upstream = tokio::spawn(async move {
            let (mut stream, _) = upstream_listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut buffer = [0_u8; 4096];
            let mut expected_len = None;
            loop {
                let read = stream.read(&mut buffer).await.unwrap();
                assert!(read > 0, "upstream request ended before body completed");
                request.extend_from_slice(&buffer[..read]);
                if expected_len.is_none() {
                    if let Some(header_end) = find_header_end(&request) {
                        let headers = String::from_utf8_lossy(&request[..header_end]);
                        let content_length = header_value_from_headers(&headers, "content-length")
                            .unwrap()
                            .parse::<usize>()
                            .unwrap();
                        expected_len = Some(header_end + 4 + content_length);
                    }
                }
                if expected_len.is_some_and(|length| request.len() >= length) {
                    break;
                }
            }
            let header_end = find_header_end(&request).unwrap();
            let body = request[header_end + 4..].to_vec();
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 13\r\nConnection: close\r\n\r\n{\"text\":\"ok\"}",
                )
                .await
                .unwrap();
            body
        });

        let helper_listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let helper_addr = helper_listener.local_addr().unwrap();
        let helper = tokio::spawn(async move {
            let (stream, remote_addr) = helper_listener.accept().await.unwrap();
            handle_helper_connection(stream, Some(remote_addr))
                .await
                .unwrap();
        });
        let mut client = tokio::net::TcpStream::connect(helper_addr).await.unwrap();
        let headers = format!(
            "POST /v1/audio/transcriptions HTTP/1.1\r\nHost: {helper_addr}\r\nContent-Type: multipart/form-data; boundary={boundary}\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n"
        );
        for fragment in headers.as_bytes().chunks(7) {
            client.write_all(fragment).await.unwrap();
        }
        for fragment in multipart.chunks(11) {
            let chunk_header = format!("{:X}\r\n", fragment.len());
            client.write_all(chunk_header.as_bytes()).await.unwrap();
            client.write_all(fragment).await.unwrap();
            client.write_all(b"\r\n").await.unwrap();
        }
        client.write_all(b"0\r\n\r\n").await.unwrap();
        let mut response = Vec::new();
        client.read_to_end(&mut response).await.unwrap();
        assert!(String::from_utf8_lossy(&response).starts_with("HTTP/1.1 200 OK"));

        helper.await.unwrap();
        assert_eq!(upstream.await.unwrap(), expected_body);
        crate::paths::set_settings_path_for_tests(previous_settings_path);
    }
}

#[cfg(test)]
mod proxy_stream_tests {
    use super::{
        forward_protocol_proxy_stream,
        non_stream_body_to_responses, upstream_stream_idle_timeout_for_settings,
    };
    use crate::protocol_proxy::UpstreamWireApi;
    use serde_json::Value;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn upstream_stream_idle_timeout_uses_normalized_settings_boundaries() {
        let defaults = crate::settings::BackendSettings::default();
        assert_eq!(
            upstream_stream_idle_timeout_for_settings(&defaults),
            Duration::from_secs(300)
        );

        let mut settings = defaults.clone();
        settings.upstream_stream_idle_timeout_secs = 1;
        assert_eq!(
            upstream_stream_idle_timeout_for_settings(&settings),
            Duration::from_secs(30)
        );
        settings.upstream_stream_idle_timeout_secs = 36_000;
        assert_eq!(
            upstream_stream_idle_timeout_for_settings(&settings),
            Duration::from_secs(3_600)
        );
    }

    #[path = "common.rs"]
    mod common;
    #[path = "helpers.rs"]
    mod helpers;
    #[path = "web_search.rs"]
    mod web_search;

    async fn forward_fixture(
        body: &str,
        truncated: bool,
        wire: UpstreamWireApi,
    ) -> (Option<String>, String) {
        let (failure, output, _, _) =
            forward_fixture_with_prefix_and_delay(&[], body, truncated, wire, Duration::ZERO)
                .await;
        (failure, output)
    }

    async fn forward_fixture_with_prefix(
        prefix: &[u8],
        body: &str,
        truncated: bool,
        wire: UpstreamWireApi,
    ) -> (Option<String>, String) {
        let (failure, output, _, _) =
            forward_fixture_with_prefix_and_delay(prefix, body, truncated, wire, Duration::ZERO)
                .await;
        (failure, output)
    }

    async fn forward_fixture_with_prefix_and_delay(
        prefix: &[u8],
        body: &str,
        truncated: bool,
        wire: UpstreamWireApi,
        initial_delay: Duration,
    ) -> (
        Option<String>,
        String,
        Option<u64>,
        Option<crate::request_log::RequestUsage>,
    ) {
        let upstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = upstream.local_addr().unwrap();
        let body = body.to_owned();
        let prefix = prefix.to_vec();
        let upstream_task = tokio::spawn(async move {
            let (mut socket, _) = upstream.accept().await.unwrap();
            let mut request = Vec::new();
            loop {
                let byte = socket.read_u8().await.unwrap();
                request.push(byte);
                if request.ends_with(b"\r\n\r\n") {
                    break;
                }
            }
            socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n").await.unwrap();
            tokio::time::sleep(initial_delay).await;
            socket
                .write_all(format!("{:X}\r\n{}\r\n", body.len(), body).as_bytes())
                .await
                .unwrap();
            if !truncated {
                socket.write_all(b"0\r\n\r\n").await.unwrap();
            }
            socket.shutdown().await.unwrap();
        });
        let response = reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .get(format!("http://{address}/stream?key=fixture-secret"))
            .send()
            .await
            .unwrap();
        let downstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut reader = tokio::net::TcpStream::connect(downstream.local_addr().unwrap())
            .await
            .unwrap();
        let (mut writer, _) = downstream.accept().await.unwrap();
        let forwarded = tokio::spawn(async move {
            let (result, usage, _detail, first_output_at_ms) =
                forward_protocol_proxy_stream(&mut writer, &prefix, response, wire, None, None)
                    .await
                    .unwrap();
            writer.shutdown().await.unwrap();
            (result, first_output_at_ms, usage)
        });
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes).await.unwrap();
        let (result, first_output_at_ms, usage) = forwarded.await.unwrap();
        upstream_task.await.unwrap();
        (result, String::from_utf8(bytes).unwrap(), first_output_at_ms, usage)
    }

    #[tokio::test]
    async fn gemini_eof_consumes_the_last_frame_before_deciding_success() {
        let event = serde_json::json!({
            "candidates":[{"content":{"parts":[{"text":"tail-answer"}]},"finishReason":"STOP"}],
            "usageMetadata":{"promptTokenCount":100,"cachedContentTokenCount":20,"candidatesTokenCount":5}
        });
        let stream = format!("data: {event}");
        for split in [0, 3, stream.len() - 1] {
            let (failure, output, _, usage) = forward_fixture_with_prefix_and_delay(
                &stream.as_bytes()[..split],
                &stream[split..],
                false,
                UpstreamWireApi::Gemini,
                Duration::ZERO,
            )
            .await;
            assert_eq!(failure, None);
            assert!(output.contains("tail-answer"));
            assert_eq!(output.matches("event: response.completed").count(), 1);
            let usage = usage.unwrap();
            assert_eq!(
                (usage.input_tokens, usage.cached_tokens, usage.output_tokens),
                (100, 20, 5)
            );
        }
        let (_, usage) = non_stream_body_to_responses(
            UpstreamWireApi::Gemini,
            event.to_string().as_bytes(),
            None,
        )
        .unwrap();
        let usage = usage.unwrap();
        assert_eq!(
            (usage.input_tokens, usage.cached_tokens, usage.output_tokens),
            (100, 20, 5)
        );

        for (body, reason) in [
            ("data: {\"candidates\":[{", "JSON"),
            (
                "data: {\"promptFeedback\":{\"blockReason\":\"SAFETY\"}}",
                "SAFETY",
            ),
            (
                "data: {\"candidates\":[{\"finishReason\":\"MALFORMED_FUNCTION_CALL\"}]}\n\n",
                "MALFORMED_FUNCTION_CALL",
            ),
        ] {
            let (failure, output) = forward_fixture(body, false, UpstreamWireApi::Gemini).await;
            assert!(failure.unwrap().contains(reason));
            assert!(output.contains(reason));
            assert_eq!(output.matches("event: response.failed").count(), 1);
            assert!(!output.contains("event: response.completed"));
        }
    }

    #[tokio::test]
    async fn chat_filtered_and_malformed_streams_return_failures_to_the_logger() {
        for body in [
            "data: {\"choices\":[{\"delta\":{\"refusal\":\"denied\"},\"finish_reason\":\"content_filter\"}]}",
            "data: {\"choices\":[{\"delta\":{\"refusal\":\"denied\"},\"finish_reason\":\"content_filter\"}]}\n\ndata: [DONE]\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"A\"}}]}\n\ndata: {bad\n\ndata: {\"choices\":[{\"delta\":{\"content\":\"C\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
        ] {
            let (failure, output) =
                forward_fixture(body, false, UpstreamWireApi::ChatCompletions).await;
            assert!(failure.is_some());
            assert_eq!(output.matches("event: response.failed").count(), 1);
            assert!(!output.contains("event: response.completed"));
        }
    }

    #[tokio::test]
    async fn chat_stream_and_json_usage_keep_the_actual_service_tier() {
        let usage = serde_json::json!({"prompt_tokens":100, "completion_tokens":5});
        let chat = serde_json::json!({
            "service_tier":"priority", "usage":usage,
            "choices":[{"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]
        });
        let (response, logged) = non_stream_body_to_responses(
            UpstreamWireApi::ChatCompletions,
            chat.to_string().as_bytes(),
            None,
        )
        .unwrap();
        assert_eq!(response["service_tier"], "priority");
        assert_eq!(logged.unwrap().service_tier.as_deref(), Some("priority"));
        let stream = format!(
            "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
            serde_json::json!({"service_tier":"priority","choices":[{"delta":{"content":"ok"},"finish_reason":"stop"}]}),
            serde_json::json!({"choices":[],"usage":usage}),
        );
        let (failure, output, _, logged) = forward_fixture_with_prefix_and_delay(
            &[],
            &stream,
            false,
            UpstreamWireApi::ChatCompletions,
            Duration::ZERO,
        )
        .await;
        assert_eq!(failure, None);
        assert_eq!(logged.unwrap().service_tier.as_deref(), Some("priority"));
        assert!(output.contains("\"service_tier\":\"priority\""));
    }

    #[tokio::test]
    async fn chat_stream_usage_is_returned_for_request_log() {
        // #2803：流式 Chat 上游的用量要进请求日志，口径与非流式一致（输入含缓存）。
        let (failure, _, _, usage) = forward_fixture_with_prefix_and_delay(
            &[],
            concat!(
                "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":120,\"completion_tokens\":30,",
                "\"prompt_tokens_details\":{\"cached_tokens\":100},",
                "\"completion_tokens_details\":{\"reasoning_tokens\":8}}}\n\n",
                "data: [DONE]\n\n"
            ),
            false,
            UpstreamWireApi::ChatCompletions,
            Duration::ZERO,
        )
        .await;
        assert_eq!(failure, None);
        let usage = usage.expect("流式 Chat 上游应返回用量");
        assert_eq!(usage.input_tokens, 120);
        assert_eq!(usage.output_tokens, 30);
        assert_eq!(usage.cached_tokens, 100);
        assert!(usage.cached_tokens_known);
        assert_eq!(usage.reasoning_tokens, 8);
    }

    #[tokio::test]
    async fn upstream_chunk_reader_enforces_idle_timeout_without_changing_eof_behavior() {
        let mut pending = futures_util::stream::pending::<Result<Vec<u8>, reqwest::Error>>();
        let error = super::next_upstream_chunk(&mut pending, Duration::from_millis(10))
            .await
            .expect("idle timeout is a stream failure, not EOF")
            .expect_err("pending stream must time out");
        assert!(error.contains("空闲超时"), "{error}");

        let mut ready = futures_util::stream::iter([Ok::<_, reqwest::Error>(b"chunk".to_vec())]);
        assert_eq!(
            super::next_upstream_chunk(&mut ready, Duration::from_secs(1)).await,
            Some(Ok(b"chunk".to_vec()))
        );
        assert_eq!(
            super::next_upstream_chunk(&mut ready, Duration::from_secs(1)).await,
            None,
            "a normally completed stream still reports EOF"
        );
    }

    #[tokio::test]
    async fn chat_usage_keeps_total_input_and_explicit_zero_in_logs() {
        for cached in [None, Some(0), Some(7), Some(40)] {
            let total_input = if cached == Some(40) { 50 } else { 10 };
            let mut usage = serde_json::json!({"prompt_tokens": 10, "completion_tokens": 2});
            if let Some(cached) = cached {
                usage["prompt_tokens_details"] = serde_json::json!({"cached_tokens": cached});
            }
            let chat = serde_json::json!({"id": "test", "model": "test-model", "usage": usage,
                "choices": [{"message": {"role": "assistant", "content": "hi"}, "finish_reason": "stop"}]});
            let (response, logged) = non_stream_body_to_responses(
                UpstreamWireApi::ChatCompletions, chat.to_string().as_bytes(), None,
            ).unwrap();
            let logged = logged.unwrap();
            assert_eq!(logged.cached_tokens_known, cached.is_some());
            assert_eq!(logged.cached_tokens, cached.unwrap_or(0));
            assert_eq!(logged.input_tokens, total_input);
            assert_eq!(logged.output_tokens, 2);
            assert_eq!(response["usage"]["input_tokens"], total_input - cached.unwrap_or(0));
            assert_eq!(response["usage"]["total_tokens"], total_input + 2);
            assert_eq!(response.pointer("/usage/input_tokens_details/cached_tokens").and_then(Value::as_u64),
                cached.filter(|&value| value > 0));

            let sse = format!("data: {{\"choices\":[{{\"delta\":{{\"content\":\"hi\"}},\"finish_reason\":\"stop\"}}]}}\n\ndata: {{\"choices\":[],\"usage\":{usage}}}\n\ndata: [DONE]\n\n");
            let (failure, body, _, logged) = forward_fixture_with_prefix_and_delay(
                &[], &sse, false, UpstreamWireApi::ChatCompletions, Duration::ZERO,
            ).await;
            assert_eq!(failure, None);
            let logged = logged.unwrap();
            assert_eq!(logged.cached_tokens_known, cached.is_some());
            assert_eq!(logged.cached_tokens, cached.unwrap_or(0));
            assert_eq!(logged.input_tokens, total_input);
            assert_eq!(logged.output_tokens, 2);
            assert_eq!(body.contains("\"cached_tokens\""), cached.is_some_and(|value| value > 0));
        }
    }

    #[tokio::test]
    async fn anthropic_stream_usage_merges_start_and_delta() {
        // Anthropic 的输入在 message_start、输出在 message_delta，两边都要记上。
        let (failure, _, _, usage) = forward_fixture_with_prefix_and_delay(
            &[],
            concat!(
                "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"model\":\"claude-sonnet-5\",",
                "\"usage\":{\"input_tokens\":7,\"cache_read_input_tokens\":50,\"output_tokens\":1}}}\n\n",
                "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\"}}\n\n",
                "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\n",
                "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":5}}\n\n",
                "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"
            ),
            false,
            UpstreamWireApi::AnthropicMessages,
            Duration::ZERO,
        )
        .await;
        assert_eq!(failure, None);
        let usage = usage.expect("流式 Anthropic 上游应返回用量");
        // #3380：Anthropic 形状的总输入含缓存读取（7 + 50）。
        assert_eq!(usage.input_tokens, 57);
        assert_eq!(usage.output_tokens, 5);
        assert_eq!(usage.cached_tokens, 50);
        assert!(usage.cached_tokens_known);
    }

    #[tokio::test]
    async fn first_output_timestamp_is_recorded_after_upstream_sends_data() {
        let started_at_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let (_, _, first_output_at_ms, _) = forward_fixture_with_prefix_and_delay(
            &[],
            "data: {\"choices\":[{\"delta\":{\"content\":\"hello\"}}]}\n\ndata: [DONE]\n\n",
            false,
            UpstreamWireApi::ChatCompletions,
            Duration::from_millis(80),
        )
        .await;
        let first_output_at_ms = first_output_at_ms.expect("应记录上游首个数据块时间");
        assert!(
            first_output_at_ms >= started_at_ms + 50,
            "首字时间不应在上游发送数据前记录: started={started_at_ms}, first={first_output_at_ms}"
        );
    }

    #[tokio::test]
    async fn live_first_output_is_published_before_stream_finishes() {
        let _guard = crate::request_log::request_log_test_guard();
        for (wire, body) in [
            (UpstreamWireApi::Responses, "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"hello\"}\n\n"),
            (UpstreamWireApi::ChatCompletions, "data: {\"choices\":[{\"delta\":{\"content\":\"hello\"}}]}\n\n"),
            (UpstreamWireApi::AnthropicMessages, "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hello\"}}\n\n"),
        ] {
            let mut log = super::ProxyRequestLog::begin("POST", "/responses", None, None);
            let live_request_id = log.entry.id.clone();
            let snapshot = || crate::request_log::running_requests().into_iter()
                .find(|row| row.id == live_request_id).unwrap();
            let mut first = None;
            super::observe_protocol_proxy_output(&[], &mut first, Some(&log.entry.id));
            assert!(first.is_none());
            assert!(snapshot().first_token_ms.is_none(), "空块不算输出");

            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let (send_body, body_ready) = tokio::sync::oneshot::channel::<()>();
            let (finish_stream, stream_finished) = tokio::sync::oneshot::channel::<()>();
            let upstream = tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    request.push(socket.read_u8().await.unwrap());
                }
                socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n").await.unwrap();
                body_ready.await.unwrap();
                socket.write_all(format!("{:X}\r\n{body}\r\n", body.len()).as_bytes()).await.unwrap();
                stream_finished.await.unwrap();
                socket.write_all(b"0\r\n\r\n").await.unwrap();
            });
            let response = reqwest::Client::builder().no_proxy().build().unwrap()
                .get(format!("http://{address}/stream")).send().await.unwrap();
            assert!(snapshot().first_token_ms.is_none(), "只有响应头时仍在等待");

            struct NotifyingSink(Option<tokio::sync::oneshot::Sender<()>>);
            impl super::SseSink for NotifyingSink {
                async fn send(&mut self, _bytes: &[u8]) -> std::io::Result<()> {
                    if let Some(notify) = self.0.take() {
                        let _ = notify.send(());
                    }
                    Ok(())
                }
            }
            let (sent, observed) = tokio::sync::oneshot::channel();
            let mut sink = NotifyingSink(Some(sent));
            let mut final_usage = None;
            let forward = super::forward_protocol_proxy_stream_for_client_with_live_request(
                &mut sink, &[], response, wire, None, None, false, Some(&live_request_id), &mut final_usage, &mut log,
            );
            tokio::pin!(forward);
            send_body.send(()).unwrap();
            tokio::select! {
                result = &mut forward => panic!("上游尚未结束，转发不应返回: {result:?}"),
                result = tokio::time::timeout(Duration::from_secs(2), observed) => result.unwrap().unwrap(),
            }
            let generating = snapshot();
            assert!(generating.first_token_ms.is_some(), "不能等转发返回才发布首字");
            assert_eq!(generating.phase.as_deref(), Some("generating"));
            crate::request_log::update_running_first_token(&live_request_id);
            assert_eq!(snapshot().first_token_ms, generating.first_token_ms);
            finish_stream.send(()).unwrap();
            let (_, _, first_output_at_ms) = tokio::time::timeout(Duration::from_secs(2), forward)
                .await.unwrap().unwrap();
            assert!(first_output_at_ms.is_some());
            upstream.await.unwrap();
        }
    }

    #[tokio::test]
    async fn transport_errors_are_failures_for_native_and_chat_streams() {
        for wire in [UpstreamWireApi::Responses, UpstreamWireApi::ChatCompletions] {
            let (failure, output) = forward_fixture(
                "data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\n",
                true,
                wire,
            )
            .await;
            let failure = failure.expect("truncated transfer must not log stream_ok");
            assert!(!failure.contains("fixture-secret"));
            assert!(!output.contains("event: response.completed"));
            if wire == UpstreamWireApi::ChatCompletions {
                assert!(output.contains("event: response.failed"));
                assert!(output.contains("\"code\":\"stream_error\""));
            }
        }
    }

    #[tokio::test]
    async fn unframed_terminal_requires_clean_http_eof() {
        for (wire, body) in [
            (UpstreamWireApi::ChatCompletions, "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\r\n"),
            (UpstreamWireApi::Responses, "event: message\r\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":12,\"output_tokens\":3}}}\r\n"),
        ] {
            let (failure, output, _, usage) = forward_fixture_with_prefix_and_delay(
                &[], body, false, wire, Duration::ZERO,
            ).await;
            assert!(failure.is_none(), "{failure:?}");
            assert_eq!(output.matches("\"type\":\"response.completed\"").count(), 1);
            if wire == UpstreamWireApi::Responses {
                assert_eq!(output, format!("{body}\r\n"));
                assert_eq!(usage.unwrap().input_tokens, 12);
            }
            let (failure, output) = forward_fixture(body, true, wire).await;
            assert!(failure.is_some());
            assert!(!output.contains("response.completed"), "{output}");
        }
    }

    #[tokio::test]
    async fn chat_stop_preserves_unframed_usage_or_error_at_eof() {
        let stop = "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\r\n\r\n";
        let usage = "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":12,\"completion_tokens\":3}}";
        let (failure, output, _, logged) = forward_fixture_with_prefix_and_delay(
            &[], &format!("{stop}{usage}"), false, UpstreamWireApi::ChatCompletions, Duration::ZERO,
        ).await;
        assert!(failure.is_none());
        assert_eq!(logged.unwrap().input_tokens, 12);
        assert_eq!(output.matches("event: response.completed").count(), 1);
        assert!(output.contains("\"input_tokens\":12"));
        for tail in ["data: {\"error\":{\"message\":\"failed\"}}", "data: {\"usage\":"] {
            let (failure, output) = forward_fixture(
                &format!("{stop}{tail}"), false, UpstreamWireApi::ChatCompletions,
            ).await;
            assert!(failure.is_some());
            assert_eq!(output.matches("event: response.failed").count(), 1);
            assert!(!output.contains("event: response.completed"));
        }
    }

    #[tokio::test]
    async fn chat_eof_and_error_events_are_not_completed_or_replayed() {
        for body in [
            "data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\n",
            "event: error\ndata: {\"error\":{\"message\":\"failed\"}}\n\n",
        ] {
            let (failure, output) =
                forward_fixture(body, false, UpstreamWireApi::ChatCompletions).await;
            assert!(failure.is_some());
            assert!(output.contains("event: response.failed"));
            assert!(!output.contains("event: response.completed"));
        }
    }

    #[tokio::test]
    async fn native_responses_failure_events_are_observed_without_rewriting_or_echoing_payload() {
        for (body, event_type) in [
            (
                "event: response.failed\ndata: {\"type\":\"response.failed\",\"response\":{\"error\":{\"message\":\"private-upstream-error\"},\"output\":[{\"encrypted_content\":\"private-payload\"}]}}\n\n",
                "response.failed",
            ),
            (
                "data: {\"type\":\"response.incomplete\",\"response\":{\"incomplete_details\":{\"reason\":\"private-upstream-error\"}}}\n\n",
                "response.incomplete",
            ),
            (
                "event: error\ndata: {\"error\":{\"message\":\"private-upstream-error\"}}\r\n\r\n",
                "error",
            ),
        ] {
            let (failure, output) = forward_fixture(body, false, UpstreamWireApi::Responses).await;
            let failure = failure.expect("原生失败事件不得记成 stream_ok");
            assert!(failure.contains(event_type));
            assert!(!failure.contains("private-upstream-error"));
            assert!(!failure.contains("private-payload"));
            assert_eq!(output, body, "原生响应必须原字节转发");
        }
    }

    #[tokio::test]
    async fn native_responses_clean_http_eof_without_completed_is_diagnosed_without_replay() {
        let body = "data: {\"type\":\"response.output_text.delta\",\"delta\":\"partial\"}\n\ndata: [DONE]\n\n";
        let (failure, output) = forward_fixture(body, false, UpstreamWireApi::Responses).await;
        assert!(
            failure
                .expect("HTTP EOF 和 DONE 均不能代替 response.completed")
                .contains("完成事件")
        );
        assert_eq!(output, body);
    }

    #[tokio::test]
    async fn deepseek_native_rewrites_think_across_prefetch_and_http_chunks() {
        let prefix = concat!(
            "data: {\"type\":\"response.created\",\"response\":{\"model\":\"deepseek-v4.1-flash-1214\"}}\n\n",
            "data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"item_id\":\"msg_a\",\"delta\":\"<th"
        );
        let body = concat!(
            "ink>步骤</thi\"}\n\n",
            "data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"item_id\":\"msg_a\",\"delta\":\"nk>回答\"}\n\n",
            "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"role\":\"assistant\",\"id\":\"msg_a\",\"type\":\"message\",\"content\":[{\"type\":\"output_text\",\"text\":\"<think>步骤</think>回答\"}]}}\n\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":42,\"output_tokens\":5}}}\n\n"
        );
        let (failure, output, _, usage) = forward_fixture_with_prefix_and_delay(
            prefix.as_bytes(), body, false, UpstreamWireApi::Responses, Duration::ZERO,
        ).await;
        assert!(failure.is_none());
        assert_eq!(usage.unwrap().input_tokens,42);
        assert!(output.contains("response.reasoning_summary_text.delta"));
        assert!(output.contains("\"delta\":\"步骤\""));
        assert!(output.contains("\"delta\":\"回答\""));
        assert!(!output.contains("<th"));
        assert!(!output.contains("</th"));
    }

    #[tokio::test]
    async fn successful_native_passthrough_and_chat_completion_are_preserved() {
        let native = "event: response.completed\ndata: {\"type\":\"response.completed\"}\n\n";
        let (failure, output) = forward_fixture(native, false, UpstreamWireApi::Responses).await;
        assert!(failure.is_none());
        assert_eq!(output, native);
        let (failure, output) = forward_fixture(
            "data: {\"choices\":[{\"delta\":{\"content\":\"done\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
            false, UpstreamWireApi::ChatCompletions,
        ).await;
        assert!(failure.is_none());
        assert!(output.contains("event: response.completed"));
        assert!(!output.contains("event: response.failed"));
    }

    /// Anthropic 上游：`message_stop` 是完成事件，缺失时按掐断上报而不是伪装成功。
    #[tokio::test]
    async fn anthropic_stream_is_converted_and_truncation_is_reported() {
        let complete = concat!(
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"model\":\"claude-sonnet-5\"}}\n\n",
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"你好\"}}\n\n",
            "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":2}}\n\n",
            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"
        );
        let (failure, output) =
            forward_fixture(complete, false, UpstreamWireApi::AnthropicMessages).await;
        assert!(failure.is_none(), "{failure:?}");
        assert!(output.contains("event: response.output_text.delta"));
        assert!(output.contains("你好"));
        assert!(output.contains("event: response.completed"));
        assert!(!output.contains("event: response.failed"));

        // 少了 message_stop：已有增量不能重放，也不能记成正常结束。
        let truncated = complete
            .split("event: message_delta")
            .next()
            .expect("fixture 由多个事件拼成");
        let (failure, output) =
            forward_fixture(truncated, false, UpstreamWireApi::AnthropicMessages).await;
        assert!(
            failure.expect("流中途断开必须报错").contains("完成事件"),
            "错误原因要能指向缺失的完成事件"
        );
        assert!(output.contains("event: response.failed"));

        // message_delta 只提供停止原因，仍要等真正的 message_stop。
        let without_stop = complete.replace(
            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
            "",
        );
        let (failure, output) =
            forward_fixture(&without_stop, false, UpstreamWireApi::AnthropicMessages).await;
        assert!(failure.unwrap().contains("缺少完成事件"));
        assert!(output.contains("event: response.failed"));
        assert!(!output.contains("event: response.completed"));

        let (failure, output) =
            forward_fixture(complete.trim_end(), false, UpstreamWireApi::AnthropicMessages).await;
        assert!(failure.is_none(), "{failure:?}");
        assert!(output.contains("event: response.completed"));

        let error_tail = format!("{without_stop}event: error\ndata: {{\"type\":\"error\",\"error\":{{\"message\":\"interrupted\"}}}}");
        let damaged = format!("{truncated}data: {{\"type\":\"content_block_delta\",\n\n{complete}");
        for stream in [error_tail, damaged] {
            let (failure, output) =
                forward_fixture(&stream, false, UpstreamWireApi::AnthropicMessages).await;
            assert!(failure.unwrap().contains("错误事件"));
            assert_eq!(output.matches("event: response.failed").count(), 1);
            assert!(!output.contains("event: response.completed"));
            assert!(output.contains("你好"));
        }
    }

    /// 断流原因要带上底层错误，光一句「error decoding response body」分不清是谁断的（#4005）。
    #[tokio::test]
    async fn cut_stream_reports_the_underlying_transport_error() {
        let created = "event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_1\"}}\n\n";
        let (failure, output) =
            forward_fixture(created, true, UpstreamWireApi::Responses).await;
        let failure = failure.expect("流中途断开必须报错");
        assert!(failure.starts_with("error decoding response body: "), "{failure}");
        assert!(failure.contains("unexpected EOF"), "{failure}");
        assert!(!failure.contains("fixture-secret"), "{failure}");
        assert!(crate::gateway::pipeline::stream_cut_off(&failure), "{failure}");
        assert!(output.contains("event: response.failed"), "{output}");
    }

    #[tokio::test]
    async fn stream_prefix_is_forwarded_before_remaining_body() {
        // 代理预读过的 response.created 必须原样补写，不能丢；
        // 剩余 response.completed 继续透传。
        let prefix = concat!(
            "event: response.created\n",
            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_1\"}}\n\n",
        );
        let remainder = concat!(
            "event: response.completed\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\"}}\n\n",
        );
        let (failure, output) = forward_fixture_with_prefix(
            prefix.as_bytes(),
            remainder,
            false,
            UpstreamWireApi::Responses,
        )
        .await;
        assert!(failure.is_none(), "{failure:?}");
        assert!(output.starts_with(prefix), "前缀必须原样先行转发: {output}");
        assert!(output.contains("response.completed"), "{output}");
        assert_eq!(output.matches("event: response.created").count(), 1);
    }

    #[tokio::test]
    async fn native_oversized_event_is_forwarded_and_stream_completes() {
        use std::time::Duration;
        use tokio::time::{sleep, timeout};

        // 超过改写缓冲上限的事件（高分辨率生图等）必须完整转发，随后的
        // response.completed 照常让流以成功结束；过去在这里截断会让 Codex
        // 收不到终态事件，按断流重试并重复计费。上游发完后保持连接，转发层
        // 在收到完成事件后不必等 EOF 也能正确上报成功。
        let upstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = upstream.local_addr().unwrap();
        let upstream_task = tokio::spawn(async move {
            let (mut socket, _) = upstream.accept().await.unwrap();
            let mut request = Vec::new();
            loop {
                let byte = socket.read_u8().await.unwrap();
                request.push(byte);
                if request.ends_with(b"\r\n\r\n") { break; }
            }
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n")
                .await
                .unwrap();
            let mut chunks = vec![b"data:{\"type\":\"response.output_item.done\",\"image\":\"".to_vec()];
            // 20 * 256 KiB = 5 MiB，超过 4 MiB 改写缓冲上限
            for _ in 0..20 {
                chunks.push(vec![b'A'; 256 * 1024]);
            }
            chunks.push(b"\"}\n\n".to_vec());
            chunks.push(b"data:{\"type\":\"response.completed\"}\n\n".to_vec());
            for chunk in chunks {
                socket
                    .write_all(format!("{:X}\r\n", chunk.len()).as_bytes())
                    .await
                    .unwrap();
                socket.write_all(&chunk).await.unwrap();
                socket.write_all(b"\r\n").await.unwrap();
            }
            socket.write_all(b"0\r\n\r\n").await.unwrap();
            sleep(Duration::from_secs(60)).await;
        });

        let response = reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .get(format!("http://{address}/stream?key=fixture-secret"))
            .send()
            .await
            .unwrap();
        let downstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut reader = tokio::net::TcpStream::connect(downstream.local_addr().unwrap())
            .await
            .unwrap();
        let (mut writer, _) = downstream.accept().await.unwrap();
        // 下游必须并发读取：5 MiB 会塞满 TCP 缓冲区，否则转发端写入阻塞。
        let reader_task = tokio::spawn(async move {
            let mut bytes = Vec::new();
            reader.read_to_end(&mut bytes).await.unwrap();
            bytes
        });

        let forwarded = timeout(
            Duration::from_secs(20),
            forward_protocol_proxy_stream(
                &mut writer,
                &[],
                response,
                UpstreamWireApi::Responses,
                None,
                None,
            ),
        )
        .await
        .expect("上游发完终止块后转发必须结束")
        .unwrap()
        .0;
        writer.shutdown().await.unwrap();
        assert!(forwarded.is_none(), "超大事件后有 response.completed，流应判为成功：{forwarded:?}");

        let forwarded_bytes = reader_task.await.unwrap();
        assert!(forwarded_bytes.len() > 5 * 1024 * 1024, "超大事件必须完整转发，收到 {} 字节", forwarded_bytes.len());
        assert!(forwarded_bytes.ends_with(b"data:{\"type\":\"response.completed\"}\n\n"));
        upstream_task.abort();
    }
}

#[cfg(test)]
mod injection_budget_tests {
    use super::{InjectionStopReason, run_injection_attempts};
    use std::time::Duration;

    #[tokio::test]
    async fn injection_stops_when_total_budget_is_exhausted() {
        // 每次尝试都卡住：总预算耗尽后必须返回，而不是跑满次数上限（issue #2681）。
        let outcome = run_injection_attempts(
            Duration::from_millis(120),
            Duration::from_millis(35),
            Duration::from_millis(10),
            10,
            |_attempt, _message| {},
            |_attempt| async {
                tokio::time::sleep(Duration::from_secs(30)).await;
                anyhow::bail!("should never finish");
            },
        )
        .await;

        assert!(!outcome.ready);
        assert_eq!(outcome.reason, InjectionStopReason::BudgetExhausted);
        assert!(outcome.attempts >= 2);
        assert!(
            outcome
                .last_error
                .as_deref()
                .unwrap_or_default()
                .contains("timed out"),
            "应记录超时原因，实际 {:?}",
            outcome.last_error
        );
        assert!(
            outcome.elapsed_ms < 3_000,
            "总耗时必须收敛到预算量级，实际 {} ms",
            outcome.elapsed_ms
        );
    }

    #[tokio::test]
    async fn injection_succeeds_on_later_attempt() {
        let mut calls = 0;
        let outcome = run_injection_attempts(
            Duration::from_secs(5),
            Duration::from_millis(50),
            Duration::from_millis(1),
            10,
            |_attempt, _message| {},
            |_attempt| {
                calls += 1;
                let attempt = calls;
                async move {
                    if attempt == 1 { std::future::pending::<()>().await; }
                    if attempt < 3 {
                        anyhow::bail!("cdp not ready yet");
                    }
                    Ok(())
                }
            },
        )
        .await;

        assert!(outcome.ready);
        assert_eq!(outcome.reason, InjectionStopReason::Succeeded);
        assert_eq!(outcome.attempts, 3);
    }

    #[tokio::test]
    async fn injection_failure_logging_is_throttled() {
        let logged_attempts = std::sync::Arc::new(std::sync::Mutex::new(Vec::<u32>::new()));
        let logged = logged_attempts.clone();

        let outcome = run_injection_attempts(
            Duration::from_millis(400),
            Duration::from_millis(100),
            Duration::from_millis(1),
            10,
            |attempt, message| {
                assert!(message.contains("connect refused"));
                logged.lock().unwrap().push(attempt);
            },
            |_attempt| async { anyhow::bail!("connect refused") },
        )
        .await;

        assert!(!outcome.ready);
        assert!(outcome.attempts >= 20, "失败很快时应尝试足够多次");
        let logged = logged_attempts.lock().unwrap();
        // 首次 + 每 10 次一条；关键是不能随尝试次数线性增长。
        assert_eq!(logged.first().copied(), Some(1));
        assert_eq!(logged.len(), 1 + (outcome.attempts as usize / 10));
        assert!(
            logged.len() * 5 < outcome.attempts as usize,
            "{} 次尝试只应记少量日志，实际 {} 条",
            outcome.attempts,
            logged.len()
        );
    }

    #[test]
    fn macos_open_env_args_passes_no_proxy_and_compat_env_before_args() {
        let extra = vec![
            ("CODEX_API_BASE_URL", "https://localhost:8000/backend-api".to_string()),
        ];
        let no_proxy = vec![
            ("NO_PROXY", "localhost,127.0.0.1,::1".to_string()),
            ("no_proxy", "localhost,127.0.0.1,::1".to_string()),
        ];
        let env_args = super::macos_open_env_args(&extra, &no_proxy);
        assert_eq!(
            env_args,
            vec![
                "--env",
                "CODEX_API_BASE_URL=https://localhost:8000/backend-api",
                "--env",
                "NO_PROXY=localhost,127.0.0.1,::1",
                "--env",
                "no_proxy=localhost,127.0.0.1,::1",
            ]
        );
    }

    #[test]
    fn macos_debug_launch_restarts_when_running_app_compat_state_mismatches() {
        assert_eq!(
            super::select_macos_debug_launch_action_with_compat(true, true, true),
            super::MacosDebugLaunchAction::ReuseRunningDebugApp
        );
        assert_eq!(
            super::select_macos_debug_launch_action_with_compat(true, true, false),
            super::MacosDebugLaunchAction::RestartRunningApp
        );
        assert_eq!(
            super::select_macos_debug_launch_action_with_compat(false, false, false),
            super::MacosDebugLaunchAction::LaunchNew
        );
    }

    #[test]
    fn protocol_proxy_memory_route_skips_redundant_first_hop_reservation_for_gateway() {
        assert_eq!(
            super::protocol_proxy_memory_route(&super::ProxyOpener::Legacy, true),
            None
        );
        assert_eq!(
            super::protocol_proxy_memory_route(&super::ProxyOpener::Legacy, false),
            Some(super::proxy_memory::Route::Direct)
        );
        assert_eq!(
            super::protocol_proxy_memory_route(
                &super::ProxyOpener::Gateway(crate::tools::ToolId::Codex),
                false,
            ),
            Some(super::proxy_memory::Route::Gateway)
        );
        assert_eq!(
            super::protocol_proxy_memory_route(
                &super::ProxyOpener::Gateway(crate::tools::ToolId::Grok),
                false,
            ),
            Some(super::proxy_memory::Route::Gateway)
        );
    }

    #[test]
    fn launch_env_after_codex_stopped_prefers_work_home_when_compat_active() {
        let _lock = crate::paths::settings_path_test_guard();
        let state_dir = tempfile::tempdir().unwrap();
        let prev_state = std::env::var_os(crate::paths::STATE_DIR_ENV);
        unsafe { std::env::set_var(crate::paths::STATE_DIR_ENV, state_dir.path()) };

        let setup_home = || {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(
                dir.path().join("config.toml"),
                "model_provider = \"custom\"\n[model_providers.custom]\nbase_url = \"https://relay.example/v1\"\nexperimental_bearer_token = \"sk-x\"\n",
            )
            .unwrap();
            let db = rusqlite::Connection::open(dir.path().join(".codex-global-state.sqlite")).unwrap();
            db.execute_batch(
                "CREATE TABLE settings (scope TEXT NOT NULL, key TEXT NOT NULL, value TEXT NOT NULL, PRIMARY KEY (scope, key)) WITHOUT ROWID",
            )
            .unwrap();
            dir
        };
        let work_mode = |home: &std::path::Path| -> Option<String> {
            let db = rusqlite::Connection::open(home.join(".codex-global-state.sqlite")).unwrap();
            db.query_row(
                "SELECT value FROM settings WHERE key = 'home-composer-mode-v1'",
                [],
                |row| row.get(0),
            )
            .ok()
        };

        let mut settings = crate::settings::BackendSettings::default();
        settings.chatgpt_compat_enabled = true;
        let fake_app = tempfile::tempdir().unwrap();

        // 1. 兼容登录未实际生效时，不应写入工作首页偏好。
        let inactive_home = setup_home();
        let inactive_instance = super::LaunchInstance {
            codex_home: Some(inactive_home.path().to_path_buf()),
            ..Default::default()
        };
        let _ = super::launch_env_after_codex_stopped(
            &settings,
            fake_app.path(),
            &inactive_instance,
            Vec::new(),
        );
        assert_eq!(work_mode(inactive_home.path()), None, "兼容登录未生效时不应写入");

        // 2. 内存登录已生效（migrate_to_memory 返回 Ok(false)）：停止旧 Codex 后应补写「工作」首页，
        // 且若停止前算出的环境变量为空（如 Windows 上旧代理入口被占用），停止后必须重算补全。
        let memory_home = setup_home();
        let fake_cli = fake_app.path().join("resources").join("codex");
        std::fs::create_dir_all(fake_cli.parent().unwrap()).unwrap();
        std::fs::write(&fake_cli, "stub").unwrap();
        crate::codex_login_proxy::activate(memory_home.path()).unwrap();
        let memory_instance = super::LaunchInstance {
            codex_home: Some(memory_home.path().to_path_buf()),
            ..Default::default()
        };
        let recovered_env = super::launch_env_after_codex_stopped(
            &settings,
            fake_app.path(),
            &memory_instance,
            Vec::new(),
        );
        assert!(
            recovered_env.iter().any(|(k, _)| *k == "CODEX_API_BASE_URL"),
            "停止旧 Codex 后应补齐 CODEX_API_BASE_URL：{recovered_env:?}"
        );
        assert!(
            recovered_env
                .iter()
                .any(|(k, _)| *k == crate::codex_login_proxy::CLI_PATH_ENV),
            "停止旧 Codex 后应补齐 CODEX_CLI_PATH：{recovered_env:?}"
        );
        let memory_mode = work_mode(memory_home.path());
        crate::codex_login_proxy::deactivate().unwrap();

        // 3. 文件登录迁移到内存登录（migrate_to_memory 返回 Ok(true)）：同样应补写「工作」首页。
        let files_home = setup_home();
        crate::chatgpt_compat_apply::reconcile_with(
            files_home.path(),
            true,
            crate::chatgpt_compat_apply::LoginMode::Files,
        )
        .unwrap();
        let files_instance = super::LaunchInstance {
            codex_home: Some(files_home.path().to_path_buf()),
            ..Default::default()
        };
        let _ = super::launch_env_after_codex_stopped(
            &settings,
            fake_app.path(),
            &files_instance,
            Vec::new(),
        );
        let files_mode = work_mode(files_home.path());
        let _ = crate::chatgpt_compat_apply::disable(files_home.path());

        unsafe {
            match prev_state {
                Some(prev) => std::env::set_var(crate::paths::STATE_DIR_ENV, prev),
                None => std::env::remove_var(crate::paths::STATE_DIR_ENV),
            }
        }

        assert_eq!(memory_mode.as_deref(), Some("\"work\""), "Ok(false) 路径应补调 prefer_work_home");
        assert_eq!(files_mode.as_deref(), Some("\"work\""), "Ok(true) 路径应补调 prefer_work_home");
    }

    #[test]
    fn macos_launch_uses_independent_open_even_for_an_unusual_bundle_name() {
        let app = std::path::Path::new(r#"/Applications/Bad" & do shell script "id.app"#);
        let command = super::build_macos_open_command(app, 9229, &[]);
        assert_eq!(&command[..4], ["open", "-n", "-W", "-a"]);
        assert_eq!(command[4], app.to_string_lossy());
        assert_eq!(command[5], "--args");
    }

    #[test]
    fn local_origin_validator_allows_only_empty_and_local_origins() {
        for allowed in [
            "",
            "app://-",
            "tauri://localhost",
            "https://tauri.localhost",
            "http://127.0.0.1:57321",
            "http://localhost:1420",
            "http://[::1]:57321",
        ] {
            assert!(super::is_allowed_local_origin_value(allowed), "{allowed}");
        }
        for rejected in [
            "https://evil.example",
            "http://127.0.0.1.evil.example",
            "http://localhost.attacker.example",
            "null",
            "file:///tmp/x.html",
        ] {
            assert!(!super::is_allowed_local_origin_value(rejected), "{rejected}");
        }
    }

    #[tokio::test]
    async fn ext_and_diagnostics_routes_reject_cross_origin_and_oversized_log_bodies() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let send = |request: Vec<u8>| async move {
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
                .await
                .unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                let (stream, remote) = listener.accept().await.unwrap();
                let _ = super::handle_helper_connection(stream, Some(remote)).await;
            });
            let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
            client.write_all(&request).await.unwrap();
            let mut response = Vec::new();
            client.read_to_end(&mut response).await.unwrap();
            server.await.unwrap();
            String::from_utf8_lossy(&response).into_owned()
        };

        let ext_csrf = send(
            b"POST /ext/demo/hook HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: https://evil.example\r\nContent-Length: 2\r\n\r\n{}"
                .to_vec(),
        )
        .await;
        assert!(ext_csrf.starts_with("HTTP/1.1 403 Forbidden"), "{ext_csrf}");

        let diag_csrf = send(
            b"POST /diagnostics/log HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: https://evil.example\r\nContent-Length: 2\r\n\r\n{}"
                .to_vec(),
        )
        .await;
        assert!(diag_csrf.starts_with("HTTP/1.1 403 Forbidden"), "{diag_csrf}");

        let huge_body = vec![b'a'; super::MAX_DIAGNOSTIC_LOG_BODY_BYTES + 1];
        let mut huge_req = format!(
            "POST /diagnostics/log HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: {}\r\n\r\n",
            huge_body.len()
        )
        .into_bytes();
        huge_req.extend_from_slice(&huge_body);
        let diag_huge = send(huge_req).await;
        assert!(
            diag_huge.starts_with("HTTP/1.1 413 Payload Too Large"),
            "{diag_huge}"
        );
    }

    #[tokio::test]
    async fn dream_skin_image_rejects_cross_origin_requests_before_reading_settings() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, remote) = listener.accept().await.unwrap();
            let _ = super::handle_helper_connection(stream, Some(remote)).await;
        });
        let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
        client
            .write_all(
                b"GET /dream-skin/image HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: https://evil.example\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();
        let mut response = Vec::new();
        client.read_to_end(&mut response).await.unwrap();
        server.await.unwrap();

        let response = String::from_utf8_lossy(&response);
        assert!(response.starts_with("HTTP/1.1 403 Forbidden"), "{response}");
        assert!(!response.contains("Access-Control-Allow-Origin"), "{response}");
    }

    #[test]
    fn dream_skin_image_reader_rejects_files_over_the_response_limit() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("oversized.png");
        let file = std::fs::File::create(&path).unwrap();
        file.set_len((super::MAX_DREAM_SKIN_IMAGE_BYTES + 1) as u64)
            .unwrap();

        assert!(super::read_dream_skin_image(&path).is_none());
    }
}
