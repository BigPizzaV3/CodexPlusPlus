//! Skydive 本机信令接入及官方应用入口。切换入口不修改 Codex 登录、系统网络或模型路由。
//! 开关和单用途令牌只在管理器进程中有效，常驻 helper 与管理器共用这一份状态。
pub mod official;
mod protocol;
mod provider;
mod upstream;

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

pub fn disable() {
    ACTIVE.revoke(None);
}

/// 前端异步确认框或旧窗口不能关闭新一轮中转。
pub fn disable_generation(generation: &str) -> std::result::Result<(), &'static str> {
    ACTIVE.revoke(Some(generation)).map(|_| ()).ok_or(OFF.1)
}

/// 先确认官方副本正在运行且已完成首次配置。任何失败均保留原绑定和令牌。
pub fn switch_to_official(generation: &str) -> std::result::Result<official::Status, &'static str> {
    ACTIVE.switch_to_official(generation, || official::inspect_or_open(Some(official::Target::Launch)))
}

pub(crate) async fn shutdown() {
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
