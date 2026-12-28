//! 局域网共享（#4011）：让同一局域网里的其他设备用本机网关里的供应商。默认关闭。
//!
//! 安全边界：
//! - 另开一个端口监听，打开开关并且至少有一台设备时才启动。原有的 helper 端口仍然只听本机回环；
//! - 这个端口只放行 `/gw/lan-share/*`，读正文之前先按请求头核对设备密钥，不对直接 401；
//! - 每台设备一把密钥，gateway.json 里只存摘要，删掉设备立即失效；
//! - 只共享用户勾选、并且用 API Key 的供应商（见 [`shareable`]）。登录账号、订阅和免 Key 供应商不能共享；
//! - 来源地址只接受私有网段、Tailscale 和本机，机器有公网地址时外网也连不进来；
//! - 走明文 HTTP，界面上提示只在可信网络里用。
//!
//! 对路由来说它是一个只存在于内存的 Agent：[`scope`] 在 `GatewaySettings::for_agent` 里把供应商
//! 裁剪到共享的那几家，后面的选路、模型列表、生图都只看得到它们。

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use anyhow::Context;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;

use super::store::{AgentBinding, GatewayProvider, GatewaySettings, GatewayStore, GroupScope, token_matches};
use crate::settings::RelayMode;
use crate::tools::ToolId;

/// 网关路径里的 Agent id：`/gw/lan-share/v1/...`。
pub const AGENT_ID: &str = "lan-share";
pub const DEFAULT_PORT: u16 = 57371;
const MAX_DEVICES: usize = 32;
const MAX_CONNECTIONS: usize = 64;
/// 请求头要在这么长时间内到齐，否则断开。
const HEADER_TIMEOUT: Duration = Duration::from_secs(10);
/// 拒绝请求后最多再读这么久，内容直接丢弃。
const REJECT_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_HEADER_BYTES: usize = 32 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LanShareSettings {
    pub enabled: bool,
    pub port: u16,
    /// 共享出去的供应商 id。默认一家都不共享。
    pub providers: Vec<String>,
    pub devices: Vec<LanDevice>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LanDevice {
    pub id: String,
    pub name: String,
    /// 密钥的 SHA-256。原文只在添加设备时给一次。
    pub token_hash: String,
    pub created_at_ms: u64,
}

impl Default for LanShareSettings {
    fn default() -> Self {
        Self { enabled: false, port: DEFAULT_PORT, providers: Vec::new(), devices: Vec::new() }
    }
}

impl LanShareSettings {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    fn active(&self) -> bool {
        self.enabled && !self.devices.is_empty()
    }

    fn accepts(&self, token: &str) -> bool {
        let hash = token_hash(token.trim());
        self.active() && self.devices.iter().fold(false, |ok, device| token_matches(&device.token_hash, &hash) | ok)
    }
}

fn token_hash(token: &str) -> String {
    Sha256::digest(token.as_bytes()).iter().map(|byte| format!("{byte:02x}")).collect()
}

/// 能不能共享：只认填了 API Key 的普通供应商。账号登录、官方订阅、借用官方登录和免 Key 的都不行。
pub fn shareable(provider: &GatewayProvider) -> bool {
    let relay = &provider.relay;
    let has_key = !relay.api_key.trim().is_empty() || relay.api_keys.iter().any(|key| !key.api_key.trim().is_empty());
    provider.enabled
        && has_key
        && !relay.base_url.trim().is_empty()
        && !relay.uses_no_auth()
        && !matches!(relay.relay_mode, RelayMode::Official | RelayMode::Aggregate)
        && !relay.official_mix_api_key
        && relay.official_account_ref.trim().is_empty()
        && relay.accounts.is_empty()
        && relay.account_id.is_empty()
        && super::accounts::relay_account_kind(relay).is_none()
        && crate::official_login::official_login_from_auth_contents(&relay.auth_contents).is_none()
        && !crate::official_login::official_login_available(relay)
}

pub fn is_lan_agent(agent: &ToolId) -> bool {
    agent.as_str() == AGENT_ID
}

/// 局域网设备看到的设置：只剩共享的供应商，不带本机的模型组、分流规则和各 Agent 的绑定。
pub(super) fn scope(mut gateway: GatewaySettings) -> GatewaySettings {
    if gateway.group_scope.as_ref().is_some_and(|scope| scope.agent == AGENT_ID) {
        return gateway;
    }
    let share = &gateway.lan_share;
    gateway.providers.retain(|provider| share.providers.contains(&provider.relay.id) && shareable(provider));
    let ids: Vec<String> = gateway.providers.iter().map(|provider| provider.relay.id.clone()).collect();
    for provider in &mut gateway.providers {
        // 识图可以借用另一家供应商，那家没共享时不能绕过去用。
        let relay = &mut provider.relay;
        if !relay.vlm_provider_id.trim().is_empty() && !ids.contains(&relay.vlm_provider_id) {
            relay.vlm_provider_id.clear();
            relay.model_vlm.clear();
        }
    }
    let shared = match gateway.group_scope.take() {
        Some(scope) => scope.shared,
        None => std::mem::take(&mut gateway.groups),
    };
    gateway.groups.clear();
    gateway.agent_groups.clear();
    gateway.auto_groups.clear();
    gateway.dynamic_routing = Default::default();
    gateway.group_scope = Some(GroupScope { agent: AGENT_ID.into(), shared });
    gateway.bindings.clear();
    gateway.bindings.insert(
        AGENT_ID.into(),
        // token 留空：设备密钥由 `authorized` 核对，空 token 永远不匹配。
        AgentBinding { enabled: gateway.lan_share.active(), ..Default::default() },
    );
    gateway
}

pub(super) fn authorized(gateway: &GatewaySettings, token: &str) -> bool {
    gateway.lan_share.accepts(token)
}

/// 局域网端口只服务共享路径，不接受 `..`。
pub(crate) fn listener_allows(path: &str) -> bool {
    let path = path.split('?').next().unwrap_or(path);
    path.strip_prefix("/gw/lan-share/").is_some_and(|rest| !rest.split('/').any(|part| part == ".."))
}

/// 私有网段、链路本地、Tailscale（100.64.0.0/10）和本机。
fn peer_allowed(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            v4.is_private() || v4.is_loopback() || v4.is_link_local() || crate::remote_control::tls::is_tailscale(&ip)
        }
        IpAddr::V6(_) => false,
    }
}

// ———————————————— 设置 ————————————————

fn device_name(name: &str) -> anyhow::Result<String> {
    let name = name.trim();
    anyhow::ensure!(!name.is_empty() && name.chars().count() <= 40, "设备名要填 1 到 40 个字");
    Ok(name.to_string())
}

/// 界面用的状态：不带密钥和摘要。
pub fn status() -> anyhow::Result<Value> {
    let gateway = GatewayStore::default().load()?.with_extension_providers();
    let share = &gateway.lan_share;
    let port = running_port();
    let addresses: Vec<String> =
        crate::remote_control::tls::local_addresses().iter().map(ToString::to_string).collect();
    Ok(json!({
        "enabled": share.enabled,
        "port": share.port,
        "running": port.is_some(),
        "error": last_error(),
        "addresses": addresses,
        "providers": gateway.providers.iter().filter(|p| shareable(p)).map(|p| json!({
            "id": p.relay.id, "name": p.relay.name, "shared": share.providers.contains(&p.relay.id),
        })).collect::<Vec<_>>(),
        "devices": share.devices.iter().map(|d| json!({
            "id": d.id, "name": d.name, "createdAtMs": d.created_at_ms,
        })).collect::<Vec<_>>(),
    }))
}

/// 保存开关、端口和共享的供应商，随后启停监听。
pub fn save(enabled: bool, port: u16, providers: Vec<String>) -> anyhow::Result<()> {
    anyhow::ensure!(port >= 1024, "端口要在 1024 到 65535 之间");
    GatewayStore::default().update(|gateway| {
        let known = gateway.clone().with_extension_providers();
        let share = &mut gateway.lan_share;
        share.enabled = enabled;
        share.port = port;
        share.providers = known
            .providers
            .iter()
            .filter(|p| shareable(p) && providers.contains(&p.relay.id))
            .map(|p| p.relay.id.clone())
            .collect();
        Ok(())
    })?;
    sync();
    Ok(())
}

/// 添加设备，返回只显示一次的密钥。
pub fn add_device(name: &str) -> anyhow::Result<String> {
    let name = device_name(name)?;
    let token = format!("cpx-lan-{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple());
    GatewayStore::default().update(|gateway| {
        let devices = &mut gateway.lan_share.devices;
        anyhow::ensure!(devices.len() < MAX_DEVICES, "最多添加 {MAX_DEVICES} 台设备");
        devices.push(LanDevice {
            id: uuid::Uuid::new_v4().simple().to_string(),
            name: name.clone(),
            token_hash: token_hash(&token),
            created_at_ms: crate::launcher::current_time_ms(),
        });
        Ok(())
    })?;
    sync();
    Ok(token)
}

/// 删掉设备，它的密钥立即失效。
pub fn remove_device(id: &str) -> anyhow::Result<()> {
    GatewayStore::default().update(|gateway| {
        gateway.lan_share.devices.retain(|device| device.id != id);
        Ok(())
    })?;
    sync();
    Ok(())
}

// ———————————————— 监听 ————————————————

struct Listener {
    port: u16,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Listener {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[derive(Default)]
struct Runtime {
    listener: Option<Listener>,
    error: Option<String>,
}

fn runtime() -> std::sync::MutexGuard<'static, Runtime> {
    static SLOT: OnceLock<Mutex<Runtime>> = OnceLock::new();
    SLOT.get_or_init(Default::default).lock().unwrap_or_else(|error| error.into_inner())
}

pub fn running_port() -> Option<u16> {
    runtime().listener.as_ref().map(|listener| listener.port)
}

fn last_error() -> Option<String> {
    runtime().error.clone()
}

/// 按已保存的设置启停监听。启动失败只记下原因，界面会显示。
pub fn sync() {
    let share = GatewayStore::default().load().map(|gateway| gateway.lan_share).unwrap_or_default();
    let mut slot = runtime();
    slot.error = None;
    let wanted = share.active().then_some(share.port);
    if slot.listener.as_ref().map(|listener| listener.port) == wanted {
        return;
    }
    slot.listener = None;
    let Some(port) = wanted else { return };
    match start(Ipv4Addr::UNSPECIFIED, port) {
        Ok(listener) => slot.listener = Some(listener),
        Err(error) => slot.error = Some(format!("{error:#}")),
    }
    let _ = crate::diagnostic_log::append_diagnostic_log(
        "gateway.lan_share.listen",
        json!({ "port": port, "error": slot.error }),
    );
}

fn start(host: Ipv4Addr, port: u16) -> anyhow::Result<Listener> {
    const STACK_SIZE: usize = 8 * 1024 * 1024;
    let socket = std::net::TcpListener::bind((host, port))
        .with_context(|| format!("端口 {port} 无法监听，可能已被占用"))?;
    socket.set_nonblocking(true)?;
    let port = socket.local_addr()?.port();
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    let (stop, mut stopped) = tokio::sync::oneshot::channel::<()>();
    let thread = std::thread::Builder::new()
        .name("codex-plus-lan-share".into())
        .stack_size(STACK_SIZE)
        .spawn(move || {
            runtime.block_on(async move {
                let Ok(listener) = tokio::net::TcpListener::from_std(socket) else { return };
                let slots = Arc::new(tokio::sync::Semaphore::new(MAX_CONNECTIONS));
                loop {
                    tokio::select! {
                        _ = &mut stopped => break,
                        accepted = listener.accept() => match accepted {
                            Ok((stream, remote)) => {
                                // 满了就直接断开，不排队占资源。
                                let Ok(slot) = slots.clone().try_acquire_owned() else { continue };
                                tokio::spawn(async move {
                                    let _slot = slot;
                                    let _ = serve(stream, remote).await;
                                });
                            }
                            // 句柄耗尽等错误会立刻重复出现，歇一下免得空转。
                            Err(_) => tokio::time::sleep(Duration::from_millis(200)).await,
                        },
                    }
                }
            });
        })
        .context("启动局域网共享监听线程失败")?;
    Ok(Listener { port, stop: Some(stop), thread: Some(thread) })
}

async fn serve(mut stream: TcpStream, remote: SocketAddr) -> anyhow::Result<()> {
    if !peer_allowed(remote.ip()) {
        return Ok(());
    }
    let head = match tokio::time::timeout(HEADER_TIMEOUT, peek_head(&stream)).await {
        Ok(Ok(Some(head))) => head,
        _ => return Ok(()),
    };
    let path = head.lines().next().and_then(|line| line.split_whitespace().nth(1)).unwrap_or_default();
    let (status, message) = if !listener_allows(path) {
        ("403 Forbidden", "这个端口只提供局域网共享接口")
    } else {
        let token = super::server::request_token(&head, path);
        let accepted = tokio::task::spawn_blocking(move || {
            GatewayStore::default().load().is_ok_and(|gateway| gateway.lan_share.accepts(&token))
        })
        .await?;
        if accepted {
            return crate::launcher::handle_helper_connection_on(
                stream,
                Some(remote),
                crate::launcher::HelperListener::Lan,
            )
            .await;
        }
        ("401 Unauthorized", "设备密钥无效，请在 Codex++ 的局域网共享里重新添加这台设备")
    };
    let body = json!({ "error": { "message": message, "type": "gateway_error" } }).to_string();
    crate::launcher::write_http_response(&mut stream, status, "application/json; charset=utf-8", body.as_bytes())
        .await?;
    // 请求还没读走，直接关闭会变成连接重置，对方收不到上面的说明。先结束写入，再限时读掉剩下的。
    stream.shutdown().await?;
    let _ = tokio::time::timeout(REJECT_DRAIN_TIMEOUT, tokio::io::copy(&mut stream, &mut tokio::io::sink())).await;
    Ok(())
}

/// 只看不取：请求头留在缓冲里，核对过密钥再交给正常流程读，没有密钥的连接不占正文内存。
async fn peek_head(stream: &TcpStream) -> std::io::Result<Option<String>> {
    let mut buffer = vec![0_u8; MAX_HEADER_BYTES];
    loop {
        let read = stream.peek(&mut buffer).await?;
        if let Some(end) = buffer[..read].windows(4).position(|part| part == b"\r\n\r\n") {
            return Ok(Some(String::from_utf8_lossy(&buffer[..end + 4]).into_owned()));
        }
        if read == 0 || read == buffer.len() {
            return Ok(None);
        }
        // peek 有数据就立即返回，请求头没到齐时稍等再看。
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::RelayProfile;

    fn provider(id: &str) -> GatewayProvider {
        GatewayProvider::new(
            RelayProfile {
                id: id.into(),
                name: id.into(),
                base_url: "https://relay.example/v1".into(),
                api_key: "fixture".into(),
                model_list: "demo".into(),
                relay_mode: RelayMode::PureApi,
                ..Default::default()
            },
            "",
        )
    }

    fn device(token: &str) -> LanDevice {
        LanDevice { id: token.into(), name: token.into(), token_hash: token_hash(token), created_at_ms: 1 }
    }

    #[test]
    fn sharing_is_off_and_empty_by_default() {
        let gateway: GatewaySettings = serde_json::from_value(json!({})).unwrap();
        assert!(gateway.lan_share.is_default());
        assert!(!gateway.lan_share.active());
        assert!(serde_json::to_value(&gateway).unwrap().get("lanShare").is_none());
        let mut share = LanShareSettings { enabled: true, ..Default::default() };
        assert!(!share.active(), "没有设备时不监听");
        share.devices.push(device("one"));
        assert!(share.accepts("one"));
        assert!(!share.accepts("") && !share.accepts("two") && !share.accepts(&token_hash("one")));
        share.enabled = false;
        assert!(!share.accepts("one"));
    }

    #[test]
    fn accounts_and_keyless_providers_cannot_be_shared() {
        assert!(shareable(&provider("ok")));
        for change in [
            (|p| p.enabled = false) as fn(&mut GatewayProvider),
            |p| p.relay.api_key.clear(),
            |p| p.relay.no_auth = true,
            |p| p.relay.relay_mode = RelayMode::Official,
            |p| p.relay.official_mix_api_key = true,
            |p| p.relay.official_account_ref = "chatgpt".into(),
            |p| p.relay.auth_contents = json!({ crate::gateway::accounts::ACCOUNT_KIND_FIELD: "copilot" }).to_string(),
            |p| p.relay.auth_contents = json!({"tokens":{"access_token":"a","refresh_token":"b"}}).to_string(),
        ] {
            let mut p = provider("x");
            change(&mut p);
            assert!(!shareable(&p), "{p:?}");
        }
    }

    #[test]
    fn scope_keeps_only_selected_providers_and_drops_local_routing() {
        let mut borrowed = provider("vision");
        borrowed.relay.vlm_provider_id = "private".into();
        borrowed.relay.model_vlm = "demo=eyes".into();
        let mut account = provider("account");
        account.relay.relay_mode = RelayMode::Official;
        let gateway = GatewaySettings {
            providers: vec![provider("shared"), borrowed, provider("private"), account],
            groups: vec![Default::default()],
            bindings: [("codex".to_string(), AgentBinding { enabled: true, token: "local".into(), ..Default::default() })].into(),
            lan_share: LanShareSettings {
                enabled: true,
                providers: vec!["shared".into(), "vision".into(), "account".into()],
                devices: vec![device("one")],
                ..Default::default()
            },
            ..Default::default()
        };
        let agent = ToolId::parse(AGENT_ID);
        let view = gateway.for_agent(&agent);
        let ids: Vec<_> = view.providers.iter().map(|p| p.relay.id.as_str()).collect();
        assert_eq!(ids, ["shared", "vision"]);
        assert!(view.providers[1].relay.vlm_provider_id.is_empty() && view.providers[1].relay.model_vlm.is_empty());
        assert!(view.groups.is_empty() && !view.bindings.contains_key("codex"));
        assert!(view.active_binding(&agent).is_some());
        assert_eq!(view.for_agent(&agent).providers.len(), 2);
        assert_eq!(gateway.for_agent(&ToolId::Codex).providers.len(), 4, "别的 Agent 不受影响");
    }

    #[test]
    fn only_shared_path_and_private_peers_are_accepted() {
        for path in ["/gw/lan-share/v1/models", "/gw/lan-share/v1/responses?x=1"] {
            assert!(listener_allows(path));
        }
        for path in ["/", "/gw/codex/v1/responses", "/gw/lan-share", "/gw/lan-share/../codex/v1", "/settings", "/v1/responses"] {
            assert!(!listener_allows(path), "{path}");
        }
        for ip in ["192.168.1.8", "10.0.0.2", "172.16.4.4", "100.100.1.1", "127.0.0.1", "169.254.3.3"] {
            assert!(peer_allowed(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["8.8.8.8", "100.200.1.1", "172.40.0.1", "2001:db8::1"] {
            assert!(!peer_allowed(ip.parse().unwrap()), "{ip}");
        }
    }

    /// 真实起监听走一遍：密钥、路径、上游收到的 Key。默认路径只能靠环境变量改，放子进程里跑。
    #[tokio::test]
    async fn listener_checks_device_key_and_forwards_only_shared_providers() {
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        const CHILD: &str = "CODEX_PLUS_LAN_SHARE_TEST";
        if std::env::var_os(CHILD).is_none() {
            let dir = tempfile::tempdir().unwrap();
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "gateway::lan_share::tests::listener_checks_device_key_and_forwards_only_shared_providers"])
                .env(CHILD, "1")
                .env("CODEX_PLUS_STATE_DIR", dir.path())
                .env("CODEX_HOME", dir.path().join("codex"))
                .env("RUST_MIN_STACK", "16777216")
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }
        let upstream = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(header("authorization", "Bearer fixture"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id":"c","object":"chat.completion","model":"demo",
                "choices":[{"index":0,"finish_reason":"stop","message":{"role":"assistant","content":"共享可用"}}],
                "usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}
            })))
            .expect(1)
            .mount(&upstream)
            .await;
        let mut shared = provider("shared");
        shared.relay.base_url = format!("{}/v1", upstream.uri());
        shared.relay.upstream_base_url = shared.relay.base_url.clone();
        shared.relay.protocol = crate::settings::RelayProtocol::ChatCompletions;
        let mut private = provider("private");
        private.relay.model_list = "secret-model".into();
        for provider in [&mut shared, &mut private] {
            crate::relay_config::normalize_relay_profile_for_storage(&mut provider.relay).unwrap();
        }
        GatewayStore::default()
            .update(|gateway| {
                gateway.providers = vec![shared, private];
                Ok(())
            })
            .unwrap();
        // 先占一个空闲端口再放开，避免撞上别的用例。
        let port = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap().local_addr().unwrap().port();
        save(true, port, vec!["shared".into(), "missing".into()]).unwrap();
        assert_eq!(running_port(), None, "没有设备时不监听");
        let token = add_device(" 书房电脑 ").unwrap();
        assert_eq!(running_port(), Some(port), "{:?}", last_error());
        let stored = std::fs::read_to_string(&GatewayStore::default().path).unwrap();
        assert!(!stored.contains(&token));
        let shown = status().unwrap();
        assert!(!shown.to_string().contains("tokenHash"));
        assert_eq!(shown["devices"][0]["name"], "书房电脑");

        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let url = |tail: &str| format!("http://127.0.0.1:{port}{tail}");
        let get = |tail: &str, key: &str| client.get(url(tail)).bearer_auth(key).send();
        assert_eq!(get("/gw/lan-share/v1/models", "wrong").await.unwrap().status(), 401);
        assert_eq!(get("/gw/codex/v1/models", &token).await.unwrap().status(), 403);
        assert_eq!(get("/settings", &token).await.unwrap().status(), 403);
        // 被拒的请求带着没读的正文时，也要收到完整的 401，而不是连接被重置。
        let rejected = tokio::task::spawn_blocking(move || {
            use std::io::{Read, Write};
            let mut stream = std::net::TcpStream::connect(("127.0.0.1", port))?;
            stream.set_read_timeout(Some(Duration::from_secs(10)))?;
            let body = vec![b'x'; 100_000];
            write!(stream, "POST /gw/lan-share/v1/responses HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer wrong\r\nContent-Length: {}\r\n\r\n", body.len())?;
            stream.write_all(&body)?;
            std::thread::sleep(Duration::from_millis(200));
            stream.shutdown(std::net::Shutdown::Write)?;
            let mut reply = String::new();
            stream.read_to_string(&mut reply)?;
            Ok::<_, std::io::Error>(reply)
        })
        .await
        .unwrap()
        .unwrap();
        assert!(rejected.starts_with("HTTP/1.1 401") && rejected.contains("设备密钥无效"), "{rejected}");
        let models = get("/gw/lan-share/v1/models", &token).await.unwrap().text().await.unwrap();
        assert!(models.contains("demo") && !models.contains("secret-model"), "{models}");
        let reply = client
            .post(url("/gw/lan-share/v1/chat/completions"))
            .bearer_auth(&token)
            .json(&json!({"model":"demo","messages":[{"role":"user","content":"hi"}]}))
            .send()
            .await
            .unwrap();
        let (code, text) = (reply.status(), reply.text().await.unwrap());
        assert!(code == 200 && text.contains("共享可用"), "{code} {text}");

        let id = shown["devices"][0]["id"].as_str().unwrap().to_string();
        remove_device(&id).unwrap();
        assert_eq!(running_port(), None);
        assert!(get("/gw/lan-share/v1/models", &token).await.is_err());
    }
}
