use anyhow::{Context, Result};
pub use codex_plus_core::launcher::LaunchOptions;
use codex_plus_core::launcher::{
    BridgeReinjector, CodexExitKind, DefaultLaunchHooks, LaunchHandle, LaunchHooks, launch_and_inject_with_hooks,
};
use codex_plus_core::models::{DeleteResult, ExportResult, SessionRef};
use codex_plus_core::routes::{BridgeContext, BridgeDataService, BridgeRuntimeService};
use codex_plus_core::status::LaunchStatus;
use codex_plus_core::user_scripts::UserScriptManager;
use serde_json::{Value, json};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::time::Duration;

type NavigationHandler = Arc<dyn Fn(Value) -> Result<()> + Send + Sync>;
static NAVIGATION_HANDLER: OnceLock<Mutex<Option<NavigationHandler>>> = OnceLock::new();

/// 显示同一进程中的主窗口；宿主可消费 pending navigation 后通知前端。
pub fn set_navigation_handler(handler: impl Fn(Value) -> Result<()> + Send + Sync + 'static) {
    *NAVIGATION_HANDLER
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = Some(Arc::new(handler));
}

/// 与查询使用同一主目录，关闭设置后立即释放用量索引。
pub fn clear_usage_history() {
    let home = codex_plus_core::codex_sqlite::default_codex_home_dir();
    codex_plus_data::usage_history::clear_history(&home);
}

/// 管理器启动和设置变更时接续证据采集，关闭面板不停止记录。
pub fn sync_usage_history_capture() {
    let home = codex_plus_core::codex_sqlite::default_codex_home_dir();
    let settings = codex_plus_core::paths::default_settings_path();
    if let Err(error) = codex_plus_data::usage_history::sync_provider_capture(&home, &settings) {
        let message = format!("{error:#}");
        if let Err(log_error) = codex_plus_core::diagnostic_log::append_diagnostic_log(
            "usage.provider_capture.start_failed",
            json!({"message":message}),
        ) {
            eprintln!("usage capture failed: {message}; diagnostic log failed: {log_error}");
        }
    }
}

fn show_gui(payload: Value) -> Result<()> {
    let handler = NAVIGATION_HANDLER
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone()
        .context("Codex++ 界面尚未初始化")?;
    handler(payload)
}

type SessionReply = mpsc::Sender<Result<()>>;
type SessionFuture = Pin<Box<dyn Future<Output = ()>>>;
#[derive(Clone)]
struct StartupReply {
    reply: SessionReply,
    state: Arc<Mutex<SessionState>>,
}

impl StartupReply {
    fn send(self, result: Result<()>) -> std::result::Result<(), mpsc::SendError<Result<()>>> {
        if result.is_ok() {
            let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
            if !state.closing {
                state.ready = true;
                record_session_probe(
                    &state.options,
                    state.status_started_at_ms,
                    state.launch_extra_args.clone(),
                );
            }
        }
        self.reply.send(result)
    }
}

struct SessionState {
    ready: bool,
    closing: bool,
    listener_exited: Option<Box<dyn Fn() -> Result<bool> + Send>>,
    attach_only: bool,
    options: LaunchOptions,
    requested_at_ms: u64,
    status_started_at_ms: u64,
    launch_extra_args: Option<Vec<String>>,
}

impl SessionState {
    fn reusable(&self) -> Result<bool> {
        if !self.ready || self.closing {
            return Ok(false);
        }
        // 实际进程已退出时，旧会话可能仍在等待 10 秒的更新交接宽限期。
        match &self.listener_exited {
            Some(exited) => Ok(!exited()?),
            None => Ok(true),
        }
    }
}

/// 本进程 launcher 会话的只读快照，供自动接管的判据使用。
///
/// 为什么需要它：launcher 被当库链接进管理器进程，`launcher_guard_port()` 的文件锁
/// 在同一进程内自证无效（`try_lock_exclusive` 必然成功），所以「我这边是不是已经有
/// 一个在管的会话」只能从内存态读，不能从锁或端口反推。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionSnapshot {
    /// 本进程当前是否存在已就绪的 launcher 会话。
    pub owned: bool,
    /// 会话是否已就绪（注入流程走完）。
    pub ready: bool,
    /// `latest-status.json` 里的状态（`running` / `running_degraded` / …）。
    pub status: Option<String>,
    pub debug_port: Option<u16>,
    /// 已就绪会话实际使用的应用目录，不从旧状态文件推测。
    pub app_dir: Option<PathBuf>,
    /// 本会话启动时实际使用的附加参数；接管已有实例时可能未知。
    pub launch_extra_args: Option<Vec<String>>,
    /// 该会话的状态代际，用来判断是不是同一次启动。
    pub started_at_ms: Option<u64>,
}

/// 会话在运行线程里创建，判据在别的线程读；用一个进程级小结构传递即可，
/// 不必把 `Arc<Mutex<SessionState>>` 暴露出去。
static SESSION_PROBE: OnceLock<Mutex<Option<SessionProbe>>> = OnceLock::new();

#[derive(Clone)]
struct SessionProbe {
    debug_port: u16,
    helper_port: u16,
    app_dir: Option<std::path::PathBuf>,
    started_at_ms: u64,
    launch_extra_args: Option<Vec<String>>,
}

fn session_probe_slot() -> &'static Mutex<Option<SessionProbe>> {
    SESSION_PROBE.get_or_init(|| Mutex::new(None))
}

fn record_session_probe(
    options: &LaunchOptions,
    started_at_ms: u64,
    launch_extra_args: Option<Vec<String>>,
) {
    let probe = SessionProbe {
        debug_port: options.debug_port,
        helper_port: options.helper_port,
        app_dir: options.app_dir.clone(),
        started_at_ms,
        launch_extra_args,
    };
    *session_probe_slot()
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = Some(probe);
}

fn clear_session_probe() {
    *session_probe_slot()
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = None;
}

fn mark_session_closing(state: &Mutex<SessionState>) {
    let mut state = state.lock().unwrap_or_else(|error| error.into_inner());
    state.ready = false;
    state.closing = true;
    clear_session_probe();
}

type SessionRunner = Arc<
    dyn Fn(LaunchOptions, tokio::sync::oneshot::Receiver<SessionStop>, StartupReply) -> SessionFuture
        + Send
        + Sync,
>;
type ActivationRunner = Arc<
    dyn Fn(LaunchOptions, u64, Arc<Mutex<SessionState>>)
            -> Pin<Box<dyn Future<Output = Result<()>>>>
        + Send
        + Sync,
>;

#[derive(Debug)]
struct StartupBusy;

impl std::fmt::Display for StartupBusy {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Codex 正在启动，请稍候再试")
    }
}

impl std::error::Error for StartupBusy {}

#[derive(Debug)]
struct ReportedLaunchFailure(anyhow::Error);

impl std::fmt::Display for ReportedLaunchFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.0, formatter)
    }
}

impl std::error::Error for ReportedLaunchFailure {}

enum RuntimeCommand {
    Start(LaunchOptions, u64, bool, SessionReply),
    Stop(SessionReply),
    StopAfterCodexExit(SessionReply),
    Shutdown(SessionReply),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SessionStop {
    ServiceOnly,
    CodexExited,
}

const SESSION_STOP_TIMEOUT: Duration = Duration::from_secs(15);
const SESSION_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);
/// Windows 默认线程栈仅 1 MiB，异步启动/协议代理状态机在深层嵌套下容易栈溢出；统一加大到 8 MiB。
const RUNTIME_THREAD_STACK_SIZE: usize = 8 * 1024 * 1024;

struct EmbeddedSession {
    stop: Option<tokio::sync::oneshot::Sender<SessionStop>>,
    thread: std::thread::JoinHandle<()>,
    finished: Option<tokio::sync::oneshot::Receiver<()>>,
    state: Arc<Mutex<SessionState>>,
}

impl EmbeddedSession {
    fn is_finished(&self) -> bool {
        self.thread.is_finished()
    }

    fn spawn(
        options: LaunchOptions,
        requested_at_ms: u64,
        attach_only: bool,
        ready: SessionReply,
        runner: SessionRunner,
    ) -> Result<Self> {
        let state = Arc::new(Mutex::new(SessionState {
            ready: false,
            closing: false,
            listener_exited: None,
            attach_only,
            options: options.clone(),
            requested_at_ms,
            status_started_at_ms: requested_at_ms,
            launch_extra_args: None,
        }));
        let ready = StartupReply {
            reply: ready,
            state: state.clone(),
        };
        let (stop, cancelled) = tokio::sync::oneshot::channel();
        let (done, finished) = tokio::sync::oneshot::channel();
        let thread = std::thread::Builder::new()
            .name("codex-plus-session".into())
            .stack_size(RUNTIME_THREAD_STACK_SIZE)
            .spawn(move || {
                match tokio::runtime::Builder::new_current_thread()
                    .thread_stack_size(RUNTIME_THREAD_STACK_SIZE)
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => {
                        tokio::task::LocalSet::new()
                            .block_on(&runtime, runner(options, cancelled, ready));
                        let backend_shutdown = runtime.block_on(
                            codex_plus_core::extension_backend::stop_current_runtime_backends(),
                        );
                        // 核心 helper/CDP 会 spawn 附属任务。销毁 session runtime 后再通知完成，
                        // 避免它们在 GUI 留存期间跨到下次启动。
                        drop(runtime);
                        drop(backend_shutdown);
                    }
                    Err(error) => {
                        let _ = ready.send(Err(error.into()));
                    }
                }
                let _ = done.send(());
            })?;
        Ok(Self {
            stop: Some(stop),
            thread,
            finished: Some(finished),
            state,
        })
    }

    fn request_stop(&mut self, reason: SessionStop) {
        mark_session_closing(&self.state);
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(reason);
        }
    }
}

async fn finish_session(session: &mut Option<EmbeddedSession>, timeout: Duration) -> Result<()> {
    let Some(current) = session.as_ref() else {
        return Ok(());
    };
    // Keep ownership on timeout. A later Start must not overlap this session.
    tokio::time::timeout(timeout, async {
        while !current.is_finished() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("旧 Codex 会话在 {} 秒内未完成清理", timeout.as_secs_f32()))?;
    let current = session.take().expect("finished session is still owned");
    clear_session_probe();
    current
        .thread
        .join()
        .map_err(|_| anyhow::anyhow!("Codex session 运行时异常退出"))
}

async fn stop_session(session: &mut Option<EmbeddedSession>, timeout: Duration, reason: SessionStop) -> Result<()> {
    if let Some(current) = session.as_mut() {
        current.request_stop(reason);
    }
    finish_session(session, timeout).await
}

struct RuntimeWorker {
    commands: tokio::sync::mpsc::UnboundedSender<RuntimeCommand>,
    thread: std::thread::JoinHandle<()>,
}

impl RuntimeWorker {
    fn spawn(runner: SessionRunner, activate: ActivationRunner) -> Result<Self> {
        Self::spawn_with_stop_timeout(runner, activate, SESSION_STOP_TIMEOUT)
    }

    fn spawn_with_stop_timeout(
        runner: SessionRunner,
        activate: ActivationRunner,
        stop_timeout: Duration,
    ) -> Result<Self> {
        let (commands, receiver) = tokio::sync::mpsc::unbounded_channel();
        let (ready, initialized) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("codex-plus-runtime".into())
            .stack_size(RUNTIME_THREAD_STACK_SIZE)
            .spawn(move || {
                let runtime = match tokio::runtime::Builder::new_current_thread()
                    .thread_stack_size(RUNTIME_THREAD_STACK_SIZE)
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => runtime,
                    Err(error) => {
                        let _ = ready.send(Err(anyhow::Error::from(error)));
                        return;
                    }
                };
                let _ = ready.send(Ok(()));
                // LaunchHooks 的 future 不要求 Send，始终留在专用线程的 LocalSet。
                tokio::task::LocalSet::new()
                    .block_on(&runtime, runtime_commands(receiver, runner, activate, stop_timeout));
            })?;
        if let Err(error) = initialized.recv().context("Codex++ 后台运行时初始化失败")? {
            let _ = thread.join();
            return Err(error);
        }
        Ok(Self { commands, thread })
    }
}

enum RuntimeState {
    Idle,
    Running(RuntimeWorker),
    ShuttingDown,
}

impl RuntimeState {
    fn commands_or_start(
        &mut self,
        create: impl FnOnce() -> Result<RuntimeWorker>,
    ) -> Result<tokio::sync::mpsc::UnboundedSender<RuntimeCommand>> {
        if matches!(self, Self::ShuttingDown) {
            anyhow::bail!("Codex++ 正在退出，无法启动新的运行时");
        }
        if matches!(self, Self::Idle) {
            *self = Self::Running(create()?);
        }
        match self {
            Self::Running(worker) => Ok(worker.commands.clone()),
            _ => unreachable!("runtime was initialized above"),
        }
    }

    fn begin_shutdown(&mut self) -> Option<RuntimeWorker> {
        // 与 commands_or_start 使用同一把锁。退出后保持终态，阻止已进入 start
        // 但仍在等锁的宿主工作线程重新初始化浏览器兼容事务。
        match std::mem::replace(self, Self::ShuttingDown) {
            Self::Running(worker) => Some(worker),
            Self::Idle | Self::ShuttingDown => None,
        }
    }
}

static RUNTIME_WORKER: OnceLock<Mutex<RuntimeState>> = OnceLock::new();

fn runtime_commands_sender() -> Result<tokio::sync::mpsc::UnboundedSender<RuntimeCommand>> {
    let mut worker = RUNTIME_WORKER
        .get_or_init(|| Mutex::new(RuntimeState::Idle))
        .lock()
        .map_err(|_| anyhow::anyhow!("Codex++ 后台运行时锁已损坏"))?;
    worker.commands_or_start(|| {
        RuntimeWorker::spawn(
            Arc::new(|options, stop, ready| Box::pin(run_embedded_session(options, stop, ready))),
            Arc::new(|options, started_at_ms, state| {
                Box::pin(async move {
                    activate_existing_codex_app(&options).await?;
                    publish_activated_session(&options, started_at_ms, &state)
                })
            }),
        )
    })
}

fn send_runtime_command(command: impl FnOnce(SessionReply) -> RuntimeCommand) -> Result<()> {
    let (reply, result) = mpsc::channel();
    let command = command(reply);
    let is_stop = matches!(&command, RuntimeCommand::Stop(_) | RuntimeCommand::StopAfterCodexExit(_));
    runtime_commands_sender()?
        .send(command)
        .map_err(|_| anyhow::anyhow!("Codex++ 后台运行时已退出"))?;
    if is_stop {
        result
            .recv_timeout(SESSION_STOP_TIMEOUT + Duration::from_secs(3))
            .context("等待 Codex++ 后台停止命令返回超时或连接已断开")?
    } else {
        result.recv().context("Codex++ 后台运行时未返回结果")?
    }
}

/// 启动官方 Codex 并等待增强初始化完成；宿主应从 blocking 工作线程调用。
/// 连续点击启动时复用当前 session，不创建第二套 helper 或 watchdog。
pub fn start(options: LaunchOptions) -> Result<()> {
    let status_options = options.clone();
    let requested_at_ms = requested_launch_timestamp(&status_options);
    let result =
        send_runtime_command(|reply| RuntimeCommand::Start(options, requested_at_ms, false, reply));
    if let Err(error) = &result
        && !error.is::<StartupBusy>()
        && !error.is::<ReportedLaunchFailure>()
    {
        record_launch_failure(&status_options, requested_at_ms, error);
    }
    result
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchReceipt {
    pub debug_port: u16,
    pub helper_port: u16,
    pub app_dir: std::path::PathBuf,
    pub started_at_ms: u64,
}

/// 与 start 相同，但只从已就绪的本进程会话返回实际端口，不读取旧状态文件猜测。
pub fn start_with_receipt(options: LaunchOptions) -> Result<LaunchReceipt> {
    start(options)?;
    let probe = session_probe_slot()
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let probe = probe.as_ref().context("Codex 启动完成后缺少会话回执")?;
    Ok(LaunchReceipt {
        debug_port: probe.debug_port,
        helper_port: probe.helper_port,
        app_dir: probe.app_dir.clone().context("Codex 会话缺少应用目录")?,
        started_at_ms: probe.started_at_ms,
    })
}

/// 只恢复已有 Codex 的后台服务。调试端点不存在时不启动或重启官方应用。
pub fn resume_if_running(options: LaunchOptions) -> Result<bool> {
    if !codex_plus_core::cdp::wait_for_existing_app_target(
        options.debug_port,
        std::time::Duration::from_secs(3),
    ) {
        return Ok(false);
    }
    let requested_at_ms = requested_launch_timestamp(&options);
    send_runtime_command(|reply| RuntimeCommand::Start(options, requested_at_ms, true, reply))?;
    Ok(true)
}

/// 释放当前 session 的 helper、watchdog 和浏览器兼容状态，保留官方 Codex。
pub fn stop() -> Result<()> {
    send_runtime_command(RuntimeCommand::Stop)
}

/// 管理器已核实当前 Codex 进程退出，结束监控宽限期并等待拓展退出脚本执行完成。
pub fn stop_after_codex_exit() -> Result<()> {
    send_runtime_command(RuntimeCommand::StopAfterCodexExit)
}

/// 退出 Codex++ 时清理所有自有服务并等待专用线程退出，保留官方 Codex。
pub fn shutdown() -> Result<()> {
    let mut worker = RUNTIME_WORKER
        .get_or_init(|| Mutex::new(RuntimeState::Idle))
        .lock()
        .map_err(|_| anyhow::anyhow!("Codex++ 后台运行时锁已损坏"))?;
    let Some(current) = worker.begin_shutdown() else {
        clear_usage_history();
        return Ok(());
    };
    let result = shutdown_worker(current);
    clear_usage_history();
    result
}

/// 读会话快照。纯内存读 + 一次状态文件读，无副作用、不会启动任何东西。
pub fn session_snapshot() -> SessionSnapshot {
    let probe = session_probe_slot()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone();
    let latest = codex_plus_core::status::StatusStore::default()
        .load_latest()
        .ok()
        .flatten();
    // status 取状态文件：它是「注入是否降级」的唯一来源（running_degraded）。
    let status = probe
        .as_ref()
        .and(latest.as_ref().map(|latest| latest.status.clone()));
    SessionSnapshot {
        owned: probe.is_some(),
        ready: probe.is_some(),
        status,
        debug_port: probe
            .as_ref()
            .map(|probe| probe.debug_port)
            .or_else(|| latest.as_ref().and_then(|latest| latest.debug_port)),
        app_dir: probe.as_ref().and_then(|probe| probe.app_dir.clone()),
        launch_extra_args: probe
            .as_ref()
            .and_then(|probe| probe.launch_extra_args.clone()),
        started_at_ms: probe
            .as_ref()
            .map(|probe| probe.started_at_ms)
            .or_else(|| latest.as_ref().map(|latest| latest.started_at_ms)),
    }
}

fn shutdown_worker(current: RuntimeWorker) -> Result<()> {
    let (reply, result) = mpsc::channel();
    let sent = current
        .commands
        .send(RuntimeCommand::Shutdown(reply))
        .is_ok();
    let cleanup = if sent {
        result
            .recv_timeout(SESSION_SHUTDOWN_TIMEOUT + Duration::from_secs(2))
            .context("等待 Codex++ 后台退出结果超时或连接已断开")?
    } else {
        Ok(())
    };
    current
        .thread
        .join()
        .map_err(|_| anyhow::anyhow!("Codex++ 后台运行时异常退出"))?;
    cleanup
}

async fn runtime_commands(
    mut commands: tokio::sync::mpsc::UnboundedReceiver<RuntimeCommand>,
    runner: SessionRunner,
    activate: ActivationRunner,
    stop_timeout: Duration,
) {
    let mut session: Option<EmbeddedSession> = None;
    loop {
        tokio::select! {
            biased;
            command = commands.recv() => {
                match command {
                    Some(RuntimeCommand::Start(options, requested_at_ms, attach_only, ready)) => {
                        if session.as_ref().is_some_and(EmbeddedSession::is_finished) {
                            let _ = finish_session(&mut session, stop_timeout).await;
                        }
                        if let Some(current) = &session {
                            let current_options = {
                                let state = current.state.lock().unwrap_or_else(|error| error.into_inner());
                                if !state.ready && !state.closing {
                                    let _ = ready.send(Err(StartupBusy.into()));
                                    continue;
                                }
                                match state.reusable() {
                                    Ok(true) => Some((state.options.clone(), state.status_started_at_ms, state.launch_extra_args.clone())),
                                    Ok(false) => None,
                                    Err(error) => {
                                        let _ = ready.send(Err(error));
                                        continue;
                                    }
                                }
                            };
                            if let Some((current_options, started_at_ms, launch_extra_args)) = current_options {
                                let result = if attach_only { Ok(()) } else { activate(current_options.clone(), started_at_ms, current.state.clone()).await };
                                let state = current.state.lock().unwrap_or_else(|error| error.into_inner());
                                // 激活跨 await 时旧目标可能已退出，不能把新打开的 App 交给旧 helper。
                                match state.reusable() {
                                    Ok(true) if !current.thread.is_finished() => {
                                        record_session_probe(&current_options, started_at_ms, launch_extra_args);
                                        let _ = ready.send(result);
                                        continue;
                                    }
                                    Err(error) => {
                                        let _ = ready.send(Err(error));
                                        continue;
                                    }
                                    _ => {}
                                }
                            }
                        }
                        // 先等退出中的会话释放 helper/runtime，再走完整启动；不取消已开始的恢复事务。
                        if let Err(error) = finish_session(&mut session, stop_timeout).await
                            && session.is_some()
                        {
                            let _ = ready.send(Err(error));
                            continue;
                        }
                        match EmbeddedSession::spawn(options, requested_at_ms, attach_only, ready.clone(), runner.clone()) {
                            Ok(current) => session = Some(current),
                            Err(error) => { let _ = ready.send(Err(error)); }
                        }
                    }
                    Some(RuntimeCommand::Stop(reply)) => {
                        let result = stop_session(&mut session, stop_timeout, SessionStop::ServiceOnly).await;
                        let _ = reply.send(result);
                    }
                    Some(RuntimeCommand::StopAfterCodexExit(reply)) => {
                        let result = stop_session(&mut session, stop_timeout, SessionStop::CodexExited).await;
                        let _ = reply.send(result);
                    }
                    Some(RuntimeCommand::Shutdown(reply)) => {
                        let result = stop_session(&mut session, stop_timeout.min(SESSION_SHUTDOWN_TIMEOUT), SessionStop::ServiceOnly).await;
                        let _ = reply.send(result);
                        break;
                    }
                    None => {
                        let _ = stop_session(&mut session, stop_timeout.min(SESSION_SHUTDOWN_TIMEOUT), SessionStop::ServiceOnly).await;
                        break;
                    }
                }
            }
            _ = async {
                if let Some(finished) = session.as_mut().and_then(|current| current.finished.as_mut()) { let _ = finished.await; }
                else { std::future::pending::<()>().await; }
            } => {
                if let Some(current) = session.as_mut() {
                    current.finished = None;
                    mark_session_closing(&current.state);
                }
                let _ = finish_session(&mut session, stop_timeout).await;
            }
        }
    }
}

#[derive(Clone)]
struct LauncherHooks {
    attach_only: bool,
    core: Arc<DefaultLaunchHooks>,
    data: Arc<LauncherDataService>,
    runtime: Arc<LauncherRuntimeService>,
    bridge_context: Arc<Mutex<Option<BridgeContext>>>,
    browser_monitor: Arc<Mutex<Option<codex_plus_core::native_browser::BrowserMonitor>>>,
    index_repair_due: Arc<AtomicBool>,
    bound_helper_port: Arc<AtomicU16>,
    session_state: Option<Arc<Mutex<SessionState>>>,
}

impl Default for LauncherHooks {
    fn default() -> Self {
        Self {
            attach_only: false,
            core: Arc::new(DefaultLaunchHooks::default()),
            data: Arc::new(LauncherDataService::default()),
            runtime: Arc::new(LauncherRuntimeService::new(
                9229,
                default_user_script_manager(),
            )),
            bridge_context: Arc::new(Mutex::new(None)),
            browser_monitor: Arc::new(Mutex::new(None)),
            index_repair_due: Arc::new(AtomicBool::new(false)),
            bound_helper_port: Arc::new(AtomicU16::new(0)),
            session_state: None,
        }
    }
}

impl LauncherHooks {
    fn actual_helper_port(&self, fallback: u16) -> u16 {
        let bound = self.bound_helper_port.load(Ordering::SeqCst);
        if bound != 0 {
            return bound;
        }
        self.session_state
            .as_ref()
            .map(|state| {
                state
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .options
                    .helper_port
            })
            .filter(|port| *port != 0)
            .unwrap_or(fallback)
    }

    fn index_repair_checks_setting(&self) -> bool {
        // A sync attempted during startup still gets its first repair if settings
        // change before injection completes. Later checks use the live setting.
        !self.index_repair_due.swap(false, Ordering::SeqCst)
    }

    fn watchdog_bridge_context(&self) -> anyhow::Result<BridgeContext> {
        self.bridge_context
            .lock()
            .map_err(|_| anyhow::anyhow!("bridge context lock poisoned"))?
            .clone()
            .ok_or_else(|| anyhow::anyhow!("bridge context is not initialized"))
    }
}

fn requested_launch_timestamp(options: &LaunchOptions) -> u64 {
    options
        .status_store
        .load_latest()
        .ok()
        .flatten()
        .filter(|latest| latest.status == "starting")
        .map(|latest| latest.started_at_ms)
        .unwrap_or_else(current_timestamp_ms)
}

fn record_launch_failure(options: &LaunchOptions, requested_at_ms: u64, error: &anyhow::Error) {
    let _ = codex_plus_core::diagnostic_log::append_diagnostic_log(
        "launcher.failed",
        json!({ "message": error.to_string() }),
    );
    if options
        .status_store
        .load_latest()
        .ok()
        .flatten()
        .is_some_and(|latest| latest.started_at_ms > requested_at_ms && latest.status != "failed")
    {
        // 旧启动取消后的返回不得把已经保存的新请求覆盖为 failed。
        return;
    }
    let _ = options.status_store.save_latest(&LaunchStatus {
        status: "failed".to_string(),
        message: error.to_string(),
        started_at_ms: requested_at_ms,
        debug_port: Some(options.debug_port),
        helper_port: Some(options.helper_port),
        codex_app: options
            .app_dir
            .as_ref()
            .map(|path| path.to_string_lossy().to_string()),
        aumid: None,
        ..LaunchStatus::default()
    });
}

async fn run_embedded_session(
    options: LaunchOptions,
    mut stop: tokio::sync::oneshot::Receiver<SessionStop>,
    ready: StartupReply,
) {
    let requested_at_ms = ready
        .state
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .requested_at_ms;
    let hooks = LauncherHooks {
        attach_only: ready
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .attach_only,
        session_state: Some(ready.state.clone()),
        ..LauncherHooks::default()
    };
    let mut stopped_by_host = false;
    let mut ready = Some(ready);
    let guard = match acquire_single_instance_guard(options.debug_port) {
        Ok(guard) => guard,
        Err(error) => {
            record_launch_failure(&options, requested_at_ms, &error);
            if let Some(ready) = ready.take() {
                let _ = ready.send(Err(ReportedLaunchFailure(error).into()));
            }
            return;
        }
    };
    sync_usage_history_capture();
    // 启动包含 spawn_blocking 的数据库/系统浏览器事务；停止请求要等它们完成，
    // 再销毁 monitor owner，不能直接取消 future 让已开始的系统改写失去恢复句柄。
    let result = match launcher_session(options.clone(), &hooks, &mut ready, guard.is_some()).await
    {
        Ok(Some(handle)) => {
            let outcome = run_periodic_until_exit(
                wait_for_session_exit_or_stop(handle.monitor_codex_exit(), &mut stop),
                std::time::Duration::from_secs(30 * 60),
                || {
                    repair_session_index_automatically(
                        hooks.index_repair_checks_setting(),
                        Some(handle.debug_port),
                    )
                },
            )
            .await;
            mark_session_closing(hooks.session_state.as_ref().unwrap());
            hooks.core.stop_bridge_watchdog().await;
            match outcome {
                Some(result) => handle.finish_codex_exit(result).await,
                None => {
                    handle.stop_isolated_api_quota_gate().await;
                    stopped_by_host = true;
                    Ok(())
                }
            }
        }
        Ok(None) => Ok(()),
        Err(error) => Err(error),
    };
    // 启动中取消也要显式清理。不能依赖进程退出，否则 GUI 仍在时端口和系统浏览器会残留。
    mark_session_closing(hooks.session_state.as_ref().unwrap());
    let actual_helper_port = hooks.actual_helper_port(options.helper_port);
    hooks.shutdown_helper(actual_helper_port).await;
    hooks.stop_native_browser_compatibility().await;
    if stopped_by_host {
        let started_at_ms = hooks
            .session_state
            .as_ref()
            .unwrap()
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .status_started_at_ms;
        if let Err(error) =
            save_stopped_service_status_if_current(&options.status_store, started_at_ms)
        {
            let _ = codex_plus_core::diagnostic_log::append_diagnostic_log(
                "launcher.stop_status_failed",
                json!({ "message": error.to_string() }),
            );
        }
    }
    drop(guard);
    if let Err(error) = result {
        record_launch_failure(&options, requested_at_ms, &error);
        if let Some(ready) = ready.take() {
            let _ = ready.send(Err(ReportedLaunchFailure(error).into()));
        }
    }
}

fn save_stopped_service_status_if_current(
    store: &codex_plus_core::status::StatusStore,
    started_at_ms: u64,
) -> Result<bool> {
    let Some(mut latest) = store.load_latest()? else {
        return Ok(false);
    };
    if latest.started_at_ms != started_at_ms || latest.status == "stopped" {
        // 新的重启请求和自然退出终态都由它们自己的生命周期管理。
        return Ok(false);
    }
    latest.status = "stopped".to_string();
    latest.message = "Codex++ 后台增强服务已停止，未关闭官方 Codex。".to_string();
    latest.phase = None;
    latest.progress = None;
    store.save_latest(&latest)?;
    Ok(true)
}

async fn launcher_session(
    mut options: LaunchOptions,
    hooks: &LauncherHooks,
    ready: &mut Option<StartupReply>,
    owns_guard: bool,
) -> Result<Option<LaunchHandle>> {
    if !owns_guard {
        anyhow::ensure!(
            !hooks.attach_only,
            "已有 Codex++ 后台服务正在运行，不能重复恢复"
        );
        // 多开实例必须是一个独立进程：每个实例有自己的 `--user-data-dir` 和调试端口，
        // 复用主实例只会让目标端口永远无人监听（issue #2684）。走到这里说明本实例
        // 的 guard 锁没拿到，绝大多数是主实例的默认 guard 端口覆盖了
        // `CODEX_PLUS_LAUNCHER_GUARD_PORT`，所以直接失败并说明原因，不激活已有窗口。
        if multi_instance_mode() {
            anyhow::bail!(
                "Codex 多开实例未能获得独立的启动锁（guard 端口 {}），已停止，避免误接管主实例。\
                 请确认主 Codex 正常后再试；若反复出现，请附 codex-plus.log 中 \
                 launcher.already_running 那一行。",
                codex_plus_core::ports::launcher_guard_port()
            );
        }
        // 读取已有运行态记录，沿用持有者的实际端口、启动时间戳与 AUMID，
        // 避免端口发生偏移时探错端口，或覆盖 started_at_ms 破坏原宿主退出时的终态写入。
        let existing_running = options
            .status_store
            .load_latest()
            .ok()
            .flatten()
            .filter(|status| matches!(status.status.as_str(), "running" | "running_degraded"));
        if let Some(existing) = &existing_running {
            if let Some(port) = existing.debug_port.filter(|port| *port > 0) {
                options.debug_port = port;
            }
            if let Some(port) = existing.helper_port.filter(|port| *port > 0) {
                options.helper_port = port;
            }
            if options.app_dir.is_none()
                && let Some(app_dir) = existing
                    .codex_app
                    .as_deref()
                    .filter(|value| !value.trim().is_empty())
            {
                options.app_dir = Some(PathBuf::from(app_dir));
            }
        }
        if codex_plus_core::watcher::find_codex_processes().is_empty()
            && !codex_plus_core::watcher::cdp_listening(options.debug_port)
        {
            anyhow::bail!("已有 Codex++ 启动服务正在运行，请退出旧版本后再启动 Codex");
        }
        let started_at_ms = existing_running
            .as_ref()
            .map(|existing| existing.started_at_ms)
            .filter(|ts| *ts > 0)
            .or_else(|| {
                ready.as_ref().map(|reply| {
                    reply
                        .state
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .requested_at_ms
                })
            })
            .unwrap_or_else(current_timestamp_ms);
        let preserved_aumid = existing_running
            .as_ref()
            .and_then(|existing| existing.aumid.clone());
        activate_and_write_running_status(&options, started_at_ms, preserved_aumid).await?;
        if let Some(ready) = ready.take() {
            let _ = ready.send(Ok(()));
        }
        return Ok(None);
    }
    let started = std::time::Instant::now();
    let handle = launch_and_inject_with_hooks(options, hooks).await?;
    let _ = codex_plus_core::diagnostic_log::append_diagnostic_log(
        "launcher.startup_phase",
        json!({"phase": "launch_and_inject", "elapsed_ms": started.elapsed().as_millis()}),
    );
    if let Some(ready) = ready.take() {
        #[cfg(windows)]
        let listener_exited = hooks.core.packaged_listener_exit_probe().await;
        {
            let mut state = ready
                .state
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            #[cfg(windows)]
            {
                state.listener_exited = listener_exited;
            }
            state.options.app_dir = Some(handle.app_dir.clone());
            state.options.debug_port = handle.debug_port;
            state.options.helper_port = handle.helper_port;
            // 「重启」许可只对这一次启动有效：之后再点「启动」复用本会话激活时，
            // 不能沿用它去结束用户另开的 Codex。
            state.options.replace_blocking_main_instance = false;
            state.status_started_at_ms = handle
                .status_store
                .load_latest()
                .ok()
                .flatten()
                .map(|status| status.started_at_ms)
                .unwrap_or(state.requested_at_ms);
        }
        let _ = ready.send(Ok(()));
    }
    Ok(Some(handle))
}

async fn activate_and_write_running_status(
    options: &LaunchOptions,
    started_at_ms: u64,
    preserved_aumid: Option<String>,
) -> Result<()> {
    activate_existing_codex_app(options).await?;
    write_activated_running_status(options, started_at_ms, preserved_aumid)
}

fn write_activated_running_status(
    options: &LaunchOptions,
    started_at_ms: u64,
    preserved_aumid: Option<String>,
) -> Result<()> {
    let existing = options
        .status_store
        .load_latest()
        .ok()
        .flatten()
        .filter(|status| matches!(status.status.as_str(), "running" | "running_degraded"));
    let aumid = preserved_aumid.or_else(|| existing.as_ref().and_then(|s| s.aumid.clone()));
    let status = existing
        .as_ref()
        .map(|s| s.status.clone())
        .unwrap_or_else(|| "running".to_string());
    options.status_store.save_latest(&LaunchStatus {
        status,
        message: "Existing Codex instance activated".to_string(),
        started_at_ms,
        debug_port: Some(options.debug_port),
        helper_port: Some(options.helper_port),
        codex_app: options
            .app_dir
            .as_ref()
            .map(|path| path.to_string_lossy().to_string()),
        aumid,
        ..LaunchStatus::default()
    })
}

fn publish_activated_session(
    options: &LaunchOptions,
    started_at_ms: u64,
    state: &Mutex<SessionState>,
) -> Result<()> {
    let state = state.lock().unwrap_or_else(|error| error.into_inner());
    anyhow::ensure!(state.reusable()?, "原 Codex 会话已退出，正在重新准备后台服务");
    write_activated_running_status(options, started_at_ms, None)
}

async fn wait_for_session_exit_or_stop(
    exit: impl std::future::Future<Output = Result<CodexExitKind>>,
    stop: &mut tokio::sync::oneshot::Receiver<SessionStop>,
) -> Option<Result<CodexExitKind>> {
    tokio::select! {
        biased;
        result = exit => Some(result),
        reason = stop => match reason {
            Ok(SessionStop::CodexExited) => Some(Ok(CodexExitKind::Stopped)),
            Ok(SessionStop::ServiceOnly) | Err(_) => None,
        },
    }
}

// App exit and host stop share this lifetime: neither cancels a started repair.
async fn run_periodic_until_exit<F, T, C, W>(
    exit: F,
    interval: std::time::Duration,
    mut check: C,
) -> T
where
    F: std::future::Future<Output = T>,
    C: FnMut() -> W,
    W: std::future::Future<Output = ()>,
{
    tokio::pin!(exit);
    // The initial index check runs only after App launch/injection. Keep all started
    // transactions inside this lifetime and do not start one after App exit.
    let mut delay = std::time::Duration::ZERO;
    loop {
        tokio::select! {
            biased;
            result = &mut exit => return result,
            _ = tokio::time::sleep(delay) => {
                check().await;
                delay = interval;
            },
        }
    }
}

async fn repair_session_index_automatically(check_setting: bool, debug_port: Option<u16>) {
    let result = tokio::task::spawn_blocking(move || -> anyhow::Result<
        Option<codex_plus_data::SessionIndexRepairReport>,
    > {
        // 索引修复只补 thread_items 投影，不改 provider；由独立的
        // sessionIndexRepairEnabled 门控，与 provider sync 的批量改写分开（#2846）。
        if check_setting
            && !codex_plus_core::settings::SettingsStore::default()
                .load()?
                .session_index_repair_enabled
        {
            return Ok(None);
        }
        let report = codex_plus_data::repair_session_index(None)?;
        let _ = codex_plus_core::diagnostic_log::append_diagnostic_log(
            "launcher.session_index_repair.completed",
            json!({
                "elapsed_ms": report.elapsed_ms,
                "scanned_files": report.scanned_files,
                "cached_files": report.cached_files,
                "repaired_items": report.repaired_items,
            }),
        );
        Ok(Some(report))
    })
    .await
    .map_err(anyhow::Error::from)
    .and_then(|result| result);
    match result {
        Ok(Some(report)) => {
            codex_plus_core::history_turn_recovery::after_index_repair(
                debug_port,
                report.aborted_reason.is_some(),
                report.checked_at_ms,
            );
        }
        Ok(None) => {}
        Err(error) => {
            let _ = codex_plus_core::diagnostic_log::append_diagnostic_log(
                "launcher.session_index_repair.failed",
                json!({ "message": error.to_string() }),
            );
        }
    }
}

/// 「激活已有实例」路径上的供应商同步与会话索引修复。
///
/// 两件事由独立开关控制（#2846）：
/// - providerSyncEnabled：启动/激活时做供应商同步（批量改写会话 model_provider），
///   前后各取一次 app state 快照；
/// - sessionIndexRepairEnabled：激活路径没有启动后 monitor，在这里补跑索引修复。
/// 同步失败只记日志——用户这次点击的诉求是把已有窗口拉到前台，不能因同步失败而中止。
async fn run_activation_provider_sync(
    hooks: &LauncherHooks,
    settings: &codex_plus_core::settings::BackendSettings,
) {
    if settings.provider_sync_enabled {
        let home = codex_plus_core::relay_config::default_codex_home_dir();
        codex_plus_core::codex_app_state::capture_app_state_snapshot_nonfatal(
            &home,
            "launcher.activate_existing.before",
        );
        if let Err(error) = hooks.run_provider_sync().await {
            let _ = codex_plus_core::diagnostic_log::append_diagnostic_log(
                "launcher.activate_existing_provider_sync.failed",
                json!({ "message": error.to_string() }),
            );
        }
        codex_plus_core::codex_app_state::sync_app_state_after_provider_switch_nonfatal(
            &home,
            "launcher.activate_existing.after_provider_sync",
        );
    }
    // 索引修复走自己的开关；不开 provider sync 的用户也会想修历史会话。
    repair_session_index_automatically(
        hooks.index_repair_checks_setting(),
        session_snapshot().debug_port,
    )
    .await;
}

fn current_timestamp_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// 当前进程是不是「Codex 多开」worker。
///
/// 多开 worker 会在自己的进程里跑一套 launcher 会话，因此这里读的是进程环境变量，
/// 与 `codex-plus-core` 里判断隔离实例用的是同一个标记。
fn multi_instance_mode() -> bool {
    std::env::var_os("CODEX_PLUS_MULTI_INSTANCE").is_some_and(|value| value == "1")
}

fn acquire_single_instance_guard(
    debug_port: u16,
) -> anyhow::Result<Option<codex_plus_core::ports::LoopbackPortGuard>> {
    match try_acquire_single_instance_guard() {
        Ok(guard) => {
            if let Some(fallback_lock_path) = guard.fallback_path() {
                log_launcher_guard_fallback(fallback_lock_path);
            }
            Ok(Some(guard))
        }
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::AddrInUse
            ) =>
        {
            log_launcher_already_running(debug_port);
            // 锁可能属于另一个 Codex++ 主进程；绝不能按旧 launcher 名称终止它。
            Ok(None)
        }
        Err(error) => Err(error)
            .with_context(|| {
                format!(
                    "failed to acquire launcher guard port {}",
                    codex_plus_core::ports::launcher_guard_port()
                )
            })
            .map(Some),
    }
}

fn try_acquire_single_instance_guard() -> std::io::Result<codex_plus_core::ports::LoopbackPortGuard>
{
    codex_plus_core::ports::acquire_resilient_loopback_port_guard(
        codex_plus_core::ports::launcher_guard_port(),
    )
}

fn log_launcher_guard_fallback(fallback_lock_path: &Path) {
    let _ = codex_plus_core::diagnostic_log::append_diagnostic_log(
        "launcher.guard_fallback",
        json!({
            "requested_guard_port": codex_plus_core::ports::launcher_guard_port(),
            "fallback_lock_path": fallback_lock_path
        }),
    );
}

async fn activate_existing_codex_app(options: &LaunchOptions) -> anyhow::Result<()> {
    let hooks = LauncherHooks::default();
    let settings = hooks.load_settings().await?;
    let app_dir = hooks.resolve_app_dir(options.app_dir.as_deref(), &settings)?;
    let has_pending_recovery = hooks.has_pending_remote_control_session_recoveries();
    let blocking_process_ids = if has_pending_recovery {
        codex_plus_core::watcher::find_session_index_cleanup_blocking_processes()
    } else {
        Vec::new()
    };
    if should_finalize_pending_remote_control_recovery(has_pending_recovery, &blocking_process_ids)
    {
        hooks.run_remote_control_session_recovery().await?;
    } else if has_pending_recovery {
        let _ = codex_plus_core::diagnostic_log::append_diagnostic_log(
            "launcher.remote_control_session_finalization_deferred_existing_app",
            json!({"blocking_process_ids": blocking_process_ids}),
        );
    }
    // 快捷方式启动且 Codex 已在运行时，这里会走到「激活已有实例」的早退分支。
    // 过去该分支直接返回，跳过了完整启动流程里的供应商同步与会话索引修复，
    // 于是「切换登录方式后 model_provider 没跟着切换」「历史会话没被自动修复」，
    // 只有管理工具的「重启」才生效（issue #2080）。失败不阻断激活，只记日志。
    run_activation_provider_sync(&hooks, &settings).await;
    codex_plus_core::launcher::ensure_chatgpt_compat_reconciled(
        &codex_plus_core::relay_config::default_codex_home_dir(),
        &settings,
    )
    .await?;
    if let Err(error) = codex_plus_core::relay_config::ensure_managed_session_provider_in_home(
        &codex_plus_core::relay_config::default_codex_home_dir(),
        &settings,
    ) {
        let _ = codex_plus_core::diagnostic_log::append_diagnostic_log(
            "launcher.managed_session_provider_repair_failed",
            json!({ "message": error.to_string(), "phase": "activate_existing" }),
        );
    }
    let launch_result = hooks
        .launch_codex(
            &app_dir,
            options.debug_port,
            &settings,
            &settings.codex_extra_args,
            &codex_plus_core::launcher::LaunchInstance::from_options(&options),
        )
        .await;
    if settings.enhancements_enabled && let Ok(launch) = &launch_result {
        anyhow::ensure!(codex_plus_core::ports::can_connect_loopback_port(options.helper_port),
            "Codex 已打开，原后台增强服务不可用，请重启 Codex++ 后重试。");
        wait_for_existing_bridge(launch.debug_port().unwrap_or(options.debug_port)).await?;
    }
    if settings.native_model_modules_requested()
        && let Ok(launch) = &launch_result
        && let Err(error) = hooks
            .apply_native_module_patches_on_launch(launch.debug_port().unwrap_or(options.debug_port))
            .await
    {
        let _ = codex_plus_core::diagnostic_log::append_diagnostic_log(
            "launcher.native_module_patch_failed",
            json!({"message": error.to_string(), "phase": "activate_existing"}),
        );
    }
    #[cfg(windows)]
    let process_ids = activation_process_ids(
        &launch_result,
        codex_plus_core::watcher::find_codex_processes_for_debug_port,
    );
    #[cfg(not(windows))]
    let process_ids = codex_plus_core::watcher::find_codex_processes();
    #[cfg(windows)]
    let activated = process_ids
        .iter()
        .copied()
        .any(codex_plus_core::windows_activate_process_window);
    #[cfg(not(windows))]
    let activated = false;
    let helper_available = !settings.enhancements_enabled
        || codex_plus_core::ports::can_connect_loopback_port(options.helper_port);
    let _ = codex_plus_core::diagnostic_log::append_diagnostic_log(
        "launcher.activate_existing_codex",
        json!({
            "app_dir": app_dir.to_string_lossy(),
            "debug_port": options.debug_port,
            "helper_port": options.helper_port,
            "requested_helper_port": options.helper_port,
            "process_ids": process_ids,
            "activated": activated,
            "helper_available": helper_available,
            "launch_ok": launch_result.is_ok(),
            "launch_error": launch_result.as_ref().err().map(|error| error.to_string())
        }),
    );
    launch_result.map(|_| ())
}

// 包上下文可能改选端口。失败或端口不明确时不能把其他实例的窗口翻到前台。
#[cfg(any(windows, test))]
fn activation_process_ids(
    launch: &Result<codex_plus_core::launcher::CodexLaunch>,
    find_for_port: impl FnOnce(u16) -> Vec<u32>,
) -> Vec<u32> {
    launch
        .as_ref()
        .ok()
        .and_then(|launch| launch.debug_port())
        .map(find_for_port)
        .unwrap_or_default()
}

fn should_finalize_pending_remote_control_recovery(
    has_pending_recovery: bool,
    blocking_process_ids: &[u32],
) -> bool {
    has_pending_recovery && blocking_process_ids.is_empty()
}

async fn wait_for_existing_bridge(debug_port: u16) -> anyhow::Result<()> {
    let wait = async {
        loop {
            if codex_plus_core::launcher::bridge_health_ok(debug_port).await.unwrap_or(false) {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(20), wait).await
        .context("Codex 已打开，但后台增强桥接尚未恢复。请稍后重试，或重启持有该实例的 Codex++。")
}

fn log_launcher_already_running(debug_port: u16) {
    let _ = codex_plus_core::diagnostic_log::append_diagnostic_log(
        "launcher.already_running",
        json!({
            "guard_port": codex_plus_core::ports::launcher_guard_port(),
            "debug_port": debug_port
        }),
    );
}

#[async_trait::async_trait(?Send)]
impl LaunchHooks for LauncherHooks {
    fn resolve_app_dir(
        &self,
        app_dir: Option<&std::path::Path>,
        settings: &codex_plus_core::settings::BackendSettings,
    ) -> anyhow::Result<std::path::PathBuf> {
        self.core.resolve_app_dir(app_dir, settings)
    }

    fn select_debug_port(&self, requested: u16) -> u16 {
        if self.attach_only {
            requested
        } else {
            self.core.select_debug_port(requested)
        }
    }

    fn select_helper_port(&self, requested: u16) -> u16 {
        if self.attach_only {
            requested
        } else {
            self.core.select_helper_port(requested)
        }
    }

    async fn load_settings(&self) -> anyhow::Result<codex_plus_core::settings::BackendSettings> {
        self.core.load_settings().await
    }

    async fn start_native_browser_compatibility(
        &self,
        settings: &codex_plus_core::settings::BackendSettings,
    ) {
        let started = std::time::Instant::now();
        let monitor = codex_plus_core::native_browser::start_monitor(
            settings.enhancements_enabled
                && settings.codex_app_native_browser_require_identification,
        )
        .await;
        *self
            .browser_monitor
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = monitor;
        let _ = codex_plus_core::diagnostic_log::append_diagnostic_log(
            "launcher.startup_phase",
            json!({"phase": "native_browser", "elapsed_ms": started.elapsed().as_millis()}),
        );
    }

    async fn stop_native_browser_compatibility(&self) {
        let monitor = self
            .browser_monitor
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(monitor) = monitor {
            monitor.stop().await;
        }
    }

    fn cleanup_unsupported_config(
        &self,
        settings: &codex_plus_core::settings::BackendSettings,
    ) -> anyhow::Result<()> {
        self.core.cleanup_unsupported_config(settings)
    }

    async fn run_provider_sync(&self) -> anyhow::Result<()> {
        // issue #2160：同步失败不再中断启动。前置读取（典型是 .codex-global-state.json
        // 为空或被截断）失败时，provider sync 返回 Skipped 并带上底层 serde_json 原文；
        // 以前这里用 `?` 把它变成致命的，用户看到一句无从下手的英文就直接退出了。
        // 口径与 run_activation_provider_sync 一致：失败只记诊断日志，不阻断启动。
        self.index_repair_due.store(true, Ordering::SeqCst);
        let started = std::time::Instant::now();
        let outcome =
            tokio::task::spawn_blocking(codex_plus_data::provider_sync::run_startup_provider_sync).await;
        match outcome {
            Ok(result) => {
                let _ = codex_plus_core::diagnostic_log::append_diagnostic_log(
                    "launcher.startup_phase",
                    json!({
                        "phase": "provider_sync",
                        "elapsed_ms": started.elapsed().as_millis(),
                        "status": format!("{:?}", result.status),
                        "skipped_rollouts": result.skipped_locked_rollout_files.len(),
                    }),
                );
                if let Err(error) = require_completed_provider_sync(&result.status, &result.message)
                {
                    let _ = codex_plus_core::diagnostic_log::append_diagnostic_log(
                        "launcher.provider_sync.degraded",
                        json!({
                            "status": format!("{:?}", result.status),
                            "message": error.to_string(),
                        }),
                    );
                }
            }
            Err(error) => {
                let _ = codex_plus_core::diagnostic_log::append_diagnostic_log(
                    "launcher.startup_phase",
                    json!({
                        "phase": "provider_sync",
                        "elapsed_ms": started.elapsed().as_millis(),
                        "status": "task_failed",
                    }),
                );
                let _ = codex_plus_core::diagnostic_log::append_diagnostic_log(
                    "launcher.provider_sync.degraded",
                    json!({ "message": format!("provider sync task failed: {error}") }),
                );
            }
        }
        // The pending repair survives degraded sync and runs after injection,
        // or in the activation helper when there is no session monitor.
        Ok(())
    }

    fn has_pending_remote_control_session_recoveries(&self) -> bool {
        codex_plus_core::paths::default_pending_remote_control_recovery_path().exists()
    }

    fn remote_control_session_recovery_is_safe_to_run(&self) -> bool {
        codex_plus_core::watcher::find_session_index_cleanup_blocking_processes().is_empty()
    }

    fn codex_desktop_running(&self) -> bool {
        !codex_plus_core::watcher::find_session_index_cleanup_blocking_processes().is_empty()
    }

    async fn run_remote_control_session_recovery(&self) -> anyhow::Result<()> {
        let outcomes = tokio::task::spawn_blocking(|| {
            let requests = codex_plus_core::remote_control_recovery::load_pending_remote_control_recoveries(None)?;
            let settings = codex_plus_core::settings::SettingsStore::default()
                .load()?;
            let mut outcomes = Vec::with_capacity(requests.len());
            for request in requests {
                let current_profile = settings
                    .relay_profiles
                    .iter()
                    .find(|profile| profile.id == request.profile_id);
                if remote_control_recovery_is_superseded_by_openai(&settings, &request) {
                    let completion_error =
                        codex_plus_core::remote_control_recovery::complete_matching_remote_control_recovery(
                            None,
                            &request,
                        )
                        .err()
                        .map(|error| error.to_string());
                    let completed = completion_error.is_none();
                    outcomes.push((
                        request,
                        codex_plus_data::ProviderSyncResult {
                            status: if completed {
                                codex_plus_data::ProviderSyncStatus::Synced
                            } else {
                                codex_plus_data::ProviderSyncStatus::Skipped
                            },
                            message: if completed {
                                "Remote Control session finalization discarded after switching to OpenAI session identity".to_string()
                            } else {
                                "Remote Control session finalization could not discard the superseded recovery request".to_string()
                            },
                            target_provider: "openai".to_string(),
                            backup_dir: None,
                            changed_session_files: 0,
                            sqlite_rows_updated: 0,
                            sqlite_provider_rows_updated: 0,
                            sqlite_user_event_rows_updated: 0,
                            sqlite_cwd_rows_updated: 0,
                            sqlite_catalog_rows_inserted: 0,
                            sqlite_catalog_rows_removed: 0,
                            updated_workspace_roots: 0,
                            skipped_locked_rollout_files: Vec::new(),
                            encrypted_content_warning: None,
                            repair_audit: codex_plus_data::ProviderSyncAudit::default(),
                            recovery_journal_path: None,
                            recovery_errors: Vec::new(),
                            database_outcomes: Vec::new(),
                        },
                        completion_error,
                    ));
                    continue;
                }
                let request_is_current = settings.active_relay_id == request.profile_id
                    && current_profile.is_some_and(|profile| {
                    codex_plus_core::remote_control_recovery::config_generation(
                        profile,
                        &request.target_provider,
                    ) == request.config_generation
                });
                if !request_is_current {
                    outcomes.push((
                        request,
                        codex_plus_data::ProviderSyncResult {
                            status: codex_plus_data::ProviderSyncStatus::Skipped,
                            message: "Remote Control session finalization deferred after relay profile changed".to_string(),
                            target_provider: String::new(),
                            backup_dir: None,
                            changed_session_files: 0,
                            sqlite_rows_updated: 0,
                            sqlite_provider_rows_updated: 0,
                            sqlite_user_event_rows_updated: 0,
                            sqlite_cwd_rows_updated: 0,
                            sqlite_catalog_rows_inserted: 0,
                            sqlite_catalog_rows_removed: 0,
                            updated_workspace_roots: 0,
                            skipped_locked_rollout_files: Vec::new(),
                            encrypted_content_warning: None,
                            repair_audit: codex_plus_data::ProviderSyncAudit::default(),
                            recovery_journal_path: None,
                            recovery_errors: Vec::new(),
                            database_outcomes: Vec::new(),
                        },
                        None,
                    ));
                    continue;
                }
                let result = codex_plus_data::run_remote_control_session_finalization_for_thread_with_target(
                    None,
                    &request.thread_id,
                    &request.target_provider,
                );
                let completed = result.status == codex_plus_data::ProviderSyncStatus::Synced
                    && result.target_provider == request.target_provider
                    && result.skipped_locked_rollout_files.is_empty();
                let completion_error = if completed {
                    codex_plus_core::remote_control_recovery::complete_matching_remote_control_recovery(
                        None,
                        &request,
                    )
                    .err()
                    .map(|error| error.to_string())
                } else {
                    None
                };
                outcomes.push((request, result, completion_error));
            }
            Ok::<_, anyhow::Error>(outcomes)
        })
        .await
        .map_err(|error| anyhow::anyhow!("Remote Control session recovery task failed: {error}"))?;
        match outcomes {
            Ok(outcomes) => {
                for (request, result, completion_error) in outcomes {
                    let _ = codex_plus_core::diagnostic_log::append_diagnostic_log(
                        "launcher.remote_control_session_finalization",
                        json!({
                            "thread_id": request.thread_id,
                            "profile_id": request.profile_id,
                            "target_provider": request.target_provider,
                            "config_generation": request.config_generation,
                            "status": result.status,
                            "message": result.message,
                            "completion_error": completion_error
                        }),
                    );
                }
            }
            Err(error) => {
                let _ = codex_plus_core::diagnostic_log::append_diagnostic_log(
                    "launcher.remote_control_session_finalization_failed_nonfatal",
                    json!({"message": error.to_string()}),
                );
            }
        }
        Ok(())
    }

    async fn apply_active_relay_profile(
        &self,
        settings: &codex_plus_core::settings::BackendSettings,
    ) -> anyhow::Result<()> {
        self.core.apply_active_relay_profile(settings).await
    }

    async fn ensure_active_protocol_proxy_config(
        &self,
        settings: &codex_plus_core::settings::BackendSettings,
    ) -> anyhow::Result<()> {
        self.core
            .ensure_active_protocol_proxy_config(settings)
            .await
    }

    async fn start_helper(&self, helper_port: u16) -> anyhow::Result<()> {
        self.bound_helper_port.store(helper_port, Ordering::SeqCst);
        self.core.start_helper(helper_port).await
    }

    async fn launch_codex(
        &self,
        app_dir: &Path,
        debug_port: u16,
        settings: &codex_plus_core::settings::BackendSettings,
        extra_args: &[String],
        instance: &codex_plus_core::launcher::LaunchInstance,
    ) -> anyhow::Result<codex_plus_core::launcher::CodexLaunch> {
        if self.attach_only {
            anyhow::ensure!(
                codex_plus_core::cdp::wait_for_existing_app_target(
                    debug_port,
                    std::time::Duration::from_secs(3),
                ),
                "恢复后台服务时 Codex 调试连接已断开"
            );
            return Ok(codex_plus_core::launcher::CodexLaunch::Process {
                command: Vec::new(),
                wait_strategy: codex_plus_core::launcher::ProcessWaitStrategy::ExternalWaitCommand,
                macos_cleanup_policy: Some(
                    codex_plus_core::launcher::MacosCleanupPolicy::SkipQuitBecauseAlreadyRunning,
                ),
            });
        }
        if let Some(state) = &self.session_state {
            state
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .launch_extra_args = Some(extra_args.to_vec());
        }
        self.core
            .launch_codex(app_dir, debug_port, settings, extra_args, instance)
            .await
    }

    async fn bridge_context(
        &self,
        debug_port: u16,
        app_dir: &Path,
    ) -> anyhow::Result<Option<BridgeContext>> {
        self.runtime.set_debug_port(debug_port);
        let ctx = BridgeContext::core_with_data_and_app_dir(
            self.runtime.clone(),
            self.data.clone(),
            app_dir.to_path_buf(),
        );
        *self
            .bridge_context
            .lock()
            .map_err(|_| anyhow::anyhow!("bridge context lock poisoned"))? = Some(ctx.clone());
        Ok(Some(ctx))
    }

    async fn inject_bridge(
        &self,
        debug_port: u16,
        helper_port: u16,
        ctx: BridgeContext,
    ) -> anyhow::Result<()> {
        try_inject_with_context(debug_port, helper_port, ctx).await
    }

    async fn inject(&self, debug_port: u16, helper_port: u16) -> anyhow::Result<()> {
        self.core.inject(debug_port, helper_port).await
    }

    fn begin_extension_session(&self) {
        // 只补回桥接时页面还是原来那个：它要是带着「跳过拓展」启动的，现在仍然没有拓展。
        if !self.attach_only {
            self.core.begin_extension_session();
        }
    }

    // 下面三个是拓展在页面之外生效的入口（见 codex_plus_core::builtin_takeover / extension_launch）。
    // LaunchHooks 给它们留了「什么都不做」的默认实现（测试钩子用），这里不转发的话发布版里就悄悄不生效：
    // 清单里的 launch、preload 不执行，被 replaces 顶替的内置功能在启动期也不让位。
    fn effective_settings(
        &self,
        settings: codex_plus_core::settings::BackendSettings,
    ) -> codex_plus_core::settings::BackendSettings {
        self.core.effective_settings(settings)
    }

    fn extension_launches(&self) -> Vec<(String, Value, codex_plus_core::extension_launch::ExtensionLaunch)> {
        // 只补回桥接时 Codex 早就起来了：不再跑启动前脚本，也没有启动参数可加；
        // 它退出时也不跑退出后脚本（那一场的启动前脚本不是这个会话跑的）。
        if self.attach_only {
            return Vec::new();
        }
        self.core.extension_launches()
    }

    async fn reload_for_extension_preloads(&self, debug_port: u16) -> anyhow::Result<()> {
        // 恢复后台服务只补回桥接，不刷新用户正在使用的页面。
        if self.attach_only {
            return Ok(());
        }
        self.core.reload_for_extension_preloads(debug_port).await
    }

    async fn apply_native_module_patches_on_launch(&self, debug_port: u16) -> anyhow::Result<()> {
        // 恢复后台服务只补回桥接，不刷新用户正在使用的页面。
        if self.attach_only {
            return Ok(());
        }
        self.core
            .apply_native_module_patches_on_launch(debug_port)
            .await
    }

    async fn capture_injected_launch_identity(&self, debug_port: u16) {
        self.core.capture_injected_launch_identity(debug_port).await;
    }

    async fn start_bridge_watchdog(&self, debug_port: u16, helper_port: u16) -> anyhow::Result<()> {
        let ctx = self.watchdog_bridge_context()?;
        let reinjector: BridgeReinjector = Arc::new(move || {
            Box::pin(run_watchdog_injection(
                try_inject_with_context(debug_port, helper_port, ctx.clone()),
                Duration::from_secs(30),
            ))
        });
        self.core.set_bridge_reinjector(reinjector).await;
        self.core
            .start_bridge_watchdog(debug_port, helper_port)
            .await
    }

    async fn write_status(&self, status: &str) {
        self.core.write_status(status).await;
    }

    async fn wait_for_codex_exit(
        &self,
        launch: &codex_plus_core::launcher::CodexLaunch,
        debug_port: u16,
    ) -> anyhow::Result<()> {
        self.wait_for_codex_exit_outcome(launch, debug_port)
            .await
            .map(|_| ())
    }

    async fn wait_for_codex_exit_outcome(
        &self,
        launch: &codex_plus_core::launcher::CodexLaunch,
        debug_port: u16,
    ) -> anyhow::Result<codex_plus_core::launcher::CodexExitKind> {
        let result = self
            .core
            .wait_for_codex_exit_outcome(launch, debug_port)
            .await;
        if let Some(state) = &self.session_state {
            mark_session_closing(state);
        }
        self.core.stop_bridge_watchdog().await;
        result
    }

    async fn shutdown_helper(&self, helper_port: u16) {
        self.core.shutdown_helper(helper_port).await;
    }

    async fn terminate_codex(&self, launch: &codex_plus_core::launcher::CodexLaunch) {
        if !self.attach_only {
            self.core.terminate_codex(launch).await;
        }
    }
}

fn require_completed_provider_sync(
    status: &codex_plus_data::ProviderSyncStatus,
    message: &str,
) -> anyhow::Result<()> {
    if *status == codex_plus_data::ProviderSyncStatus::Synced {
        return Ok(());
    }
    anyhow::bail!("provider sync did not complete ({status:?}): {message}")
}

#[derive(Debug, Clone)]
struct LauncherDataService {
    db_path: PathBuf,
    backup_dir: PathBuf,
}

impl Default for LauncherDataService {
    fn default() -> Self {
        Self {
            db_path: default_codex_db_path(),
            backup_dir: codex_plus_core::paths::default_app_state_dir().join("backups"),
        }
    }
}

#[async_trait::async_trait]
impl BridgeDataService for LauncherDataService {
    async fn delete(&self, session: SessionRef) -> anyhow::Result<DeleteResult> {
        // 只读本地 SQLite 的实现不能接收远端/未知来源；同 ID 不代表同一主机。
        session.require_local_delete()?;
        let backup_store = codex_plus_data::BackupStore::new(self.backup_dir.clone());
        let home = codex_plus_core::codex_sqlite::default_codex_home_dir();
        tokio::task::spawn_blocking(move || {
            // 数据层入口持有共享生命周期锁，覆盖备份、删除以及索引回退。
            codex_plus_data::delete_local_from_paths(
                codex_plus_core::codex_sqlite::writable_session_db_paths_from_home(&home),
                backup_store,
                &session,
                Some(&home),
            )
        })
        .await
        .map_err(|error| anyhow::anyhow!("delete task failed: {error}"))
    }

    async fn undo(&self, undo_token: String) -> anyhow::Result<DeleteResult> {
        let adapter = self.managed_storage_adapter()?;
        // 同一个数据层入口持锁并在写入前登记所有备份的恢复保护。
        tokio::task::spawn_blocking(move || adapter.undo(&undo_token))
            .await
            .map_err(|error| anyhow::anyhow!("undo task failed: {error}"))
    }

    async fn export_markdown(&self, session: SessionRef) -> anyhow::Result<ExportResult> {
        let home = codex_plus_core::codex_sqlite::default_codex_home_dir();
        tokio::task::spawn_blocking(move || {
            codex_plus_data::markdown::export_markdown_in_home(
                codex_plus_core::codex_sqlite::writable_session_db_paths_from_home(&home),
                &session, Some(&home),
            )
        })
        .await
        .map_err(|error| anyhow::anyhow!("export markdown task failed: {error}"))
    }

    /// Codex 设置页「会话维护」的「修复会话索引」：和管理器的 `repair_session_index` 命令同一流程，
    /// 修完照样触发历史轮次补载（当前页面里已打开的会话补齐消息）。
    async fn repair_session_index(&self) -> anyhow::Result<Value> {
        let report = tokio::task::spawn_blocking(|| codex_plus_data::repair_session_index(None))
            .await
            .map_err(|error| anyhow::anyhow!("session index repair task failed: {error}"))??;
        let _ = codex_plus_core::diagnostic_log::append_diagnostic_log(
            "bridge.session_index_repair.completed",
            json!({
                "elapsed_ms": report.elapsed_ms,
                "scanned_files": report.scanned_files,
                "repaired_items": report.repaired_items,
                "aborted": report.aborted_reason.is_some(),
            }),
        );
        codex_plus_core::history_turn_recovery::after_index_repair(
            session_snapshot().debug_port,
            report.aborted_reason.is_some(),
            report.checked_at_ms,
        );
        let mut payload = json!(report);
        payload["frontendRecovery"] = json!({ "status": "pending", "loadedPages": 0, "metadataPages": 0 });
        Ok(json!({
            "status": "ok",
            "message": format!("会话索引检查完成，恢复 {} 条消息。", report.repaired_items),
            "report": payload,
        }))
    }

    async fn session_index_repair_report(&self) -> anyhow::Result<Value> {
        let report = tokio::task::spawn_blocking(|| {
            codex_plus_data::load_session_index_repair_report(None).map(|report| {
                report.map(|report| {
                    let frontend = codex_plus_core::history_turn_recovery::load_report(
                        &codex_plus_core::relay_config::default_codex_home_dir(),
                        report.checked_at_ms,
                    );
                    let mut payload = json!(report);
                    payload["frontendRecovery"] = json!(frontend);
                    payload
                })
            })
        })
        .await
        .map_err(|error| anyhow::anyhow!("session index report task failed: {error}"))??;
        Ok(json!({ "status": "ok", "report": report }))
    }

    async fn thread_usage_history(&self, session: SessionRef) -> anyhow::Result<Value> {
        let adapter = self.storage_adapter();
        tokio::task::spawn_blocking(move || adapter.codex_thread_usage_history(&session))
            .await
            .map_err(|error| anyhow::anyhow!("thread usage history task failed: {error}"))
    }

    async fn thread_usage_live(&self, session: SessionRef) -> anyhow::Result<Value> {
        let adapter = self.storage_adapter();
        tokio::task::spawn_blocking(move || adapter.codex_thread_usage_live(&session))
            .await
            .map_err(|error| anyhow::anyhow!("thread usage live task failed: {error}"))
    }

    async fn usage_history(&self, query: Value) -> anyhow::Result<Value> {
        let home = codex_plus_core::codex_sqlite::default_codex_home_dir();
        tokio::task::spawn_blocking(move || {
            codex_plus_data::usage_history::query_history(&home, &query)
        })
        .await
        .map_err(|error| anyhow::anyhow!("structured usage history task failed: {error}"))
    }

    async fn usage_executions(&self, query: Value) -> anyhow::Result<Value> {
        let home = codex_plus_core::codex_sqlite::default_codex_home_dir();
        tokio::task::spawn_blocking(move || {
            codex_plus_data::usage_history::query_executions(&home, &query)
        })
        .await
        .map_err(|error| anyhow::anyhow!("usage executions task failed: {error}"))
    }

    async fn usage_execution_detail(&self, query: Value) -> anyhow::Result<Value> {
        static READS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
        let Ok(permit) = READS.try_acquire() else {
            return Ok(json!({"status":"unavailable","reason":"busy","message":"工具详情正在读取，请稍后重试"}));
        };
        let home = codex_plus_core::codex_sqlite::default_codex_home_dir();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            codex_plus_data::usage_history::query_execution_detail(&home, &query)
        })
        .await
        .map_err(|error| anyhow::anyhow!("usage execution detail task failed: {error}"))
    }

    async fn usage_archive(&self, request: Value) -> anyhow::Result<Value> {
        let home = codex_plus_core::codex_sqlite::default_codex_home_dir();
        let settings = codex_plus_core::paths::default_settings_path();
        Ok(tokio::task::spawn_blocking(move || {
            codex_plus_data::usage_archive::query_archive(&home, &settings, &request)
        })
        .await
        .unwrap_or_else(|_| json!({"status":"failed","code":"archive-task-failed"})))
    }

    async fn usage_history_storage_info(&self) -> anyhow::Result<Value> {
        tokio::task::spawn_blocking(|| {
            codex_plus_data::usage_history::storage_info(
                &codex_plus_core::codex_sqlite::default_codex_home_dir(),
                &codex_plus_core::paths::default_settings_path(),
            )
        })
        .await?
    }

    async fn clear_usage_history(&self) {
        let _ = tokio::task::spawn_blocking(|| {
            let home = codex_plus_core::codex_sqlite::default_codex_home_dir();
            codex_plus_data::usage_history::clear_query_cache(&home);
        }).await;
    }

    async fn disable_usage_history(&self) {
        let _ = tokio::task::spawn_blocking(clear_usage_history).await;
    }

    async fn whale_session(&self, session: SessionRef) -> anyhow::Result<Value> {
        let adapter = self.storage_adapter();
        tokio::task::spawn_blocking(move || {
            codex_plus_data::whale_usage::session_summary(&adapter, &session)
        })
        .await
        .map_err(|error| anyhow::anyhow!("whale session task failed: {error}"))
    }

    async fn whale_history(&self, query: Value) -> anyhow::Result<Value> {
        let home = codex_plus_core::codex_sqlite::default_codex_home_dir();
        tokio::task::spawn_blocking(move || {
            codex_plus_data::whale_history::query_history(&home, &query)
        })
        .await
        .map_err(|error| anyhow::anyhow!("whale history task failed: {error}"))
    }

    async fn find_archived_thread_by_title(
        &self,
        title: String,
    ) -> anyhow::Result<Option<SessionRef>> {
        let adapter = self.managed_storage_adapter()?;
        tokio::task::spawn_blocking(move || adapter.find_archived_thread_by_title(&title))
            .await
            .map_err(|error| anyhow::anyhow!("archived lookup task failed: {error}"))
    }

    async fn prepare_thread_provider(&self, request: Value) -> anyhow::Result<Value> {
        tokio::task::spawn_blocking(move || {
            let settings = codex_plus_core::settings::SettingsStore::default().load()?;
            // 单条续接可以进出受管连接；内部别名不能由请求自行启用。
            let entering = request["target_provider"] == "codex_plus_managed";
            let leaving = request["source_provider"] == "codex_plus_managed";
            let enabled = if entering {
                settings.uses_managed_session_connection()
            } else if leaving {
                !settings.uses_managed_session_connection()
            } else {
                settings.provider_sync_enabled
            };
            codex_plus_data::prepare_thread_provider(
                &codex_plus_core::codex_sqlite::default_codex_home_dir(),
                enabled,
                &request,
            )
        })
        .await
        .map_err(|error| anyhow::anyhow!("Thread provider preparation task failed: {error}"))?
    }

    async fn recover_remote_control_session(&self, thread_id: String) -> anyhow::Result<Value> {
        let settings = codex_plus_core::settings::SettingsStore::default()
            .load()
            .unwrap_or_default();
        let profile = settings.active_relay_profile();
        if !settings.relay_profiles_enabled
            || profile.relay_mode != codex_plus_core::settings::RelayMode::Official
            || !profile.official_mix_api_key
        {
            return Ok(json!({
                "status": "skipped",
                "message": "Remote Control session recovery is disabled for the active profile"
            }));
        }
        let home = codex_plus_core::codex_sqlite::default_codex_home_dir();
        let target_provider =
            codex_plus_core::model_catalog::codex_model_provider_for_relay_profile(&home, &profile);
        if target_provider.trim().is_empty() || target_provider == "openai" {
            return Ok(json!({
                "status": "skipped",
                "message": "Remote Control session recovery requires a non-openai target provider"
            }));
        }
        let candidate_thread_id = thread_id.clone();
        let candidate = tokio::task::spawn_blocking(move || {
            codex_plus_data::remote_control_session_recovery_candidate_exists(
                None,
                &candidate_thread_id,
            )
        })
        .await
        .map_err(|error| anyhow::anyhow!("Remote Control candidate check failed: {error}"))??;
        if !candidate {
            return Ok(json!({
                "status": "skipped",
                "message": "Remote Control session recovery is waiting for a recent openai thread"
            }));
        }
        let request = codex_plus_core::remote_control_recovery::PendingRemoteControlRecovery {
            thread_id: thread_id.clone(),
            profile_id: profile.id.clone(),
            target_provider: target_provider.clone(),
            config_generation: codex_plus_core::remote_control_recovery::config_generation(
                &profile,
                &target_provider,
            ),
            created_at: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs() as i64,
        };
        let queued = codex_plus_core::remote_control_recovery::enqueue_pending_remote_control_recovery(
            None, request.clone(),
        )?;
        if !queued.same_target(&request) {
            return Ok(json!({
                "status": "skipped",
                "message": "Remote Control session recovery is already queued for a different relay profile or configuration"
            }));
        }
        tokio::task::spawn_blocking(move || {
            serde_json::to_value(
                codex_plus_data::run_remote_control_session_catalog_recovery_for_thread_with_target(
                    None,
                    &thread_id,
                    &target_provider,
                ),
            )
            .map_err(anyhow::Error::from)
        })
        .await
        .map_err(|error| anyhow::anyhow!("Remote Control session recovery task failed: {error}"))?
    }
}

impl LauncherDataService {
    fn candidate_db_paths(&self) -> Vec<PathBuf> {
        let mut paths = vec![self.db_path.clone()];
        for path in codex_plus_core::codex_sqlite::codex_session_db_paths_from_home(
            &codex_plus_core::codex_sqlite::default_codex_home_dir(),
        ) {
            if !paths.iter().any(|candidate| candidate == &path) {
                paths.push(path);
            }
        }
        paths
    }

    fn managed_storage_adapter(&self) -> anyhow::Result<codex_plus_data::SQLiteStorageAdapter> {
        let home = codex_plus_core::codex_sqlite::default_codex_home_dir();
        let paths = codex_plus_core::codex_sqlite::writable_session_db_paths_from_home(&home);
        let primary = paths.first().cloned().ok_or_else(|| anyhow::anyhow!("找不到受管会话数据库"))?;
        Ok(codex_plus_data::SQLiteStorageAdapter::new(
            primary,
            codex_plus_data::BackupStore::new(&self.backup_dir),
        )
        .with_allowed_db_paths(paths)
        .with_codex_home(home))
    }

    fn storage_adapter(&self) -> codex_plus_data::SQLiteStorageAdapter {
        let allowed_db_paths = self.candidate_db_paths();
        codex_plus_data::SQLiteStorageAdapter::new(
            self.db_path.clone(),
            codex_plus_data::BackupStore::new(self.backup_dir.clone()),
        )
        .with_allowed_db_paths(allowed_db_paths)
        .with_codex_home(codex_plus_core::codex_sqlite::default_codex_home_dir())
    }
}

// 多个窗口共用运行时。脚本和捕获请求必须回到发出请求的桥接连接，
// 不能让下一次注入（包括失败或超时的尝试）覆盖旧窗口的地址。
tokio::task_local! {
    static REQUEST_WEBSOCKET: Arc<str>;
}

fn request_websocket() -> Result<Arc<str>> {
    REQUEST_WEBSOCKET.try_with(Arc::clone).context("Codex 页面尚未连接")
}

struct LauncherRuntimeService {
    debug_port: Mutex<u16>,
    user_scripts: UserScriptManager,
}

impl LauncherRuntimeService {
    fn new(debug_port: u16, user_scripts: UserScriptManager) -> Self {
        Self {
            debug_port: Mutex::new(debug_port),
            user_scripts,
        }
    }

    fn set_debug_port(&self, debug_port: u16) {
        *self.debug_port.lock().unwrap_or_else(|e| e.into_inner()) = debug_port;
    }
}

#[async_trait::async_trait]
impl BridgeRuntimeService for LauncherRuntimeService {
    fn user_script_manager(&self) -> anyhow::Result<&UserScriptManager> {
        Ok(&self.user_scripts)
    }

    async fn user_script_inventory(&self) -> anyhow::Result<Value> {
        self.user_scripts.inventory()
    }

    async fn user_script_inventory_with_runtime_status(
        &self,
        payload: Value,
    ) -> anyhow::Result<Value> {
        self.user_scripts
            .inventory_with_runtime_status(payload.get("runtime_status"))
    }

    async fn load_user_scripts(&self) -> anyhow::Result<Value> {
        let websocket_url = request_websocket()?;
        codex_plus_core::user_scripts::load_scripts_at(&websocket_url, &self.user_scripts).await
    }

    async fn reload_user_scripts(&self) -> anyhow::Result<Value> {
        let websocket_url = request_websocket()?;
        codex_plus_core::user_scripts::reload_scripts_at(&websocket_url, &self.user_scripts).await
    }

    async fn cdp_targets(&self) -> anyhow::Result<Value> {
        let debug_port = *self.debug_port.lock().unwrap_or_else(|e| e.into_inner());
        codex_plus_core::cdp::list_extension_cdp_targets(debug_port).await
    }

    async fn cdp_evaluate(&self, payload: Value) -> anyhow::Result<Value> {
        let debug_port = *self.debug_port.lock().unwrap_or_else(|e| e.into_inner());
        codex_plus_core::routes::evaluate_extension_cdp(debug_port, &payload).await
    }

    async fn request_app_server_client_capture(&self) -> anyhow::Result<Value> {
        let websocket_url = request_websocket()?;
        let started = codex_plus_core::bridge::request_app_server_client_capture(&websocket_url);
        Ok(serde_json::json!({ "status": "ok", "started": started }))
    }

    async fn set_thread_goal_in_owner(&self, payload: Value) -> anyhow::Result<Value> {
        let debug_port = *self.debug_port.lock().unwrap_or_else(|e| e.into_inner());
        codex_plus_core::native_thread_goal::set_in_owner(debug_port, payload).await
    }

    async fn script_market_list(&self) -> anyhow::Result<Value> {
        codex_plus_core::script_market::list_market_scripts(&self.user_scripts).await
    }

    async fn script_market_install(&self, payload: Value) -> anyhow::Result<Value> {
        let id = payload
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default();
        if id.is_empty() {
            anyhow::bail!("脚本 id 不能为空");
        }
        codex_plus_core::script_market::install_market_script_by_id(&self.user_scripts, id).await
    }

    async fn script_market_package(&self, action: &str, payload: Value) -> anyhow::Result<Value> {
        codex_plus_core::script_market::market_package_request(&self.user_scripts, action, &payload).await
    }

    async fn open_devtools(&self) -> anyhow::Result<Value> {
        let debug_port = *self.debug_port.lock().unwrap_or_else(|e| e.into_inner());
        let targets = codex_plus_core::cdp::list_targets(debug_port).await?;
        let target = codex_plus_core::cdp::pick_page_target(&targets)?;
        let url = codex_plus_core::routes::devtools_url(debug_port, &target.id);
        open_url(&url)?;
        Ok(json!({
            "status": "ok",
            "target_id": target.id,
            "url": url
        }))
    }

    async fn open_manager(&self, payload: Value) -> anyhow::Result<Value> {
        let navigation =
            codex_plus_core::manager_navigation::save_pending_manager_navigation_from_payload(
                &payload,
            )?;
        show_gui(payload)
            .map_err(|error| anyhow::anyhow!("打开 Codex++ 界面失败：{error}"))
            .map_err(|error| {
                codex_plus_core::manager_navigation::rollback_pending_manager_navigation_after_launch_failure(
                    navigation.as_ref(),
                    error,
                )
            })?;
        Ok(json!({
            "status": "ok",
            "path": std::env::current_exe().ok(),
            "navigation": navigation
        }))
    }

    async fn open_transient_manager(&self, payload: Value) -> anyhow::Result<Value> {
        self.open_manager(payload).await
    }

    async fn backend_status(&self) -> anyhow::Result<Value> {
        Ok(
            json!({"status": "ok", "message": "后端已连接", "version": codex_plus_core::version::VERSION}),
        )
    }

    async fn codex_model_catalog(&self) -> anyhow::Result<Value> {
        Ok(codex_plus_core::model_catalog::read_codex_model_catalog().await)
    }

    async fn ads(&self) -> anyhow::Result<Value> {
        codex_plus_core::ads::fetch_ad_list().await
    }
}

// 和首次注入一样只跑一轮。重试前由 watchdog 重新探测实例、桥接健康和退避时间。
async fn run_watchdog_injection(
    attempt: impl Future<Output = Result<()>>,
    budget: Duration,
) -> Result<()> {
    tokio::time::timeout(budget, attempt)
        .await
        .with_context(|| format!("桥接重注入超时（{} 秒）", budget.as_secs_f32()))?
}

fn remote_control_recovery_is_superseded_by_openai(
    settings: &codex_plus_core::settings::BackendSettings,
    request: &codex_plus_core::remote_control_recovery::PendingRemoteControlRecovery,
) -> bool {
    settings.active_relay_id == request.profile_id
        && settings.active_relay_session_provider()
            == codex_plus_core::settings::RelaySessionProvider::Openai
}

async fn try_inject_with_context(
    debug_port: u16,
    helper_port: u16,
    ctx: BridgeContext,
) -> anyhow::Result<()> {
    let targets = codex_plus_core::cdp::list_targets(debug_port).await?;
    let target = codex_plus_core::cdp::pick_injectable_codex_page_target(&targets)?;
    let websocket_url = target
        .web_socket_debugger_url
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("selected CDP target has no websocket URL"))?;
    let renderer = Arc::<str>::from(websocket_url);
    // 页面脚本与拓展的 preload 和 core 的注入共用一份（被顶替的内置功能在里面按「关」处理），
    // 再加上本启动器才有的用户脚本启动器。
    let mut new_document_scripts = codex_plus_core::launcher::injection_document_scripts(helper_port);
    new_document_scripts.push(codex_plus_core::user_scripts::BOOTSTRAP_SCRIPT.to_string());
    let ctx = ctx.with_helper_port(helper_port);
    codex_plus_core::bridge::install_bridge(
        websocket_url,
        codex_plus_core::bridge::BRIDGE_BINDING_NAME,
        Arc::new(move |path, payload| {
            let ctx = ctx.clone();
            Box::pin(REQUEST_WEBSOCKET.scope(renderer.clone(), async move {
                Ok(codex_plus_core::routes::handle_bridge_request(ctx, &path, payload).await)
            }))
        }),
        &new_document_scripts,
    )
    .await
}

fn default_codex_db_path() -> PathBuf {
    codex_plus_core::codex_sqlite::codex_session_db_path()
}

fn open_url(url: &str) -> anyhow::Result<()> {
    #[cfg(windows)]
    {
        codex_plus_core::windows_open_url(url)
            .map_err(|error| anyhow::anyhow!("failed to open DevTools URL: {error}"))
    }

    #[cfg(target_os = "macos")]
    {
        let mut child = std::process::Command::new("open")
            .arg(url)
            .spawn()
            .map_err(|error| anyhow::anyhow!("failed to open DevTools URL: {error}"))?;
        let _ = std::thread::Builder::new()
            .name("codex-plus-open-url-reaper".into())
            .spawn(move || {
                let _ = child.wait();
            });
        Ok(())
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let mut child = std::process::Command::new("xdg-open")
            .arg(url)
            .spawn()
            .map_err(|error| anyhow::anyhow!("failed to open DevTools URL: {error}"))?;
        let _ = std::thread::Builder::new()
            .name("codex-plus-open-url-reaper".into())
            .spawn(move || {
                let _ = child.wait();
            });
        Ok(())
    }

    #[cfg(not(any(windows, target_os = "macos", unix)))]
    {
        let _ = url;
        anyhow::bail!("opening DevTools URL is not supported on this platform")
    }
}

fn default_user_script_manager() -> UserScriptManager {
    // 目录算法统一在 core，管理器、本地代理、钩子分发共用同一份。
    codex_plus_core::user_scripts::default_user_script_manager()
}

#[cfg(test)]
mod idle_bridge;

#[cfg(test)]
mod usage_history_bridge;

#[cfg(all(test, target_os = "macos"))]
mod isolated_injection;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_index_repair_preserves_startup_sync_even_if_setting_changes() {
        let hooks = LauncherHooks::default();
        assert!(hooks.index_repair_checks_setting());
        hooks.index_repair_due.store(true, Ordering::SeqCst);
        assert!(!hooks.clone().index_repair_checks_setting());
        assert!(hooks.index_repair_checks_setting());
    }

    #[tokio::test]
    async fn session_index_monitor_host_stop_finishes_started_transaction() {
        let (stop, mut stopped) = tokio::sync::oneshot::channel::<SessionStop>();
        let mut stop = Some(stop);
        let finished = std::cell::Cell::new(false);
        let checks = std::cell::Cell::new(0);
        let outcome = run_periodic_until_exit(
            wait_for_session_exit_or_stop(std::future::pending(), &mut stopped),
            std::time::Duration::ZERO,
            || {
                checks.set(checks.get() + 1);
                stop.take().expect("only one repair").send(SessionStop::ServiceOnly).unwrap();
                let finished = &finished;
                async move {
                    // This represents the awaited blocking database transaction.
                    tokio::task::spawn_blocking(|| std::thread::yield_now())
                        .await
                        .unwrap();
                    finished.set(true);
                }
            },
        )
        .await;
        assert!(outcome.is_none());
        assert!(finished.get());
        assert_eq!(checks.get(), 1);
    }

    #[tokio::test]
    async fn session_index_monitor_host_stop_before_first_check_skips_repair() {
        let (stop, mut stopped) = tokio::sync::oneshot::channel::<SessionStop>();
        stop.send(SessionStop::ServiceOnly).unwrap();
        let checks = std::cell::Cell::new(0);
        let outcome = run_periodic_until_exit(
            wait_for_session_exit_or_stop(std::future::pending(), &mut stopped),
            std::time::Duration::ZERO,
            || {
                checks.set(checks.get() + 1);
                std::future::ready(())
            },
        )
        .await;
        assert!(outcome.is_none());
        assert_eq!(checks.get(), 0);
    }

    #[tokio::test]
    async fn session_index_monitor_preserves_app_exit_errors() {
        let (_stop, mut stopped) = tokio::sync::oneshot::channel::<SessionStop>();
        let outcome = run_periodic_until_exit(
            wait_for_session_exit_or_stop(
                async { anyhow::bail!("process monitoring failed") },
                &mut stopped,
            ),
            std::time::Duration::ZERO,
            || std::future::ready(()),
        )
        .await;
        assert!(
            outcome.unwrap()
                .unwrap_err()
                .to_string()
                .contains("process monitoring failed")
        );
    }

    #[tokio::test]
    async fn confirmed_codex_exit_finishes_during_monitor_grace_but_service_stop_does_not() {
        for reason in [SessionStop::CodexExited, SessionStop::ServiceOnly] {
            let (stop, mut receiver) = tokio::sync::oneshot::channel();
            stop.send(reason).unwrap();
            let outcome = wait_for_session_exit_or_stop(std::future::pending(), &mut receiver).await;
            assert_eq!(outcome.transpose().unwrap(), (reason == SessionStop::CodexExited).then_some(CodexExitKind::Stopped));
        }
        let (stop, mut receiver) = tokio::sync::oneshot::channel();
        stop.send(SessionStop::ServiceOnly).unwrap();
        let natural = wait_for_session_exit_or_stop(std::future::ready(Ok(CodexExitKind::Stopped)), &mut receiver).await;
        assert_eq!(natural.unwrap().unwrap(), CodexExitKind::Stopped);
    }

    /// `LaunchHooks` 给不少方法留了「什么都不做」的默认实现（给测试钩子用）。真实启动走的是这里的 `LauncherHooks`，
    /// 它包着 `DefaultLaunchHooks`：`DefaultLaunchHooks` 实现了、这里却没转发的方法，在发布版里会悄悄落到那个默认实现上。
    /// 拓展的 launch、preload、启动期顶替就这样漏过一次（测试都用 `DefaultLaunchHooks`，发现不了）。
    #[test]
    fn production_hooks_forward_every_method_the_default_hooks_implement() {
        fn methods(source: &str, header: &str) -> std::collections::BTreeSet<String> {
            let start = source.find(header).unwrap_or_else(|| panic!("找不到 {header}"));
            let end = source[start..].find("\n}\n").unwrap() + start;
            source[start..end]
                .lines()
                .filter_map(|line| {
                    let line = line.strip_prefix("    ")?;
                    let line = line.strip_prefix("async ").unwrap_or(line);
                    let name = line.strip_prefix("fn ")?;
                    Some(name.split(['(', '<']).next().unwrap().to_string())
                })
                .collect()
        }
        let core = include_str!("../../../crates/codex-plus-core/src/launcher.rs");
        let default = methods(core, "impl LaunchHooks for DefaultLaunchHooks {");
        let production = methods(include_str!("main.rs"), "impl LaunchHooks for LauncherHooks {");
        assert!(default.len() >= 20 && production.len() >= 20, "解析方式失效了：{} / {}", default.len(), production.len());
        let missing = default.difference(&production).collect::<Vec<_>>();
        assert!(missing.is_empty(), "LauncherHooks 没有转发这些方法，发布版里它们不生效：{missing:?}");
        for name in ["effective_settings", "extension_launches", "reload_for_extension_preloads", "begin_extension_session"] {
            assert!(production.contains(name), "{name}");
        }
    }

    /// 发布版的注入和 core 的注入登记同一份新文档脚本（页面脚本 + 拓展的 preload，顶替在里面处理），再加用户脚本启动器。
    #[test]
    fn production_injection_registers_the_shared_document_scripts() {
        let source = include_str!("main.rs");
        let start = source.find("async fn try_inject_with_context(").unwrap();
        let end = source[start..].find("codex_plus_core::bridge::install_bridge(").unwrap() + start;
        let body = &source[start..end];
        assert!(body.contains("codex_plus_core::launcher::injection_document_scripts(helper_port)"));
        assert!(body.contains("new_document_scripts.push(codex_plus_core::user_scripts::BOOTSTRAP_SCRIPT.to_string());"));
        // 不再自己读设置拼页面脚本：那样拿到的是没按顶替处理过的设置。
        assert!(!body.contains("injection_script_with_settings"));
    }

    #[test]
    fn automatic_index_repair_starts_after_launch_and_injection() {
        let source = include_str!("main.rs");
        let start = source.find("async fn run_embedded_session(").unwrap();
        let end = source[start..]
            .find("fn save_stopped_service_status_if_current(")
            .unwrap()
            + start;
        let body = &source[start..end];
        let launched = body.find("launcher_session(options.clone()").unwrap();
        let checked = body.find("repair_session_index_automatically(").unwrap();
        assert!(launched < checked);
        assert_eq!(
            body.matches("repair_session_index_automatically(").count(),
            1
        );
        assert!(
            body.contains("wait_for_session_exit_or_stop(handle.monitor_codex_exit(), &mut stop)")
                && body.contains("handle.finish_codex_exit(result).await")
        );
        let quota_stop = body
            .find("handle.stop_isolated_api_quota_gate().await")
            .unwrap();
        let helper_stop = body
            .find("hooks.shutdown_helper(actual_helper_port).await")
            .unwrap();
        assert!(quota_stop < helper_stop);
        let launch_start = source.find("async fn launcher_session(").unwrap();
        let launch_end = source[launch_start..]
            .find("async fn activate_and_write_running_status(")
            .unwrap()
            + launch_start;
        let launch_body = &source[launch_start..launch_end];
        assert!(launch_body.contains("launch_and_inject_with_hooks(options, hooks).await?"));
        assert!(launch_body.contains("Ok(Some(handle))"));
        assert!(!launch_body.contains("repair_session_index_automatically("));
    }

    #[tokio::test]
    async fn session_index_monitor_runs_initial_check_without_waiting_for_interval() {
        let (done, exit) = tokio::sync::oneshot::channel::<()>();
        let mut done = Some(done);
        let checks = std::cell::Cell::new(0);
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            run_periodic_until_exit(exit, std::time::Duration::from_secs(30 * 60), || {
                checks.set(checks.get() + 1);
                done.take().expect("only one check").send(()).unwrap();
                std::future::ready(())
            }),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(checks.get(), 1);
    }

    #[tokio::test]
    async fn session_index_monitor_waits_between_checks() {
        let checks = std::cell::Cell::new(0);
        run_periodic_until_exit(
            tokio::time::sleep(std::time::Duration::from_millis(30)),
            std::time::Duration::from_secs(30 * 60),
            || {
                checks.set(checks.get() + 1);
                std::future::ready(())
            },
        )
        .await;
        assert_eq!(checks.get(), 1);
    }

    #[tokio::test]
    async fn session_index_monitor_does_not_start_after_exit() {
        let checks = std::cell::Cell::new(0);
        let result = run_periodic_until_exit(async { 42 }, std::time::Duration::ZERO, || {
            checks.set(checks.get() + 1);
            std::future::ready(())
        })
        .await;
        assert_eq!(result, 42);
        assert_eq!(checks.get(), 0);
    }

    #[tokio::test]
    async fn session_index_monitor_finishes_current_check_before_exit() {
        let (done, exit) = tokio::sync::oneshot::channel::<()>();
        let mut done = Some(done);
        let finished = std::cell::Cell::new(false);
        run_periodic_until_exit(exit, std::time::Duration::from_millis(1), || {
            done.take().expect("only one check").send(()).unwrap();
            let finished = &finished;
            async move {
                tokio::task::yield_now().await;
                finished.set(true);
            }
        })
        .await
        .unwrap();
        assert!(finished.get());
    }

    #[test]
    fn launcher_accepts_only_a_completed_provider_sync() {
        assert!(
            require_completed_provider_sync(
                &codex_plus_data::ProviderSyncStatus::Synced,
                "Provider sync complete",
            )
            .is_ok()
        );

        for status in [
            codex_plus_data::ProviderSyncStatus::Disabled,
            codex_plus_data::ProviderSyncStatus::Skipped,
        ] {
            let error = require_completed_provider_sync(&status, "target is unresolved")
                .expect_err("an incomplete provider sync must stop launch");
            assert!(error.to_string().contains("target is unresolved"));
        }
    }

    /// issue #2160：判定函数仍然把不完整同步视作失败，但启动路径必须把它降级成
    /// 一条诊断日志——.codex-global-state.json 坏掉不能把整次启动带下去。
    #[test]
    fn startup_provider_sync_failure_is_non_fatal() {
        let source = include_str!("main.rs");
        let start = source
            .find("async fn run_provider_sync(&self)")
            .expect("provider sync hook");
        let end = source[start..]
            .find("fn has_pending_remote_control_session_recoveries")
            .map(|offset| start + offset)
            .expect("next method after the hook");
        let body = &source[start..end];

        // 不再用 `?` 把同步失败变成致命错误。
        assert!(
            !body.contains("require_completed_provider_sync(&result.status, &result.message)?"),
            "provider sync 失败不得中断启动"
        );
        assert!(
            body.contains("launcher.provider_sync.degraded"),
            "降级要留下诊断日志"
        );
        // Both successful and degraded sync schedule a repair after launch/injection.
        assert!(body.contains("self.index_repair_due.store(true, Ordering::SeqCst)"));
        assert!(!body.contains("repair_session_index_automatically("));
        assert!(body.trim_end().ends_with("Ok(())\n    }"));
    }

    #[test]
    fn launcher_uses_single_instance_guard_before_launching() {
        let source = include_str!("main.rs");

        assert!(source.contains("acquire_single_instance_guard(options.debug_port)"));
        assert!(source.contains("launcher_guard_port"));
        assert!(source.contains("launcher.already_running"));
        assert!(source.contains("Existing Codex instance activated"));
        assert!(source.contains("status: \"failed\".to_string()"));
    }

    #[test]
    fn multi_instance_worker_never_falls_back_to_activating_the_main_instance() {
        // issue #2684：多开 worker 拿不到 guard 锁时，若退化成「激活已有实例」，
        // 目标调试端口永远不会被监听。必须先按多开身份失败，再考虑激活分支。
        let source = include_str!("main.rs");
        let start = source.find("async fn launcher_session(").unwrap();
        let end = source[start..]
            .find("async fn activate_and_write_running_status(")
            .unwrap()
            + start;
        let body = &source[start..end];
        let multi_guard = body.find("if multi_instance_mode()").unwrap();
        let activate = body.find("activate_and_write_running_status(&options").unwrap();
        assert!(
            multi_guard < activate,
            "多开判断必须排在激活已有实例之前"
        );
        assert!(body[multi_guard..activate].contains("anyhow::bail!"));
    }

    #[test]
    fn multi_instance_mode_reads_the_worker_env_flag() {
        let source = include_str!("main.rs");
        let start = source.find("fn multi_instance_mode()").unwrap();
        let end = source[start..].find("\n}\n").unwrap() + start;
        let body = &source[start..end];
        assert!(body.contains("CODEX_PLUS_MULTI_INSTANCE"));
        assert!(body.contains("\"1\""));
    }

    #[test]
    fn occupied_session_guard_does_not_terminate_another_gui_process() {
        let source = include_str!("main.rs");
        let start = source.find("fn acquire_single_instance_guard(").unwrap();
        let end = source[start..]
            .find("fn try_acquire_single_instance_guard()")
            .unwrap()
            + start;
        let body = &source[start..end];
        assert!(body.contains("std::io::ErrorKind::WouldBlock | std::io::ErrorKind::AddrInUse"));
        assert!(!body.contains("stop_launcher_processes"));
        assert!(body.contains("Ok(None)"));
    }

    fn send_test_command(
        worker: &RuntimeWorker,
        command: impl FnOnce(SessionReply) -> RuntimeCommand,
    ) -> Result<()> {
        let (reply, result) = mpsc::channel();
        worker.commands.send(command(reply)).unwrap();
        result
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("runtime command timed out")
    }

    fn test_start_command(options: LaunchOptions, reply: SessionReply) -> RuntimeCommand {
        RuntimeCommand::Start(options, 100, false, reply)
    }

    #[tokio::test]
    async fn restore_attaches_without_launching_and_preserves_requested_ports() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0; 1024];
            stream.read(&mut request).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(450));
            let body = format!(
                r#"[{{"id":"codex","type":"page","title":"Codex","url":"app://-/index.html","webSocketDebuggerUrl":"ws://127.0.0.1:{port}/devtools/page/1"}}]"#
            );
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        });
        let hooks = LauncherHooks {
            attach_only: true,
            ..Default::default()
        };
        assert_eq!(hooks.select_debug_port(port), port);
        assert_eq!(hooks.select_helper_port(port), port);
        // 路径不可执行也能附着，证明恢复不会走启动官方应用的分支。
        let launch = hooks
            .launch_codex(
                Path::new("/missing-codex"),
                port,
                &codex_plus_core::settings::BackendSettings::default(),
                &[],
                &codex_plus_core::launcher::LaunchInstance::default(),
            )
            .await
            .unwrap();
        assert_eq!(
            launch,
            codex_plus_core::launcher::CodexLaunch::Process {
                command: Vec::new(),
                wait_strategy: codex_plus_core::launcher::ProcessWaitStrategy::ExternalWaitCommand,
                macos_cleanup_policy: Some(
                    codex_plus_core::launcher::MacosCleanupPolicy::SkipQuitBecauseAlreadyRunning
                ),
            }
        );
        server.join().unwrap();
    }

    #[tokio::test]
    async fn restore_does_not_launch_if_the_debugger_disappears() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let hooks = LauncherHooks {
            attach_only: true,
            ..Default::default()
        };
        let error = hooks
            .launch_codex(
                Path::new("/missing-codex"),
                port,
                &codex_plus_core::settings::BackendSettings::default(),
                &[],
                &codex_plus_core::launcher::LaunchInstance::default(),
            )
            .await
            .unwrap_err();
        assert!(error.to_string().contains("调试连接已断开"));
        assert!(
            !resume_if_running(LaunchOptions {
                debug_port: port,
                ..Default::default()
            })
            .unwrap()
        );
    }

    #[test]
    fn restore_mode_reaches_the_session_and_repeated_restore_does_not_activate_codex() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let restored = Arc::new(AtomicUsize::new(0));
        let count = restored.clone();
        let worker = RuntimeWorker::spawn(
            Arc::new(move |_, stop, ready| {
                assert!(ready.state.lock().unwrap().attach_only);
                count.fetch_add(1, Ordering::SeqCst);
                Box::pin(async move {
                    ready.send(Ok(())).unwrap();
                    let _ = stop.await;
                })
            }),
            Arc::new(|_, _, _| panic!("restoration must not activate or restart Codex")),
        )
        .unwrap();
        for _ in 0..2 {
            send_test_command(&worker, |reply| {
                RuntimeCommand::Start(LaunchOptions::default(), 100, true, reply)
            })
            .unwrap();
        }
        assert_eq!(restored.load(Ordering::SeqCst), 1);
        send_test_command(&worker, RuntimeCommand::Shutdown).unwrap();
        worker.thread.join().unwrap();
    }

    #[test]
    fn shutdown_rejects_a_concurrent_start_waiting_for_the_worker_lock() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let creations = Arc::new(AtomicUsize::new(0));
        let state = Arc::new(Mutex::new(RuntimeState::Idle));
        let mut exiting = state.lock().unwrap();
        exiting
            .commands_or_start(|| {
                creations.fetch_add(1, Ordering::SeqCst);
                RuntimeWorker::spawn(
                    Arc::new(|_, stop, ready| {
                        Box::pin(async move {
                            let _ = ready.send(Ok(()));
                            let _ = stop.await;
                        })
                    }),
                    Arc::new(|_, _, _| Box::pin(async { Ok(()) })),
                )
            })
            .unwrap();

        let (entered, waiting) = mpsc::channel();
        let caller_state = state.clone();
        let caller_creations = creations.clone();
        let pending_start = std::thread::spawn(move || {
            // 模拟已通过宿主退出预检查、正在等待 worker 锁的启动任务。
            entered.send(()).unwrap();
            caller_state.lock().unwrap().commands_or_start(|| {
                caller_creations.fetch_add(1, Ordering::SeqCst);
                anyhow::bail!("unexpected runtime creation after shutdown")
            })
        });
        waiting
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        shutdown_worker(exiting.begin_shutdown().unwrap()).unwrap();
        drop(exiting);
        let rejected = pending_start.join().unwrap().unwrap_err();
        assert!(rejected.to_string().contains("正在退出"));
        assert_eq!(creations.load(Ordering::SeqCst), 1);
        assert!(matches!(*state.lock().unwrap(), RuntimeState::ShuttingDown));
    }

    #[test]
    fn shutdown_of_an_idle_runtime_is_permanent_without_spawning_a_worker() {
        let mut state = RuntimeState::Idle;
        assert!(state.begin_shutdown().is_none());
        assert!(state.begin_shutdown().is_none());
        let rejected = state.commands_or_start(|| panic!("shutdown must not initialize a runtime"));
        assert!(rejected.unwrap_err().to_string().contains("正在退出"));
    }

    #[test]
    fn embedded_runtime_does_not_reuse_a_dead_listener_during_exit_grace() {
        use std::sync::atomic::AtomicUsize;
        let launches = Arc::new(AtomicUsize::new(0));
        let count = launches.clone();
        let cleaned = Arc::new(AtomicBool::new(false));
        let worker = RuntimeWorker::spawn(
            Arc::new(move |_, stop, ready| {
                let first = count.fetch_add(1, Ordering::SeqCst) == 0;
                let cleaned = cleaned.clone();
                Box::pin(async move {
                    if first {
                        // 保持 ready，直到第二次启动在宽限期内检查原进程。
                        let checked = Arc::new(tokio::sync::Notify::new());
                        let notify = checked.clone();
                        ready.state.lock().unwrap().listener_exited = Some(Box::new(move || {
                            notify.notify_one();
                            Ok(true)
                        }));
                        ready.send(Ok(())).unwrap();
                        checked.notified().await;
                        cleaned.store(true, Ordering::SeqCst);
                    } else {
                        assert!(cleaned.load(Ordering::SeqCst));
                        ready.send(Ok(())).unwrap();
                        let _ = stop.await;
                    }
                })
            }),
            Arc::new(|_, _, _| panic!("must not activate a replacement on the old helper")),
        )
        .unwrap();
        for _ in 0..2 {
            send_test_command(&worker, |reply| test_start_command(LaunchOptions::default(), reply)).unwrap();
        }
        send_test_command(&worker, RuntimeCommand::Shutdown).unwrap();
        worker.thread.join().unwrap();
        assert_eq!(launches.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn embedded_runtime_rebuilds_if_the_session_exits_during_activation() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let temp = tempfile::tempdir().unwrap();
        let options = LaunchOptions {
            status_store: codex_plus_core::status::StatusStore::new(temp.path().join("status.json")),
            ..LaunchOptions::default()
        };
        let launched = Arc::new(AtomicUsize::new(0));
        let cleaned = Arc::new(AtomicUsize::new(0));
        let (exit, exiting) = tokio::sync::oneshot::channel();
        let (closing, closed) = tokio::sync::oneshot::channel();
        let (cleanup, cleanup_allowed) = tokio::sync::oneshot::channel();
        let exiting = Arc::new(Mutex::new(Some(exiting)));
        let cleanup_allowed = Arc::new(Mutex::new(Some(cleanup_allowed)));
        let closing = Arc::new(Mutex::new(Some(closing)));
        let runner: SessionRunner = {
            let launched = launched.clone();
            let cleaned = cleaned.clone();
            Arc::new(move |_, stop, ready| {
                let generation = launched.fetch_add(1, Ordering::SeqCst);
                let cleaned = cleaned.clone();
                let exiting = exiting.lock().unwrap().take();
                let cleanup_allowed = cleanup_allowed.lock().unwrap().take();
                let closing = closing.lock().unwrap().take();
                Box::pin(async move {
                    assert_eq!(cleaned.load(Ordering::SeqCst), generation);
                    let state = ready.state.clone();
                    ready.send(Ok(())).unwrap();
                    if generation == 0 {
                        exiting.unwrap().await.unwrap();
                        mark_session_closing(&state);
                        closing.unwrap().send(()).unwrap();
                        cleanup_allowed.unwrap().await.unwrap();
                    } else {
                        let _ = stop.await;
                    }
                    cleaned.fetch_add(1, Ordering::SeqCst);
                })
            })
        };
        let activation = Arc::new(Mutex::new(Some((exit, closed, cleanup))));
        let worker = RuntimeWorker::spawn(runner, Arc::new(move |options, started_at_ms, state| {
            let (exit, closed, cleanup) = activation.lock().unwrap().take().unwrap();
            Box::pin(async move {
                exit.send(()).unwrap();
                closed.await.unwrap();
                let result = publish_activated_session(&options, started_at_ms, &state);
                cleanup.send(()).unwrap();
                result
            })
        })).unwrap();
        send_test_command(&worker, |reply| test_start_command(options.clone(), reply)).unwrap();
        send_test_command(&worker, |reply| test_start_command(options.clone(), reply)).unwrap();
        send_test_command(&worker, RuntimeCommand::Shutdown).unwrap();
        worker.thread.join().unwrap();
        assert_eq!(launched.load(Ordering::SeqCst), 2, "activation must not reuse an exiting session");
        assert_eq!(cleaned.load(Ordering::SeqCst), 2);
        assert!(options.status_store.load_latest().unwrap().is_none(), "stale activation must not publish running");
    }

    #[test]
    fn embedded_runtime_keeps_a_live_session_when_activation_fails() {
        let launched = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let launches = launched.clone();
        let worker = RuntimeWorker::spawn(
            Arc::new(move |_, stop, ready| {
                launches.fetch_add(1, Ordering::SeqCst);
                Box::pin(async move {
                    ready.send(Ok(())).unwrap();
                    let _ = stop.await;
                })
            }),
            Arc::new(|_, _, _| Box::pin(async { anyhow::bail!("fixture activation error") })),
        ).unwrap();
        send_test_command(&worker, |reply| test_start_command(LaunchOptions::default(), reply)).unwrap();
        let result = send_test_command(&worker, |reply| test_start_command(LaunchOptions::default(), reply));
        send_test_command(&worker, RuntimeCommand::Shutdown).unwrap();
        worker.thread.join().unwrap();
        assert!(result.unwrap_err().to_string().contains("fixture activation error"));
        assert_eq!(launched.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn embedded_runtime_deduplicates_start_and_waits_for_cleanup_before_restarting() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let child_root = std::env::var_os("CODEX_PLUS_RUNTIME_PROBE_TEST_ROOT");
        if child_root.is_none() {
            let fixture = tempfile::tempdir().unwrap();
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command
                .args([
                    "--exact",
                    "tests::embedded_runtime_deduplicates_start_and_waits_for_cleanup_before_restarting",
                    "--nocapture",
                ])
                .env("CODEX_PLUS_RUNTIME_PROBE_TEST_ROOT", fixture.path());
            for (variable, directory) in [
                ("CODEX_PLUS_STATE_DIR", "state"),
                ("CODEX_HOME", "home"),
                ("CODEX_SQLITE_HOME", "sqlite"),
                ("APPDATA", "appdata"),
                ("XDG_CONFIG_HOME", "xdg"),
            ] {
                let directory = fixture.path().join(directory);
                std::fs::create_dir(&directory).unwrap();
                command.env(variable, directory);
            }
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                command.creation_flags(codex_plus_core::windows_create_no_window());
            }
            // 其他 runtime 用例也会清空进程级快照；在单独测试进程内验证该快照。
            let output = command.output().unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(std::fs::read(fixture.path().join("completed")).unwrap(), b"ok");
            if cfg!(windows) {
                print!("{}", String::from_utf8_lossy(&output.stdout));
            }
            return;
        }
        let launched = Arc::new(AtomicUsize::new(0));
        let cleaned = Arc::new(AtomicUsize::new(0));
        let activations = Arc::new(AtomicUsize::new(0));
        let connections_dropped = Arc::new(AtomicUsize::new(0));
        #[cfg(windows)]
        let node_fixture = codex_plus_core::extension_node::require_node()
            .ok()
            .map(|node| {
                let root = PathBuf::from(child_root.as_ref().unwrap());
                let user = root.join("user");
                let extension = user.join("restart-probe");
                std::fs::create_dir_all(&extension).unwrap();
                std::fs::write(
                    extension.join("codexpp.json"),
                    r#"{"id":"restart-probe","name":"Restart probe","backend":{"script":"backend.mjs"}}"#,
                )
                .unwrap();
                std::fs::write(
                    extension.join("backend.mjs"),
                    "export default () => ({ pid: () => process.pid });",
                )
                .unwrap();
                let manager = UserScriptManager::new(
                    root.join("builtin"),
                    user,
                    root.join("user_scripts.json"),
                );
                (node, manager, Arc::new(Mutex::new(Vec::<u32>::new())))
            });
        #[cfg(windows)]
        let assert_backend_exited = |index: usize| {
            use std::os::windows::process::CommandExt;
            let Some((node, _, processes)) = &node_fixture else {
                println!("Node unavailable; skipped the launcher child-process check");
                return;
            };
            let pid = processes.lock().unwrap()[index];
            let result = std::process::Command::new(node)
                .args(["-e", r#"
                  const deadline = Date.now() + 1500;
                  const poll = () => {
                    try { process.kill(Number(process.argv[1]), 0); }
                    catch (error) { if (error.code === 'ESRCH') return; throw error; }
                    if (Date.now() >= deadline) process.exit(1);
                    else setTimeout(poll, 25);
                  };
                  poll();
                "#, &pid.to_string()])
                .creation_flags(codex_plus_core::windows_create_no_window())
                .output()
                .unwrap();
            assert!(result.status.success(), "Node backend PID {pid} remained after session cleanup");
            println!("Node backend PID {pid} exited");
        };
        struct ConnectionGuard(Arc<AtomicUsize>);
        impl Drop for ConnectionGuard {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
        let runner: SessionRunner = {
            let launched = launched.clone();
            let cleaned = cleaned.clone();
            let connections_dropped = connections_dropped.clone();
            #[cfg(windows)]
            let node_fixture = node_fixture.clone();
            Arc::new(move |_, stop, ready| {
                let launched = launched.clone();
                let cleaned = cleaned.clone();
                let connections_dropped = connections_dropped.clone();
                #[cfg(windows)]
                let node_fixture = node_fixture.clone();
                Box::pin(async move {
                    // Rc 横跨 await，验证宿主无需把 ?Send hook future 送进多线程 executor。
                    let local = std::rc::Rc::new(1);
                    launched.fetch_add(*local, Ordering::SeqCst);
                    tokio::spawn(async move {
                        let _connection = ConnectionGuard(connections_dropped);
                        std::future::pending::<()>().await;
                    });
                    tokio::task::yield_now().await;
                    #[cfg(windows)]
                    if let Some((_, manager, processes)) = node_fixture {
                        let reply = codex_plus_core::extension_backend::call(
                            &manager,
                            "user:restart-probe",
                            "pid",
                            Value::Null,
                            Duration::from_secs(3),
                            None,
                        )
                        .await
                        .unwrap();
                        let pid = u32::try_from(reply.as_u64().unwrap()).unwrap();
                        processes.lock().unwrap().push(pid);
                    }
                    ready.state.lock().unwrap().launch_extra_args =
                        Some(vec!["--user-data-dir=C:\\test\\started-instance".to_string()]);
                    ready.send(Ok(())).unwrap();
                    let _ = stop.await;
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                    cleaned.fetch_add(*local, Ordering::SeqCst);
                })
            })
        };
        let activated = activations.clone();
        let worker = RuntimeWorker::spawn(
            runner,
            Arc::new(move |options, started_at_ms, _| {
                assert_eq!(options.debug_port, LaunchOptions::default().debug_port);
                assert_eq!(started_at_ms, 100);
                activated.fetch_add(1, Ordering::SeqCst);
                Box::pin(async { Ok(()) })
            }),
        )
        .unwrap();
        send_test_command(&worker, |reply| {
            test_start_command(LaunchOptions::default(), reply)
        })
        .unwrap();
        assert_eq!(
            session_probe_slot().lock().unwrap().as_ref().unwrap().launch_extra_args,
            Some(vec!["--user-data-dir=C:\\test\\started-instance".to_string()])
        );
        send_test_command(&worker, |reply| {
            test_start_command(
                LaunchOptions {
                    debug_port: 9999,
                    ..LaunchOptions::default()
                },
                reply,
            )
        })
        .unwrap();
        assert_eq!(
            session_probe_slot().lock().unwrap().as_ref().unwrap().launch_extra_args,
            Some(vec!["--user-data-dir=C:\\test\\started-instance".to_string()])
        );
        assert_eq!(launched.load(Ordering::SeqCst), 1);
        assert_eq!(activations.load(Ordering::SeqCst), 1);
        send_test_command(&worker, RuntimeCommand::Stop).unwrap();
        assert_eq!(cleaned.load(Ordering::SeqCst), 1);
        assert_eq!(connections_dropped.load(Ordering::SeqCst), 1);
        #[cfg(windows)]
        assert_backend_exited(0);
        send_test_command(&worker, |reply| {
            test_start_command(LaunchOptions::default(), reply)
        })
        .unwrap();
        assert_eq!(launched.load(Ordering::SeqCst), 2);
        send_test_command(&worker, RuntimeCommand::Shutdown).unwrap();
        worker.thread.join().unwrap();
        assert_eq!(cleaned.load(Ordering::SeqCst), 2);
        assert_eq!(connections_dropped.load(Ordering::SeqCst), 2);
        #[cfg(windows)]
        assert_backend_exited(1);
        std::fs::write(PathBuf::from(child_root.unwrap()).join("completed"), b"ok").unwrap();
    }

    #[test]
    fn confirmed_codex_exit_command_waits_for_the_session_to_finish_once() {
        let (finished, events) = mpsc::channel();
        let runner: SessionRunner = Arc::new(move |_, mut stop, ready| {
            let finished = finished.clone();
            Box::pin(async move {
                ready.send(Ok(())).unwrap();
                let outcome = wait_for_session_exit_or_stop(std::future::pending(), &mut stop).await;
                finished.send(outcome.transpose().unwrap()).unwrap();
            })
        });
        let worker = RuntimeWorker::spawn(runner, Arc::new(|_, _, _| panic!("unexpected activation"))).unwrap();
        send_test_command(&worker, |reply| test_start_command(LaunchOptions::default(), reply)).unwrap();
        send_test_command(&worker, RuntimeCommand::StopAfterCodexExit).unwrap();
        assert_eq!(events.try_recv().unwrap(), Some(CodexExitKind::Stopped));
        send_test_command(&worker, RuntimeCommand::StopAfterCodexExit).unwrap();
        assert!(events.try_recv().is_err());
        send_test_command(&worker, |reply| test_start_command(LaunchOptions::default(), reply)).unwrap();
        send_test_command(&worker, RuntimeCommand::Stop).unwrap();
        assert_eq!(events.try_recv().unwrap(), None);
        send_test_command(&worker, RuntimeCommand::Shutdown).unwrap();
        worker.thread.join().unwrap();
    }

    #[test]
    fn embedded_runtime_can_stop_a_pending_session_without_exiting_the_gui_runtime() {
        let runner: SessionRunner = Arc::new(|_, stop, ready| {
            Box::pin(async move {
                let _ = stop.await;
                let _ = ready.send(Err(anyhow::anyhow!("cancelled")));
            })
        });
        let worker =
            RuntimeWorker::spawn(runner, Arc::new(|_, _, _| Box::pin(async { Ok(()) }))).unwrap();
        let (ready, pending) = mpsc::channel();
        worker
            .commands
            .send(test_start_command(LaunchOptions::default(), ready))
            .unwrap();
        send_test_command(&worker, RuntimeCommand::Stop).unwrap();
        assert_eq!(
            pending.recv().unwrap().unwrap_err().to_string(),
            "cancelled"
        );
        // 同一条命令通道仍可服务，不随 Codex session 生命周期退出。
        send_test_command(&worker, RuntimeCommand::Stop).unwrap();
        send_test_command(&worker, RuntimeCommand::Shutdown).unwrap();
        worker.thread.join().unwrap();
    }

    #[test]
    fn stop_timeout_preserves_the_old_session_until_its_blocking_work_finishes() {
        use std::sync::atomic::AtomicUsize;

        let (release, blocked) = mpsc::channel();
        let blocked = Mutex::new(Some(blocked));
        let launches = Arc::new(AtomicUsize::new(0));
        let count = launches.clone();
        let runner: SessionRunner = Arc::new(move |_, stop, ready| {
            let wait = blocked.lock().unwrap().take();
            count.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                let blocking_task = wait.map(|wait| {
                    tokio::task::spawn_blocking(move || {
                        let _ = wait.recv();
                    })
                });
                ready.send(Ok(())).unwrap();
                let _ = stop.await;
                if let Some(task) = blocking_task {
                    task.await.unwrap();
                }
            })
        });
        let worker = RuntimeWorker::spawn_with_stop_timeout(
            runner,
            Arc::new(|_, _, _| panic!("a stopping session must not be activated")),
            Duration::from_millis(250),
        )
        .unwrap();
        let start = |reply| test_start_command(LaunchOptions::default(), reply);
        send_test_command(&worker, start).unwrap();

        let stopped = send_test_command(&worker, RuntimeCommand::Stop);
        let premature_start = send_test_command(&worker, start);
        let launches_while_stopping = launches.load(Ordering::SeqCst);
        release.send(()).unwrap();
        send_test_command(&worker, RuntimeCommand::Stop).unwrap();
        send_test_command(&worker, start).unwrap();
        let launches_after_cleanup = launches.load(Ordering::SeqCst);
        send_test_command(&worker, RuntimeCommand::Shutdown).unwrap();
        worker.thread.join().unwrap();

        assert!(stopped.unwrap_err().to_string().contains("未完成清理"));
        assert!(premature_start.unwrap_err().to_string().contains("未完成清理"));
        assert_eq!(launches_while_stopping, 1);
        assert_eq!(launches_after_cleanup, 2);
    }

    #[test]
    fn stop_waits_for_started_initialization_and_busy_does_not_start_another_session() {
        let (finish_initialization, initialization) = tokio::sync::oneshot::channel();
        let initialization = Arc::new(Mutex::new(Some(initialization)));
        let (entered, initializations) = mpsc::channel();
        let runner: SessionRunner = Arc::new(move |_, stop, ready| {
            let initialization = initialization.lock().unwrap().take().expect("one session");
            let entered = entered.clone();
            Box::pin(async move {
                entered.send(()).unwrap();
                initialization.await.unwrap();
                let _ = ready.send(Ok(()));
                let _ = stop.await;
            })
        });
        let worker =
            RuntimeWorker::spawn(runner, Arc::new(|_, _, _| Box::pin(async { Ok(()) }))).unwrap();
        let (ready, pending) = mpsc::channel();
        worker
            .commands
            .send(test_start_command(LaunchOptions::default(), ready))
            .unwrap();
        initializations
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        let busy = send_test_command(&worker, |reply| {
            test_start_command(LaunchOptions::default(), reply)
        })
        .unwrap_err();
        assert!(busy.is::<StartupBusy>());
        let (stopped, cleanup) = mpsc::channel();
        worker.commands.send(RuntimeCommand::Stop(stopped)).unwrap();
        assert!(matches!(cleanup.try_recv(), Err(mpsc::TryRecvError::Empty)));
        finish_initialization.send(()).unwrap();
        pending
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap()
            .unwrap();
        cleanup
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap()
            .unwrap();
        send_test_command(&worker, RuntimeCommand::Shutdown).unwrap();
        worker.thread.join().unwrap();
    }

    #[test]
    fn launch_failure_keeps_request_identity_and_does_not_overwrite_a_newer_start() {
        let temp = tempfile::tempdir().unwrap();
        let options = LaunchOptions {
            app_dir: Some(PathBuf::from("/test/Codex.app")),
            debug_port: 9333,
            helper_port: 57322,
            status_store: codex_plus_core::status::StatusStore::new(
                temp.path().join("latest.json"),
            ),
            ..LaunchOptions::default()
        };
        let request = LaunchStatus {
            status: "starting".into(),
            started_at_ms: 100,
            ..LaunchStatus::default()
        };
        options.status_store.save_latest(&request).unwrap();
        record_launch_failure(&options, 99, &anyhow::anyhow!("old failure"));
        assert_eq!(
            options.status_store.load_latest().unwrap().unwrap(),
            request
        );
        record_launch_failure(&options, 100, &anyhow::anyhow!("launch failed"));
        let failed = options.status_store.load_latest().unwrap().unwrap();
        assert_eq!(failed.status, "failed");
        assert_eq!(failed.started_at_ms, 100);
        assert_eq!(failed.debug_port, Some(9333));
        assert_eq!(failed.helper_port, Some(57322));
        assert_eq!(failed.codex_app, Some("/test/Codex.app".into()));
    }

    #[test]
    fn manual_service_stop_marks_its_session_stopped_without_overwriting_new_requests() {
        let temp = tempfile::tempdir().unwrap();
        let store = codex_plus_core::status::StatusStore::new(temp.path().join("latest.json"));
        let running = LaunchStatus {
            status: "running".into(),
            started_at_ms: 100,
            debug_port: Some(9333),
            helper_port: Some(57322),
            phase: Some("ready".into()),
            progress: Some(100),
            ..LaunchStatus::default()
        };
        store.save_latest(&running).unwrap();
        assert!(save_stopped_service_status_if_current(&store, 100).unwrap());
        let stopped = store.load_latest().unwrap().unwrap();
        assert_eq!(stopped.status, "stopped");
        assert_eq!(stopped.started_at_ms, 100);
        assert_eq!(stopped.debug_port, Some(9333));
        assert_eq!(stopped.helper_port, Some(57322));
        assert!(stopped.message.contains("后台增强服务已停止"));
        assert!(stopped.message.contains("未关闭官方 Codex"));
        assert_eq!(stopped.phase, None);
        assert_eq!(stopped.progress, None);
        assert!(!save_stopped_service_status_if_current(&store, 100).unwrap());
        assert_eq!(store.load_latest().unwrap().unwrap(), stopped);

        for status in ["starting", "stopping"] {
            let next_request = LaunchStatus {
                status: status.into(),
                started_at_ms: 200,
                phase: Some("stop_processes".into()),
                ..LaunchStatus::default()
            };
            store.save_latest(&next_request).unwrap();
            assert!(!save_stopped_service_status_if_current(&store, 100).unwrap());
            assert_eq!(store.load_latest().unwrap().unwrap(), next_request);
        }
    }

    #[tokio::test]
    async fn navigation_routes_show_the_same_embedded_gui_window() {
        let navigations = Arc::new(Mutex::new(Vec::new()));
        let received = navigations.clone();
        set_navigation_handler(move |payload| {
            received.lock().unwrap().push(payload);
            Ok(())
        });
        let runtime = LauncherRuntimeService::new(9229, default_user_script_manager());
        runtime.open_manager(json!({})).await.unwrap();
        runtime.open_transient_manager(json!({})).await.unwrap();
        assert_eq!(*navigations.lock().unwrap(), vec![json!({}), json!({})]);
        *NAVIGATION_HANDLER.get().unwrap().lock().unwrap() = None;
    }

    #[tokio::test]
    async fn thread_goal_uses_the_launchers_current_instance_port() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = vec![0; 4096];
            let length = stream.read(&mut request).await.unwrap();
            assert!(String::from_utf8_lossy(&request[..length]).starts_with("GET /json "));
            stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n[]"
            ).await.unwrap();
        });
        let runtime = LauncherRuntimeService::new(1, default_user_script_manager());
        runtime.set_debug_port(port);
        let result = runtime.set_thread_goal_in_owner(json!({
            "hostId": "local", "threadId": "synthetic-thread", "requestId": "test-request",
            "params": { "objective": "synthetic objective" }
        })).await;
        let served = tokio::time::timeout(std::time::Duration::from_secs(3), server).await;
        assert!(served.unwrap().is_ok());
        assert_eq!(result.unwrap_err().to_string(), "会话所在窗口暂不可用，请稍后重试设置目标");
    }

    #[test]
    fn existing_launcher_path_drains_pending_remote_control_recovery_before_activation() {
        let source = include_str!("main.rs");
        let start = source
            .find("async fn activate_existing_codex_app")
            .expect("existing launcher activation function");
        let body = &source[start..];
        let recovery = body
            .find(
                "let has_pending_recovery = hooks.has_pending_remote_control_session_recoveries()",
            )
            .expect("pending recovery guard");
        let launch = body
            .find("let launch_result = hooks")
            .expect("Codex activation");

        assert!(recovery < launch);
        assert!(body[recovery..launch].contains("find_session_index_cleanup_blocking_processes"));
        assert!(body[recovery..launch].contains("should_finalize_pending_remote_control_recovery"));
        assert!(
            body[recovery..launch].contains("hooks.run_remote_control_session_recovery().await?")
        );
    }

    #[test]
    fn activation_only_looks_up_the_successful_launch_port() {
        let packaged = |arguments: &str| {
            Ok(codex_plus_core::launcher::CodexLaunch::PackagedActivation {
                app_user_model_id: "fixture".into(),
                arguments: arguments.into(),
                process_id: None,
            })
        };
        let launch = packaged("--remote-debugging-port=59651");
        let ids = activation_process_ids(&launch, |port| {
            assert_eq!(port, 59651);
            vec![42]
        });
        assert_eq!(ids, vec![42]);
        for unavailable in [
            Err(anyhow::anyhow!("launch failed")),
            packaged(""),
            packaged("--remote-debugging-port=9229 --remote-debugging-port=59651"),
        ] {
            let ids = activation_process_ids(&unavailable, |_| panic!("unrelated process lookup"));
            assert!(ids.is_empty());
        }
    }

    #[test]
    fn existing_launcher_path_reuses_the_primary_launcher_runtime() {
        let source = include_str!("main.rs");
        let start = source
            .find("async fn activate_existing_codex_app")
            .expect("existing launcher activation function");
        let end = source[start..]
            .find("fn should_finalize_pending_remote_control_recovery")
            .map(|offset| start + offset)
            .expect("next function after existing launcher activation");
        let body = &source[start..end];

        assert!(!body.contains("hooks.start_helper"));
        assert!(!body.contains("hooks.ensure_injection"));
        assert!(!body.contains("hooks.start_bridge_watchdog"));
        assert!(body.contains("can_connect_loopback_port(options.helper_port)"));
    }

    #[test]
    fn existing_launcher_path_runs_provider_sync_before_activation() {
        // issue #2080：快捷方式启动且 Codex 已在运行时走早退分支，过去直接返回，
        // 跳过了供应商同步与会话索引修复，只有管理工具的「重启」才生效。
        let source = include_str!("main.rs");
        let start = source
            .find("async fn activate_existing_codex_app")
            .expect("existing launcher activation function");
        let end = source[start..]
            .find("fn should_finalize_pending_remote_control_recovery")
            .map(|offset| start + offset)
            .expect("next function after existing launcher activation");
        let body = &source[start..end];

        let sync = body
            .find("run_activation_provider_sync(&hooks, &settings)")
            .expect("provider sync on the activation path");
        let launch = body
            .find("let launch_result = hooks")
            .expect("Codex activation");
        assert!(sync < launch, "provider sync must run before activation");
    }

    #[test]
    fn existing_launcher_path_applies_native_fast_after_successful_activation() {
        let source = include_str!("main.rs");
        let start = source
            .find("async fn activate_existing_codex_app")
            .expect("existing launcher activation function");
        let end = source[start..]
            .find("fn should_finalize_pending_remote_control_recovery")
            .map(|offset| start + offset)
            .expect("next function after existing launcher activation");
        let body = &source[start..end];
        let launch = body.find("let launch_result = hooks").unwrap();
        let patch = body.find(".apply_native_module_patches_on_launch(").unwrap();

        assert!(
            launch < patch,
            "Fast must be applied after Codex activation"
        );
        let guard = &body[launch..patch];
        assert!(guard.contains("settings.native_model_modules_requested()"));
        assert!(guard.contains("let Ok(launch) = &launch_result"));
        assert!(body[patch..].contains("launch.debug_port().unwrap_or(options.debug_port)"));
        assert!(body[patch..].contains("launcher.native_module_patch_failed"));
        assert!(body[patch..].contains("launch_result.map(|_| ())"));
    }

    #[test]
    fn activation_provider_sync_respects_the_setting_and_is_non_fatal() {
        let source = include_str!("main.rs");
        let start = source
            .find("async fn run_activation_provider_sync")
            .expect("activation provider sync helper");
        let end = source[start..]
            .find("fn should_finalize_pending_remote_control_recovery")
            .map(|offset| start + offset)
            .expect("next function after the helper");
        let body = &source[start..end];

        // provider sync 只在设置启用时做，与完整启动流程一致（#2846 拆开后仍由 providerSyncEnabled 门控）。
        assert!(body.contains("if settings.provider_sync_enabled"));
        // 同步失败只记日志，不能把用户这次「激活已有窗口」的诉求一起弄失败。
        assert!(!body.contains("hooks.run_provider_sync().await?"));
        assert!(body.contains("launcher.activate_existing_provider_sync.failed"));
        // 索引修复由独立开关控制，即使 provider sync 关着也要照常跑：
        // 断言 repair_session_index_automatically 本体的开关读的是 sessionIndexRepairEnabled。
        let repair_body_start = source
            .find("async fn repair_session_index_automatically")
            .expect("repair helper");
        let repair_body_end = source[repair_body_start..]
            .find("\n}\n\n/// 「激活已有实例」")
            .map(|offset| repair_body_start + offset + 3)
            .expect("end of repair helper");
        let repair_body = &source[repair_body_start..repair_body_end];
        assert!(repair_body.contains("session_index_repair_enabled"));
        // 且 repair 不再被 providerSyncEnabled 顺带门控。
        assert!(!repair_body.contains("provider_sync_enabled"));
        let compact = body.split_whitespace().collect::<String>();
        assert!(compact.contains(
            "repair_session_index_automatically(hooks.index_repair_checks_setting(),session_snapshot().debug_port,).await"
        ));
    }

    #[test]
    fn pending_remote_control_finalization_requires_an_idle_desktop() {
        assert!(should_finalize_pending_remote_control_recovery(true, &[]));
        assert!(!should_finalize_pending_remote_control_recovery(false, &[]));
        assert!(!should_finalize_pending_remote_control_recovery(
            true,
            &[42]
        ));
    }

    #[tokio::test]
    async fn remote_control_conflicting_profile_skips_catalog_write() {
        use codex_plus_core::remote_control_recovery::{
            PendingRemoteControlRecovery, enqueue_pending_remote_control_recovery,
            load_pending_remote_control_recoveries,
        };
        use codex_plus_core::settings::{BackendSettings, RelayMode, RelayProfile, SettingsStore};

        // 正常入口使用默认设置和会话目录，在独立测试进程中隔离这些路径。
        const CHILD: &str = "CODEX_PLUS_TEST_RECOVERY_CONFLICT";
        if std::env::var_os(CHILD).is_none() {
            let fixture = tempfile::tempdir().unwrap();
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                command.creation_flags(codex_plus_core::windows_create_no_window());
            }
            let output = command
                .args(["--exact", "tests::remote_control_conflicting_profile_skips_catalog_write"])
                .env(CHILD, "1")
                .env("CODEX_PLUS_STATE_DIR", fixture.path().join("state"))
                .env("CODEX_HOME", fixture.path().join("codex"))
                .env("CODEX_SQLITE_HOME", fixture.path().join("codex"))
                .output().unwrap();
            assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stdout));
            assert!(fixture.path().join("codex/state_5.sqlite").is_file());
            return;
        }
        let home = codex_plus_core::codex_sqlite::default_codex_home_dir();
        std::fs::create_dir_all(&home).unwrap();
        let path = home.join("state_5.sqlite");
        std::fs::File::create_new(&path).unwrap();
        let (db, _) = codex_plus_core::codex_sqlite::open_joined_session_dbs(&[path]).unwrap();
        db.execute_batch(
            "CREATE TABLE threads (id TEXT PRIMARY KEY, model_provider TEXT, created_at INTEGER);
             INSERT INTO threads VALUES ('mobile', 'openai', unixepoch());
             CREATE TABLE local_thread_catalog (thread_id TEXT PRIMARY KEY, model_provider TEXT);
             INSERT INTO local_thread_catalog VALUES ('mobile', 'provider-a');",
        ).unwrap();
        let first = enqueue_pending_remote_control_recovery(None, PendingRemoteControlRecovery {
            thread_id: "mobile".into(),
            profile_id: "relay-a".into(),
            target_provider: "provider-a".into(),
            config_generation: "first".into(),
            created_at: 1,
        }).unwrap();
        SettingsStore::default().save(&BackendSettings {
            relay_profiles_enabled: true,
            active_relay_id: "relay-b".into(),
            relay_profiles: vec![RelayProfile {
                id: "relay-b".into(),
                relay_mode: RelayMode::Official,
                official_mix_api_key: true,
                config_contents: "model_provider = \"provider-b\"\n".into(),
                ..Default::default()
            }],
            ..Default::default()
        }).unwrap();
        let result = LauncherDataService::default().recover_remote_control_session("mobile".into()).await.unwrap();
        assert_eq!(result["status"], "skipped", "{result}");
        assert!(result["message"].as_str().is_some_and(|message| message.contains("already queued")), "{result}");
        assert_eq!(load_pending_remote_control_recoveries(None).unwrap(), [first]);
        let provider: String = db.query_row("SELECT model_provider FROM local_thread_catalog", [], |row| row.get(0)).unwrap();
        assert_eq!(provider, "provider-a");
    }

    #[test]
    fn openai_session_identity_supersedes_only_its_active_pending_recovery() {
        let request = codex_plus_core::remote_control_recovery::PendingRemoteControlRecovery {
            thread_id: "mobile".to_string(),
            profile_id: "relay".to_string(),
            target_provider: "custom".to_string(),
            config_generation: "old-generation".to_string(),
            created_at: 1,
        };
        let mut settings = codex_plus_core::settings::BackendSettings {
            active_relay_id: "relay".to_string(),
            relay_profiles: vec![codex_plus_core::settings::RelayProfile {
                id: "relay".to_string(),
                config_contents: "model_provider = \"openai\"\n".to_string(),
                ..codex_plus_core::settings::RelayProfile::default()
            }],
            ..codex_plus_core::settings::BackendSettings::default()
        };

        assert!(remote_control_recovery_is_superseded_by_openai(
            &settings, &request
        ));

        settings.relay_profiles[0].config_contents = "model_provider = \"custom\"\n".to_string();
        assert!(!remote_control_recovery_is_superseded_by_openai(
            &settings, &request
        ));

        settings.relay_profiles[0].config_contents = "model_provider = \"openai\"\n".to_string();
        settings.active_relay_id = "other".to_string();
        assert!(!remote_control_recovery_is_superseded_by_openai(
            &settings, &request
        ));
    }

    #[test]
    fn launcher_hooks_forward_runtime_watchdog_and_protocol_proxy_methods() {
        let source = include_str!("main.rs");
        let compact_source = source.split_whitespace().collect::<String>();

        assert!(source.contains("async fn start_bridge_watchdog"));
        assert!(source.contains("self.watchdog_bridge_context()?"));
        assert!(source.contains("set_bridge_reinjector(reinjector)"));
        assert!(source.contains("try_inject_with_context(debug_port, helper_port, ctx.clone())"));
        assert!(source.contains("async fn ensure_active_protocol_proxy_config"));
        assert!(
            compact_source
                .contains("self.core.ensure_active_protocol_proxy_config(settings).await")
        );
    }

    #[tokio::test]
    async fn launcher_hooks_forward_native_fast_instead_of_using_the_default_noop() {
        let hooks = LauncherHooks::default();
        // 没有 CDP 端点时核心实现会返回错误；trait 默认的空实现则错误地成功。
        let result = hooks.apply_native_module_patches_on_launch(0).await;
        assert!(
            result.is_err(),
            "native Fast hook must reach the core launcher"
        );
    }

    #[tokio::test]
    async fn background_recovery_does_not_apply_or_reload_native_fast() {
        let hooks = LauncherHooks {
            attach_only: true,
            ..LauncherHooks::default()
        };
        // 后台恢复不访问 CDP，因此相同的不可用端点也应成功跳过。
        hooks.apply_native_module_patches_on_launch(0).await.unwrap();
    }

    #[tokio::test]
    async fn concurrent_renderer_requests_keep_their_own_websocket_across_awaits() {
        let request = |url: &'static str| {
            REQUEST_WEBSOCKET.scope(Arc::from(url), async move {
                tokio::task::yield_now().await;
                request_websocket().unwrap()
            })
        };
        let (first, second) = tokio::join!(request("window-a"), request("window-b"));
        assert_eq!(&*first, "window-a");
        assert_eq!(&*second, "window-b");
        assert!(request_websocket().is_err());
    }

    #[tokio::test]
    async fn watchdog_returns_command_errors_and_bounds_a_stalled_attempt() {
        let failed = async { anyhow::bail!("Runtime.evaluate timed out") };
        let error = run_watchdog_injection(failed, Duration::from_secs(30)).await.unwrap_err();
        assert_eq!(error.to_string(), "Runtime.evaluate timed out");

        let error = run_watchdog_injection(std::future::pending(), Duration::from_millis(1))
            .await
            .unwrap_err();
        assert!(error.is::<tokio::time::error::Elapsed>());
    }

    #[tokio::test]
    async fn watchdog_reuses_bridge_context_with_data_service() {
        let test_dir = std::env::temp_dir().join(format!(
            "codex-plus-launcher-watchdog-test-{}",
            std::process::id()
        ));
        let hooks = LauncherHooks {
            attach_only: false,
            core: Arc::new(DefaultLaunchHooks::default()),
            data: Arc::new(LauncherDataService {
                db_path: test_dir.join("state.sqlite"),
                backup_dir: test_dir.join("backups"),
            }),
            runtime: Arc::new(LauncherRuntimeService::new(
                9229,
                UserScriptManager::new(
                    test_dir.join("builtin"),
                    test_dir.join("user"),
                    test_dir.join("settings.json"),
                ),
            )),
            bridge_context: Arc::new(Mutex::new(None)),
            browser_monitor: Arc::new(Mutex::new(None)),
            index_repair_due: Arc::new(AtomicBool::new(false)),
            bound_helper_port: Arc::new(AtomicU16::new(0)),
            session_state: None,
        };

        hooks.bridge_context(9229, &test_dir).await.unwrap();
        let ctx = hooks.watchdog_bridge_context().unwrap();
        let result =
            codex_plus_core::routes::handle_bridge_request(ctx, "/backend/status", json!({})).await;

        assert_ne!(result["message"], "Unknown bridge path");
    }
}


/// 测试不许碰用户的真实目录：main 之前进家目录沙箱（见 `codex_plus_core::test_sandbox`）。
#[cfg(test)]
#[ctor::ctor]
fn enter_test_sandbox() {
    codex_plus_core::test_sandbox::enter();
}
