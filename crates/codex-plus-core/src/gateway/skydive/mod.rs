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
    vault_restart_recommended: bool,
    #[cfg(unix)]
    lease: Option<Arc<route_watchdog::RouteLeaseGuard>>,
}

static BRIDGE: Mutex<Option<ActiveBridge>> = Mutex::new(None);

fn bridge_op_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BridgeStatus {
    pub supported: bool,
    pub ca_ready: bool,
    pub ca_trusted: bool,
    pub watchdog_installed: bool,
    pub watchdog_ready: bool,
    pub watchdog_outdated: bool,
    pub active: bool,
    pub generation: Option<String>,
    pub transparent_route_active: bool,
    pub split_addr: Option<String>,
    pub proxy_addr: Option<String>,
    pub vault_profile: String,
    pub vault_restart_recommended: bool,
    pub activity: bridge::BridgeActivity,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BridgeDiagnostics {
    pub ca_trusted: bool,
    pub leaf_days_remaining: Option<i64>,
    pub watchdog_installed: bool,
    pub watchdog_ready: bool,
    pub watchdog_outdated: bool,
    pub pf_lo0_skipped: bool,
    pub external_proxy: Option<String>,
    pub direct_dns_ok: bool,
    pub vault_profile: String,
    pub skydive_running: bool,
}

fn stop_bridge_for_generation(generation: Option<&str>) -> Option<ActiveBridge> {
    let previous = {
        let mut guard = BRIDGE.lock().unwrap_or_else(|e| e.into_inner());
        let matches = match (guard.as_ref(), generation) {
            (Some(active), Some(id)) => active.generation == id,
            (Some(_), None) => true,
            (None, _) => false,
        };
        if matches { guard.take() } else { None }
    };
    if previous.is_some() {
        let _ = vault::switch_profile_safe(true, "");
    }
    previous
}

async fn release_bridge(active: ActiveBridge) {
    active.proxy.set_intercept_enabled(false);
    #[cfg(unix)]
    if let Some(lease) = active.lease {
        lease.release().await;
    }
    active.proxy.abort();
}

pub async fn bridge_disable() {
    let _op = bridge_op_lock().lock().await;
    if let Some(active) = stop_bridge_for_generation(None) {
        release_bridge(active).await;
    }
}

pub async fn bridge_disable_if_generation(generation: &str) {
    let _op = bridge_op_lock().lock().await;
    if let Some(active) = stop_bridge_for_generation(Some(generation)) {
        release_bridge(active).await;
    }
}

fn compute_vault_restart_recommended(active_flag: Option<&mut bool>, vault_synced: bool) -> bool {
    match active_flag {
        Some(flag) => {
            if vault_synced {
                *flag = false;
            }
            *flag || !vault_synced
        }
        None => !vault_synced,
    }
}

pub fn bridge_status() -> BridgeStatus {
    // 持续按期望态自动补切：若 Skydive.app 运行中跳过了热切，退出后下次状态轮询立即生效。
    let vault_synced = vault::sync_desired_if_idle();
    let supported = official::is_macos_26_or_newer();
    let cert_dir = cert::default_cert_dir();
    let ca_ready = cert_dir.join(cert::CA_CERT_FILE).is_file()
        && cert_dir.join(cert::LEAF_CERT_FILE).is_file();
    let ca_trusted = ca_ready && cert::is_ca_trusted(&cert_dir);
    let watchdog_installed = route_watchdog::watchdog_installed();
    let probe =
        route_watchdog::probe_watchdog(std::path::Path::new(route_watchdog::DEFAULT_SOCKET_PATH));
    let vault_profile = vault::default_skydive_support_dir()
        .map(|dir| vault::current_profile(&dir))
        .unwrap_or_else(|| "default".to_string());
    let mut guard = BRIDGE.lock().unwrap_or_else(|e| e.into_inner());
    match guard.as_mut() {
        Some(active) => {
            let vault_restart_recommended = compute_vault_restart_recommended(
                Some(&mut active.vault_restart_recommended),
                vault_synced,
            );
            #[cfg(unix)]
            let transparent_route_active = active
                .lease
                .as_ref()
                .is_some_and(|lease| lease.is_active());
            #[cfg(not(unix))]
            let transparent_route_active = false;
            BridgeStatus {
                supported,
                ca_ready,
                ca_trusted,
                watchdog_installed,
                watchdog_ready: probe.ready,
                watchdog_outdated: probe.outdated,
                active: true,
                generation: Some(active.generation.clone()),
                transparent_route_active,
                split_addr: Some(active.proxy.split_addr.to_string()),
                proxy_addr: active.proxy.proxy_addr.map(|addr| addr.to_string()),
                vault_profile,
                vault_restart_recommended,
                activity: active.proxy.stats.snapshot(),
            }
        }
        None => BridgeStatus {
            supported,
            ca_ready,
            ca_trusted,
            watchdog_installed,
            watchdog_ready: probe.ready,
            watchdog_outdated: probe.outdated,
            active: false,
            generation: None,
            transparent_route_active: false,
            split_addr: None,
            proxy_addr: None,
            vault_profile,
            vault_restart_recommended: compute_vault_restart_recommended(None, vault_synced),
            activity: bridge::BridgeActivity::default(),
        },
    }
}

/// 轻量只读诊断：检查 CA 信任与剩余天数、Watchdog、PF `lo0 (Skip)`、外部代理、直连 DNS 与 `Tasks.vault` 状态。
pub fn bridge_diagnose() -> BridgeDiagnostics {
    let _ = vault::sync_desired_if_idle();
    let cert_dir = cert::default_cert_dir();
    let ca_trusted = cert_dir.join(cert::CA_CERT_FILE).is_file()
        && cert_dir.join(cert::LEAF_CERT_FILE).is_file()
        && cert::is_ca_trusted(&cert_dir);
    let leaf_days_remaining = cert::leaf_days_remaining(&cert_dir);
    let watchdog_installed = route_watchdog::watchdog_installed();
    let probe =
        route_watchdog::probe_watchdog(std::path::Path::new(route_watchdog::DEFAULT_SOCKET_PATH));
    let pf_lo0_skipped = route_watchdog::is_pf_lo0_skipped();
    let exclude_ports = {
        let guard = BRIDGE.lock().unwrap_or_else(|e| e.into_inner());
        let mut ports = Vec::new();
        if let Some(active) = guard.as_ref() {
            ports.push(active.proxy.split_addr.port());
            if let Some(pa) = active.proxy.proxy_addr {
                ports.push(pa.port());
            }
        }
        ports
    };
    let (external_proxy, direct_dns_ok) = dns::diagnose_dns_and_proxy(&exclude_ports);
    let vault_profile = vault::default_skydive_support_dir()
        .map(|dir| vault::current_profile(&dir))
        .unwrap_or_else(|| "default".to_string());
    let skydive_running = official::is_running();
    let diag = BridgeDiagnostics {
        ca_trusted,
        leaf_days_remaining,
        watchdog_installed,
        watchdog_ready: probe.ready,
        watchdog_outdated: probe.outdated,
        pf_lo0_skipped,
        external_proxy,
        direct_dns_ok,
        vault_profile,
        skydive_running,
    };
    let _ = crate::diagnostic_log::append_diagnostic_log(
        "skydive.bridge.diagnosed",
        json!({
            "caTrusted": diag.ca_trusted,
            "leafDaysRemaining": diag.leaf_days_remaining,
            "watchdogInstalled": diag.watchdog_installed,
            "watchdogReady": diag.watchdog_ready,
            "watchdogOutdated": diag.watchdog_outdated,
            "pfLo0Skipped": diag.pf_lo0_skipped,
            "hasExternalProxy": diag.external_proxy.is_some(),
            "directDnsOk": diag.direct_dns_ok,
            "vaultProfile": diag.vault_profile,
            "skydiveRunning": diag.skydive_running,
        }),
    );
    diag
}

/// 优雅退出当前官方 `Skydive.app` → 补切 `Tasks.vault` 并清除重启提示 → 重新拉起官方应用。
pub async fn restart_official() -> std::result::Result<official::Status, &'static str> {
    let _op = bridge_op_lock().lock().await;
    let exited = tokio::task::spawn_blocking(official::quit_running_skydive)
        .await
        .unwrap_or(false);
    let synced = tokio::task::spawn_blocking(vault::sync_desired_if_idle)
        .await
        .unwrap_or(false);
    if synced {
        let mut guard = BRIDGE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(active) = guard.as_mut() {
            active.vault_restart_recommended = false;
        }
    }
    let _ = crate::diagnostic_log::append_diagnostic_log(
        "skydive.official.restart",
        json!({ "exited": exited, "vaultSynced": synced }),
    );
    tokio::task::spawn_blocking(|| official::inspect_or_open(Some(official::Target::Launch)))
        .await
        .map_err(|_| "official_open_failed")?
}

async fn bridge_status_async() -> BridgeStatus {
    tokio::task::spawn_blocking(bridge_status)
        .await
        .unwrap_or_else(|_| BridgeStatus {
            supported: official::is_macos_26_or_newer(),
            ca_ready: false,
            ca_trusted: false,
            watchdog_installed: false,
            watchdog_ready: false,
            watchdog_outdated: false,
            active: false,
            generation: None,
            transparent_route_active: false,
            split_addr: None,
            proxy_addr: None,
            vault_profile: "default".to_string(),
            vault_restart_recommended: false,
            activity: bridge::BridgeActivity::default(),
        })
}

pub fn bridge_trust_ca() -> std::result::Result<BridgeStatus, &'static str> {
    cert::trust_ca(&cert::default_cert_dir())?;
    Ok(bridge_status())
}

pub async fn bridge_untrust_ca() -> std::result::Result<BridgeStatus, &'static str> {
    let _op = bridge_op_lock().lock().await;
    if let Some(active) = stop_bridge_for_generation(None) {
        release_bridge(active).await;
    }
    tokio::task::spawn_blocking(|| cert::untrust_ca(&cert::default_cert_dir()))
        .await
        .map_err(|_| "cert_untrust_failed")??;
    Ok(bridge_status_async().await)
}

pub async fn bridge_install_route() -> std::result::Result<BridgeStatus, &'static str> {
    let _op = bridge_op_lock().lock().await;
    tokio::task::spawn_blocking(route_watchdog::install_watchdog_interactive)
        .await
        .map_err(|_| "route_install_failed")??;
    // 若桥接已经开启但此前未拿到透明路由租约，立即补拿租约激活透明路由。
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
                    && active.lease.is_none()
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
    Ok(bridge_status_async().await)
}

pub async fn bridge_uninstall_route() -> std::result::Result<BridgeStatus, &'static str> {
    let _op = bridge_op_lock().lock().await;
    if let Some(active) = stop_bridge_for_generation(None) {
        release_bridge(active).await;
    }
    tokio::task::spawn_blocking(route_watchdog::uninstall_watchdog_interactive)
        .await
        .map_err(|_| "route_uninstall_failed")??;
    // 卸载路由后，若 Skydive.app 未运行且 Tasks 指向 official vault，顺带尝试还原回原始实体目录。
    let _ = tokio::task::spawn_blocking(vault::restore_physical_official_tasks).await;
    Ok(bridge_status_async().await)
}

/// 为当前开启的中转绑定启动官方 Skydive.app 按进程分流桥接。
pub async fn bridge_enable(generation: &str) -> std::result::Result<BridgeStatus, &'static str> {
    if !official::is_macos_26_or_newer() {
        return Err("bridge_unsupported");
    }
    let _op = bridge_op_lock().lock().await;
    let binding = checked(generation)?;
    let (acceptor, watchdog_ready) = tokio::task::spawn_blocking(|| -> std::result::Result<_, &'static str> {
        let cert_dir = cert::default_cert_dir();
        let bundle = cert::ensure_local_certs(&cert_dir).map_err(|_| "cert_generate_failed")?;
        if !cert::is_ca_trusted(&cert_dir) {
            return Err("cert_not_trusted");
        }
        let acceptor = bundle
            .build_tls_acceptor()
            .map_err(|_| "cert_generate_failed")?;
        let probe = route_watchdog::probe_watchdog(std::path::Path::new(
            route_watchdog::DEFAULT_SOCKET_PATH,
        ));
        if probe.ready && !probe.proto_compatible {
            return Err("watchdog_outdated");
        }
        Ok((acceptor, probe.ready))
    })
    .await
    .map_err(|_| "cert_generate_failed")??;

    // 若已有旧桥接实例，先优雅关闭并释放旧租约。
    if let Some(active) = stop_bridge_for_generation(None) {
        release_bridge(active).await;
    }

    let proxy = bridge::spawn_bridge_proxy(
        bridge::BridgeProxyConfig::default(),
        acceptor,
        Arc::clone(&binding),
    )
    .await
    .map_err(|_| "bridge_start_failed")?;

    #[cfg(unix)]
    let lease = if watchdog_ready {
        let sock = std::path::Path::new(route_watchdog::DEFAULT_SOCKET_PATH);
        match route_watchdog::RouteLeaseGuard::acquire(sock, proxy.split_addr.port()).await {
            Ok(guard) => Some(Arc::new(guard)),
            Err(err) => {
                let code = if route_watchdog::is_lo0_skipped_error(&err) {
                    "pf_lo0_skipped"
                } else {
                    "route_activate_failed"
                };
                let _ = crate::diagnostic_log::append_diagnostic_log(
                    "skydive.bridge.route_activate_failed",
                    json!({ "errorCode": code }),
                );
                proxy.abort();
                return Err(code);
            }
        }
    } else {
        None
    };

    // 在临界区内复核中转绑定未被关闭或换代；Skydive.app 运行中时不热切 SQLite，只标记建议重启。
    let provider_id = binding.info.provider.id.clone();
    let switched_vault = tokio::task::spawn_blocking(move || {
        vault::switch_profile_safe(false, &provider_id).unwrap_or(false)
    })
    .await
    .unwrap_or(false);
    let vault_restart_recommended = !switched_vault;

    let installed = {
        let mut guard = BRIDGE.lock().unwrap_or_else(|e| e.into_inner());
        if checked(generation).is_ok() {
            *guard = Some(ActiveBridge {
                generation: generation.to_string(),
                proxy,
                vault_restart_recommended,
                #[cfg(unix)]
                lease: lease.clone(),
            });
            true
        } else {
            false
        }
    };
    if !installed {
        #[cfg(unix)]
        if let Some(lease) = lease {
            lease.release().await;
        }
        let _ = tokio::task::spawn_blocking(|| vault::switch_profile_safe(true, "")).await;
        return Err(OFF.1);
    }

    Ok(bridge_status_async().await)
}

pub fn disable() {
    drop(stop_bridge_for_generation(None));
    ACTIVE.revoke(None);
}

/// 前端异步确认框或旧窗口不能关闭新一轮中转。
pub fn disable_generation(generation: &str) -> std::result::Result<(), &'static str> {
    drop(stop_bridge_for_generation(Some(generation)));
    ACTIVE.revoke(Some(generation)).map(|_| ()).ok_or(OFF.1)
}

/// 先停桥接释放透明路由，再确认官方副本正在运行且已完成首次配置。任何失败均保留原中转绑定和令牌。
pub fn switch_to_official(generation: &str) -> std::result::Result<official::Status, &'static str> {
    drop(stop_bridge_for_generation(Some(generation)));
    ACTIVE.switch_to_official(generation, || official::inspect_or_open(Some(official::Target::Launch)))
}

pub async fn shutdown() {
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

    /// 官方应用桥接专用交换：独立于外部客户端的 `SignalActivity` 计数，避免双重统计。
    pub(super) async fn bridge_exchange(
        self: &Arc<Self>,
        body: &[u8],
        forward_dcid_zero: bool,
    ) -> std::result::Result<upstream::SignalResponse, upstream::SignalError> {
        self.exchange(body, forward_dcid_zero).await
    }

    async fn client_exchange(
        self: &Arc<Self>,
        body: &[u8],
        forward_dcid_zero: bool,
    ) -> std::result::Result<upstream::SignalResponse, upstream::SignalError> {
        // 即使客户端断开导致任务取消，也不会留下永远在协商的状态。
        struct Pending<'a>(&'a Mutex<SignalActivity>);
        impl Drop for Pending<'_> {
            fn drop(&mut self) {
                self.0.lock().unwrap_or_else(|e| e.into_inner()).pending -= 1;
            }
        }
        self.activity.lock().unwrap_or_else(|e| e.into_inner()).pending += 1;
        let _pending = Pending(&self.activity);
        let result = self.exchange(body, forward_dcid_zero).await;
        let mut activity = self.activity.lock().unwrap_or_else(|e| e.into_inner());
        match &result {
            Ok(_) => {
                activity.answered += 1;
                activity.last_error = None;
            }
            Err(sig_err) => {
                activity.failed += 1;
                activity.last_error = Some(sig_err.error.1);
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
        self.exchange(body.to_string().as_bytes(), false)
            .await
            .map(|resp| resp.body)
            .map_err(|err| err.error)
    }

    async fn exchange(
        self: &Arc<Self>,
        body: &[u8],
        forward_dcid_zero: bool,
    ) -> std::result::Result<upstream::SignalResponse, upstream::SignalError> {
        // 先完成协议校验再向 Key 池申请名额，无法转换的请求不消耗本地 RPM。
        let protocol = self.info.protocol;
        let offer = Offer::parse(body, protocol)?.encode(protocol)?;
        let id = self.info.provider.id.clone();
        let path = self.gateway_path.clone();
        let start = async {
            let upstream =
                tokio::task::spawn_blocking(move || provider::find(&path, &id)?.open(protocol))
                    .await
                    .map_err(|_| upstream::SignalError::from(provider::UNAVAILABLE))?
                    .map_err(upstream::SignalError::from)?;
            upstream::signal(self, upstream, offer, forward_dcid_zero).await
        };
        let mut stop = self.stop.subscribe();
        if *stop.borrow() {
            return Err(upstream::SignalError::from(OFF));
        }
        tokio::select! {
            biased;
            _ = stop.changed() => Err(upstream::SignalError::from(OFF)),
            result = tokio::time::timeout(Duration::from_secs(30), start) =>
                result.unwrap_or_else(|_| Err(upstream::SignalError::from(Error(504, "relay_timeout")))),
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

struct DispatchReply {
    status: u16,
    body: Value,
    cache_expires_at: Option<String>,
    retry_after: Option<String>,
}

async fn dispatch_full(
    binding: Option<&Arc<Binding>>,
    local: bool,
    method: &str,
    raw_path: &str,
    headers: &str,
    body: &[u8],
) -> std::result::Result<DispatchReply, upstream::SignalError> {
    let binding = binding.ok_or_else(|| upstream::SignalError::from(OFF))?;
    let (path, query) = raw_path.split_once('?').unwrap_or((raw_path, ""));
    let bridge = binding.info.protocol == Protocol::SkyBridge;
    if matches!(path, "/v1/connect" | "/healthz") && !bridge {
        return Err(upstream::SignalError::from(OFF));
    }
    if path == "/healthz" {
        // 健康检查仅说明本机服务可用。无账号、供应商、令牌或会话信息，也不访问上游。
        local_client(local, headers)?;
        if method != "GET" {
            return Err(upstream::SignalError::from(Error(405, "get_required")));
        }
        return Ok(DispatchReply {
            status: 200,
            body: json!({"ok":true, "protocol":"skydive-v1"}),
            cache_expires_at: None,
            retry_after: None,
        });
    }
    authorize(local, method, headers, &binding.token)?;
    if let Some(id) = hangup_id(path) {
        if !binding.hangup(id) {
            return Err(upstream::SignalError::from(Error(404, "unknown_call")));
        }
        return Ok(DispatchReply {
            status: 202,
            body: json!({"status":"closing"}),
            cache_expires_at: None,
            retry_after: None,
        });
    }
    if !matches!(path, "/v1/skydive" | "/realtime/sd" | "/v1/connect") {
        return Err(upstream::SignalError::from(Error(404, "unknown_route")));
    }
    // 只接受规范的通道 0，拒绝重复值与 URL 中的凭据。上游查询串由后端重新生成。
    if bridge && !matches!(query, "" | "dcid=0") {
        return Err(upstream::SignalError::from(Error(400, "invalid_offer")));
    }
    if headers.lines().skip(1).filter_map(|line| line.split_once(':')).any(|(k, v)| {
        k.trim().eq_ignore_ascii_case("content-type")
            && !v.split(';').next().unwrap_or_default().trim().eq_ignore_ascii_case("application/json")
    }) {
        return Err(upstream::SignalError::from(Error(415, "json_required")));
    }
    let forward_dcid_zero = query.split('&').any(|part| part == "dcid=0");
    let resp = binding.client_exchange(body, forward_dcid_zero).await?;
    Ok(DispatchReply {
        status: 201,
        body: resp.body,
        cache_expires_at: resp.cache_expires_at,
        retry_after: resp.retry_after,
    })
}

#[cfg(test)]
async fn dispatch(
    binding: Option<&Arc<Binding>>,
    local: bool,
    method: &str,
    raw_path: &str,
    headers: &str,
    body: &[u8],
) -> Result<(u16, Value)> {
    dispatch_full(binding, local, method, raw_path, headers, body)
        .await
        .map(|reply| (reply.status, reply.body))
        .map_err(|err| err.error)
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
    let reply = match dispatch_full(binding.as_ref(), local, method, path, headers, body).await {
        Ok(ok) => ok,
        Err(sig_err) => DispatchReply {
            status: sig_err.error.0,
            body: json!({"error": {"code": sig_err.error.1}}),
            cache_expires_at: None,
            retry_after: sig_err.retry_after,
        },
    };
    let code = reply.status;
    let value = reply.body;
    let reason = http::StatusCode::from_u16(code)?
        .canonical_reason()
        .unwrap_or("Error");
    let json = serde_json::to_vec(&value)?;
    let mut head = format!(
        "HTTP/1.1 {code} {reason}\r\nContent-Type: application/json\r\nCache-Control: no-store\r\n"
    );
    if let Some(expires_at) = reply.cache_expires_at {
        head.push_str(&format!("OpenAI-Cache-Expires-At: {expires_at}\r\n"));
    }
    if let Some(retry_after) = reply.retry_after {
        head.push_str(&format!("Retry-After: {retry_after}\r\n"));
    }
    head.push_str(&format!(
        "Content-Length: {}\r\nConnection: close\r\n\r\n",
        json.len()
    ));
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
