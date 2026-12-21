//! Skydive 本机信令接入、官方应用入口及内置按进程分流桥接。
//! 开关和单用途令牌只在管理器进程中有效，常驻 helper 与管理器共用这一份状态。
pub mod bridge;
pub mod cert;
mod dns;
pub mod official;
mod protocol;
mod provider;
pub mod route_watchdog;
mod upstream;
pub mod vault;

#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Serialize;
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::sync::watch;
use uuid::Uuid;

use super::store::GatewayStore;
use protocol::Offer;
pub use protocol::Protocol;
pub use provider::ProviderView;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Error(u16, &'static str);
type Result<T> = std::result::Result<T, Error>;
const OFF: Error = Error(404, "connector_disabled");
const DENIED: Error = Error(401, "invalid_local_token");

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    pub generation: String,
    pub provider: ProviderView,
    pub protocol: Protocol,
    pub base_url: String,
    pub signaling_url: String,
    pub activity: SignalActivity,
}

/// 仅统计已通过本机鉴权的客户端信令，不含管理器自测、健康检查和媒体状态。
#[derive(Clone, Copy, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SignalActivity {
    pub pending: u32,
    pub answered: u64,
    pub failed: u64,
    pub last_error: Option<&'static str>,
}

struct Binding {
    info: Status,
    gateway_path: PathBuf,
    token: String,
    stop: watch::Sender<bool>,
    calls: Mutex<HashMap<String, watch::Sender<bool>>>,
    activity: Mutex<SignalActivity>,
}

struct RelaySlot(Mutex<Option<Arc<Binding>>>);
static ACTIVE: RelaySlot = RelaySlot(Mutex::new(None));

impl RelaySlot {
    fn current(&self) -> Option<Arc<Binding>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn activate(&self, binding: Arc<Binding>) -> std::result::Result<Status, &'static str> {
        let mut active = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if active.is_some() {
            return Err("connector_active");
        }
        let info = binding.snapshot();
        *active = Some(binding);
        Ok(info)
    }

    fn revoke(&self, generation: Option<&str>) -> Option<Arc<Binding>> {
        let mut active = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let current = active.as_ref()?;
        if generation.is_some_and(|id| id != current.info.generation) {
            return None;
        }
        let binding = active.take()?;
        binding.stop.send_replace(true);
        Some(binding)
    }

    fn switch_to_official(
        &self,
        generation: &str,
        open: impl FnOnce() -> std::result::Result<official::Status, &'static str>,
    ) -> std::result::Result<official::Status, &'static str> {
        if self.current().is_none_or(|binding| binding.info.generation != generation) {
            return Err(OFF.1);
        }
        // 不持锁等待 LaunchServices。返回期间用户可能已经切换过供应商。
        let status = open()?;
        if !status.running || !status.setup_complete {
            return Err("official_not_ready");
        }
        self.revoke(Some(generation)).ok_or(OFF.1)?;
        Ok(status)
    }
}

pub fn providers() -> std::result::Result<Vec<ProviderView>, &'static str> {
    provider::list(&GatewayStore::default_path())
        .map(|items| items.into_iter().map(|item| item.view).collect())
        .map_err(|e| e.1)
}

pub fn status() -> Option<Status> {
    ACTIVE.current().map(|binding| binding.snapshot())
}

pub fn enable(provider_id: &str, protocol: Protocol) -> std::result::Result<Status, &'static str> {
    let path = GatewayStore::default_path();
    let provider = provider::find(&path, provider_id).map_err(|e| e.1)?;
    let port = crate::resident_helper::resident_helper_port()
        .unwrap_or_else(crate::protocol_proxy::protocol_proxy_port);
    crate::resident_helper::ensure_resident_helper(port).map_err(|_| "helper_unavailable")?;
    ACTIVE.activate(Arc::new(Binding::new(provider.view, protocol, port, path)))
}

struct ActiveBridge {
    generation: String,
    proxy: bridge::RunningBridgeProxy,
    #[cfg(unix)]
    lease: Option<Arc<route_watchdog::RouteLeaseGuard>>,
}

static BRIDGE: Mutex<Option<ActiveBridge>> = Mutex::new(None);

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BridgeStatus {
    pub supported: bool,
    pub ca_ready: bool,
    pub ca_trusted: bool,
    pub watchdog_installed: bool,
    pub watchdog_ready: bool,
    pub active: bool,
    pub generation: Option<String>,
    pub transparent_route_active: bool,
    pub split_addr: Option<String>,
    pub proxy_addr: Option<String>,
    pub vault_profile: String,
    pub activity: bridge::BridgeActivity,
}

fn stop_bridge_sync() -> Option<ActiveBridge> {
    let previous = BRIDGE.lock().unwrap_or_else(|e| e.into_inner()).take();
    if previous.is_some()
        && let Some(dir) = vault::default_skydive_support_dir()
        && dir.join("Tasks.vault").is_dir()
    {
        let _ = vault::switch_profile_in_dir(&dir, "official");
    }
    previous
}

pub async fn bridge_disable() {
    if let Some(active) = stop_bridge_sync() {
        active.proxy.set_intercept_enabled(false);
        #[cfg(unix)]
        if let Some(lease) = active.lease {
            lease.release().await;
        }
        active.proxy.abort();
    }
}

pub fn bridge_status() -> BridgeStatus {
    let cert_dir = cert::default_cert_dir();
    let ca_ready = cert_dir.join(cert::CA_CERT_FILE).is_file()
        && cert_dir.join(cert::LEAF_CERT_FILE).is_file();
    let ca_trusted = ca_ready && cert::is_ca_trusted(&cert_dir);
    let watchdog_installed = route_watchdog::watchdog_installed();
    let watchdog_ready =
        route_watchdog::watchdog_ready(std::path::Path::new(route_watchdog::DEFAULT_SOCKET_PATH));
    let vault_profile = vault::default_skydive_support_dir()
        .map(|dir| vault::current_profile(&dir))
        .unwrap_or_else(|| "default".to_string());
    let guard = BRIDGE.lock().unwrap_or_else(|e| e.into_inner());
    match guard.as_ref() {
        Some(active) => {
            #[cfg(unix)]
            let transparent_route_active = active
                .lease
                .as_ref()
                .is_some_and(|lease| lease.is_active());
            #[cfg(not(unix))]
            let transparent_route_active = false;
            BridgeStatus {
                supported: cfg!(target_os = "macos"),
                ca_ready,
                ca_trusted,
                watchdog_installed,
                watchdog_ready,
                active: true,
                generation: Some(active.generation.clone()),
                transparent_route_active,
                split_addr: Some(active.proxy.split_addr.to_string()),
                proxy_addr: active.proxy.proxy_addr.map(|addr| addr.to_string()),
                vault_profile,
                activity: active.proxy.stats.snapshot(),
            }
        }
        None => BridgeStatus {
            supported: cfg!(target_os = "macos"),
            ca_ready,
            ca_trusted,
            watchdog_installed,
            watchdog_ready,
            active: false,
            generation: None,
            transparent_route_active: false,
            split_addr: None,
            proxy_addr: None,
            vault_profile,
            activity: bridge::BridgeActivity::default(),
        },
    }
}

pub fn bridge_trust_ca() -> std::result::Result<BridgeStatus, &'static str> {
    cert::trust_ca(&cert::default_cert_dir())?;
    Ok(bridge_status())
}

pub async fn bridge_untrust_ca() -> std::result::Result<BridgeStatus, &'static str> {
    bridge_disable().await;
    cert::untrust_ca(&cert::default_cert_dir())?;
    Ok(bridge_status())
}

pub async fn bridge_install_route() -> std::result::Result<BridgeStatus, &'static str> {
    tokio::task::spawn_blocking(route_watchdog::install_watchdog_interactive)
        .await
        .map_err(|_| "route_install_failed")??;
    // 若桥接已经开启但此前未安装透明路由，立即补拿租约激活透明路由。
    #[cfg(unix)]
    {
        let split_port = {
            let guard = BRIDGE.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .as_ref()
                .filter(|b| b.lease.is_none())
                .map(|b| (b.generation.clone(), b.proxy.split_addr.port()))
        };
        if let Some((gen_id, port)) = split_port
            && let Ok(lease) = route_watchdog::RouteLeaseGuard::acquire(
                std::path::Path::new(route_watchdog::DEFAULT_SOCKET_PATH),
                port,
            )
            .await
        {
            let lease = Arc::new(lease);
            let attached = {
                let mut guard = BRIDGE.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(active) = guard.as_mut()
                    && active.generation == gen_id
                {
                    active.lease = Some(Arc::clone(&lease));
                    true
                } else {
                    false
                }
            };
            if !attached {
                lease.release().await;
            }
        }
    }
    Ok(bridge_status())
}

pub async fn bridge_uninstall_route() -> std::result::Result<BridgeStatus, &'static str> {
    bridge_disable().await;
    tokio::task::spawn_blocking(route_watchdog::uninstall_watchdog_interactive)
        .await
        .map_err(|_| "route_uninstall_failed")??;
    Ok(bridge_status())
}

/// 为当前开启的中转绑定启动官方 Skydive.app 按进程分流桥接。
pub async fn bridge_enable(generation: &str) -> std::result::Result<BridgeStatus, &'static str> {
    if !cfg!(target_os = "macos") {
        return Err("bridge_unsupported");
    }
    let binding = checked(generation)?;
    let cert_dir = cert::default_cert_dir();
    let bundle = cert::ensure_local_certs(&cert_dir).map_err(|_| "cert_generate_failed")?;
    if !cert::is_ca_trusted(&cert_dir) {
        return Err("cert_not_trusted");
    }
    let acceptor = bundle
        .build_tls_acceptor()
        .map_err(|_| "cert_generate_failed")?;

    // 若已有旧桥接实例，先优雅关闭并释放旧租约。
    bridge_disable().await;

    let proxy = bridge::spawn_bridge_proxy(
        bridge::BridgeProxyConfig::default(),
        acceptor,
        Arc::clone(&binding),
    )
    .await
    .map_err(|_| "bridge_start_failed")?;

    #[cfg(unix)]
    let lease = {
        let sock = std::path::Path::new(route_watchdog::DEFAULT_SOCKET_PATH);
        if route_watchdog::watchdog_ready(sock) {
            match route_watchdog::RouteLeaseGuard::acquire(sock, proxy.split_addr.port()).await {
                Ok(guard) => Some(Arc::new(guard)),
                Err(_) => {
                    proxy.abort();
                    return Err("route_activate_failed");
                }
            }
        } else {
            None
        }
    };

    // 确认中转绑定在异步建连期间未被关闭或替换。
    if checked(generation).is_err() {
        #[cfg(unix)]
        if let Some(lease) = lease {
            lease.release().await;
        }
        proxy.abort();
        return Err(OFF.1);
    }

    if let Some(dir) = vault::default_skydive_support_dir()
        && dir.join("Tasks").exists()
    {
        let key = vault::profile_key(false, &binding.info.provider.id);
        let _ = vault::switch_profile_in_dir(&dir, &key);
    }

    *BRIDGE.lock().unwrap_or_else(|e| e.into_inner()) = Some(ActiveBridge {
        generation: generation.to_string(),
        proxy,
        #[cfg(unix)]
        lease,
    });
    Ok(bridge_status())
}

pub fn disable() {
    drop(stop_bridge_sync());
    ACTIVE.revoke(None);
}

/// 前端异步确认框或旧窗口不能关闭新一轮中转。
pub fn disable_generation(generation: &str) -> std::result::Result<(), &'static str> {
    if BRIDGE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .is_some_and(|b| b.generation == generation)
    {
        drop(stop_bridge_sync());
    }
    ACTIVE.revoke(Some(generation)).map(|_| ()).ok_or(OFF.1)
}

/// 先停桥接释放透明路由，再确认官方副本正在运行且已完成首次配置。任何失败均保留原中转绑定和令牌。
pub fn switch_to_official(generation: &str) -> std::result::Result<official::Status, &'static str> {
    if BRIDGE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .is_some_and(|b| b.generation == generation)
    {
        drop(stop_bridge_sync());
    }
    ACTIVE.switch_to_official(generation, || official::inspect_or_open(Some(official::Target::Launch)))
}

pub(crate) async fn shutdown() {
    bridge_disable().await;
    if let Some(binding) = ACTIVE.revoke(None) {
        // 先撤销授权，等在途协商取消、RawRoute 控制通道关闭并发出挂断，再停止运行时。
        let _ = tokio::time::timeout(Duration::from_secs(3), binding.stop.closed()).await;
    }
}

fn checked(generation: &str) -> std::result::Result<Arc<Binding>, &'static str> {
    ACTIVE.current()
        .filter(|v| v.info.generation == generation)
        .ok_or(OFF.1)
}

/// 只有点击「复制本机令牌」时主窗口才会取这个值，普通的状态查询不含任何凭据。
pub fn local_token(generation: &str) -> std::result::Result<String, &'static str> {
    checked(generation).map(|binding| binding.token.clone())
}

/// 管理器无媒体测试与本机 HTTP 客户端共用同一条建连路径。
pub async fn probe(generation: &str, sdp: String) -> std::result::Result<Value, &'static str> {
    let binding = checked(generation)?;
    binding.probe(sdp).await.map_err(|e| e.1)
}

pub fn hangup(generation: &str, id: &str) {
    if let Ok(binding) = checked(generation) {
        binding.hangup(id);
    }
}

impl Binding {
    fn new(provider: ProviderView, protocol: Protocol, port: u16, gateway_path: PathBuf) -> Self {
        let base_url = format!("http://127.0.0.1:{port}");
        Self {
            gateway_path,
            info: Status {
                generation: Uuid::new_v4().to_string(),
                provider,
                protocol,
                signaling_url: format!("{base_url}{}", protocol.local_path()),
                base_url,
                activity: SignalActivity::default(),
            },
            token: format!("cpx-sd-{}", Uuid::new_v4().simple()),
            stop: watch::Sender::new(false),
            calls: Mutex::new(HashMap::new()),
            activity: Mutex::default(),
        }
    }

    fn snapshot(&self) -> Status {
        Status {
            activity: *self.activity.lock().unwrap_or_else(|e| e.into_inner()),
            ..self.info.clone()
        }
    }

    async fn client_exchange(self: &Arc<Self>, body: &[u8]) -> Result<Value> {
        // 即使客户端断开导致任务取消，也不会留下永远在协商的状态。
        struct Pending<'a>(&'a Mutex<SignalActivity>);
        impl Drop for Pending<'_> {
            fn drop(&mut self) {
                self.0.lock().unwrap_or_else(|e| e.into_inner()).pending -= 1;
            }
        }
        self.activity.lock().unwrap_or_else(|e| e.into_inner()).pending += 1;
        let _pending = Pending(&self.activity);
        let result = self.exchange(body).await;
        let mut activity = self.activity.lock().unwrap_or_else(|e| e.into_inner());
        match result {
            Ok(_) => {
                activity.answered += 1;
                activity.last_error = None;
            }
            Err(error) => {
                activity.failed += 1;
                activity.last_error = Some(error.1);
            }
        }
        result
    }

    fn hangup(&self, id: &str) -> bool {
        let calls = self.calls.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(call) = calls.get(id) {
            call.send_replace(true);
            return true;
        }
        false
    }

    async fn probe(self: &Arc<Self>, sdp: String) -> Result<Value> {
        let mut computer = json!({"platform": "macos"});
        if self.info.protocol == Protocol::OpenDive {
            computer["timing"] = json!({"client_action_freshness": true});
        }
        let body = json!({
            "session": {"type": "skydive", "computer": computer, "context": ""},
            "transport": {"type": "webrtc", "dcid": 0, "sdp": sdp},
        });
        self.exchange(body.to_string().as_bytes()).await
    }

    async fn exchange(self: &Arc<Self>, body: &[u8]) -> Result<Value> {
        // 先完成协议校验再向 Key 池申请名额，无法转换的请求不消耗本地 RPM。
        let protocol = self.info.protocol;
        let offer = Offer::parse(body, protocol)?.encode(protocol)?;
        let id = self.info.provider.id.clone();
        let path = self.gateway_path.clone();
        let start = async {
            let upstream = tokio::task::spawn_blocking(move || provider::find(&path, &id)?.open(protocol))
                .await
                .map_err(|_| provider::UNAVAILABLE)??;
            upstream::signal(self, upstream, offer).await
        };
        let mut stop = self.stop.subscribe();
        if *stop.borrow() {
            return Err(OFF);
        }
        tokio::select! {
            biased;
            _ = stop.changed() => Err(OFF),
            result = tokio::time::timeout(Duration::from_secs(30), start) =>
                result.unwrap_or(Err(Error(504, "relay_timeout"))),
        }
    }
}

fn hangup_id(path: &str) -> Option<&str> {
    protocol::call_id(path.strip_suffix("/hangup")?).ok()
}

pub(crate) fn is_path(path: &str) -> bool {
    matches!(path, "/v1/skydive" | "/realtime/sd" | "/v1/connect" | "/healthz")
        || hangup_id(path).is_some()
}

fn local_client(local: bool, headers: &str) -> Result<()> {
    if !local {
        return Err(Error(403, "local_only"));
    }
    if headers.lines().skip(1).filter_map(|line| line.split_once(':'))
        .any(|(name, _)| name.trim().eq_ignore_ascii_case("origin"))
    {
        return Err(Error(403, "browser_forbidden"));
    }
    Ok(())
}

fn authorize(local: bool, method: &str, headers: &str, token: &str) -> Result<()> {
    local_client(local, headers)?;
    if method != "POST" {
        return Err(Error(405, "post_required"));
    }
    let mut provided = None;
    for (name, value) in headers.lines().skip(1).filter_map(|line| line.split_once(':')) {
        if name.trim().eq_ignore_ascii_case("authorization") {
            if provided.is_some() {
                return Err(DENIED);
            }
            let (kind, key) = value.trim().split_once(' ').ok_or(DENIED)?;
            if !kind.eq_ignore_ascii_case("bearer") {
                return Err(DENIED);
            }
            provided = Some(key.trim());
        }
    }
    if !super::store::token_matches(token, provided.unwrap_or_default()) {
        return Err(DENIED);
    }
    Ok(())
}

async fn dispatch(
    binding: Option<&Arc<Binding>>,
    local: bool,
    method: &str,
    raw_path: &str,
    headers: &str,
    body: &[u8],
) -> Result<(u16, Value)> {
    let binding = binding.ok_or(OFF)?;
    let (path, query) = raw_path.split_once('?').unwrap_or((raw_path, ""));
    let bridge = binding.info.protocol == Protocol::SkyBridge;
    if matches!(path, "/v1/connect" | "/healthz") && !bridge {
        return Err(OFF);
    }
    if path == "/healthz" {
        // 健康检查仅说明本机服务可用。无账号、供应商、令牌或会话信息，也不访问上游。
        local_client(local, headers)?;
        if method != "GET" {
            return Err(Error(405, "get_required"));
        }
        return Ok((200, json!({"ok":true, "protocol":"skydive-v1"})));
    }
    authorize(local, method, headers, &binding.token)?;
    if let Some(id) = hangup_id(path) {
        if !binding.hangup(id) {
            return Err(Error(404, "unknown_call"));
        }
        return Ok((202, json!({"status":"closing"})));
    }
    if !matches!(path, "/v1/skydive" | "/realtime/sd" | "/v1/connect") {
        return Err(Error(404, "unknown_route"));
    }
    // 只接受规范的通道 0，拒绝重复值与 URL 中的凭据。上游查询串由后端重新生成。
    if bridge && !matches!(query, "" | "dcid=0") {
        return Err(Error(400, "invalid_offer"));
    }
    if headers.lines().skip(1).filter_map(|line| line.split_once(':')).any(|(k, v)| {
        k.trim().eq_ignore_ascii_case("content-type")
            && !v.split(';').next().unwrap_or_default().trim().eq_ignore_ascii_case("application/json")
    }) {
        return Err(Error(415, "json_required"));
    }
    Ok((201, binding.client_exchange(body).await?))
}

pub(crate) async fn handle(
    stream: &mut tokio::net::TcpStream,
    local: bool,
    method: &str,
    path: &str,
    headers: &str,
    body: &[u8],
) -> anyhow::Result<()> {
    // CODEX_PLUS_HELPER_BIND 可覆盖默认监听地址；即便主监听绑到了网卡也不向局域网开放。
    let local = local
        && stream.peer_addr().is_ok_and(|addr| addr.ip().to_canonical().is_loopback());
    let binding = ACTIVE.current();
    let (code, value) = dispatch(binding.as_ref(), local, method, path, headers, body)
        .await
        .unwrap_or_else(|Error(status, code)| (status, json!({"error": {"code": code}})));
    let reason = http::StatusCode::from_u16(code)?
        .canonical_reason()
        .unwrap_or("Error");
    let json = serde_json::to_vec(&value)?;
    let head = format!("HTTP/1.1 {code} {reason}\r\nContent-Type: application/json\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", json.len());
    let result = async {
        stream.write_all(head.as_bytes()).await?;
        stream.write_all(&json).await?;
        stream.shutdown().await
    }
    .await;
    if result.is_err()
        && code == 201
        && let Some(binding) = binding
        && let Some(id) = value["session"]["id"].as_str()
    {
        binding.hangup(id);
    }
    Ok(result?)
}
