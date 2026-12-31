//! 标准 Responses WS 传输；请求准备仍走 protocol_proxy / gateway。
use std::collections::{HashMap, HashSet};
use std::pin::Pin;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
};
use std::task::{Context as TaskContext, Poll};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{Message, protocol::Role},
};

use crate::gateway::{
    key_pool::KeyRef,
    route::{GatewayCandidate, RoutePlan},
};

/// 上游 WebSocket 发送停滞超时默认值（仅在连续无任何底层写入进展时触发，慢速但持续上传不误杀）。
const DEFAULT_UPSTREAM_SEND_STALL_TIMEOUT: Duration = Duration::from_secs(30);
const MIN_UPSTREAM_SEND_STALL_TIMEOUT_SECS: u64 = 5;
const MAX_UPSTREAM_SEND_STALL_TIMEOUT_SECS: u64 = 3_600;
const ENV_UPSTREAM_SEND_TIMEOUT_SECS: &str = "CODEX_PLUS_WS_UPSTREAM_SEND_TIMEOUT_SECS";

fn resolve_upstream_send_stall_timeout(env_value: Option<&str>) -> Duration {
    env_value
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .filter(|secs| *secs > 0)
        .map(|secs| {
            Duration::from_secs(secs.clamp(
                MIN_UPSTREAM_SEND_STALL_TIMEOUT_SECS,
                MAX_UPSTREAM_SEND_STALL_TIMEOUT_SECS,
            ))
        })
        .unwrap_or(DEFAULT_UPSTREAM_SEND_STALL_TIMEOUT)
}

fn configured_upstream_send_stall_timeout() -> Duration {
    resolve_upstream_send_stall_timeout(
        std::env::var(ENV_UPSTREAM_SEND_TIMEOUT_SECS)
            .ok()
            .as_deref(),
    )
}

/// 跟踪底层流实际写入字节数与最近一次写入进展时刻，用于按写入进度判定发送停滞。
struct WriteProgress {
    origin: Instant,
    last_write_ms: AtomicU64,
    bytes_written: AtomicU64,
}

impl WriteProgress {
    fn new() -> Self {
        Self {
            origin: Instant::now(),
            last_write_ms: AtomicU64::new(0),
            bytes_written: AtomicU64::new(0),
        }
    }

    fn now_ms(&self) -> u64 {
        self.origin.elapsed().as_millis().min(u64::MAX as u128) as u64
    }

    fn mark_activity_now(&self) {
        self.last_write_ms.store(self.now_ms(), Ordering::Relaxed);
    }

    fn record_write(&self, bytes: u64) {
        if bytes > 0 {
            self.bytes_written.fetch_add(bytes, Ordering::Relaxed);
            self.last_write_ms.store(self.now_ms(), Ordering::Relaxed);
        }
    }

    fn bytes_written(&self) -> u64 {
        self.bytes_written.load(Ordering::Relaxed)
    }

    fn idle_duration(&self) -> Duration {
        let now_ms = self.now_ms();
        let last_ms = self.last_write_ms.load(Ordering::Relaxed);
        Duration::from_millis(now_ms.saturating_sub(last_ms))
    }
}

/// 在不改变底层读/写语义的前提下记录实际写出进度，避免大图慢上行被固定总时长超时误杀。
struct ProgressStream<S> {
    inner: S,
    progress: Arc<WriteProgress>,
}

impl<S> ProgressStream<S> {
    fn new(inner: S) -> Self {
        Self {
            inner,
            progress: Arc::new(WriteProgress::new()),
        }
    }

    fn progress(&self) -> &Arc<WriteProgress> {
        &self.progress
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for ProgressStream<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for ProgressStream<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let poll = Pin::new(&mut self.inner).poll_write(cx, buf);
        if let Poll::Ready(Ok(n)) = poll {
            self.progress.record_write(n as u64);
        }
        poll
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        bufs: &[std::io::IoSlice<'_>],
    ) -> Poll<std::io::Result<usize>> {
        let poll = Pin::new(&mut self.inner).poll_write_vectored(cx, bufs);
        if let Poll::Ready(Ok(n)) = poll {
            self.progress.record_write(n as u64);
        }
        poll
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_flush(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

type UpstreamSocket = WebSocketStream<ProgressStream<reqwest::Upgraded>>;

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(crate) struct Unsupported(pub(crate) &'static str);

/// WS 续接（带 `previous_response_id`）接不上：原连接已关（上游闲置断开等）、模型变了、
/// 原供应商或 Key 已不在路由里，或本连接根本没有这个响应。回给客户端 OpenAI 的标准错误码
/// `previous_response_not_found`：Codex 收到后自己重连并发送完整上下文（0.169 实测），
/// 用户看不到报错；以前回自定义错误码，Codex 把它当失败显示出来（#3169 / #3176 / #3183）。
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(crate) struct ContinuationLost(pub(crate) &'static str);

/// 客户端据此重发完整上下文的错误码（OpenAI Responses WebSocket 的约定）。
const CONTINUATION_LOST_CODE: &str = "previous_response_not_found";
const CONTINUATION_QUOTA_RECOVERY_MESSAGE: &str =
    "WS 续接的原供应商或 Key 额度受限，请使用完整上下文开始新响应";
const LOCAL_ERROR_CODE: &str = "local_responses_websocket_error";
const SUBSCRIPTION_LIMIT_CODE: &str = "subscription_limit_reached";
const GATEWAY_KEYS_COOLING_CODE: &str = "gateway_keys_cooling";
/// 单次独立 WS 请求遇到额度耗尽 / 限流时的最大自动切候选次数，避免极端配置下死循环。
const MAX_WS_FAILOVER_RETRIES: u8 = 4;

/// 这次请求只能走 HTTP（HTTP 专用的压缩 / exec 转换）。与 [`Unsupported`] 不同，
/// 它说明的是传输选择而不是请求本身有误：下游连接会被关掉，让客户端重连时拿到 426 改走 HTTP。
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(crate) struct RequiresHttp(pub(crate) &'static str);

/// 101 之后才知道上游不接受 WS：此时已不能回 426，客户端只会按 WS 错误重试，
/// 重试预算耗尽（实测 5 次）才切 HTTP（#3154 / #3149 / #3145）。所以一旦遇到，
/// 本进程在这段时间内对新的升级直接回 426；误判的代价只是退回 2.6 的 HTTP 行为。
const HTTP_FALLBACK_WINDOW: Duration = Duration::from_secs(30 * 60);
static HTTP_FALLBACK_UNTIL: Mutex<Option<std::time::Instant>> = Mutex::new(None);

fn require_http_for_a_while(reason: &str) {
    *HTTP_FALLBACK_UNTIL.lock().unwrap_or_else(|p| p.into_inner()) =
        Some(std::time::Instant::now() + HTTP_FALLBACK_WINDOW);
    let _ = crate::diagnostic_log::append_diagnostic_log(
        "helper.responses_websocket_http_fallback",
        json!({ "reason": reason, "windowSecs": HTTP_FALLBACK_WINDOW.as_secs() }),
    );
}

fn http_fallback_active() -> bool {
    HTTP_FALLBACK_UNTIL
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .is_some_and(|until| std::time::Instant::now() < until)
}

#[derive(Clone)]
struct Affinity {
    connection: String,
    relay: String,
    model: String,
    key: Option<KeyRef>,
    standalone_truncation: bool,
}

#[derive(Default)]
struct Registry {
    // 指纹只用于复用；响应亲和绑定具体连接实例，重连不能恢复 connection-local cache。
    connections: HashMap<String, String>,
    locks: HashMap<String, Arc<tokio::sync::Mutex<()>>>,
    responses: HashMap<String, Affinity>,
}

impl Registry {
    /// 清理已关闭且无任何进行中握手引用的指纹锁，防止长连接切换上游后锁表泄漏至 8 上限。
    fn prune_idle_locks(&mut self) {
        let connections = &self.connections;
        self.locks
            .retain(|fp, lock| connections.contains_key(fp) || Arc::strong_count(lock) > 1);
    }
}

#[derive(Clone)]
pub(crate) struct RequestContext {
    registry: Arc<Mutex<Registry>>,
    previous: Option<Affinity>,
}

tokio::task_local! {
    pub(crate) static REQUEST: RequestContext;
}

pub(crate) fn active() -> bool {
    REQUEST.try_with(|_| ()).is_ok()
}

pub(crate) fn pinned_key() -> Option<KeyRef> {
    REQUEST
        .try_with(|ctx| ctx.previous.as_ref().and_then(|p| p.key.clone()))
        .ok()
        .flatten()
}

pub(crate) fn pinned_relay() -> Option<String> {
    REQUEST
        .try_with(|ctx| ctx.previous.as_ref().map(|p| p.relay.clone()))
        .ok()
        .flatten()
}

/// 原 Key 必须在路由收集阶段筛选，保留它的冷却候选，再由既有队列等名额。
pub(crate) fn restrict_plan(plan: &mut RoutePlan) -> anyhow::Result<()> {
    if pinned_key().is_some() && plan.candidates.is_empty() && plan.waiting.is_empty() {
        return Err(ContinuationLost(
            "WS 续接的原供应商或 Key 已不在当前模型路由中；请使用完整上下文开始新响应",
        )
        .into());
    }
    Ok(())
}

pub(crate) struct PreparedWebsocket {
    connection: String,
    fingerprint: String,
    relay: String,
    body: Value,
    can_interrupt: bool,
    socket: Option<UpstreamSocket>,
    // 同指纹首次握手串行，其他指纹及 Key 排队互不阻塞；注册连接之后释放。
    registration: Option<tokio::sync::OwnedMutexGuard<()>>,
    pub(crate) headers: reqwest::header::HeaderMap,
    pub(crate) gateway: Option<GatewayResponse>,
    pub(crate) rotation: Option<crate::relay_rotation::RotationAttempt>,
    pub(crate) recorder: Option<crate::gateway::activity::RouteRecorder>,
    pub(crate) busy: Option<crate::gateway::activity::InFlight>,
}

pub(crate) struct GatewayResponse {
    pub(crate) plan: RoutePlan,
    pub(crate) candidate: GatewayCandidate,
    pub(crate) key_conversation: Option<String>,
    pub(crate) remember_route: bool,
}

pub(crate) enum PreparedUpstream {
    Websocket(Box<PreparedWebsocket>),
    Rejected(reqwest::Response),
}

fn connection_id(
    relay_id: &str,
    request: &reqwest::Request,
    official_account_scope: Option<&str>,
) -> String {
    let official_account_scope = official_account_scope.map(str::trim).filter(|id| !id.is_empty());
    let mut hash = Sha256::new();
    hash.update(relay_id.as_bytes());
    hash.update(request.url().as_str().as_bytes());
    if let Some(scope) = official_account_scope {
        // 使用签发方、用户与工作区的完整身份；同账号刷新不改变存活连接的身份。
        hash.update(b"\0official-account\0");
        hash.update(scope.as_bytes());
        hash.update([0]);
    }
    let mut headers: Vec<_> = request
        .headers()
        .iter()
        .filter(|(name, _)| {
            !matches!(
                name.as_str(),
                "content-type"
                    | "content-length"
                    | "accept"
                    | "cache-control"
                    | "connection"
                    | "upgrade"
                    | "sec-websocket-key"
                    | "sec-websocket-version"
                    | "sec-websocket-protocol"
                    | "sec-websocket-extensions"
            ) && !(official_account_scope.is_some() && name.as_str() == "authorization")
                && !crate::protocol_proxy::is_volatile_client_identity_header(name.as_str())
        })
        .collect();
    headers.sort_by_key(|(name, _)| name.as_str());
    for (name, value) in headers {
        hash.update(name.as_str().as_bytes());
        hash.update([0]);
        hash.update(value.as_bytes());
        hash.update([0]);
    }
    format!("{:x}", hash.finalize())
}

// WS 升级成功只说明支持 response.create。仅对官方登录的 ChatGPT Lite 请求透传中断；
// 第三方即使收到客户端的 Lite 标记也可能把控制帧当成整条连接的错误（#3787）。
fn supports_interrupt(url: &reqwest::Url, account: Option<&str>, body: &Value) -> bool {
    account.is_some_and(|scope| !scope.trim().is_empty())
        && url.scheme() == "https"
        && url.host_str() == Some("chatgpt.com")
        && body["client_metadata"]["ws_request_header_x_openai_internal_codex_responses_lite"] == "true"
}

/// reqwest 的升级沿用现有供应商代理、系统 CA 与自定义认证，不另建一套 TLS 栈。
pub(crate) async fn prepare(
    relay_id: &str,
    mut builder: reqwest::RequestBuilder,
    body: Value,
    timeout: impl Into<Option<Duration>>,
    official_account_scope: Option<&str>,
) -> anyhow::Result<PreparedUpstream> {
    let timeout = timeout.into();
    for (name, value) in crate::extension_gateway::extension_headers() {
        builder = builder.header(name, value);
    }
    let (client, request) = builder.build_split();
    let mut request = request?;
    let fingerprint = connection_id(relay_id, &request, official_account_scope);
    let can_interrupt = supports_interrupt(request.url(), official_account_scope, &body);
    let registry = REQUEST.with(|ctx| ctx.registry.clone());
    let lock = {
        let mut registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        registry.prune_idle_locks();
        if registry.locks.len() >= 8 && !registry.locks.contains_key(&fingerprint) {
            return Err(Unsupported("一个本地 WS 会话最多连接 8 个上游，请新建连接").into());
        }
        registry
            .locks
            .entry(fingerprint.clone())
            .or_default()
            .clone()
    };
    let registration = lock.lock_owned().await;
    crate::gateway::pipeline::before_upstream_send()?;
    let reuse = {
        let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        let current = registry.connections.get(&fingerprint).cloned();
        REQUEST.with(|ctx| -> anyhow::Result<()> {
            if let Some(previous) = &ctx.previous {
                if current.as_deref() != Some(&previous.connection)
                    || body.get("model").and_then(Value::as_str) != Some(&previous.model)
                {
                    return Err(ContinuationLost(
                        "WS 续接的原连接已关闭或模型已变更；请使用完整上下文开始新响应",
                    )
                    .into());
                }
            }
            Ok(())
        })?;
        current
    };
    let mut response_headers = reqwest::header::HeaderMap::new();
    let socket = if reuse.is_some() {
        None
    } else {
        let key = tokio_tungstenite::tungstenite::handshake::client::generate_key();
        *request.method_mut() = reqwest::Method::GET;
        *request.version_mut() = reqwest::Version::HTTP_11;
        *request.body_mut() = None;
        for name in [
            "content-type",
            "content-length",
            "transfer-encoding",
            "accept",
            "cache-control",
            "sec-websocket-extensions",
            "sec-websocket-protocol",
        ] {
            request.headers_mut().remove(name);
        }
        for (name, value) in [
            ("connection", "Upgrade"),
            ("upgrade", "websocket"),
            ("sec-websocket-version", "13"),
            ("sec-websocket-key", key.as_str()),
        ] {
            request.headers_mut().insert(
                reqwest::header::HeaderName::from_bytes(name.as_bytes())?,
                value.parse()?,
            );
        }
        let response = match timeout {
            Some(limit) => tokio::time::timeout(limit, client.execute(request))
                .await
                .context("WS 上游握手超时")??,
            None => client.execute(request).await?,
        };
        if response.status() != reqwest::StatusCode::SWITCHING_PROTOCOLS {
            return Ok(PreparedUpstream::Rejected(response));
        }
        let header = |name| {
            response
                .headers()
                .get(name)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
        };
        let accept = tokio_tungstenite::tungstenite::handshake::derive_accept_key(key.as_bytes());
        if !header("upgrade").eq_ignore_ascii_case("websocket")
            || !header("connection")
                .split(',')
                .any(|v| v.trim().eq_ignore_ascii_case("upgrade"))
            || header("sec-websocket-accept") != accept
            || response.headers().contains_key("sec-websocket-extensions")
            || response.headers().contains_key("sec-websocket-protocol")
        {
            bail!("WS 上游返回无效的升级握手");
        }
        response_headers = response.headers().clone();
        Some(
            WebSocketStream::from_raw_socket(
                ProgressStream::new(response.upgrade().await?),
                Role::Client,
                Some(ws_config()),
            )
            .await,
        )
    };
    // 握手期间凭据可能已经失效。交回候选循环重选，尚未写入生成请求。
    crate::gateway::pipeline::before_upstream_send()?;
    static NEXT_CONNECTION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let connection = reuse.unwrap_or_else(|| {
        format!(
            "{}:{}",
            fingerprint,
            NEXT_CONNECTION.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        )
    });
    Ok(PreparedUpstream::Websocket(Box::new(PreparedWebsocket {
        connection,
        fingerprint,
        relay: relay_id.into(),
        body,
        can_interrupt,
        socket,
        registration: Some(registration),
        headers: response_headers,
        gateway: None,
        rotation: None,
        recorder: None,
        busy: None,
    })))
}

fn ws_message_limit_bytes() -> usize {
    crate::launcher::configured_http_body_bytes()
}

fn ws_config_with_limit(
    limit: usize,
) -> tokio_tungstenite::tungstenite::protocol::WebSocketConfig {
    tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default()
        .max_message_size(Some(limit))
        .max_frame_size(Some(limit))
}

fn ws_config() -> tokio_tungstenite::tungstenite::protocol::WebSocketConfig {
    ws_config_with_limit(ws_message_limit_bytes())
}

/// 记录脱敏的 WS 帧读取错误，便于区分消息超限与上游断流，绝不记录消息正文。
fn log_ws_read_error(
    direction: &str,
    path: &str,
    error: &tokio_tungstenite::tungstenite::Error,
    limit_bytes: usize,
) {
    use tokio_tungstenite::tungstenite::{Error as WsError, error::CapacityError};
    if matches!(error, WsError::ConnectionClosed | WsError::AlreadyClosed) {
        return;
    }
    let detail = match error {
        WsError::Capacity(CapacityError::MessageTooLong { size, max_size }) => json!({
            "direction": direction,
            "path": path,
            "errorKind": "message_too_long",
            "messageBytes": size,
            "limitBytes": max_size,
            "limitMib": max_size / (1024 * 1024),
        }),
        WsError::Capacity(_) => json!({
            "direction": direction,
            "path": path,
            "errorKind": "capacity",
            "limitBytes": limit_bytes,
        }),
        WsError::Protocol(_) => json!({
            "direction": direction,
            "path": path,
            "errorKind": "protocol",
            "limitBytes": limit_bytes,
        }),
        WsError::Io(io_err) => json!({
            "direction": direction,
            "path": path,
            "errorKind": "io",
            "ioKind": format!("{:?}", io_err.kind()),
            "limitBytes": limit_bytes,
        }),
        WsError::Utf8 => json!({
            "direction": direction,
            "path": path,
            "errorKind": "utf8",
            "limitBytes": limit_bytes,
        }),
        _ => json!({
            "direction": direction,
            "path": path,
            "errorKind": "other",
            "limitBytes": limit_bytes,
        }),
    };
    let _ = crate::diagnostic_log::append_diagnostic_log(
        "helper.responses_websocket_read_error",
        detail,
    );
}

#[derive(Clone)]
struct ClientHeaders {
    user_agent: Option<String>,
    beta: Option<String>,
    session: Option<String>,
    thread: Option<String>,
    opencode: Option<String>,
    identity: Vec<(String, String)>,
}

impl ClientHeaders {
    fn read(headers: &str) -> Self {
        let get = |name| crate::launcher::header_value_from_headers(headers, name);
        Self {
            user_agent: get("user-agent"),
            beta: get("x-codex-beta-features"),
            session: get("session-id"),
            thread: get("thread-id"),
            opencode: get("x-opencode-session"),
            identity: crate::protocol_proxy::codex_client_identity_headers(headers),
        }
    }

    fn for_request(&self, body: &Value) -> Self {
        let mut headers = self.clone();
        // Codex 在长连接的 client_metadata 中携带逐回合身份，不能一直沿用握手那一回合。
        if let Some(metadata) = body.get("client_metadata").and_then(Value::as_object) {
            for (name, value) in metadata {
                if crate::protocol_proxy::CODEX_CLIENT_IDENTITY_HEADERS
                    .iter()
                    .any(|n| name.eq_ignore_ascii_case(n))
                    && let Some(value) = value
                        .as_str()
                        .filter(|v| v.len() <= 4096 && !v.contains(['\r', '\n']))
                {
                    headers
                        .identity
                        .retain(|(n, _)| !n.eq_ignore_ascii_case(name));
                    headers.identity.push((name.clone(), value.to_string()));
                }
            }
        }
        if let Some(metadata) = body.get("client_metadata") {
            let turn = metadata
                .get("x-codex-turn-metadata")
                .and_then(Value::as_str)
                .and_then(|text| serde_json::from_str::<Value>(text).ok());
            if let Some(thread) = metadata
                .get("thread_id")
                .and_then(Value::as_str)
                .or_else(|| {
                    turn.as_ref()
                        .and_then(|turn| turn.get("thread_id"))
                        .and_then(Value::as_str)
                })
                .filter(|id| id.len() <= 4096 && !id.contains(['\r', '\n']))
            {
                headers.thread = Some(thread.into());
                headers.session = Some(thread.into());
            }
            if let Some(session) = metadata
                .get("session_id")
                .and_then(Value::as_str)
                .filter(|id| id.len() <= 4096 && !id.contains(['\r', '\n']))
            {
                headers.session = Some(session.into());
            }
        }
        headers
    }
}

struct Opened {
    lane: String,
    response: ActiveResponse,
}

/// 准备失败。`http` 为 true 表示上游 / 请求只能走 HTTP：调用方要让客户端尽快改走 HTTP。
struct OpenFailure {
    lane: String,
    status: u16,
    message: String,
    http: bool,
    /// 错误事件里的 `error.code`：续接接不上时是 [`CONTINUATION_LOST_CODE`]。
    code: &'static str,
}

struct Reservation {
    slot: Option<crate::gateway::key_pool::KeySlot>,
    submitted: bool,
}
impl Drop for Reservation {
    fn drop(&mut self) {
        if !self.submitted
            && let Some(slot) = self.slot.take()
        {
            slot.cancel();
        }
    }
}

struct RetryState {
    body: Value,
    headers: ClientHeaders,
    remaining: u8,
    tried_keys: HashSet<KeyRef>,
    fallback_error: Option<String>,
}

struct ActiveResponse {
    ready: Box<PreparedWebsocket>,
    log: crate::launcher::ProxyRequestLog,
    reservation: Reservation,
    transformer: crate::protocol_proxy::ResponsesSseTransformer,
    filter: Option<crate::extension_gateway::ResponseFilter>,
    started: std::time::Instant,
    response_id: Option<String>,
    /// 本响应是否已向下游转发过任何事件；一旦转发过就禁止再切换候选重发，避免重复输出或重复执行工具。
    forwarded_any_event: bool,
    /// 请求是否携带 `previous_response_id`；续接请求绝不直接切到其他账号复用旧响应 ID。
    has_previous_response_id: bool,
    /// 原始请求携带的 `previous_response_id`，用于额度恢复时清理本地亲和映射。
    previous_response_id: Option<String>,
    /// 失败分类标签，供路由动态记录（`RouteRecorder::step`）展示。
    failure_class: Option<&'static str>,
    /// 仅独立网关请求保存的故障转移上下文。
    retry: Option<RetryState>,
}

impl ActiveResponse {
    fn mark_event_forwarded(&mut self) {
        self.forwarded_any_event = true;
        // 首个上游事件转发给下游后即禁止切候选重发，立即释放可能很大的原始请求体。
        self.retry = None;
    }
}

fn build_initial_retry_state(
    existing: Option<RetryState>,
    can_build_retry: bool,
    candidate_count: usize,
    body: Value,
    headers: ClientHeaders,
) -> Option<RetryState> {
    if let Some(mut retry) = existing {
        // 已无剩余重试额度时清空请求体，仅保留 tried_keys / fallback_error 供命中重复 Key 判重。
        if retry.remaining == 0 {
            retry.body = Value::Null;
        }
        return Some(retry);
    }
    if !can_build_retry || candidate_count <= 1 {
        return None;
    }
    let remaining = candidate_count
        .saturating_sub(1)
        .min(MAX_WS_FAILOVER_RETRIES as usize) as u8;
    Some(RetryState {
        body,
        headers,
        remaining,
        tried_keys: HashSet::new(),
        fallback_error: None,
    })
}

impl Drop for ActiveResponse {
    fn drop(&mut self) {
        if self.log.entry.stream_outcome.is_none() {
            self.log.record_stream(
                Some(if self.reservation.submitted {
                    "disconnected"
                } else {
                    "cancelled"
                }),
                None,
                None,
            );
        }
        if let Some(mut recorder) = self.ready.recorder.take() {
            let success =
                self.log.entry.success && self.log.entry.stream_outcome.as_deref() == Some("ok");
            if let Some(gateway) = &self.ready.gateway {
                recorder.step(
                    &gateway.candidate,
                    if success { "answered" } else { "failed" },
                    if success { None } else { self.failure_class },
                    Some(self.log.entry.status_code),
                );
            }
            recorder.finish(success);
        }
    }
}

fn error_status(event: &Value) -> u16 {
    if let Some(status) = event
        .get("status")
        .and_then(Value::as_u64)
        .filter(|status| (400..600).contains(status))
    {
        return status as u16;
    }
    let error = event.pointer("/response/error").unwrap_or(&event["error"]);
    let code = error["code"].as_str().unwrap_or("");
    let kind = error["type"].as_str().unwrap_or("");
    let message = error["message"].as_str().unwrap_or("");
    let code_lower = code.to_ascii_lowercase();
    let kind_lower = kind.to_ascii_lowercase();
    let message_lower = message.to_ascii_lowercase();
    if code_lower.contains("rate_limit")
        || kind_lower.contains("rate_limit")
        || code_lower.contains("quota")
        || kind_lower.contains("quota")
        || code_lower.contains("usage_limit")
        || kind_lower.contains("usage_limit")
        || crate::gateway::key_pool::has_quota_hint(&code_lower)
        || crate::gateway::key_pool::has_quota_hint(&kind_lower)
        || crate::gateway::key_pool::has_quota_hint(&message_lower)
    {
        429
    } else if code == "invalid_api_key" || kind == "authentication_error" {
        401
    } else if kind == "permission_error" {
        403
    } else if kind == "invalid_request_error"
        || code.starts_with("invalid_")
        || code == "previous_response_not_found"
    {
        400
    } else {
        502
    }
}

/// 只提取错误对象及重置时间字段给失败分类器，避免把 `response.failed` 中回显的提示词误判成错误关键字。
fn failure_payload(event: &Value) -> Vec<u8> {
    let error = event.pointer("/response/error").unwrap_or(&event["error"]);
    let mut obj = serde_json::Map::new();
    obj.insert("error".into(), error.clone());
    for field in ["resets_in_seconds", "resets_at"] {
        if let Some(val) = event
            .get(field)
            .or_else(|| event.pointer(&format!("/response/{field}")))
        {
            obj.insert(field.into(), val.clone());
        }
    }
    Value::Object(obj).to_string().into_bytes()
}

fn sanitize_error_identifier(raw: Option<&str>) -> Option<String> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() || trimmed.len() > 64 {
        return None;
    }
    trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
        .then(|| trimmed.to_string())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WsFailureAction {
    /// 非续接请求，尚未转发事件，直接由网关在本请求内切到下一个候选重发。
    Failover,
    /// 续接请求，尚未转发事件，原 Key 已冷却且当前路由仍有其他可用 WS 候选：
    /// 返回 `previous_response_not_found` 引导客户端重发完整上下文重新选路。
    RecoverResendFullContext,
    /// 原样透传上游错误；网关模式下附带未切换原因标签。
    PassThrough(Option<&'static str>),
}

impl WsFailureAction {
    fn will_failover(self) -> bool {
        matches!(self, Self::Failover)
    }

    fn no_failover_reason(self) -> Option<&'static str> {
        match self {
            Self::Failover => None,
            Self::RecoverResendFullContext => Some("continuation"),
            Self::PassThrough(reason) => reason,
        }
    }

    fn recovery(self) -> Option<&'static str> {
        match self {
            Self::RecoverResendFullContext => Some("resend_full_context"),
            Self::Failover | Self::PassThrough(_) => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ContinuationRecoveryProbe {
    Available,
    NotCooled,
    NoOtherCandidate,
}

fn candidate_supports_ws(candidate: &GatewayCandidate) -> bool {
    let mut relay = candidate.relay.clone();
    if crate::gateway::opencode::prepare(&mut relay, &candidate.upstream_model, None).is_err() {
        return false;
    }
    relay.protocol == crate::settings::RelayProtocol::Responses
}

/// 复用现有只读路由预览（不推进轮询、不占名额、不写粘性）确认：
/// 1. 原 Key 确实已从可用候选中排除（防止重发后又选中原 Key 死循环）；
/// 2. 当前路由里至少存在另一个此刻可用且支持原生 Responses WS 的候选。
fn probe_continuation_recovery(
    gateway: &GatewayResponse,
    request_body: &Value,
) -> ContinuationRecoveryProbe {
    let Ok(settings) = crate::gateway::store::GatewayStore::default().load() else {
        return ContinuationRecoveryProbe::NoOtherCandidate;
    };
    let scoped = settings
        .with_extension_providers()
        .into_agent_scope(&gateway.plan.agent);
    let Ok(preview) = crate::gateway::route::preview_plan_for_request(
        &scoped,
        &gateway.plan.agent,
        &gateway.plan.source_model,
        gateway.plan.conversation.as_deref(),
        request_body,
    ) else {
        return ContinuationRecoveryProbe::NoOtherCandidate;
    };
    if preview
        .candidates
        .iter()
        .any(|candidate| candidate.key == gateway.candidate.key)
    {
        return ContinuationRecoveryProbe::NotCooled;
    }
    if preview
        .candidates
        .iter()
        .any(|candidate| candidate.key != gateway.candidate.key && candidate_supports_ws(candidate))
    {
        ContinuationRecoveryProbe::Available
    } else {
        ContinuationRecoveryProbe::NoOtherCandidate
    }
}

fn ws_failure_log_detail(
    event: &Value,
    recorded: Option<&(crate::gateway::key_pool::FailureClass, Option<u64>)>,
    action: WsFailureAction,
) -> String {
    let error = event.pointer("/response/error").unwrap_or(&event["error"]);
    let error_type = sanitize_error_identifier(error["type"].as_str());
    let error_code = sanitize_error_identifier(error["code"].as_str());
    let mut parts = Vec::new();
    if let Some((class, cooldown_secs)) = recorded {
        parts.push(format!("class={}", class.label()));
        if let Some(secs) = cooldown_secs {
            parts.push(format!("cooldownSecs={secs}"));
        }
    }
    if let Some(kind) = error_type {
        parts.push(format!("type={kind}"));
    }
    if let Some(code) = error_code {
        parts.push(format!("code={code}"));
    }
    if action.will_failover() {
        parts.push("failover=true".to_string());
    } else if let Some(reason) = action.no_failover_reason() {
        parts.push(format!("noFailover={reason}"));
    }
    if let Some(recovery) = action.recovery() {
        parts.push(format!("recovery={recovery}"));
    }
    if parts.is_empty() {
        "failed".to_string()
    } else {
        format!("WS upstream failure ({})", parts.join(", "))
    }
}

fn can_failover_active_response(
    response: &ActiveResponse,
    class: &crate::gateway::key_pool::FailureClass,
    draining: bool,
) -> bool {
    !draining
        && !response.forwarded_any_event
        && !response.has_previous_response_id
        && response.ready.gateway.is_some()
        && response
            .retry
            .as_ref()
            .is_some_and(|retry| retry.remaining > 0)
        && matches!(
            class,
            crate::gateway::key_pool::FailureClass::QuotaExhausted { .. }
                | crate::gateway::key_pool::FailureClass::RateLimited { .. }
        )
        && !crate::extension_gateway::builtin_replaced("builtin:gateway-failover")
}

fn decide_ws_failure_action(
    response: &ActiveResponse,
    class: &crate::gateway::key_pool::FailureClass,
    cooldown_secs: Option<u64>,
    draining: bool,
) -> WsFailureAction {
    let Some(gateway) = &response.ready.gateway else {
        return WsFailureAction::PassThrough(None);
    };
    if !matches!(
        class,
        crate::gateway::key_pool::FailureClass::QuotaExhausted { .. }
            | crate::gateway::key_pool::FailureClass::RateLimited { .. }
    ) {
        return WsFailureAction::PassThrough(Some("non_quota_error"));
    }
    if draining {
        return WsFailureAction::PassThrough(Some("draining"));
    }
    if response.forwarded_any_event {
        return WsFailureAction::PassThrough(Some("events_forwarded"));
    }
    if crate::extension_gateway::builtin_replaced("builtin:gateway-failover") {
        return WsFailureAction::PassThrough(Some("failover_disabled"));
    }
    if !response.has_previous_response_id {
        if can_failover_active_response(response, class, draining) {
            return WsFailureAction::Failover;
        }
        return if gateway.plan.candidates.len() <= 1 {
            WsFailureAction::PassThrough(Some("no_other_candidate"))
        } else {
            WsFailureAction::PassThrough(Some("retry_exhausted"))
        };
    }
    // 续接请求不直接切候选（can_failover_active_response 严格要求 !has_previous_response_id）；
    // 仅在原 Key 确实已冷却且路由中存在其他可用 WS 候选时，返回 previous_response_not_found 引导重发完整上下文。
    if cooldown_secs.is_none()
        || crate::extension_gateway::builtin_replaced("builtin:key-cooldown")
    {
        return WsFailureAction::PassThrough(Some("not_cooled"));
    }
    match probe_continuation_recovery(gateway, &response.ready.body) {
        ContinuationRecoveryProbe::Available => WsFailureAction::RecoverResendFullContext,
        ContinuationRecoveryProbe::NotCooled => WsFailureAction::PassThrough(Some("not_cooled")),
        ContinuationRecoveryProbe::NoOtherCandidate => {
            WsFailureAction::PassThrough(Some("no_other_candidate"))
        }
    }
}

fn record_failure_effects(
    response: &mut ActiveResponse,
    status: u16,
    body: &[u8],
) -> Option<(crate::gateway::key_pool::FailureClass, Option<u64>)> {
    let mut recorded = None;
    if let Some(gateway) = &response.ready.gateway {
        let candidate = &gateway.candidate;
        let class = crate::gateway::key_pool::classify_failure(
            status,
            &reqwest::header::HeaderMap::new(),
            body,
        );
        response.failure_class = Some(class.label());
        crate::gateway::pipeline::record_candidate_failure(
            candidate,
            &class,
            gateway.plan.disable_on_auth_error,
        );
        crate::gateway::speed::record_failure(&candidate.relay.id, &candidate.upstream_model);
        let cooldown_secs = crate::gateway::key_pool::cooling_remaining(
            &candidate.key,
            &candidate.upstream_model,
            Instant::now(),
        )
        .map(|dur| dur.as_secs().max(1));
        recorded = Some((class, cooldown_secs));
    }
    if let Some(rotation) = response.ready.rotation {
        rotation.failure();
    }
    recorded
}

fn log_ws_upstream_failure(
    response: &ActiveResponse,
    status: u16,
    event: Option<&Value>,
    recorded: Option<&(crate::gateway::key_pool::FailureClass, Option<u64>)>,
    action: WsFailureAction,
) {
    let (Some(gateway), Some((class, cooldown_secs))) = (&response.ready.gateway, recorded) else {
        return;
    };
    let candidate = &gateway.candidate;
    let error = event.map(|ev| ev.pointer("/response/error").unwrap_or(&ev["error"]));
    let error_type = error.and_then(|err| sanitize_error_identifier(err["type"].as_str()));
    let error_code = error.and_then(|err| sanitize_error_identifier(err["code"].as_str()));
    let _ = crate::diagnostic_log::append_diagnostic_log(
        "gateway.ws_upstream_failed",
        json!({
            "relayId": candidate.relay.id,
            "relayName": crate::gateway::accounts::mask_account_name(&candidate.relay.name),
            "keyId": candidate.key.key_id,
            "upstreamModel": candidate.upstream_model,
            "status": status,
            "errorType": error_type,
            "errorCode": error_code,
            "failureClass": class.label(),
            "cooldownSecs": cooldown_secs,
            "willFailover": action.will_failover(),
            "noFailoverReason": action.no_failover_reason(),
            "recovery": action.recovery(),
            "hasPreviousResponseId": response.has_previous_response_id,
            "forwardedAnyEvent": response.forwarded_any_event,
        }),
    );
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum UpstreamCloseReason {
    SendTimeout {
        message_bytes: usize,
        bytes_written: u64,
        elapsed_ms: u64,
        stall_timeout_ms: u64,
    },
    WriteError {
        error_kind: &'static str,
        io_kind: Option<String>,
        message_bytes: usize,
        bytes_written: u64,
        elapsed_ms: u64,
        stall_timeout_ms: u64,
    },
    RemoteClose {
        close_code: Option<u16>,
        eof: bool,
        during_send: bool,
        message_bytes: Option<usize>,
        bytes_written: Option<u64>,
        elapsed_ms: Option<u64>,
    },
    ReadError {
        error_kind: &'static str,
        io_kind: Option<String>,
        during_send: bool,
        message_bytes: Option<usize>,
        bytes_written: Option<u64>,
        elapsed_ms: Option<u64>,
    },
    DownstreamClosed,
}

impl UpstreamCloseReason {
    /// 构造脱敏诊断详情，明确区分上游发送超时、写入错误与远端关闭，绝不记录请求正文。
    fn diagnostic_detail(&self) -> Option<Value> {
        Some(match self {
            Self::SendTimeout {
                message_bytes,
                bytes_written,
                elapsed_ms,
                stall_timeout_ms,
            } => json!({
                "reason": "send_timeout",
                "duringSend": true,
                "messageBytes": message_bytes,
                "bytesWritten": bytes_written,
                "elapsedMs": elapsed_ms,
                "stallTimeoutMs": stall_timeout_ms,
            }),
            Self::WriteError {
                error_kind,
                io_kind,
                message_bytes,
                bytes_written,
                elapsed_ms,
                stall_timeout_ms,
            } => json!({
                "reason": "write_error",
                "duringSend": true,
                "errorKind": error_kind,
                "ioKind": io_kind,
                "messageBytes": message_bytes,
                "bytesWritten": bytes_written,
                "elapsedMs": elapsed_ms,
                "stallTimeoutMs": stall_timeout_ms,
            }),
            Self::RemoteClose {
                close_code,
                eof,
                during_send,
                message_bytes,
                bytes_written,
                elapsed_ms,
            } => json!({
                "reason": "remote_close",
                "duringSend": during_send,
                "eof": eof,
                "closeCode": close_code,
                "messageBytes": message_bytes,
                "bytesWritten": bytes_written,
                "elapsedMs": elapsed_ms,
            }),
            Self::ReadError {
                error_kind,
                io_kind,
                during_send,
                message_bytes,
                bytes_written,
                elapsed_ms,
            } => json!({
                "reason": "read_error",
                "duringSend": during_send,
                "errorKind": error_kind,
                "ioKind": io_kind,
                "messageBytes": message_bytes,
                "bytesWritten": bytes_written,
                "elapsedMs": elapsed_ms,
            }),
            Self::DownstreamClosed => return None,
        })
    }

    fn log_diagnostic(&self) {
        if let Some(detail) = self.diagnostic_detail() {
            let _ = crate::diagnostic_log::append_diagnostic_log(
                "helper.responses_websocket_upstream_closed",
                detail,
            );
        }
    }

    fn client_message(&self) -> &'static str {
        match self {
            Self::SendTimeout { .. } => {
                "WS 上游发送超时（写入停滞）；生成结果可能不完整，未自动重发"
            }
            Self::WriteError { .. } => "WS 上游写入失败；生成结果可能不完整，未自动重发",
            Self::RemoteClose { .. } | Self::ReadError { .. } | Self::DownstreamClosed => {
                "WS 上游连接已关闭；生成结果可能不完整，未自动重发"
            }
        }
    }

    fn request_log_detail(&self) -> String {
        match self {
            Self::SendTimeout {
                message_bytes,
                bytes_written,
                elapsed_ms,
                stall_timeout_ms,
            } => format!(
                "WS upstream send_timeout (messageBytes={message_bytes}, bytesWritten={bytes_written}, elapsedMs={elapsed_ms}, stallTimeoutMs={stall_timeout_ms})"
            ),
            Self::WriteError {
                error_kind,
                io_kind,
                message_bytes,
                bytes_written,
                elapsed_ms,
                stall_timeout_ms,
            } => format!(
                "WS upstream write_error (errorKind={error_kind}, ioKind={}, messageBytes={message_bytes}, bytesWritten={bytes_written}, elapsedMs={elapsed_ms}, stallTimeoutMs={stall_timeout_ms})",
                io_kind.as_deref().unwrap_or("none")
            ),
            Self::RemoteClose {
                close_code,
                eof,
                during_send,
                message_bytes,
                elapsed_ms,
                ..
            } => format!(
                "WS upstream remote_close (duringSend={during_send}, eof={eof}, closeCode={}, messageBytes={}, elapsedMs={})",
                close_code
                    .map(|code| code.to_string())
                    .unwrap_or_else(|| "none".to_string()),
                message_bytes
                    .map(|bytes| bytes.to_string())
                    .unwrap_or_else(|| "none".to_string()),
                elapsed_ms
                    .map(|ms| ms.to_string())
                    .unwrap_or_else(|| "none".to_string()),
            ),
            Self::ReadError {
                error_kind,
                io_kind,
                during_send,
                ..
            } => format!(
                "WS upstream read_error (duringSend={during_send}, errorKind={error_kind}, ioKind={})",
                io_kind.as_deref().unwrap_or("none")
            ),
            Self::DownstreamClosed => "disconnected".to_string(),
        }
    }
}

fn ws_message_len(message: &Message) -> usize {
    match message {
        Message::Text(text) => text.len(),
        Message::Binary(bytes) => bytes.len(),
        Message::Ping(bytes) | Message::Pong(bytes) => bytes.len(),
        Message::Close(_) => 0,
        Message::Frame(frame) => frame.len(),
    }
}

fn classify_ws_error(error: &tokio_tungstenite::tungstenite::Error) -> (&'static str, Option<String>) {
    use tokio_tungstenite::tungstenite::Error as WsError;
    match error {
        WsError::ConnectionClosed | WsError::AlreadyClosed => ("closed", None),
        WsError::Io(io_err) => ("io", Some(format!("{:?}", io_err.kind()))),
        WsError::Tls(_) => ("tls", None),
        WsError::Capacity(_) => ("capacity", None),
        WsError::Protocol(_) => ("protocol", None),
        WsError::WriteBufferFull(_) => ("write_buffer_full", None),
        WsError::Utf8 => ("utf8", None),
        _ => ("other", None),
    }
}

enum UpstreamEvent {
    Frame(String, Message),
    Closed(String, UpstreamCloseReason),
}

struct Connection {
    sender: tokio::sync::mpsc::Sender<Message>,
    task: tokio::task::JoinHandle<()>,
    // 确认可晚于 response.completed，按原连接和响应 ID 关联，不能借用下一轮的 lane。
    pending_interrupts: HashMap<String, String>,
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn start_connection(
    id: String,
    socket: UpstreamSocket,
    events: tokio::sync::mpsc::Sender<UpstreamEvent>,
) -> Connection {
    start_connection_with_stall_timeout(id, socket, events, configured_upstream_send_stall_timeout())
}

fn start_connection_with_stall_timeout<S>(
    id: String,
    socket: WebSocketStream<ProgressStream<S>>,
    events: tokio::sync::mpsc::Sender<UpstreamEvent>,
    stall_timeout: Duration,
) -> Connection
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (sender, mut commands) = tokio::sync::mpsc::channel::<Message>(64);
    let task = tokio::spawn(async move {
        let progress = socket.get_ref().progress().clone();
        let (mut sink, mut stream) = socket.split();
        let stall_timeout_ms = stall_timeout.as_millis().min(u64::MAX as u128) as u64;
        let close_reason = loop {
            tokio::select! {
                command = commands.recv() => match command {
                    Some(message) => {
                        let message_bytes = ws_message_len(&message);
                        let bytes_before = progress.bytes_written();
                        let send_started = Instant::now();
                        progress.mark_activity_now();
                        let send_fut = sink.send(message);
                        tokio::pin!(send_fut);
                        let mut deadline = tokio::time::Instant::now() + stall_timeout;
                        let send_outcome = loop {
                            tokio::select! {
                                result = &mut send_fut => match result {
                                    Ok(()) => break None,
                                    Err(error) => {
                                        let (error_kind, io_kind) = classify_ws_error(&error);
                                        break Some(UpstreamCloseReason::WriteError {
                                            error_kind,
                                            io_kind,
                                            message_bytes,
                                            bytes_written: progress.bytes_written().saturating_sub(bytes_before),
                                            elapsed_ms: send_started.elapsed().as_millis().min(u64::MAX as u128) as u64,
                                            stall_timeout_ms,
                                        });
                                    }
                                },
                                event = stream.next() => match event {
                                    Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                                    Some(Ok(Message::Close(frame))) => {
                                        break Some(UpstreamCloseReason::RemoteClose {
                                            close_code: frame.as_ref().map(|f| u16::from(f.code)),
                                            eof: false,
                                            during_send: true,
                                            message_bytes: Some(message_bytes),
                                            bytes_written: Some(progress.bytes_written().saturating_sub(bytes_before)),
                                            elapsed_ms: Some(send_started.elapsed().as_millis().min(u64::MAX as u128) as u64),
                                        });
                                    }
                                    None => {
                                        break Some(UpstreamCloseReason::RemoteClose {
                                            close_code: None,
                                            eof: true,
                                            during_send: true,
                                            message_bytes: Some(message_bytes),
                                            bytes_written: Some(progress.bytes_written().saturating_sub(bytes_before)),
                                            elapsed_ms: Some(send_started.elapsed().as_millis().min(u64::MAX as u128) as u64),
                                        });
                                    }
                                    Some(Err(error)) => {
                                        log_ws_read_error("upstream", "", &error, ws_message_limit_bytes());
                                        let (error_kind, io_kind) = classify_ws_error(&error);
                                        break Some(UpstreamCloseReason::ReadError {
                                            error_kind,
                                            io_kind,
                                            during_send: true,
                                            message_bytes: Some(message_bytes),
                                            bytes_written: Some(progress.bytes_written().saturating_sub(bytes_before)),
                                            elapsed_ms: Some(send_started.elapsed().as_millis().min(u64::MAX as u128) as u64),
                                        });
                                    }
                                    Some(Ok(frame)) => {
                                        if events.send(UpstreamEvent::Frame(id.clone(), frame)).await.is_err() {
                                            break Some(UpstreamCloseReason::DownstreamClosed);
                                        }
                                    }
                                },
                                _ = tokio::time::sleep_until(deadline) => {
                                    let idle = progress.idle_duration();
                                    if idle >= stall_timeout {
                                        break Some(UpstreamCloseReason::SendTimeout {
                                            message_bytes,
                                            bytes_written: progress.bytes_written().saturating_sub(bytes_before),
                                            elapsed_ms: send_started.elapsed().as_millis().min(u64::MAX as u128) as u64,
                                            stall_timeout_ms,
                                        });
                                    }
                                    deadline = tokio::time::Instant::now() + stall_timeout.saturating_sub(idle);
                                }
                            }
                        };
                        if let Some(reason) = send_outcome {
                            break reason;
                        }
                    }
                    None => break UpstreamCloseReason::DownstreamClosed,
                },
                event = stream.next() => match event {
                    Some(Ok(Message::Close(frame))) => break UpstreamCloseReason::RemoteClose {
                        close_code: frame.as_ref().map(|f| u16::from(f.code)),
                        eof: false,
                        during_send: false,
                        message_bytes: None,
                        bytes_written: None,
                        elapsed_ms: None,
                    },
                    None => break UpstreamCloseReason::RemoteClose {
                        close_code: None,
                        eof: true,
                        during_send: false,
                        message_bytes: None,
                        bytes_written: None,
                        elapsed_ms: None,
                    },
                    Some(Err(error)) => {
                        log_ws_read_error("upstream", "", &error, ws_message_limit_bytes());
                        let (error_kind, io_kind) = classify_ws_error(&error);
                        break UpstreamCloseReason::ReadError {
                            error_kind,
                            io_kind,
                            during_send: false,
                            message_bytes: None,
                            bytes_written: None,
                            elapsed_ms: None,
                        };
                    }
                    Some(Ok(Message::Ping(_) | Message::Pong(_))) => {},
                    Some(Ok(message)) => if events.send(UpstreamEvent::Frame(id.clone(), message)).await.is_err() {
                        break UpstreamCloseReason::DownstreamClosed;
                    },
                }
            }
        };
        close_reason.log_diagnostic();
        let _ = events.send(UpstreamEvent::Closed(id, close_reason)).await;
    });
    Connection {
        sender,
        task,
        pending_interrupts: HashMap::new(),
    }
}

// Codex 的 Drain 和 Cancel 都发送同一帧。中断是尽力而为的控制请求，不能结束响应、
// 释放 lane 或改走 HTTP 重发。无法安全转发时继续等上游真实终态，不合成确认。
fn forward_interrupt(
    active: &mut HashMap<String, ActiveResponse>,
    connections: &mut HashMap<String, Connection>,
    lane: &str,
    response_id: String,
) {
    let mut matches = active
        .iter_mut()
        .filter(|(_, response)| response.response_id.as_deref() == Some(response_id.as_str()));
    let Some((target, response)) = matches.next() else {
        return;
    };
    if matches.next().is_some()
        || (!lane.is_empty() && lane != target)
        || !response.ready.can_interrupt
    {
        return;
    }
    let Some(connection) = connections.get_mut(&response.ready.connection) else {
        return;
    };
    if connection.pending_interrupts.contains_key(&response_id) {
        return;
    }
    let mut event = json!({
        "type":"response.interrupt", "response_id":response_id, "mode":"discard_partial_items"
    });
    if !target.is_empty() {
        event["stream_id"] = json!(target);
    }
    if connection.sender.try_send(Message::Text(event.to_string().into())).is_ok() {
        response.ready.can_interrupt = false;
        connection.pending_interrupts.insert(response_id, target.clone());
    }
}

fn interrupt_ack(connection: &mut Connection, mut event: Value) -> Option<Message> {
    let id = event["response_id"].as_str()?;
    let lane = connection.pending_interrupts.get(id)?;
    if event.get("stream_id").is_some_and(|value| value != lane) {
        return None;
    }
    let lane = connection.pending_interrupts.remove(id)?;
    if !lane.is_empty() {
        event["stream_id"] = json!(lane);
    }
    Some(Message::Text(event.to_string().into()))
}

fn error_event(lane: &str, status: u16, message: &str) -> Message {
    error_event_with_code(lane, status, LOCAL_ERROR_CODE, message)
}

fn error_event_with_code(lane: &str, status: u16, code: &str, message: &str) -> Message {
    let error_type = if status == 429 {
        "rate_limit_error"
    } else {
        "invalid_request_error"
    };
    let mut value = json!({"type":"error","status":status,"error":{"type":error_type,"code":code,"message":message}});
    if code == CONTINUATION_LOST_CODE {
        value["error"]["param"] = json!("previous_response_id");
    }
    if !lane.is_empty() {
        value["stream_id"] = json!(lane);
    }
    Message::Text(value.to_string().into())
}

fn with_stream_id(raw: String, lane: &str) -> Message {
    if lane.is_empty() {
        return Message::Text(raw.into());
    }
    if let Ok(mut value) = serde_json::from_str::<Value>(&raw)
        && value.is_object()
    {
        value["stream_id"] = json!(lane);
        return Message::Text(value.to_string().into());
    }
    Message::Text(raw.into())
}

#[derive(Debug)]
enum ClientEvent {
    Create(String, Value),
    Interrupt(String, String),
}

fn parse_client_event(text: &str) -> Result<ClientEvent, Message> {
    let mut body: serde_json::Map<String, Value> = serde_json::from_str(text)
        .map_err(|_| error_event("", 400, "Responses WS 请求必须是 JSON 对象"))?;
    let lane = match body.remove("stream_id") {
        None => String::new(),
        Some(Value::String(id))
            if !id.is_empty()
                && id.len() <= 256
                && id
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')) =>
        {
            id
        }
        _ => return Err(error_event("", 400, "stream_id 格式无效")),
    };
    match body.remove("type").as_ref().and_then(Value::as_str) {
        Some("response.interrupt") => {
            let id = match body.remove("response_id") {
                Some(Value::String(id)) if !id.trim().is_empty() => id,
                _ => return Err(error_event(&lane, 400, "response.interrupt 的 response_id 无效")),
            };
            if body.get("mode").and_then(Value::as_str) != Some("discard_partial_items") {
                return Err(error_event(&lane, 400, "response.interrupt 的 mode 无效"));
            }
            Ok(ClientEvent::Interrupt(lane, id))
        }
        Some("response.create") => {
            body.remove("background");
            // 现有准备链按流式请求配置路由；发给 WS 上游前再去掉 HTTP 字段。
            body.insert("stream".into(), json!(true));
            Ok(ClientEvent::Create(lane, Value::Object(body)))
        }
        _ => Err(error_event(&lane, 400, "未知的 Responses WS 事件类型")),
    }
}

async fn open_request(
    lane: String,
    body: Value,
    headers: ClientHeaders,
    path: String,
    opener: crate::launcher::ProxyOpener,
    registry: Arc<Mutex<Registry>>,
    retry_state: Option<RetryState>,
) -> Result<Opened, OpenFailure> {
    if registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .responses
        .len()
        >= 4096
    {
        return Err(OpenFailure {
            lane,
            status: 429,
            message: "本地 WS 响应亲和记录已达上限，请重新连接并发送完整上下文".into(),
            http: false,
            code: LOCAL_ERROR_CODE,
        });
    }
    let previous_id = body
        .get("previous_response_id")
        .and_then(Value::as_str)
        .filter(|id| !id.trim().is_empty())
        .map(str::to_string);
    let has_previous_response_id = previous_id.is_some();
    let previous = previous_id.as_deref().and_then(|id| {
        registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .responses
            .get(id)
            .cloned()
    });
    // 本连接没见过这个响应：不能把它当新请求发给某个上游（那边没有前文，增量输入会丢上下文），
    // 让客户端重发完整上下文。
    if has_previous_response_id && previous.is_none() {
        let message = ContinuationLost("WS 续接引用的响应不在本连接上；请使用完整上下文开始新响应").to_string();
        return Err(OpenFailure { lane, status: 400, message, http: false, code: CONTINUATION_LOST_CODE });
    }
    let is_gateway = matches!(opener, crate::launcher::ProxyOpener::Gateway(_));
    let can_build_retry = !has_previous_response_id && is_gateway && retry_state.is_none();
    let context = RequestContext { registry, previous };
    REQUEST.scope(context, crate::extension_gateway::with_codex_response_plan(Box::pin(async {
        let mut log = crate::launcher::ProxyRequestLog::begin("GET", &path, Some(&body), headers.thread.clone().or(headers.session.clone()));
        log.entry.stream = true;
        let session = crate::protocol_proxy::ProxySessionHeaders { session_id: headers.session.as_deref(), thread_id: headers.thread.as_deref(),
            opencode_session: headers.opencode.as_deref(), client_identity: &headers.identity };
        let body_text = body.to_string();
        let result = match &opener {
            crate::launcher::ProxyOpener::Legacy => Box::pin(
                crate::protocol_proxy::open_responses_proxy_request_for_path_with_session_headers_and_live_id(
                    &body_text,
                    headers.user_agent.as_deref(),
                    &path,
                    headers.beta.as_deref(),
                    session,
                    Some(&log.entry.id),
                ),
            )
            .await
            .map(|r| (r, None)),
            crate::launcher::ProxyOpener::Gateway(agent) => {
                log.set_agent(agent);
                Box::pin(crate::gateway::server::open_responses_for_agent(
                    agent,
                    &path,
                    &body_text,
                    headers.user_agent.as_deref(),
                    session,
                    Some(&log.entry.id),
                    None,
                    &mut log.redaction,
                ))
                .await
            }
        };
        let (mut upstream, slot) = match result {
            Ok(result) => result,
            Err(error) => {
                if let Some(error) = error.downcast_ref::<RequiresHttp>() {
                    let message = error.to_string();
                    require_http_for_a_while(&message);
                    log.record_error("400", message.clone());
                    return Err(OpenFailure { lane, status: 400, message, http: true, code: LOCAL_ERROR_CODE });
                }
                if let Some(error) = error.downcast_ref::<ContinuationLost>() {
                    let message = error.to_string();
                    log.record_error("400", message.clone());
                    return Err(OpenFailure { lane, status: 400, message, http: false, code: CONTINUATION_LOST_CODE });
                }
                if let Some(blocked) = error.downcast_ref::<crate::gateway::quota::SubscriptionBlocked>() {
                    let message = blocked.message.clone();
                    log.record_error(&blocked.status.to_string(), message.clone());
                    return Err(OpenFailure {
                        lane,
                        status: blocked.status,
                        message,
                        http: false,
                        code: SUBSCRIPTION_LIMIT_CODE,
                    });
                }
                if let Some(limited) = error.downcast_ref::<crate::gateway::pipeline::LocalRateLimited>() {
                    let message = limited.to_string();
                    log.record_error("429", message.clone());
                    return Err(OpenFailure { lane, status: 429, message, http: false, code: LOCAL_ERROR_CODE });
                }
                let (status, message) = if let Some(error) = error.downcast_ref::<Unsupported>() {
                    (400, error.to_string())
                } else if let Some(error) = error.downcast_ref::<crate::vision::VlmPreprocessError>() {
                    let status = if error.is_client_rejection() { 400 } else { 502 };
                    (status, error.to_string())
                } else {
                    (502, "WS 上游连接或请求准备失败".to_string())
                };
                log.record_error(&status.to_string(), message.clone());
                return Err(OpenFailure { lane, status, message, http: false, code: LOCAL_ERROR_CODE });
            }
        };
        let reservation = Reservation { slot, submitted: false };
        log.record_upstream(&upstream);
        log.entry.success = false;
        let Some(ready) = upstream.websocket.take() else {
            // 本地网关全部候选冷却/熔断返回 429 cooling_response，不属于上游不接受 WS，不得触发全局 HTTP 回退。
            if upstream.status_code == 429
                && let Some(bytes) = upstream.buffered_body.as_deref()
                && let Ok(parsed) = serde_json::from_slice::<Value>(bytes)
                && parsed.pointer("/error/code").and_then(Value::as_str) == Some(GATEWAY_KEYS_COOLING_CODE)
            {
                let message = parsed
                    .pointer("/error/message")
                    .and_then(Value::as_str)
                    .unwrap_or("当前请求通道的可用凭据正在冷却，请稍后再试")
                    .to_string();
                log.record_error("429", message.clone());
                return Err(OpenFailure {
                    lane,
                    status: 429,
                    message,
                    http: false,
                    code: GATEWAY_KEYS_COOLING_CODE,
                });
            }
            let status = if upstream.status_code == 200 { 502 } else { upstream.status_code };
            let message = "选中的上游未接受标准 Responses WebSocket，请为此配置使用 HTTP".to_string();
            log.record_error(&status.to_string(), message.clone());
            require_http_for_a_while(&format!("upstream rejected WebSocket upgrade with HTTP {}", upstream.status_code));
            return Err(OpenFailure { lane, status, message, http: true, code: LOCAL_ERROR_CODE });
        };
        let phase = crate::settings::SettingsStore::default().load().unwrap_or_default().codex_app_third_party_reasoning_collapse;
        let transformer = crate::protocol_proxy::ResponsesSseTransformer::for_request(Some(&body))
            .filling_message_phase(phase && !crate::extension_gateway::builtin_replaced("builtin:reasoning-collapse"));
        let filter = crate::extension_gateway::ResponseFilter::start(&path, Some(&body)).await;
        let candidate_count = ready
            .gateway
            .as_ref()
            .map(|gw| gw.plan.candidates.len())
            .unwrap_or(0);
        let retry = build_initial_retry_state(
            retry_state,
            can_build_retry,
            candidate_count,
            body,
            headers,
        );
        let response = ActiveResponse {
            ready,
            log,
            reservation,
            transformer,
            filter,
            started: std::time::Instant::now(),
            response_id: None,
            forwarded_any_event: false,
            has_previous_response_id,
            previous_response_id: previous_id,
            failure_class: None,
            retry,
        };
        Ok(Opened { lane, response })
    }))).await
}

/// 网关准备链会内联协议代理与 Web Search 编排，整条 future 在 debug 构建下
/// 超过默认 worker 线程的 2 MiB 栈。任务入口先装箱，避免展开到栈上。
async fn prepare_request(
    lane: String,
    body: Value,
    headers: ClientHeaders,
    path: String,
    opener: crate::launcher::ProxyOpener,
    registry: Arc<Mutex<Registry>>,
) -> Result<Opened, OpenFailure> {
    Box::pin(open_request(lane, body, headers, path, opener, registry, None)).await
}

async fn prepare_request_with_retry(
    lane: String,
    body: Value,
    headers: ClientHeaders,
    path: String,
    opener: crate::launcher::ProxyOpener,
    registry: Arc<Mutex<Registry>>,
    retry: RetryState,
) -> Result<Opened, OpenFailure> {
    Box::pin(open_request(lane, body, headers, path, opener, registry, Some(retry))).await
}

const HTTP_FALLBACK_MESSAGE: &str = "上游需要使用 HTTP，本连接即将关闭；请重连并改用 HTTP";

async fn close_for_http_fallback<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(
    ws: &mut WebSocketStream<S>,
) {
    use tokio_tungstenite::tungstenite::protocol::{CloseFrame, frame::coding::CloseCode};
    let frame = CloseFrame {
        code: CloseCode::Again,
        reason: "retry with HTTP".into(),
    };
    let _ = tokio::time::timeout(Duration::from_secs(5), ws.close(Some(frame))).await;
}

async fn close_for_message_too_long<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(
    ws: &mut WebSocketStream<S>,
    max_size: usize,
) {
    use tokio_tungstenite::tungstenite::protocol::{CloseFrame, frame::coding::CloseCode};
    let reason = if max_size >= 1024 * 1024 {
        format!(
            "WebSocket message exceeds {} MiB limit",
            max_size / (1024 * 1024)
        )
    } else {
        format!("WebSocket message exceeds {} bytes limit", max_size)
    };
    let frame = CloseFrame {
        code: CloseCode::Size,
        reason: reason.into(),
    };
    // tungstenite 遇到 MessageTooLong 时可能已把 1009 关闭帧排进发送缓冲；
    // 先尝试 close 再 flush，确保对端读到明确的 1009 而不是直接被 RST。
    let _ = tokio::time::timeout(Duration::from_secs(2), ws.close(Some(frame))).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), ws.flush()).await;
}

async fn send_message<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(
    ws: &mut WebSocketStream<S>,
    message: Message,
) -> anyhow::Result<()> {
    tokio::time::timeout(Duration::from_secs(30), ws.send(message))
        .await
        .context("WS 下游写入超时")??;
    Ok(())
}

async fn send_sse<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(
    ws: &mut WebSocketStream<S>,
    lane: &str,
    bytes: &[u8],
    redaction: Option<&crate::gateway::redaction::RedactionSession>,
) -> anyhow::Result<()> {
    let text = String::from_utf8_lossy(bytes);
    let mut rest = text.as_ref();
    while !rest.is_empty() {
        let (len, delimiter) =
            crate::protocol_proxy::sse_framing::next_sse_boundary(rest).unwrap_or((rest.len(), 0));
        let block = &rest[..len];
        rest = &rest[len + delimiter..];
        let data = block
            .lines()
            .filter_map(|line| line.strip_prefix("data:").map(str::trim))
            .collect::<Vec<_>>()
            .join("\n");
        if !data.is_empty() && data != "[DONE]" {
            let mut value: Value =
                serde_json::from_str(&data).context("WS 响应中间件返回非 JSON 事件")?;
            if !lane.is_empty() {
                value["stream_id"] = json!(lane);
            }
            let mut encoded = value.to_string();
            if let Some(session) = redaction {
                encoded = session.restore_json_encoded_bytes(&encoded);
            }
            send_message(ws, Message::Text(encoded.into())).await?;
        }
    }
    Ok(())
}

async fn forward_response_event<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(
    ws: &mut WebSocketStream<S>,
    lane: &str,
    response: &mut ActiveResponse,
    event: &Value,
    record_usage: bool,
) -> anyhow::Result<()> {
    // 已看到上游计量就保存；成功回执仍需等下游写完。
    if record_usage && response.log.entry.usage.is_none() {
        response.log.entry.usage = crate::request_log::usage_from_body_json(event);
    }
    // WS 帧允许任意缩进，交给 SSE 中间件时必须是一条完整的 data 行。
    let bytes = response
        .transformer
        .push_bytes(format!("data: {event}\n\n").as_bytes());
    let bytes = if let Some(filter) = response.filter.as_mut() {
        filter.push(&bytes).await
    } else {
        bytes
    };
    send_sse(ws, lane, &bytes, response.log.redaction.as_deref()).await
}

async fn finish_response<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(
    ws: &mut WebSocketStream<S>,
    lane: &str,
    response: &mut ActiveResponse,
) -> anyhow::Result<()> {
    // 断线也要放行阶段填补暂存的完成事件，并结束本响应的中间件。
    let bytes = response.transformer.flush_pending();
    let bytes = if let Some(filter) = response.filter.as_mut() {
        filter.push(&bytes).await
    } else {
        bytes
    };
    send_sse(ws, lane, &bytes, response.log.redaction.as_deref()).await?;
    if let Some(filter) = response.filter.as_mut() {
        send_sse(ws, lane, &filter.finish().await, response.log.redaction.as_deref()).await?;
    }
    Ok(())
}

struct FailureContext<'a> {
    path: &'a str,
    opener: &'a crate::launcher::ProxyOpener,
    registry: &'a Arc<Mutex<Registry>>,
    opened_tx: &'a tokio::sync::mpsc::Sender<Result<Opened, OpenFailure>>,
    preparing: &'a mut HashMap<String, tokio::task::JoinHandle<()>>,
    draining: bool,
}

/// 统一处理上游 WS 终态失败（连接级 error 与 lane 级 error / response.failed）：
/// 只记账冷却一次，再按决策执行直接切候选、续接引导重发完整上下文或原样透传。
#[allow(clippy::too_many_arguments)]
async fn handle_upstream_terminal_failure<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(
    ws: &mut WebSocketStream<S>,
    lane: String,
    mut response: ActiveResponse,
    status: u16,
    payload: &[u8],
    event: &Value,
    text: &str,
    record_usage: bool,
    ctx: &mut FailureContext<'_>,
) -> anyhow::Result<()> {
    let recorded = record_failure_effects(&mut response, status, payload);
    let action = match recorded.as_ref() {
        Some((class, cooldown_secs)) => {
            decide_ws_failure_action(&response, class, *cooldown_secs, ctx.draining)
        }
        None => WsFailureAction::PassThrough(None),
    };
    log_ws_upstream_failure(&response, status, Some(event), recorded.as_ref(), action);
    response.log.entry.status_code = status;
    response.log.record_stream(
        Some("failed"),
        None,
        Some(ws_failure_log_detail(event, recorded.as_ref(), action)),
    );
    match action {
        WsFailureAction::Failover => {
            if let Some(mut retry) = response.retry.take()
                && let Some(gateway) = &response.ready.gateway
            {
                retry.tried_keys.insert(gateway.candidate.key.clone());
                retry.remaining = retry.remaining.saturating_sub(1);
                retry.fallback_error = Some(text.to_string());
                let retry_body = if retry.remaining == 0 {
                    std::mem::take(&mut retry.body)
                } else {
                    retry.body.clone()
                };
                let retry_headers = retry.headers.clone();
                drop(response);
                let (opener, registry, path, sender) = (
                    ctx.opener.clone(),
                    ctx.registry.clone(),
                    ctx.path.to_string(),
                    ctx.opened_tx.clone(),
                );
                let task_lane = lane.clone();
                ctx.preparing.insert(
                    lane,
                    tokio::spawn(async move {
                        let result = prepare_request_with_retry(
                            task_lane,
                            retry_body,
                            retry_headers,
                            path,
                            opener,
                            registry,
                            retry,
                        )
                        .await;
                        let _ = sender.send(result).await;
                    }),
                );
            } else {
                forward_response_event(ws, &lane, &mut response, event, record_usage).await?;
                finish_response(ws, &lane, &mut response).await?;
            }
        }
        WsFailureAction::RecoverResendFullContext => {
            if let Some(prev_id) = response.previous_response_id.as_deref() {
                ctx.registry
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .responses
                    .remove(prev_id);
            }
            drop(response);
            send_message(
                ws,
                error_event_with_code(
                    &lane,
                    400,
                    CONTINUATION_LOST_CODE,
                    CONTINUATION_QUOTA_RECOVERY_MESSAGE,
                ),
            )
            .await?;
        }
        WsFailureAction::PassThrough(_) => {
            forward_response_event(ws, &lane, &mut response, event, record_usage).await?;
            finish_response(ws, &lane, &mut response).await?;
        }
    }
    Ok(())
}

/// 只在同一上游连接中寻找归属。已知响应 ID 优先，尚未收到 created 的流也可能直接收到完成帧。
fn unlabelled_response_lanes(
    active: &HashMap<String, ActiveResponse>,
    connection: &str,
    response_id: Option<&str>,
) -> Vec<String> {
    let mut matched = Vec::new();
    let mut possible = Vec::new();
    for (lane, response) in active {
        if response.ready.connection != connection {
            continue;
        }
        match (response_id, response.response_id.as_deref()) {
            (Some(id), Some(known)) if id == known => matched.push(lane.clone()),
            (Some(_), Some(_)) => {}
            _ => possible.push(lane.clone()),
        }
    }
    if matched.is_empty() {
        possible
    } else {
        matched
    }
}

fn prune_idle_lane(
    lanes: &mut HashSet<String>,
    lane: &str,
    active: &HashMap<String, ActiveResponse>,
    preparing: &HashMap<String, tokio::task::JoinHandle<()>>,
    queue: &std::collections::VecDeque<(String, Value, usize)>,
) {
    if !lane.is_empty()
        && !active.contains_key(lane)
        && !preparing.contains_key(lane)
        && !queue.iter().any(|(queued_lane, _, _)| queued_lane == lane)
    {
        lanes.remove(lane);
    }
}

/// 下游握手完成后仍通过既有准备链为每个 response.create 选模型、认证和 Key。
pub(crate) async fn handle(
    stream: &mut tokio::net::TcpStream,
    headers: &str,
    read_ahead: Vec<u8>,
    path: &str,
    opener: crate::launcher::ProxyOpener,
) -> anyhow::Result<()> {
    handle_with_limit(
        stream,
        headers,
        read_ahead,
        path,
        opener,
        ws_message_limit_bytes(),
    )
    .await
}

async fn handle_with_limit(
    stream: &mut tokio::net::TcpStream,
    headers: &str,
    read_ahead: Vec<u8>,
    path: &str,
    mut opener: crate::launcher::ProxyOpener,
    max_message_bytes: usize,
) -> anyhow::Result<()> {
    let request_line = headers.lines().next().unwrap_or_default();
    let mut request = http::Request::builder()
        .method("GET")
        .uri(request_line.split_whitespace().nth(1).unwrap_or("/"));
    for line in headers.lines().skip(1) {
        if let Some((name, value)) = line.split_once(':') {
            request = request.header(name.trim(), value.trim());
        }
    }
    let response = request.body(()).ok().and_then(|r| {
        use base64::Engine;
        let valid_key = r
            .headers()
            .get("sec-websocket-key")
            .and_then(|key| {
                base64::engine::general_purpose::STANDARD
                    .decode(key.as_bytes())
                    .ok()
            })
            .is_some_and(|key| key.len() == 16);
        valid_key
            .then(|| tokio_tungstenite::tungstenite::handshake::server::create_response(&r).ok())
            .flatten()
    });
    let Some(response) = response else {
        crate::launcher::write_http_response(
            stream,
            "400 Bad Request",
            "application/json",
            br#"{"error":"invalid WebSocket upgrade"}"#,
        )
        .await?;
        return Ok(());
    };
    // 升级只在路由能全程服务原生 Responses 时才允许：客户端升级后才收到路由拒绝不会
    // 自动回落 HTTP，整轮会失败。混合协议池按既有约定继续走 HTTP/SSE。
    let settings = crate::settings::SettingsStore::default()
        .load_for_proxy()
        .await?;
    let blocked = if http_fallback_active() {
        Some("upstream_requires_http")
    } else {
        crate::protocol_proxy::websocket_upgrade_block_reason(&settings)
    };
    if let Some(reason) = blocked {
        crate::launcher::write_http_response(
            stream,
            "426 Upgrade Required",
            "application/json; charset=utf-8",
            br#"{"status":"upgrade_required","message":"WebSocket transport requires native Responses upstreams; retry with HTTP."}"#,
        )
        .await?;
        let _ = crate::diagnostic_log::append_diagnostic_log(
            "helper.responses_websocket_upgrade_required",
            json!({
                "method": "GET",
                "path": path,
                "status": "426 Upgrade Required",
                "reason": reason,
            }),
        );
        return Ok(());
    }
    use tokio::io::AsyncWriteExt;
    let mut wire = "HTTP/1.1 101 Switching Protocols\r\n".to_string();
    for (name, value) in response.headers() {
        wire.push_str(&format!("{}: {}\r\n", name, value.to_str()?));
    }
    // 「按上报用量判断压缩」在 WS 上也要生效（#3333）：Codex 只在握手响应里读 X-Reasoning-Included，
    // 整条连接的每个回合都按它判断上报用量是否已含推理。握手时还没选上游，只能按本地口径标记。
    let identity = crate::protocol_proxy::codex_client_identity_headers(headers);
    if crate::launcher::codex_reported_usage_policy(&opener, &identity) {
        wire.push_str(crate::launcher::response_usage_headers(false, true));
        let _ = crate::diagnostic_log::append_diagnostic_log(
            "protocol_proxy.reported_usage_compaction",
            json!({ "source": "local_codex_policy", "transport": "websocket" }),
        );
    }
    wire.push_str("\r\n");
    stream.write_all(wire.as_bytes()).await?;
    let mut ws = WebSocketStream::from_partially_read(
        stream,
        read_ahead,
        Role::Server,
        Some(ws_config_with_limit(max_message_bytes)),
    )
    .await;
    let max_queued_bytes = max_message_bytes;
    // 官方身份的本地代理原本再跳一次网关；WS 直接调用同一网关准备入口，避免双重 hooks 与日志。
    if matches!(opener, crate::launcher::ProxyOpener::Legacy)
        && crate::gateway::apply::codex_hops_through_gateway()
    {
        opener = crate::launcher::ProxyOpener::Gateway(crate::tools::ToolId::Codex);
    }
    let headers = ClientHeaders::read(headers);
    let registry = Arc::new(Mutex::new(Registry::default()));
    let (events_tx, mut events) = tokio::sync::mpsc::channel(64);
    let (opened_tx, mut opened_rx) = tokio::sync::mpsc::channel(16);
    let mut connections: HashMap<String, Connection> = HashMap::new();
    let mut active: HashMap<String, ActiveResponse> = HashMap::new();
    let mut queue: std::collections::VecDeque<(String, Value, usize)> =
        std::collections::VecDeque::new();
    let mut queued_bytes = 0usize;
    let mut lanes = HashSet::new();
    struct PreparationTasks(HashMap<String, tokio::task::JoinHandle<()>>);
    impl Drop for PreparationTasks {
        fn drop(&mut self) {
            for task in self.0.values() {
                task.abort();
            }
        }
    }
    let mut preparing = PreparationTasks(HashMap::new());
    // 有请求发现只能走 HTTP 后，不再接新的 response.create；手上的响应收尾后关掉连接，
    // 客户端重连时在握手阶段拿到 426，立即改走 HTTP。
    let mut draining = false;
    loop {
        if draining && active.is_empty() && preparing.0.is_empty() {
            close_for_http_fallback(&mut ws).await;
            return Ok(());
        }
        while active.len() + preparing.0.len() < 16 {
            let Some(index) = queue.iter().position(|(lane, _, _)| {
                !active.contains_key(lane) && !preparing.0.contains_key(lane)
            }) else {
                break;
            };
            let (lane, body, size) = queue.remove(index).unwrap();
            queued_bytes -= size;
            let headers = headers.for_request(&body);
            let (opener, registry, path, sender) = (
                opener.clone(),
                registry.clone(),
                path.to_string(),
                opened_tx.clone(),
            );
            let task_lane = lane.clone();
            preparing.0.insert(
                lane,
                tokio::spawn(async move {
                    let result =
                        prepare_request(task_lane, body, headers, path, opener, registry).await;
                    let _ = sender.send(result).await;
                }),
            );
        }
        tokio::select! {
            message = ws.next() => match message {
                Some(Ok(Message::Text(text))) => match parse_client_event(&text) {
                    Ok(ClientEvent::Interrupt(lane, response_id)) => {
                        forward_interrupt(&mut active, &mut connections, &lane, response_id);
                    }
                    Ok(ClientEvent::Create(lane, _)) if draining => {
                        send_message(&mut ws, error_event(&lane, 503, HTTP_FALLBACK_MESSAGE)).await?;
                    }
                    Ok(ClientEvent::Create(lane, body)) => {
                        if (!lane.is_empty() && !lanes.contains(&lane) && lanes.len() >= 32)
                            || queue.len() >= 64
                            || queued_bytes.saturating_add(text.len()) > max_queued_bytes
                        {
                            send_message(&mut ws, error_event(&lane, 429, "本地 WS 流或待处理请求数量已达上限")).await?;
                        } else {
                            if !lane.is_empty() { lanes.insert(lane.clone()); }
                            queued_bytes += text.len();
                            queue.push_back((lane, body, text.len()));
                        }
                    }
                    Err(error) => send_message(&mut ws, error).await?,
                },
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {},
                Some(Ok(Message::Close(_))) | None => return Ok(()),
                Some(Err(error)) => {
                    log_ws_read_error("client", path, &error, max_message_bytes);
                    if let tokio_tungstenite::tungstenite::Error::Capacity(
                        tokio_tungstenite::tungstenite::error::CapacityError::MessageTooLong {
                            max_size,
                            ..
                        },
                    ) = &error
                    {
                        close_for_message_too_long(&mut ws, *max_size).await;
                    }
                    return Err(anyhow::Error::from(error));
                }
                _ => send_message(&mut ws, error_event("", 400, "Responses WS 请求必须是 JSON 文本事件")).await?,
            },
            result = opened_rx.recv(), if !preparing.0.is_empty() => {
                match result.context("WS 请求准备任务退出")? {
                    Err(OpenFailure { lane, status, message, http, code }) => {
                        preparing.0.remove(&lane);
                        if http {
                            draining = true;
                            queue.clear();
                            queued_bytes = 0;
                            lanes.retain(|l| active.contains_key(l) || preparing.0.contains_key(l));
                            // 没有其它进行中的响应时不发错误事件，直接关连接：客户端把断线当作可重试，
                            // 重连拿到 426 就改走 HTTP。还有别的响应时先回错误，等它们收尾再关。
                            if !active.is_empty() || !preparing.0.is_empty() {
                                send_message(&mut ws, error_event(&lane, status, &message)).await?;
                            }
                        } else {
                            prune_idle_lane(&mut lanes, &lane, &active, &preparing.0, &queue);
                            send_message(&mut ws, error_event_with_code(&lane, status, code, &message)).await?;
                        }
                    }
                    Ok(opened) => {
                        let Opened { lane, mut response } = opened;
                        preparing.0.remove(&lane);
                        // 若重试阶段因拓展关掉冷却等原因又命中本轮已失败过的 Key，停止重试并原样回传上次上游错误。
                        if let Some(gateway) = &response.ready.gateway
                            && let Some(retry) = response.retry.as_mut()
                            && retry.tried_keys.contains(&gateway.candidate.key)
                        {
                            prune_idle_lane(&mut lanes, &lane, &active, &preparing.0, &queue);
                            if let Some(raw) = retry.fallback_error.take() {
                                send_message(&mut ws, with_stream_id(raw, &lane)).await?;
                            } else {
                                send_message(&mut ws, error_event_with_code(&lane, 429, SUBSCRIPTION_LIMIT_CODE, "可用候选均已尝试且额度受限")).await?;
                            }
                            continue;
                        }
                        if response.retry.as_ref().is_some_and(|retry| retry.remaining == 0) {
                            response.retry = None;
                        }
                        if let Some(gateway) = &response.ready.gateway
                            && gateway.plan.dispatch_policy.blocked(
                                &gateway.candidate.key,
                                &gateway.candidate.upstream_model,
                                Instant::now(),
                            ).is_some()
                        {
                            prune_idle_lane(&mut lanes, &lane, &active, &preparing.0, &queue);
                            let reason = "上游 Key 已不可用，已取消尚未提交的响应";
                            response.log.record_error("503", reason.into());
                            send_message(&mut ws, error_event(&lane, 503, reason)).await?;
                            continue;
                        }
                        let id = response.ready.connection.clone();
                        if let Some(socket) = response.ready.socket.take() {
                            connections.insert(id.clone(), start_connection(id.clone(), socket, events_tx.clone()));
                            registry.lock().unwrap_or_else(|p| p.into_inner()).connections.insert(response.ready.fingerprint.clone(), id.clone());
                        }
                        response.ready.registration.take();
                        let mut body = response.ready.body.clone();
                        let object = body.as_object_mut().context("WS 上游请求不是 JSON 对象")?;
                        object.remove("stream"); object.remove("background");
                        object.insert("type".into(), json!("response.create"));
                        if !lane.is_empty() { object.insert("stream_id".into(), json!(lane)); }
                        let Some(connection) = connections.get(&id) else {
                            prune_idle_lane(&mut lanes, &lane, &active, &preparing.0, &queue);
                            response.log.record_error("502", "WS 上游连接已关闭".into());
                            send_message(&mut ws, error_event(&lane, 502, "WS 上游连接已关闭")).await?;
                            continue;
                        };
                        // 使用非阻塞 try_send，避免主循环与上游连接任务在双向有界通道满时互相阻塞死锁。
                        match connection.sender.try_send(Message::Text(body.to_string().into())) {
                            Ok(()) => {}
                            Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
                                prune_idle_lane(&mut lanes, &lane, &active, &preparing.0, &queue);
                                response.log.record_error("429", "WS 上游发送队列已满".into());
                                send_message(&mut ws, error_event(&lane, 429, "WS 上游发送队列已满，请稍后重试")).await?;
                                continue;
                            }
                            Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                                prune_idle_lane(&mut lanes, &lane, &active, &preparing.0, &queue);
                                response.log.record_error("502", "WS 上游连接已关闭".into());
                                send_message(&mut ws, error_event(&lane, 502, "WS 上游连接已关闭")).await?;
                                continue;
                            }
                        }
                        // 入上游写队列后可能已生成；取消不再退 RPM，更不能自动重发。
                        response.reservation.submitted = true;
                        active.insert(lane, response);
                    }
                }
            },
            event = events.recv() => match event.context("WS 上游事件通道退出")? {
                UpstreamEvent::Closed(id, reason) => {
                    connections.remove(&id);
                    {
                        let mut reg = registry.lock().unwrap_or_else(|p| p.into_inner());
                        reg.connections.retain(|_, current| current != &id);
                        reg.prune_idle_locks();
                    }
                    let failed: Vec<_> = active.iter().filter(|(_, r)| r.ready.connection == id).map(|(lane, _)| lane.clone()).collect();
                    let detail = reason.request_log_detail();
                    let client_message = reason.client_message();
                    for lane in failed {
                        if let Some(mut response) = active.remove(&lane) {
                            response.log.entry.status_code = 502;
                            response.log.record_stream(Some("disconnected"), None, Some(detail.clone()));
                            finish_response(&mut ws, &lane, &mut response).await?;
                            let recorded = record_failure_effects(&mut response, 502, b"");
                            log_ws_upstream_failure(
                                &response,
                                502,
                                None,
                                recorded.as_ref(),
                                WsFailureAction::PassThrough(Some("upstream_closed")),
                            );
                        }
                        prune_idle_lane(&mut lanes, &lane, &active, &preparing.0, &queue);
                        send_message(&mut ws, error_event(&lane, 502, client_message)).await?;
                    }
                }
                UpstreamEvent::Frame(id, Message::Text(text)) => {
                    let event: Value = serde_json::from_str(&text).context("WS 上游返回无效 JSON")?;
                    let mut lane = event.get("stream_id").and_then(Value::as_str).unwrap_or("").to_string();
                    let kind = crate::protocol_proxy::sse_framing::responses_event_type(
                        event["type"].as_str().unwrap_or(""),
                        None,
                        event["response"]["status"].as_str(),
                    );
                    // 中断回执独立于响应流，不能按当前默认 lane 进入中间件或计量。
                    if matches!(kind, "response.interrupt.accepted" | "response.interrupt.failed") {
                        if let Some(ack) = connections.get_mut(&id).and_then(|c| interrupt_ack(c, event)) {
                            send_message(&mut ws, ack).await?;
                        }
                        continue;
                    }
                    let terminal = matches!(kind, "response.completed" | "response.failed" | "response.incomplete" | "error");
                    let nested_id = event.pointer("/response/id").and_then(Value::as_str).filter(|s| !s.is_empty());
                    let top_id = event["response_id"].as_str().filter(|s| !s.is_empty());
                    let response_id = nested_id.or(top_id);
                    if (terminal || kind.starts_with("response."))
                        && let Some(response_id) = response_id
                    {
                        // 先排除旧响应，再考虑尚未收到 created 的候选。命名流也可能刚被下一轮复用。
                        if nested_id.zip(top_id).is_some_and(|(a, b)| a != b)
                            || (!lane.is_empty() && active.get(&lane).is_some_and(|r|
                                r.ready.connection == id && r.response_id.as_deref().is_some_and(|known| known != response_id)))
                        {
                            continue;
                        }
                        // 有的兼容站对每次独立截断都返回同一个占位 ID。仅在默认流没有
                        // created、也没有续接关系时允许这种回执，避免永久占住活动流。
                        let standalone_truncation = kind == "response.incomplete"
                            && lane.is_empty()
                            && active.get("").is_some_and(|r| r.ready.connection == id
                                && r.response_id.is_none() && r.ready.body["previous_response_id"].is_null());
                        if registry.lock().unwrap_or_else(|p| p.into_inner()).responses
                            .get(response_id).is_some_and(|prior| prior.connection == id
                                && !(standalone_truncation && prior.standalone_truncation))
                            && !active.iter().any(|(name, r)| (lane.is_empty() || *name == lane)
                                && r.ready.connection == id && r.response_id.as_deref() == Some(response_id))
                        {
                            continue;
                        }
                    }
                    // 不带 lane 的连接级错误影响该连接上的全部活动响应。
                    if kind == "error" && event.get("stream_id").is_none()
                        && !active.get("").is_some_and(|response| response.ready.connection == id)
                    {
                        let failed: Vec<_> = active.iter().filter(|(_, r)| r.ready.connection == id).map(|(lane, _)| lane.clone()).collect();
                        let status = error_status(&event);
                        let payload = failure_payload(&event);
                        let mut ctx = FailureContext {
                            path,
                            opener: &opener,
                            registry: &registry,
                            opened_tx: &opened_tx,
                            preparing: &mut preparing.0,
                            draining,
                        };
                        for lane in failed {
                            if let Some(response) = active.remove(&lane) {
                                handle_upstream_terminal_failure(
                                    &mut ws,
                                    lane.clone(),
                                    response,
                                    status,
                                    &payload,
                                    &event,
                                    &text,
                                    false,
                                    &mut ctx,
                                )
                                .await?;
                                prune_idle_lane(&mut lanes, &lane, &active, ctx.preparing, &queue);
                            }
                        }
                        continue;
                    }
                    if lane.is_empty() && kind.starts_with("response.") {
                        let mut candidates = unlabelled_response_lanes(&active, &id, response_id);
                        if candidates.len() == 1 {
                            lane = candidates.remove(0);
                        } else if terminal {
                            if candidates.is_empty() {
                                // 全新的冲突 ID 无法归给任何活动流。
                                candidates.extend(active.iter()
                                    .filter(|(_, response)| response.ready.connection == id)
                                    .map(|(lane, _)| lane.clone()));
                            }
                            // 不能把一条无法确认归属的完成帧记给任意一个客户端，也不能让队列永久阻塞。
                            let reason = "WS 上游终态缺少 stream_id，无法确定所属响应";
                            for affected in candidates {
                                if let Some(mut response) = active.remove(&affected) {
                                    if let Some(response_id) = &response.response_id {
                                        registry.lock().unwrap_or_else(|p| p.into_inner()).responses.remove(response_id);
                                    }
                                    response.log.entry.status_code = 502;
                                    response.log.record_stream(Some(reason), None, None);
                                    finish_response(&mut ws, &affected, &mut response).await?;
                                    send_message(&mut ws, error_event(&affected, 502, reason)).await?;
                                }
                                prune_idle_lane(&mut lanes, &affected, &active, &preparing.0, &queue);
                            }
                            continue;
                        }
                    }
                    let matches_lane = active
                        .get(&lane)
                        .is_some_and(|r| r.ready.connection == id);
                    if !matches_lane {
                        // 服务端控制事件可发生在响应终态之后，保留其原始协议形状。
                        send_message(&mut ws, Message::Text(text)).await?;
                        continue;
                    }
                    let success = kind == "response.completed"
                        && event["response"]["error"].is_null()
                        && event
                            .pointer("/response/status")
                            .and_then(Value::as_str)
                            .is_none_or(|s| s == "completed");
                    // lane 级终态失败（error / response.failed）：先统一记账冷却，再决定切候选、引导续接重发完整上下文或原样透传。
                    if terminal && !success && kind != "response.incomplete" {
                        if let Some(response) = active.remove(&lane) {
                            let status = error_status(&event);
                            let payload = failure_payload(&event);
                            let mut ctx = FailureContext {
                                path,
                                opener: &opener,
                                registry: &registry,
                                opened_tx: &opened_tx,
                                preparing: &mut preparing.0,
                                draining,
                            };
                            handle_upstream_terminal_failure(
                                &mut ws,
                                lane.clone(),
                                response,
                                status,
                                &payload,
                                &event,
                                &text,
                                true,
                                &mut ctx,
                            )
                            .await?;
                            prune_idle_lane(&mut lanes, &lane, &active, ctx.preparing, &queue);
                        }
                        continue;
                    }
                    let Some(response) = active.get_mut(&lane) else {
                        continue;
                    };
                    if response.response_id.is_none()
                        && let Some(response_id) = response_id
                    {
                        // Codex 只对 response.created 给出的 ID 发中断，不能用其他事件猜测目标。
                        response.ready.can_interrupt &= kind == "response.created";
                        response.response_id = Some(response_id.into());
                        registry.lock().unwrap_or_else(|p| p.into_inner()).responses.insert(response_id.into(), Affinity {
                            connection: id.clone(), relay: response.ready.relay.clone(),
                            model: response.ready.body["model"].as_str().unwrap_or("").into(),
                            key: response.ready.gateway.as_ref().map(|gateway| gateway.candidate.key.clone()),
                            standalone_truncation: kind == "response.incomplete" && lane.is_empty()
                                && response.ready.body["previous_response_id"].is_null(),
                        });
                    }
                    if kind.ends_with(".delta") { response.log.mark_first_token_at(crate::launcher::current_time_ms()); }
                    forward_response_event(&mut ws, &lane, response, &event, terminal).await?;
                    if !terminal {
                        response.mark_event_forwarded();
                    }
                    if terminal {
                        finish_response(&mut ws, &lane, response).await?;
                        response.log.entry.status_code = 200;
                        if success {
                            response.log.record_stream(None, None, None);
                            response.log.record_final_response(response.transformer.final_response_usage());
                            if let Some(gateway) = &response.ready.gateway {
                                let candidate = &gateway.candidate;
                                let current = crate::gateway::key_pool::record_success_since(
                                    &candidate.key, &candidate.upstream_model,
                                    gateway.key_conversation.as_deref(), response.started,
                                );
                                if current && gateway.remember_route {
                                    crate::gateway::route::remember_answer(&gateway.plan, candidate);
                                }
                                crate::gateway::speed::record(&candidate.relay.id, &candidate.upstream_model, response.started.elapsed());
                            }
                        } else {
                            response.log.record_stream(Some("incomplete"), None, None);
                        }
                        active.remove(&lane);
                        prune_idle_lane(&mut lanes, &lane, &active, &preparing.0, &queue);
                    }
                }
                UpstreamEvent::Frame(_, _) => bail!("WS 上游返回非 JSON 文本事件"),
            },
        }
    }
}

#[cfg(test)]
mod retry_state_tests {
    use super::*;

    #[test]
    fn retry_state_only_retains_body_with_multiple_candidates_and_releases_on_first_event() {
        let body = json!({ "model": "gpt-5", "input": "large payload" });
        let headers = ClientHeaders::read("GET /v1/responses HTTP/1.1\r\n\r\n");

        assert!(build_initial_retry_state(None, true, 0, body.clone(), headers.clone()).is_none());
        assert!(build_initial_retry_state(None, true, 1, body.clone(), headers.clone()).is_none());
        assert!(build_initial_retry_state(None, false, 3, body.clone(), headers.clone()).is_none());

        let multi = build_initial_retry_state(None, true, 3, body.clone(), headers.clone())
            .expect("multiple candidates should retain retry state");
        assert_eq!(multi.remaining, 2);
        assert_eq!(multi.body, body);

        let capped = build_initial_retry_state(None, true, 16, body.clone(), headers.clone())
            .expect("retry budget should be capped");
        assert_eq!(capped.remaining, MAX_WS_FAILOVER_RETRIES);

        // 末次重试 remaining == 0 时释放 body，仅保留 tried_keys 与 fallback_error。
        let exhausted = RetryState {
            body: body.clone(),
            headers: headers.clone(),
            remaining: 0,
            tried_keys: HashSet::new(),
            fallback_error: Some("{\"type\":\"error\"}".into()),
        };
        let preserved =
            build_initial_retry_state(Some(exhausted), false, 2, Value::Null, headers.clone())
                .expect("final retry keeps dedup metadata");
        assert_eq!(preserved.body, Value::Null);
        assert_eq!(
            preserved.fallback_error.as_deref(),
            Some("{\"type\":\"error\"}")
        );

        let mut response = ActiveResponse {
            ready: Box::new(PreparedWebsocket {
                connection: String::new(),
                fingerprint: String::new(),
                relay: String::new(),
                body: Value::Null,
                can_interrupt: false,
                socket: None,
                registration: None,
                headers: reqwest::header::HeaderMap::new(),
                gateway: None,
                rotation: None,
                recorder: None,
                busy: None,
            }),
            log: crate::launcher::ProxyRequestLog::begin_with(
                "GET",
                "/v1/responses",
                None,
                None,
                true,
            ),
            reservation: Reservation {
                slot: None,
                submitted: true,
            },
            transformer: crate::protocol_proxy::ResponsesSseTransformer::for_request(None),
            filter: None,
            started: Instant::now(),
            response_id: None,
            forwarded_any_event: false,
            has_previous_response_id: false,
            previous_response_id: None,
            failure_class: None,
            retry: Some(multi),
        };
        assert!(response.retry.is_some());
        response.mark_event_forwarded();
        assert!(response.forwarded_any_event);
        assert!(response.retry.is_none());
    }

    #[test]
    fn registry_prune_idle_locks_removes_unreferenced_closed_fingerprints() {
        let mut reg = Registry::default();
        let active_lock = Arc::new(tokio::sync::Mutex::new(()));
        let inflight_lock = Arc::new(tokio::sync::Mutex::new(()));
        let held_ref = Arc::clone(&inflight_lock);
        let closed_lock = Arc::new(tokio::sync::Mutex::new(()));

        reg.connections.insert("fp-active".into(), "conn-1".into());
        reg.locks.insert("fp-active".into(), active_lock);
        reg.locks.insert("fp-inflight".into(), inflight_lock);
        reg.locks.insert("fp-closed".into(), closed_lock);

        reg.prune_idle_locks();
        assert!(reg.locks.contains_key("fp-active"));
        assert!(reg.locks.contains_key("fp-inflight"));
        assert!(!reg.locks.contains_key("fp-closed"));

        drop(held_ref);
        reg.connections.remove("fp-active");
        reg.prune_idle_locks();
        assert!(reg.locks.is_empty());
    }

    #[test]
    fn prune_idle_lane_releases_completed_lane_only_when_no_work_remains() {
        let mut lanes: HashSet<String> = ["lane-a".to_string(), "lane-b".to_string()]
            .into_iter()
            .collect();
        let active: HashMap<String, ActiveResponse> = HashMap::new();
        let preparing: HashMap<String, tokio::task::JoinHandle<()>> = HashMap::new();
        let mut queue = std::collections::VecDeque::new();
        queue.push_back(("lane-b".to_string(), Value::Null, 0));

        prune_idle_lane(&mut lanes, "lane-a", &active, &preparing, &queue);
        prune_idle_lane(&mut lanes, "lane-b", &active, &preparing, &queue);
        assert!(!lanes.contains("lane-a"));
        assert!(lanes.contains("lane-b"));

        queue.clear();
        prune_idle_lane(&mut lanes, "lane-b", &active, &preparing, &queue);
        assert!(lanes.is_empty());
    }
}

#[cfg(test)]
mod tests;
