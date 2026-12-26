//! 远程控制：手机与浏览器共用会话服务。
//!
//! - 新版 Codex 复用本机桌面管理器，旧版仍可通过 IPC 跟随已有窗口；
//! - 桌面不可用时由侧车读取会话并在后台执行。已派发的写操作不跨通道重试；
//! - 新建与发消息不会导航，只有「在桌面打开」才主动切换桌面窗口。
//!
//! 本模块负责开关、端口、令牌的持久化与服务的启停。服务跑在独立线程的 tokio 运行时里，
//! 由管理器进程托管：管理器开着、开关打开时在线。
//!
//! 两个入口共用一个服务：
//! - 本机回环 `127.0.0.1:port`（HTTP），认主令牌与设备令牌；
//! - 局域网 / Tailscale `0.0.0.0:lan_port`（自签 HTTPS，默认关），只认配对过的设备令牌。

mod changes;
pub mod chat_notifications;
pub mod devices;
pub mod follower;
pub mod headless;
pub mod internet;
pub mod ipc;
pub mod jiajia;
pub mod mirror;
mod mobile_index;
mod native;
pub use native::{
    ComputerUseDecision, approve_computer_use_session, pending_computer_use,
    pending_computer_use_at, reply_computer_use,
};
mod operations;
mod projects;
mod workspace;
pub mod patch;
pub mod server;
pub mod service;
pub mod sidecar;
mod sync;
pub mod tls;
pub mod tunnel;
pub mod uploads;
pub mod versions;

use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, TryLockError};
use std::time::Duration;

use anyhow::Context;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub const DEFAULT_PORT: u16 = 57360;
pub const DEFAULT_LAN_PORT: u16 = 57361;
const STATE_FILE: &str = "remote-control.json";
const THREAD_NAME: &str = "codex-plus-remote-control";
const SHUTDOWN_GRACE: Duration = Duration::from_secs(10);
const RUNTIME_SHUTDOWN_GRACE: Duration = Duration::from_secs(1);
pub(crate) const WEIXIN_FOCUS_BUSY: &str = "Codex 会话服务正在切换，请稍后重试";
pub(crate) const WEIXIN_FOCUS_DISABLED: &str = "请先在 Codex++ 打开远程控制，或在「微信连接 → 权限」开启「允许微信专注操作桌面会话」。";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteControlState {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub weixin_focus_enabled: bool,
    #[serde(default = "default_port")]
    pub port: u16,
    #[serde(default)]
    pub token: String,
    /// 允许局域网 / Tailscale 上配对过的设备访问。
    #[serde(default)]
    pub lan_enabled: bool,
    /// 空值表示跨网入口关闭；关闭后废弃旧身份，再次开启需重新扫码。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub internet_seed: String,
    /// Web / 通用公网外出连接（Cloudflare / OpenTunnel）。
    #[serde(default)]
    pub tunnel: tunnel::TunnelConfig,
    #[serde(default = "default_lan_port")]
    pub lan_port: u16,
    #[serde(default)]
    pub devices: Vec<devices::Device>,
}

fn default_port() -> u16 {
    DEFAULT_PORT
}

fn default_lan_port() -> u16 {
    DEFAULT_LAN_PORT
}

impl Default for RemoteControlState {
    fn default() -> Self {
        Self {
            enabled: false,
            weixin_focus_enabled: false,
            port: DEFAULT_PORT,
            token: String::new(),
            lan_enabled: false,
            internet_seed: String::new(),
            tunnel: tunnel::TunnelConfig::default(),
            lan_port: DEFAULT_LAN_PORT,
            devices: Vec::new(),
        }
    }
}

fn state_path_override() -> &'static Mutex<Option<PathBuf>> {
    static OVERRIDE: Mutex<Option<PathBuf>> = Mutex::new(None);
    &OVERRIDE
}

/// 测试用：把状态文件（及同目录的证书）挪到临时目录；同时清掉内存里的设备表。
pub fn set_state_path_for_tests(path: Option<PathBuf>) {
    *state_path_override().lock().unwrap_or_else(|e| e.into_inner()) = path;
    devices::reload();
}

pub fn state_path() -> PathBuf {
    if let Some(path) = state_path_override().lock().unwrap_or_else(|e| e.into_inner()).clone() {
        return path;
    }
    crate::paths::default_app_state_dir().join(STATE_FILE)
}

pub fn load_state_from(path: &std::path::Path) -> RemoteControlState {
    try_load_state_from(path).unwrap_or_default()
}

/// 只有首次使用才能从默认值开始写入。读取失败或新版本字段无法解析时保留原文件。
fn try_load_state_from(path: &std::path::Path) -> anyhow::Result<RemoteControlState> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(RemoteControlState::default()),
        Err(error) => return Err(error).context("无法读取远程控制状态文件"),
    };
    serde_json::from_slice(&bytes).map_err(|error| {
        anyhow::anyhow!("无法解析远程控制状态文件（第 {} 行，第 {} 列）", error.line(), error.column())
    })
}

/// 桌面镜像要 Codex 在后台、被别的窗口挡住时照常出画面。Chromium 默认会：
/// 给被完全遮挡的窗口停帧 / 降帧、给后台渲染进程降优先级、节流后台计时器。焦点模拟（见 `mirror`）只骗过页面，
/// 管不到窗口遮挡这一层，所以从 Codex++ 启动 Codex 时就带上这三个开关。
pub const MIRROR_LAUNCH_ARGS: &[&str] = &[
    "--disable-backgrounding-occluded-windows",
    "--disable-renderer-backgrounding",
    "--disable-background-timer-throttling",
];

/// 已有的不重复加（用户可能自己在「Codex 额外启动参数」里写过）。
pub fn append_mirror_launch_args(args: &mut Vec<String>) {
    for flag in MIRROR_LAUNCH_ARGS {
        if !args.iter().any(|arg| arg == flag) {
            args.push((*flag).to_string());
        }
    }
}

/// 远程控制开着才加：这些开关让 Codex 在后台也照常耗电，没在用远程控制就不必。
pub fn with_mirror_launch_args(mut args: Vec<String>) -> Vec<String> {
    if load_state_from(&state_path()).enabled {
        append_mirror_launch_args(&mut args);
    }
    args
}

pub fn save_state_to(path: &std::path::Path, state: &RemoteControlState) -> anyhow::Result<()> {
    crate::settings::atomic_write_secret(path, &serde_json::to_vec_pretty(state)?)
}

/// 读改写状态文件（串行化，设备表与开关可能同时在改）。
pub fn update_state<R>(change: impl FnOnce(&mut RemoteControlState) -> R) -> anyhow::Result<(RemoteControlState, R)> {
    static LOCK: Mutex<()> = Mutex::new(());
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let path = state_path();
    let original = try_load_state_from(&path)?;
    let mut state = original.clone();
    let result = change(&mut state);
    if state != original {
        save_state_to(&path, &state)?;
    }
    Ok((state, result))
}

/// 这台电脑给人看的名字（手机顶栏显示「xxx 的 MacBook Pro」那种）：macOS 取「电脑名称」，
/// Windows 取 COMPUTERNAME，其它取主机名。只算一次。
pub fn host_display_name() -> String {
    static NAME: OnceLock<String> = OnceLock::new();
    NAME.get_or_init(|| {
        #[cfg(target_os = "macos")]
        {
            if let Ok(output) = std::process::Command::new("scutil").args(["--get", "ComputerName"]).output() {
                let name = String::from_utf8_lossy(&output.stdout).trim().to_string();
                if output.status.success() && !name.is_empty() {
                    return name;
                }
            }
        }
        std::env::var("COMPUTERNAME")
            .ok()
            .filter(|name| !name.trim().is_empty())
            .or_else(|| tls::local_hostname().map(|name| name.trim_end_matches(".local").to_string()))
            .unwrap_or_else(|| "这台电脑".to_string())
    })
    .clone()
}

/// 64 位十六进制随机令牌。
pub fn generate_token() -> String {
    format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple())
}

pub fn page_url(state: &RemoteControlState) -> String {
    format!("http://127.0.0.1:{}/#token={}", state.port, state.token)
}

/// 一次启动用的监听参数。
#[derive(Clone)]
pub struct ListenOptions {
    pub port: u16,
    pub token: String,
    pub lan: Option<LanOptions>,
}

#[derive(Clone)]
pub struct LanOptions {
    pub port: u16,
    pub tls: Arc<rustls::ServerConfig>,
    pub fingerprint: String,
}

impl ListenOptions {
    fn same_as(&self, other: &ListenOptions) -> bool {
        self.port == other.port
            && self.token == other.token
            && match (&self.lan, &other.lan) {
                (None, None) => true,
                (Some(a), Some(b)) => a.port == b.port && a.fingerprint == b.fingerprint,
                _ => false,
            }
    }
}

struct Running {
    options: ListenOptions,
    internet: internet::State,
    internet_switch: tokio::sync::watch::Sender<Option<String>>,
    tunnel: tunnel::State,
    tunnel_switch: tokio::sync::watch::Sender<tunnel::TunnelConfig>,
    port: u16,
    /// 局域网入口实际监听的端口。
    lan_port: Option<u16>,
    /// 公网隧道代理的独立回环端口（不认主令牌）。
    tunnel_port: Option<u16>,
    stop: tokio::sync::oneshot::Sender<()>,
    thread: std::thread::JoinHandle<()>,
}

struct FocusHost {
    runtime: tokio::runtime::Runtime,
    service: Arc<service::RemoteService>,
}

#[derive(Default)]
struct Hosts {
    web: Option<Running>,
    focus: Option<FocusHost>,
    closed: bool,
    focus_calls: Arc<tokio::sync::RwLock<()>>,
}

impl Hosts {
    fn ensure_open(&self) -> anyhow::Result<()> {
        anyhow::ensure!(!self.closed, "Codex 会话服务已停止");
        Ok(())
    }

    fn stop_focus(&mut self) {
        if let Some(host) = self.focus.take() {
            let result = host.runtime.block_on(finish_shutdown(async {
                let _drained = self.focus_calls.write().await;
                host.service.shutdown().await;
            }));
            host.runtime.shutdown_timeout(RUNTIME_SHUTDOWN_GRACE);
            if let Err(error) = result {
                eprintln!("微信专注会话服务已强制关闭：{error}");
            }
        }
    }

    fn stop_web(&mut self) {
        if let Some(web) = self.web.take() {
            stop_running(web);
        }
    }

    fn shutdown(&mut self) {
        self.closed = true;
        self.stop_web();
        self.stop_focus();
    }

    fn focus_host(&mut self) -> anyhow::Result<&FocusHost> {
        self.ensure_open()?;
        if self.focus.is_none() {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .thread_name("codex-plus-weixin-focus")
                .worker_threads(2)
                .enable_all()
                .build()
                .context("无法启动微信专注会话服务")?;
            self.focus = Some(FocusHost { runtime, service: service::RemoteService::new(service::ServiceConfig::detect()) });
        }
        Ok(self.focus.as_ref().expect("focus host initialized"))
    }
}

fn hosts() -> &'static Mutex<Hosts> {
    static HOSTS: OnceLock<Mutex<Hosts>> = OnceLock::new();
    HOSTS.get_or_init(|| Mutex::new(Hosts::default()))
}

fn try_hosts() -> anyhow::Result<MutexGuard<'static, Hosts>> {
    match hosts().try_lock() {
        Ok(guard) => Ok(guard),
        Err(TryLockError::Poisoned(error)) => Ok(error.into_inner()),
        Err(TryLockError::WouldBlock) => anyhow::bail!("{WEIXIN_FOCUS_BUSY}"),
    }
}

async fn finish_shutdown(cleanup: impl std::future::Future<Output = ()>) -> anyhow::Result<()> {
    tokio::time::timeout(SHUTDOWN_GRACE, cleanup).await.context("等待会话服务停机超时")
}

fn check_weixin_focus_permission(web_running: bool) -> anyhow::Result<()> {
    let state = load_state_from(&state_path());
    if web_running {
        anyhow::ensure!(state.enabled, "远程控制正在关闭，请稍后重试");
    } else {
        anyhow::ensure!(state.weixin_focus_enabled, "{WEIXIN_FOCUS_DISABLED}");
    }
    Ok(())
}

pub(crate) fn check_weixin_focus_access() -> anyhow::Result<()> {
    let hosts = try_hosts()?;
    hosts.ensure_open()?;
    check_weixin_focus_permission(hosted_service().is_some())
}

pub(crate) async fn with_weixin_focus<T, F, Fut>(work: F) -> anyhow::Result<T>
where
    F: FnOnce(Arc<service::RemoteService>) -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<T>> + Send + 'static,
    T: Send + 'static,
{
    let task = {
        let mut hosts = try_hosts()?;
        hosts.ensure_open()?;
        // 持有 Hosts 锁时登记在途调用，停机等它完成后再关闭侧车。
        let call = hosts.focus_calls.clone().try_read_owned().context("Codex 会话服务正在关闭，请稍后重试")?;
        let web = hosted_service();
        check_weixin_focus_permission(web.is_some())?;
        let (service, runtime) = if let Some((service, runtime)) = web {
            (service, runtime)
        } else {
            let host = hosts.focus_host()?;
            (host.service.clone(), host.runtime.handle().clone())
        };
        let work = work(service);
        runtime.spawn(async move {
            let _call = call;
            work.await
        })
    };
    task.await.context("Codex 会话服务已停止")?
}

/// 同一进程里的其它模块（微信连接里的加加）直接用远程控制服务，不绕 HTTP。
///
/// 服务对象只活在监听线程自己的 tokio 运行时里：这里登记它的弱引用和那个运行时的句柄，
/// 调用方把要做的事 `spawn` 到这个运行时上跑（加加内部会 `tokio::spawn` 后台任务，
/// 必须落在服务自己的运行时里，否则调用方的运行时一停这些任务就跟着没了）。
/// 服务启动时登记、停止时清掉；只存弱引用，不会拖住服务的释放。
#[derive(Clone)]
struct HostedService {
    service: std::sync::Weak<service::RemoteService>,
    runtime: tokio::runtime::Handle,
}

fn hosted_slot() -> &'static Mutex<Option<HostedService>> {
    static SLOT: OnceLock<Mutex<Option<HostedService>>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(None))
}

/// 在当前运行时（监听线程里）登记服务。
fn register_hosted(service: &Arc<service::RemoteService>) {
    *hosted_slot().lock().unwrap_or_else(|e| e.into_inner()) = Some(HostedService {
        service: Arc::downgrade(service),
        runtime: tokio::runtime::Handle::current(),
    });
}

/// 只清掉自己登记的那一份：重启时新服务可能已经登记上了。
fn unregister_hosted(service: &Arc<service::RemoteService>) {
    let mut slot = hosted_slot().lock().unwrap_or_else(|e| e.into_inner());
    if slot.as_ref().is_some_and(|hosted| std::ptr::eq(hosted.service.as_ptr(), Arc::as_ptr(service))) {
        *slot = None;
    }
}

/// 正在运行的远程控制服务和它所在的运行时；没开（或正在停）时返回 None。
pub fn hosted_service() -> Option<(Arc<service::RemoteService>, tokio::runtime::Handle)> {
    let slot = hosted_slot().lock().unwrap_or_else(|e| e.into_inner());
    let hosted = slot.as_ref()?;
    Some((hosted.service.upgrade()?, hosted.runtime.clone()))
}

fn last_error_slot() -> &'static Mutex<Option<String>> {
    static SLOT: OnceLock<Mutex<Option<String>>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(None))
}

fn lan_error_slot() -> &'static Mutex<Option<String>> {
    static SLOT: OnceLock<Mutex<Option<String>>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(None))
}

fn set_last_error(error: Option<String>) {
    *last_error_slot().lock().unwrap_or_else(|e| e.into_inner()) = error;
}

fn set_lan_error(error: Option<String>) {
    *lan_error_slot().lock().unwrap_or_else(|e| e.into_inner()) = error;
}

/// 只开本机入口（测试与 example 用）。
pub fn start(port: u16, token: &str) -> anyhow::Result<()> {
    start_with(ListenOptions { port, token: token.to_string(), lan: None })
}

async fn bind_preferred_listener(host: &str, port: u16) -> std::io::Result<(tokio::net::TcpListener, u16)> {
    let listener = match tokio::net::TcpListener::bind((host, port)).await {
        Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => {
            tokio::net::TcpListener::bind((host, 0)).await?
        }
        result => result?,
    };
    let actual_port = listener.local_addr()?.port();
    Ok((listener, actual_port))
}

/// 按给定参数启动服务；参数没变时什么也不做。
pub fn start_with(options: ListenOptions) -> anyhow::Result<()> {
    start_web(options, None, tunnel::TunnelConfig::default())
}

fn start_web(options: ListenOptions, seed: Option<String>, tunnel_config: tunnel::TunnelConfig) -> anyhow::Result<()> {
    let mut hosts = hosts().lock().unwrap_or_else(|e| e.into_inner());
    hosts.ensure_open()?;
    // 参数没变、且局域网入口（若要）确实在听时不用重启；上次端口被占就再试一次。
    if let Some(running) = hosts.web.as_ref().filter(|running| {
        running.options.same_as(&options) && (options.lan.is_none() || running.lan_port.is_some())
    }) {
        // 只切换跨网入口或公网隧道时不重启网页服务，保留正在执行的后台会话和局域网订阅。
        running.internet_switch.send_if_modified(|current| {
            if current == &seed { return false; }
            *current = seed;
            true
        });
        running.tunnel_switch.send_if_modified(|current| {
            if current == &tunnel_config { return false; }
            // 配置变化即收回旧入口，不能在新域名连通前继续接受旧 Host。
            running.tunnel.set_off();
            *current = tunnel_config;
            true
        });
        return Ok(());
    }
    hosts.stop_web();
    hosts.stop_focus();
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<anyhow::Result<(u16, Option<u16>, Option<u16>)>>();
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let thread_options = options.clone();
    let internet = internet::State::default();
    let thread_internet = internet.clone();
    let (internet_switch, internet_changes) = tokio::sync::watch::channel(seed);
    let tunnel = tunnel::State::default();
    let thread_tunnel = tunnel.clone();
    let (tunnel_switch, tunnel_changes) = tokio::sync::watch::channel(tunnel_config);
    let focus_calls = hosts.focus_calls.clone();
    let thread = std::thread::Builder::new()
        .name(THREAD_NAME.into())
        .spawn(move || {
            let options = thread_options;
            let runtime = match tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(error) => {
                    let _ = ready_tx.send(Err(error.into()));
                    return;
                }
            };
            let result = runtime.block_on(async move {
                let preferred_port = options.port;
                let (listener, port) = match bind_preferred_listener("127.0.0.1", preferred_port).await {
                    Ok(result) => result,
                    Err(error) => {
                        let _ = ready_tx.send(Err(anyhow::anyhow!("无法启动本机远程控制监听（首选端口 {preferred_port}）：{error}")));
                        return Ok(());
                    }
                };
                let lan_listener = match &options.lan {
                    Some(lan) => match bind_preferred_listener("0.0.0.0", lan.port).await {
                        Ok((listener, port)) => {
                            set_lan_error(None);
                            Some((listener, tokio_rustls::TlsAcceptor::from(lan.tls.clone()), port))
                        }
                        Err(error) => {
                            set_lan_error(Some(format!("监听局域网端口 {} 失败：{error}", lan.port)));
                            None
                        }
                    },
                    None => None,
                };
                // 公网隧道独占独立回环端口（Scope::Tunnel），绝不与认主令牌的本机入口混用。
                let tunnel_listener = bind_preferred_listener("127.0.0.1", tunnel::DEFAULT_TUNNEL_PORT).await.ok();
                let tunnel_port = tunnel_listener.as_ref().map(|(_, port)| *port);
                let service = service::RemoteService::new(service::ServiceConfig::detect());
                // 加加的工具经本机入口转回来：先告诉它端口，再起后台循环（没配置过就什么也不做）。
                let jiajia = service.jiajia();
                jiajia.set_port(port);
                jiajia.start_with_lan_port(lan_listener.as_ref().map(|(_, _, port)| *port));
                register_hosted(&service);
                let local = Arc::new(server::ServerContext {
                    service: service.clone(),
                    token: options.token.clone(),
                    port,
                    scope: server::Scope::Loopback,
                    tunnel: None,
                });
                let _ = ready_tx.send(Ok((port, lan_listener.as_ref().map(|(_, _, port)| *port), tunnel_port)));
                let mut local_connections = tokio::task::JoinSet::new();
                let mut lan_connections = tokio::task::JoinSet::new();
                let mut tunnel_connections = tokio::task::JoinSet::new();
                let lan_task = async {
                    match lan_listener {
                        Some((listener, acceptor, lan_port)) => {
                            let context = Arc::new(server::ServerContext {
                                service: service.clone(),
                                token: String::new(),
                                port: lan_port,
                                scope: server::Scope::Lan,
                                tunnel: None,
                            });
                            tokio::select! {
                                _ = thread_internet.monitor(internet_changes, context.clone()) => {},
                                _ = server::serve_tls_with_connections(listener, acceptor, context.clone(), &mut lan_connections) => {},
                            }
                        }
                        None => std::future::pending().await,
                    }
                };
                let tunnel_task = async {
                    match tunnel_listener {
                        Some((listener, t_port)) => {
                            let context = Arc::new(server::ServerContext {
                                service: service.clone(),
                                token: String::new(),
                                port: t_port,
                                scope: server::Scope::Tunnel,
                                tunnel: Some(thread_tunnel.clone()),
                            });
                            tokio::select! {
                                _ = thread_tunnel.monitor(tunnel_changes, t_port) => {},
                                _ = server::serve_with_connections(listener, context, &mut tunnel_connections) => {},
                            }
                        }
                        None => std::future::pending().await,
                    }
                };
                tokio::select! {
                    _ = server::serve_with_connections(listener, local, &mut local_connections) => {}
                    _ = lan_task => {}
                    _ = tunnel_task => {}
                    _ = stop_rx => {}
                }
                unregister_hosted(&service);
                finish_shutdown(async {
                    local_connections.abort_all();
                    tunnel_connections.abort_all();
                    lan_connections.shutdown().await;
                    tunnel_connections.shutdown().await;
                    local_connections.shutdown().await;
                    let _drained = focus_calls.write().await;
                    service.shutdown().await;
                }).await
            });
            // 排空超时后丢弃剩余任务；服务的侧车随最后一个引用释放而结束。
            runtime.shutdown_timeout(RUNTIME_SHUTDOWN_GRACE);
            if let Err(error) = result {
                eprintln!("网页远程控制会话服务已强制关闭：{error}");
            }
        })
        .context("无法创建远程控制线程")?;
    match ready_rx.recv_timeout(Duration::from_secs(10)) {
        Ok(Ok((port, lan_port, tunnel_port))) => {
            let _ = crate::diagnostic_log::append_diagnostic_log(
                "remote_control.started",
                json!({
                    "port": port,
                    "preferredPort": options.port,
                    "lanPort": lan_port,
                    "preferredLanPort": options.lan.as_ref().map(|lan| lan.port),
                    "tunnelPort": tunnel_port,
                }),
            );
            hosts.web = Some(Running { options, internet, internet_switch, tunnel, tunnel_switch, port, lan_port, tunnel_port, stop: stop_tx, thread });
            set_last_error(None);
            Ok(())
        }
        Ok(Err(error)) => {
            let _ = thread.join();
            set_last_error(Some(error.to_string()));
            Err(error)
        }
        Err(_) => {
            let _ = stop_tx.send(());
            let _ = thread.join();
            set_last_error(Some("远程控制服务启动超时".into()));
            anyhow::bail!("远程控制服务启动超时")
        }
    }
}

fn stop_running(running: Running) {
    let _ = running.stop.send(());
    let _ = running.thread.join();
    let _ = crate::diagnostic_log::append_diagnostic_log("remote_control.stopped", json!({ "port": running.port }));
}

pub fn stop() {
    hosts().lock().unwrap_or_else(|e| e.into_inner()).stop_web();
}

/// 只在管理器退出时调用；退出期间微信轮询不能重建会话服务。
pub fn shutdown() {
    hosts().lock().unwrap_or_else(|e| e.into_inner()).shutdown();
}

pub fn running_port() -> Option<u16> {
    hosts().lock().unwrap_or_else(|e| e.into_inner()).web.as_ref().map(|running| running.port)
}

/// 局域网入口正在监听的端口。
pub fn running_lan_port() -> Option<u16> {
    hosts()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .web
        .as_ref()
        .and_then(|running| running.lan_port)
}

/// 按状态文件组装监听参数；局域网打开时准备好证书。
fn options_from_state(state: &RemoteControlState) -> anyhow::Result<ListenOptions> {
    let lan = if state.lan_enabled {
        let certificate = tls::ensure_certificate_at(&tls::tls_path(), &tls::local_addresses())?;
        Some(LanOptions { port: state.lan_port, tls: tls::server_config(&certificate)?, fingerprint: certificate.fingerprint() })
    } else {
        None
    };
    Ok(ListenOptions { port: state.port, token: state.token.clone(), lan })
}

/// 按状态文件启停服务。
fn apply_state(state: &RemoteControlState) -> anyhow::Result<()> {
    if !state.enabled {
        stop();
        return Ok(());
    }
    set_lan_error(None);
    // 证书出问题只影响局域网入口，本机入口照常起。
    let options = options_from_state(state).unwrap_or_else(|error| {
        set_lan_error(Some(format!("准备局域网证书失败：{error:#}")));
        ListenOptions { port: state.port, token: state.token.clone(), lan: None }
    });
    let seed = (options.lan.is_some() && !state.internet_seed.is_empty()).then(|| state.internet_seed.clone());
    start_web(options, seed, state.tunnel.clone())
}

/// 管理器启动时调用：开关打开就把服务拉起来。
pub fn start_from_saved_state() {
    let state = match update_state(|state| {
        if state.enabled && state.token.is_empty() {
            state.token = generate_token();
        }
    }) {
        Ok((state, ())) => state,
        Err(error) => {
            set_last_error(Some(error.to_string()));
            return;
        }
    };
    set_last_error(None);
    if !state.enabled {
        return;
    }
    if let Err(error) = apply_state(&state) {
        let _ = crate::diagnostic_log::append_diagnostic_log(
            "remote_control.start_failed",
            json!({ "port": state.port, "message": error.to_string() }),
        );
    }
}

/// 打开 / 关闭远程控制。打开时没有令牌就生成一个。
pub fn set_enabled(enabled: bool) -> anyhow::Result<Value> {
    let (state, ()) = update_state(|state| {
        state.enabled = enabled;
        if enabled && state.token.is_empty() {
            state.token = generate_token();
        }
    })?;
    apply_state(&state)?;
    Ok(status())
}

pub fn set_weixin_focus_enabled(enabled: bool) -> anyhow::Result<Value> {
    {
        let mut hosts = hosts().lock().unwrap_or_else(|e| e.into_inner());
        hosts.ensure_open()?;
        update_state(|state| state.weixin_focus_enabled = enabled)?;
        if !enabled {
            hosts.stop_focus();
        }
    }
    Ok(status())
}

/// 打开 / 关闭局域网访问（只影响配对设备，本机入口不变）。
pub fn set_lan_enabled(enabled: bool) -> anyhow::Result<Value> {
    let (state, ()) = update_state(|state| {
        state.lan_enabled = enabled;
        if !enabled { state.internet_seed.clear(); }
    })?;
    if !enabled {
        devices::cancel_pairing();
    }
    apply_state(&state)?;
    Ok(status())
}

fn set_internet_enabled(enabled: bool) -> anyhow::Result<Value> {
    let (state, ()) = update_state(|state| {
        if !enabled { state.internet_seed.clear(); }
        else if state.enabled && state.lan_enabled && state.internet_seed.is_empty() {
            state.internet_seed = generate_token();
        }
    })?;
    anyhow::ensure!(!enabled || !state.internet_seed.is_empty(), "请先启用远程控制和局域网访问");
    devices::cancel_pairing();
    apply_state(&state)?;
    Ok(status())
}

fn running_tunnel_url() -> Option<String> {
    hosts()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .web
        .as_ref()
        .and_then(|running| running.tunnel.public_url())
}

fn set_tunnel_enabled(enabled: bool, expected_mode: Option<&str>) -> anyhow::Result<Value> {
    let mut validation_error: Option<anyhow::Error> = None;
    let (state, ()) = update_state(|state| {
        if !enabled {
            state.tunnel.enabled = false;
            return;
        }
        if !state.enabled {
            validation_error = Some(anyhow::anyhow!("请先启用远程控制"));
            return;
        }
        if expected_mode.is_some_and(|mode| mode != state.tunnel.mode)
            || (state.tunnel.is_opentunnel() && expected_mode != Some("opentunnel"))
        {
            validation_error = Some(anyhow::anyhow!("隧道服务已变化，请重新确认后启用"));
            return;
        }
        if state.tunnel.is_named() {
            if state.tunnel.token.trim().is_empty() {
                validation_error = Some(anyhow::anyhow!("请先填写 Cloudflare Tunnel Token"));
                return;
            }
            if let Err(err) = tunnel::normalize_public_url(&state.tunnel.public_url) {
                validation_error = Some(err);
                return;
            }
        }
        state.tunnel.enabled = true;
    })?;
    if let Some(err) = validation_error {
        return Err(err);
    }
    apply_state(&state)?;
    Ok(status())
}

fn configure_tunnel(args: &Value) -> anyhow::Result<Value> {
    let mode = args.get("mode").and_then(Value::as_str);
    if let Some(m) = mode {
        anyhow::ensure!(matches!(m, "quick" | "named" | "opentunnel"), "不支持的隧道模式：{m}");
    }
    let parsed_token = match args.get("token").and_then(Value::as_str).map(str::trim) {
        Some(raw) if !raw.is_empty() => Some(tunnel::extract_tunnel_token(raw)?),
        _ => None,
    };
    let clear_token = args.get("clearToken").and_then(Value::as_bool).unwrap_or(false);
    let public_url_arg = args.get("publicUrl").and_then(Value::as_str).map(str::trim);
    let normalized_url = match public_url_arg {
        Some(raw) if !raw.is_empty() => Some(tunnel::normalize_public_url(raw)?),
        Some(_) => Some(String::new()),
        None => None,
    };
    let keep_awake = args.get("keepAwake").and_then(Value::as_bool);
    let enabled_arg = args.get("enabled").and_then(Value::as_bool);

    let mut validation_error: Option<anyhow::Error> = None;
    let (state, ()) = update_state(|state| {
        let mut next = state.tunnel.clone();
        let switch_provider = mode.is_some_and(|m| (m == "opentunnel") != next.is_opentunnel());
        if let Some(m) = mode {
            next.mode = m.to_string();
        }
        if clear_token {
            next.token.clear();
        } else if let Some(tok) = &parsed_token {
            next.token = tok.clone();
        }
        if let Some(url) = &normalized_url {
            next.public_url = url.clone();
        }
        if let Some(awake) = keep_awake {
            next.keep_awake = awake;
        }
        if switch_provider || (next.is_opentunnel() && !next.enabled) {
            // 选中不同服务不代表同意创建新的公网入口，需要单独确认启用。
            next.enabled = false;
        } else if let Some(en) = enabled_arg {
            next.enabled = en;
        }
        if next.enabled {
            if !state.enabled {
                validation_error = Some(anyhow::anyhow!("请先启用远程控制"));
                return;
            }
            if next.is_named() {
                if next.token.trim().is_empty() {
                    validation_error = Some(anyhow::anyhow!("请先填写 Cloudflare Tunnel Token"));
                    return;
                }
                if let Err(err) = tunnel::normalize_public_url(&next.public_url) {
                    validation_error = Some(err);
                    return;
                }
            }
        }
        state.tunnel = next;
    })?;
    if let Some(err) = validation_error {
        return Err(err);
    }
    apply_state(&state)?;
    Ok(status())
}

/// 换一个新令牌：之前打开的页面立刻失效（配对设备不受影响）。
pub fn reset_token() -> anyhow::Result<Value> {
    let (state, ()) = update_state(|state| state.token = generate_token())?;
    apply_state(&state)?;
    Ok(status())
}

/// 局域网可用地址与对应的网址。
fn lan_addresses(port: u16) -> Vec<Value> {
    tls::local_addresses()
        .into_iter()
        .map(|ip| {
            json!({
                "address": ip.to_string(),
                "kind": if tls::is_tailscale(&ip) { "tailscale" } else { "lan" },
                "url": format!("https://{ip}:{port}/"),
            })
        })
        .collect()
}

/// 开始配对：生成配对码，返回带二维码的状态。
pub fn start_pairing(role: &str) -> anyhow::Result<Value> {
    let role = devices::Role::parse(role)?;
    if running_lan_port().is_none() && running_tunnel_url().is_none() {
        anyhow::bail!("先打开局域网访问或外出连接");
    }
    devices::start_pairing(role);
    Ok(status())
}

pub fn cancel_pairing() -> Value {
    devices::cancel_pairing();
    status()
}

pub fn set_device_role(id: &str, role: &str) -> anyhow::Result<Value> {
    devices::set_role(id, devices::Role::parse(role)?)?;
    if let Some((service, _)) = hosted_service() {
        service.notify_changes([]);
    }
    Ok(status())
}

pub fn revoke_device(id: &str) -> anyhow::Result<Value> {
    devices::revoke(id)?;
    if let Some((service, _)) = hosted_service() {
        service.notify_changes([]);
    }
    let _ = crate::diagnostic_log::append_diagnostic_log("remote_control.device_revoked", json!({ "id": id }));
    Ok(status())
}

/// 管理器与 Codex 页面共用的动作分发：`status`、`enable`、`disable`、`setWeixinFocus {enabled}`、`resetToken`、`enableLan`、`disableLan`、
/// `enableInternet`、`disableInternet`、`enableTunnel`、`disableTunnel`、`configureTunnel`、`startPairing {role}`、`cancelPairing`、`setDeviceRole {id, role}`、`revokeDevice {id}`。
pub fn dispatch(action: &str, args: &Value) -> anyhow::Result<Value> {
    let arg = |key: &str| -> anyhow::Result<&str> {
        args.get(key).and_then(Value::as_str).with_context(|| format!("缺少参数 {key}"))
    };
    match action {
        "status" => Ok(status()),
        "enable" => set_enabled(true),
        "disable" => set_enabled(false),
        "setWeixinFocus" => set_weixin_focus_enabled(
            args.get("enabled").and_then(Value::as_bool).context("缺少布尔参数 enabled")?,
        ),
        "resetToken" => reset_token(),
        "enableLan" => set_lan_enabled(true),
        "enableInternet" => set_internet_enabled(true),
        "disableInternet" => set_internet_enabled(false),
        "disableLan" => set_lan_enabled(false),
        "enableTunnel" => set_tunnel_enabled(true, args.get("mode").and_then(Value::as_str)),
        "disableTunnel" => set_tunnel_enabled(false, None),
        "configureTunnel" => configure_tunnel(args),
        "startPairing" => start_pairing(arg("role")?),
        "cancelPairing" => Ok(cancel_pairing()),
        "setDeviceRole" => set_device_role(arg("id")?, arg("role")?),
        "revokeDevice" => revoke_device(arg("id")?),
        other => anyhow::bail!("未知操作：{other}"),
    }
}

/// 服务由管理器进程托管：管理器启动时标记。Codex 页面经 bridge 调用时，若 bridge 跑在别的进程
/// （没有管理器），就不能在那里起服务——否则和管理器抢端口、开关状态两边对不上。
static HOSTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static BRIDGE_CHANGED: OnceLock<Box<dyn Fn() + Send + Sync>> = OnceLock::new();

pub fn mark_hosted_by_this_process() {
    HOSTED.store(true, std::sync::atomic::Ordering::SeqCst);
}

/// 只通知管理器重新读取，不在跨窗口事件中携带令牌、地址或设备数据。
pub fn on_bridge_change(listener: impl Fn() + Send + Sync + 'static) {
    let _ = BRIDGE_CHANGED.set(Box::new(listener));
}

/// Codex 页面（`45-remote-control-page.js`）的 bridge 路由 `/remote-control`：`{ action, ...args }`。
/// 不在拓展路由白名单里：能开关服务、发配对码、移除设备。
pub fn bridge_route(payload: &Value) -> anyhow::Result<Value> {
    if !HOSTED.load(std::sync::atomic::Ordering::SeqCst) {
        anyhow::bail!("Codex++ 管理器未运行，暂时不能在 Codex 里操作远程控制；请先打开 Codex++。");
    }
    let action = payload.get("action").and_then(Value::as_str).unwrap_or("status");
    anyhow::ensure!(
        !matches!(action, "enableInternet" | "disableInternet" | "enableTunnel" | "disableTunnel" | "configureTunnel"),
        "请在管理器里设置跨网与外出连接"
    );
    let mut value = dispatch(action, payload)?;
    if action != "status" && let Some(notify) = BRIDGE_CHANGED.get() {
        notify();
    }
    if let Some(object) = value.as_object_mut() {
        object.insert("status".into(), json!("ok"));
    }
    Ok(value)
}

/// Codex 远程控制页里「钉钉与飞书通知」的 bridge 路由 `/remote-control/robots`：`{ action, provider?, update? }`，
/// 动作同管理器（`chat_notifications::dispatch`）。通知由管理器里的远程控制服务发出，机器人配置也缓存在它的内存里，
/// 所以同样只在管理器进程里放行。不在拓展路由白名单里。
pub async fn robots_bridge_route(payload: &Value) -> anyhow::Result<Value> {
    if !HOSTED.load(std::sync::atomic::Ordering::SeqCst) {
        anyhow::bail!("Codex++ 管理器未运行，暂时不能在 Codex 里设置钉钉与飞书通知；请先打开 Codex++。");
    }
    let field = |key: &str| payload.get(key).filter(|value| !value.is_null()).cloned();
    let provider = field("provider").map(serde_json::from_value).transpose().context("不支持的机器人平台")?;
    let update = field("update").map(serde_json::from_value).transpose().context("机器人配置格式不对")?;
    let action = payload.get("action").and_then(Value::as_str).unwrap_or("status");
    let mut value = chat_notifications::dispatch(action, provider, update).await?;
    if let Some(object) = value.as_object_mut() {
        object.insert("status".into(), json!("ok"));
    }
    Ok(value)
}

fn render_qr_svg(content: &str) -> Option<String> {
    let code = qrcode::QrCode::new(content.as_bytes()).ok()?;
    Some(
        code.render::<qrcode::render::svg::Color>()
            .min_dimensions(220, 220)
            .dark_color(qrcode::render::svg::Color("#111827"))
            .light_color(qrcode::render::svg::Color("#ffffff"))
            .build(),
    )
}

pub fn status() -> Value {
    let (mut state, state_error) = match try_load_state_from(&state_path()) {
        Ok(state) => (state, None),
        Err(error) => (RemoteControlState::default(), Some(error.to_string())),
    };
    let running = running_port();
    state.port = running.unwrap_or(state.port);
    let lan_port = running_lan_port();
    let last_error = state_error.or_else(|| last_error_slot().lock().unwrap_or_else(|e| e.into_inner()).clone());
    let lan_error = lan_error_slot().lock().unwrap_or_else(|e| e.into_inner()).clone();
    let addresses = lan_port.map(lan_addresses).unwrap_or_default();
    let fingerprint = lan_port.and_then(|_| tls::load_from(&tls::tls_path())).map(|cert| cert.fingerprint());
    let (internet_online, tunnel_snapshot) = {
        let guard = hosts().lock().unwrap_or_else(|e| e.into_inner());
        match guard.web.as_ref() {
            Some(host) => (
                state.lan_enabled && !state.internet_seed.is_empty() && host.internet.online(),
                host.tunnel.snapshot(&state.tunnel, host.tunnel_port),
            ),
            None => (false, tunnel::State::default().snapshot(&state.tunnel, None)),
        }
    };
    let internet_enabled = state.lan_enabled && !state.internet_seed.is_empty();
    // 地址和二维码取自同一份已校验模式的状态，避免切换服务时混用旧域名。
    let tunnel_url = tunnel_snapshot["publicUrl"].as_str();
    let has_remote_entry = lan_port.is_some() || tunnel_url.is_some();
    let pairing = has_remote_entry.then(devices::current_pairing).flatten().map(|pairing| {
        let mut links: Vec<Value> = Vec::new();
        if let Some(public_url) = tunnel_url {
            let host = tunnel::host_from_https_url(public_url).unwrap_or_else(|| public_url.to_owned());
            let pair_url = format!("{public_url}/#pair={}", pairing.code);
            links.push(json!({
                "address": host,
                "kind": if state.tunnel.is_opentunnel() { "opentunnel" } else { "cloudflare" },
                "url": pair_url,
                "qrSvg": render_qr_svg(&pair_url),
            }));
        }
        links.extend(
            addresses
                .iter()
                .filter_map(|address| {
                    // 浏览器仍只读 pair；原生端在发出配对请求前用扫码得到的指纹核对服务器。
                    // 把同一证书的其他内网地址放在片段中，手机换网时可以改走 Tailscale。
                    let mut url = format!("{}#pair={}", address["url"].as_str()?, pairing.code);
                    if let Some(fp) = &fingerprint {
                        url.push_str(&format!("&fp={}", fp.replace(':', "")));
                        if internet_enabled {
                            let id = internet::key(&state.internet_seed).public();
                            let proof = internet::ticket(&state.internet_seed, &pairing.code);
                            url.push_str(&format!("&net={id}&ticket={proof}"));
                        }
                        if let Some(cf_host) = tunnel_url.and_then(tunnel::host_from_https_url) {
                            url.push_str(&format!("&cf={cf_host}"));
                        }
                        let alternatives = addresses.iter()
                            .filter(|other| other["address"] != address["address"])
                            .filter_map(|other| other["address"].as_str())
                            .filter(|host| host.parse::<std::net::Ipv4Addr>().is_ok_and(|ip| ip.is_private() || tls::is_tailscale(&ip.into())))
                            .take(4).collect::<Vec<_>>();
                        if !alternatives.is_empty() {
                            url.push_str(&format!("&alt={}", alternatives.join(",")));
                        }
                    }
                    Some(json!({ "address": address["address"], "kind": address["kind"], "url": url, "qrSvg": render_qr_svg(&url) }))
                }),
        );
        json!({ "code": pairing.code, "role": pairing.role.as_str(), "expiresAt": pairing.expires_at, "links": links })
    });
    json!({
        "enabled": state.enabled,
        "weixinFocusEnabled": state.weixin_focus_enabled,
        "running": running.is_some(),
        "port": state.port,
        "url": (state.enabled && running.is_some() && !state.token.is_empty()).then(|| page_url(&state)),
        "error": last_error,
        "lan": {
            "enabled": state.lan_enabled,
            "running": lan_port.is_some(),
            "port": lan_port.unwrap_or(state.lan_port),
            "addresses": addresses,
            "fingerprint": fingerprint,
            "error": if state.lan_enabled && state.enabled { lan_error } else { None },
        },
        "internet": { "enabled": internet_enabled, "online": internet_online },
        "tunnel": tunnel_snapshot,
        "pairing": pairing,
        "devices": devices::list().iter().map(devices::Device::public).collect::<Vec<_>>(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) static HOSTS_TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn focus_poll_does_not_wait_for_the_hosts_lock() {
        let _serial = HOSTS_TEST_LOCK.lock().unwrap();
        let guard = hosts().lock().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || tx.send(check_weixin_focus_access()).unwrap());
        let result = rx.recv_timeout(Duration::from_secs(1));
        drop(guard);
        thread.join().unwrap();
        assert_eq!(result.unwrap().unwrap_err().to_string(), WEIXIN_FOCUS_BUSY);
    }

    #[test]
    fn weixin_focus_checks_saved_permission_before_creating_or_using_a_host() {
        let _serial = HOSTS_TEST_LOCK.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(STATE_FILE);
        set_state_path_for_tests(Some(path));
        struct RestoreState;
        impl Drop for RestoreState {
            fn drop(&mut self) {
                hosts().lock().unwrap_or_else(|e| e.into_inner()).stop_focus();
                set_state_path_for_tests(None);
            }
        }
        let _restore = RestoreState;
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let unexpected = |_| async { panic!("unauthorized work must not run") };

        assert_eq!(check_weixin_focus_access().unwrap_err().to_string(), WEIXIN_FOCUS_DISABLED);
        assert_eq!(runtime.block_on(with_weixin_focus::<(), _, _>(unexpected)).unwrap_err().to_string(), WEIXIN_FOCUS_DISABLED);
        assert!(hosts().lock().unwrap().focus.is_none());

        set_weixin_focus_enabled(true).unwrap();
        check_weixin_focus_access().unwrap();
        assert!(hosts().lock().unwrap().focus.is_none(), "权限检查本身不创建服务");
        let focus = runtime.block_on(with_weixin_focus(|service| async move { Ok(Arc::downgrade(&service)) })).unwrap();
        assert!(focus.upgrade().is_some());
        assert!(hosted_service().is_none(), "独立授权不注册网页服务");

        set_weixin_focus_enabled(false).unwrap();
        assert!(focus.upgrade().is_none());
        assert_eq!(check_weixin_focus_access().unwrap_err().to_string(), WEIXIN_FOCUS_DISABLED);
        assert_eq!(runtime.block_on(with_weixin_focus::<(), _, _>(unexpected)).unwrap_err().to_string(), WEIXIN_FOCUS_DISABLED);
        assert!(hosts().lock().unwrap().focus.is_none());

        set_weixin_focus_enabled(true).unwrap();
        let web = service::RemoteService::new(service::ServiceConfig::detect());
        runtime.block_on(async { register_hosted(&web) });
        let closing = check_weixin_focus_access().unwrap_err().to_string();
        assert!(closing.contains("远程控制正在关闭"));
        assert_eq!(runtime.block_on(with_weixin_focus::<(), _, _>(unexpected)).unwrap_err().to_string(), closing);
        assert!(hosts().lock().unwrap().focus.is_none());
        unregister_hosted(&web);
    }

    #[test]
    fn focus_shutdown_cancels_calls_that_do_not_drain() {
        let mut hosts = Hosts::default();
        let call = hosts.focus_calls.clone().try_read_owned().unwrap();
        let host = hosts.focus_host().unwrap();
        let focus = Arc::downgrade(&host.service);
        let service = host.service.clone();
        host.runtime.spawn(async move {
            let (_call, _service) = (call, service);
            std::future::pending::<()>().await;
        });
        let start = std::time::Instant::now();
        hosts.stop_focus();
        assert!(start.elapsed() < SHUTDOWN_GRACE + Duration::from_secs(5));
        assert!(focus.upgrade().is_none());
    }

    #[test]
    fn weixin_focus_bridge_rejects_updates_without_a_manager() {
        let error = bridge_route(&json!({ "action": "setWeixinFocus", "enabled": true })).unwrap_err();
        assert!(error.to_string().contains("管理器未运行"));
    }

    #[test]
    fn shutdown_releases_focus_host_and_prevents_recreation() {
        let mut hosts = Hosts::default();
        let focus = Arc::downgrade(&hosts.focus_host().unwrap().service);
        hosts.stop_focus();
        assert!(focus.upgrade().is_none());
        let focus = Arc::downgrade(&hosts.focus_host().unwrap().service);
        hosts.shutdown();
        assert!(focus.upgrade().is_none());
        assert!(hosts.focus_host().is_err());
        assert!(hosts.focus.is_none());
    }
}
