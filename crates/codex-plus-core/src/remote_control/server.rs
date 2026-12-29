//! 远程控制的 HTTP / WebSocket 入口。
//!
//! 两个入口共用这里的路由：
//! - 本机回环（HTTP）：Host 只认 127.0.0.1 / localhost / [::1]（防 DNS 重绑定），主令牌与设备令牌都认；
//! - 局域网（自签 HTTPS）：Host 只认 IP 字面量、`*.local`、`*.ts.net`，只认配对过的设备令牌。
//!
//! 所有 `/api/*` 都要带令牌（`Authorization: Bearer`，WebSocket 用 `?token=`），只有配对接口例外；
//! 带 Origin 的请求必须与自身同源（防跨站请求）。网页本身（`/`）不含任何数据。
//! 设备按权限等级放行：查看 < 发消息 < 完全控制（见 `devices::Role`）。

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, bail};
use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use sha1::{Digest, Sha1};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::task::JoinSet;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::{
    Message,
    protocol::{Role as WebSocketRole, WebSocketConfig},
};

use super::devices::{self, Principal, Role};
use super::service::{RemoteService, StreamSource};

const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_BODY_BYTES: usize = 1024 * 1024;
/// 认证前最多保留这么多条连接，避免未认证的慢连接耗尽任务资源。
pub const MAX_CONNECTIONS: usize = 64;
/// 远程控制 WebSocket 的单条入站消息上限。
pub const MAX_WS_MESSAGE_BYTES: usize = 64 * 1024;
/// 上传图片 / 文件的大小上限（手机原图常见 3–10 MB，网页端会先把大图压缩）。
pub const MAX_UPLOAD_BYTES: usize = 30 * 1024 * 1024;
const PAGE: &str = include_str!("../../assets/remote-control/index.html");
const MANIFEST: &str = r##"{
    "name":"Codex++ 远程控制", "short_name":"Codex++", "id":"/", "start_url":"/", "display":"standalone",
    "background_color":"#0f1115", "theme_color":"#0f1115",
    "icons":[{"src":"/icon-192.png","sizes":"192x192","type":"image/png"},
             {"src":"/icon-512.png","sizes":"512x512","type":"image/png"}]
}"##;
/// 推送合并窗口：流式输出时状态每秒变几十次，合并后再推。
const PUSH_COALESCE: Duration = Duration::from_millis(80);
/// 推送连接每隔多久复查一次设备是否被吊销。
const REVALIDATE_EVERY: Duration = Duration::from_secs(3);
const TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const REQUEST_READ_TIMEOUT: Duration = Duration::from_secs(30);
const WS_PING_INTERVAL: Duration = Duration::from_secs(20);
const WS_IDLE_PONG_TIMEOUT: Duration = Duration::from_secs(60);

/// 入口类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    Loopback,
    Lan,
    Tunnel,
}

pub struct ServerContext {
    pub service: Arc<RemoteService>,
    /// 主令牌；局域网与隧道入口不认它，留空。
    pub token: String,
    pub port: u16,
    pub scope: Scope,
    /// 公网隧道状态（仅 `Scope::Tunnel` 用于校验当前公网 Host）。
    pub tunnel: Option<super::tunnel::State>,
}

trait Connection: AsyncRead + AsyncWrite + Unpin + Send + 'static {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send + 'static> Connection for T {}

pub async fn serve(listener: TcpListener, context: Arc<ServerContext>) {
    let mut connections = JoinSet::new();
    serve_with_connections(listener, context, &mut connections).await;
}

pub(crate) async fn serve_with_connections(listener: TcpListener, context: Arc<ServerContext>, connections: &mut JoinSet<()>) {
    loop {
        let Ok((stream, peer)) = (tokio::select! {
            result = listener.accept(), if connections.len() < MAX_CONNECTIONS => result,
            _ = connections.join_next(), if !connections.is_empty() => continue,
        }) else { continue };
        let _ = stream.set_nodelay(true);
        let context = context.clone();
        connections.spawn(async move {
            let _ = handle_connection(stream, peer, context).await;
        });
    }
}

pub async fn serve_tls(listener: TcpListener, acceptor: tokio_rustls::TlsAcceptor, context: Arc<ServerContext>) {
    let mut connections = JoinSet::new();
    serve_tls_with_connections(listener, acceptor, context, &mut connections).await;
}

pub(crate) async fn serve_tls_with_connections(
    listener: TcpListener,
    acceptor: tokio_rustls::TlsAcceptor,
    context: Arc<ServerContext>,
    connections: &mut JoinSet<()>,
) {
    loop {
        let Ok((stream, peer)) = (tokio::select! {
            result = listener.accept(), if connections.len() < MAX_CONNECTIONS => result,
            _ = connections.join_next(), if !connections.is_empty() => continue,
        }) else { continue };
        let _ = stream.set_nodelay(true);
        let context = context.clone();
        let acceptor = acceptor.clone();
        connections.spawn(async move {
            let Ok(Ok(stream)) = tokio::time::timeout(TLS_HANDSHAKE_TIMEOUT, acceptor.accept(stream)).await else { return };
            let _ = handle_connection(stream, peer, context).await;
        });
    }
}

#[derive(Debug)]
pub struct HttpRequest {
    pub method: String,
    pub path: String,
    pub query: HashMap<String, String>,
    pub headers: HashMap<String, String>,
    pub body: Vec<u8>,
    /// 请求头里声明的长度；请求体在认证通过后才读完（见 `read_body`）。
    pub content_length: usize,
}

impl HttpRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).map(String::as_str)
    }
}

/// 只读请求头（以及顺带读到的那一点请求体）。请求体等认证通过再读，免得没配对的人也能让我们收大文件。
async fn read_request<S: Connection>(stream: &mut S) -> anyhow::Result<HttpRequest> {
    tokio::time::timeout(REQUEST_READ_TIMEOUT, async {
        let mut buffer = Vec::with_capacity(2048);
        let header_end = loop {
            let mut chunk = [0u8; 2048];
            let read = stream.read(&mut chunk).await?;
            if read == 0 {
                bail!("连接已关闭");
            }
            buffer.extend_from_slice(&chunk[..read]);
            if let Some(position) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
                break position;
            }
            if buffer.len() > MAX_HEADER_BYTES {
                bail!("请求头过大");
            }
        };
        let head = String::from_utf8_lossy(&buffer[..header_end]).to_string();
        let request = parse_head(&head)?;
        let content_length = request
            .headers
            .get("content-length")
            .map(|value| value.parse::<usize>())
            .transpose()
            .context("Content-Length 无效")?
            .unwrap_or(0);
        Ok(HttpRequest { body: buffer[header_end + 4..].to_vec(), content_length, ..request })
    })
    .await
    .map_err(|_| anyhow::anyhow!("读取请求超时"))?
}

/// 读完请求体（不超过 `limit`）。
async fn read_body<S: Connection>(stream: &mut S, request: &mut HttpRequest, limit: usize) -> anyhow::Result<()> {
    let length = request.content_length;
    if length > limit {
        bail!("请求体过大（上限 {} MB）", limit / 1024 / 1024);
    }
    while request.body.len() < length {
        let mut chunk = vec![0u8; (length - request.body.len()).min(64 * 1024)];
        let read = tokio::time::timeout(REQUEST_READ_TIMEOUT, stream.read(&mut chunk))
            .await
            .map_err(|_| anyhow::anyhow!("读取请求体超时"))??;
        if read == 0 {
            bail!("请求体不完整");
        }
        request.body.extend_from_slice(&chunk[..read]);
    }
    request.body.truncate(length);
    Ok(())
}

pub fn parse_head(head: &str) -> anyhow::Result<HttpRequest> {
    let mut lines = head.split("\r\n");
    let request_line = lines.next().context("缺少请求行")?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next().context("缺少方法")?.to_string();
    let target = parts.next().context("缺少路径")?;
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let query = query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .filter_map(|pair| {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            Some((percent_decode(key)?, percent_decode(value)?))
        })
        .collect();
    let headers = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_string()))
        .collect();
    Ok(HttpRequest { method, path: path.to_string(), query, headers, body: Vec::new(), content_length: 0 })
}

fn percent_decode_lossy(text: &str) -> String {
    percent_decode(text).unwrap_or_else(|| text.to_string())
}

fn percent_decode(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'%' if index + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).ok()?;
                out.push(u8::from_str_radix(hex, 16).ok()?);
                index += 3;
            }
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8(out).ok()
}

/// 只认本机回环 Host：DNS 重绑定的网页拿到的 Host 是它自己的域名。
pub fn host_allowed(host: Option<&str>, port: u16) -> bool {
    let Some(host) = host else { return false };
    [format!("127.0.0.1:{port}"), format!("localhost:{port}"), format!("[::1]:{port}")]
        .iter()
        .any(|allowed| allowed.eq_ignore_ascii_case(host))
}

/// 局域网入口的 Host：IP 字面量、mDNS 名（`*.local`）、Tailscale MagicDNS（`*.ts.net`）。
/// 其它域名一律拒绝——指向内网地址的外部域名就是 DNS 重绑定。
pub fn lan_host_allowed(host: Option<&str>, port: u16) -> bool {
    let Some(host) = host else { return false };
    let Some(name) = host.strip_suffix(&format!(":{port}")) else { return false };
    let bare = name.trim_start_matches('[').trim_end_matches(']');
    if bare.parse::<IpAddr>().is_ok() {
        return true;
    }
    let name = name.to_ascii_lowercase();
    let valid_label = |label: &str| !label.is_empty() && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
    (name.ends_with(".local") || name.ends_with(".ts.net") || name == "localhost") && name.split('.').all(valid_label)
}

/// 公网隧道入口的 Host：只允许当前在线的隧道公网域名（忽略默认 `:443` 端口）。
pub fn tunnel_host_allowed(host: Option<&str>, expected: Option<&str>) -> bool {
    let (Some(host), Some(expected)) = (host, expected) else {
        return false;
    };
    let normalize = |value: &str| {
        let lower = value.trim().to_ascii_lowercase();
        lower.strip_suffix(":443").unwrap_or(&lower).to_string()
    };
    !expected.is_empty() && normalize(host) == normalize(expected)
}

/// 带 Origin 时必须与自身同源。
pub fn origin_allowed(origin: Option<&str>, host: &str, scheme: &str) -> bool {
    match origin {
        None => true,
        Some(origin) => origin.eq_ignore_ascii_case(&format!("{scheme}://{host}")),
    }
}

/// 常量时间比较，避免按响应时间猜令牌。
pub fn token_matches(expected: &str, provided: &str) -> bool {
    if expected.is_empty() || expected.len() != provided.len() {
        return false;
    }
    expected.bytes().zip(provided.bytes()).fold(0u8, |acc, (a, b)| acc | (a ^ b)) == 0
}

fn provided_token(request: &HttpRequest) -> Option<String> {
    if let Some(value) = request.header("authorization") {
        return value.strip_prefix("Bearer ").map(str::to_string);
    }
    request.query.get("token").cloned()
}

fn client_source(request: &HttpRequest, context: &ServerContext, peer: &SocketAddr) -> String {
    if context.scope == Scope::Tunnel {
        // OpenTunnel 将 TLS 字节直送本机，访客能自行填写任何 HTTP 代理头。
        if context.tunnel.as_ref().is_some_and(super::tunnel::State::is_opentunnel) {
            return "OpenTunnel".to_string();
        }
        if let Some(ip) = request.header("cf-connecting-ip").map(str::trim).filter(|s| !s.is_empty()) {
            return format!("Cloudflare ({ip})");
        }
        return "Cloudflare".to_string();
    }
    peer.ip().to_string()
}

/// 认出请求方：本机入口认主令牌；所有入口都认设备令牌。
fn authenticate(request: &HttpRequest, context: &ServerContext, peer: &SocketAddr) -> Option<Principal> {
    let token = provided_token(request)?;
    if context.scope == Scope::Loopback && token_matches(&context.token, &token) {
        return Some(Principal::Master);
    }
    let source = client_source(request, context, peer);
    devices::authorize_device(&token, Some(&source))
}

/// 每个接口需要的最低权限。
pub fn required_role(method: &str, segments: &[&str]) -> Role {
    match (method, segments) {
        // 浏览电脑上的文件夹：新建会话选目录用，和新建会话同一档。
        ("GET", ["fs", ..]) => Role::Message,
        // 桌面镜像能操作 Codex 的一切（设置、审批……），只给完全控制。
        ("GET" | "POST", ["mirror"] | ["threads", _, "files" | "file"] | ["jiajia", "memory"]) => Role::Full,
        ("GET", _) => Role::View,
        // 标记加加的消息已读：只读设备也能看加加。
        ("POST", ["jiajia", "read"]) => Role::View,
        (
            "POST",
            ["threads", _, "settings"]
            | ["threads", _, "requests", _]
            | ["automations"]
            | ["jiajia", "settings" | "clear" | "avatar"],
        ) => Role::Full,
        _ => Role::Message,
    }
}

async fn handle_connection<S: Connection>(mut stream: S, peer: SocketAddr, context: Arc<ServerContext>) -> anyhow::Result<()> {
    let mut request = match read_request(&mut stream).await {
        Ok(request) => request,
        Err(error) => return write_json(&mut stream, 400, &json!({ "ok": false, "error": error.to_string() })).await,
    };
    let host = request.header("host").map(str::to_string);
    let (host_ok, scheme) = match context.scope {
        Scope::Loopback => (host_allowed(host.as_deref(), context.port), "http"),
        Scope::Lan => (lan_host_allowed(host.as_deref(), context.port), "https"),
        Scope::Tunnel => {
            let expected = context.tunnel.as_ref().and_then(super::tunnel::State::allowed_host);
            (tunnel_host_allowed(host.as_deref(), expected.as_deref()), "https")
        }
    };
    if !host_ok {
        return write_json(&mut stream, 421, &json!({ "ok": false, "error": "Host 不被允许" })).await;
    }
    let host = host.unwrap_or_default();
    if request.method == "GET" && (request.path == "/" || request.path == "/index.html") {
        return write_page(&mut stream, &host).await;
    }
    if request.method == "GET" && request.path == "/manifest.webmanifest" {
        return write_body(&mut stream, 200, "application/manifest+json", MANIFEST.as_bytes()).await;
    }
    if request.method == "GET" && request.path == "/icon-192.png" {
        return write_body(&mut stream, 200, "image/png", include_bytes!("../../assets/remote-control/icon-192.png")).await;
    }
    if request.method == "GET" && request.path == "/icon-512.png" {
        return write_body(&mut stream, 200, "image/png", include_bytes!("../../../../apps/codex-plus-manager/src-tauri/icons/icon.png")).await;
    }
    if !request.path.starts_with("/api/") {
        return write_json(&mut stream, 404, &json!({ "ok": false, "error": "not found" })).await;
    }
    if !origin_allowed(request.header("origin"), &host, scheme) {
        return write_json(&mut stream, 403, &json!({ "ok": false, "error": "Origin 不被允许" })).await;
    }
    if request.method == "POST" && request.path == "/api/pair" {
        if let Err(error) = read_body(&mut stream, &mut request, MAX_BODY_BYTES).await {
            return write_json(&mut stream, 400, &json!({ "ok": false, "error": error.to_string() })).await;
        }
        let source = client_source(&request, &context, &peer);
        return pair(&mut stream, &request, &source).await;
    }
    // 加加的 MCP 进程转回来的工具调用：只认本机入口和加加专用令牌（不是主令牌，也不是设备令牌）。
    if request.method == "POST" && request.path == "/api/jiajia/tool" {
        return jiajia_tool(&mut stream, &mut request, &context).await;
    }
    let Some(principal) = authenticate(&request, &context, &peer) else {
        let error = match context.scope {
            Scope::Loopback => "令牌无效，请从 Codex++ 重新打开远程控制页面",
            Scope::Lan | Scope::Tunnel => "这台设备未配对或已被移除，请在 Codex++ 里重新扫码配对",
        };
        return write_json(&mut stream, 401, &json!({ "ok": false, "error": error })).await;
    };
    let segments: Vec<&str> = request.path.trim_start_matches("/api/").split('/').filter(|s| !s.is_empty()).collect();
    if principal.role() < required_role(&request.method, &segments) {
        return write_json(&mut stream, 403, &json!({ "ok": false, "error": "这台设备的权限不够，可在 Codex++ 的设备列表里调整" })).await;
    }
    let limit = if request.method == "POST" && segments.as_slice() == ["uploads"] { MAX_UPLOAD_BYTES } else { MAX_BODY_BYTES };
    if let Err(error) = read_body(&mut stream, &mut request, limit).await {
        return write_json(&mut stream, 400, &json!({ "ok": false, "error": error.to_string() })).await;
    }
    let segments: Vec<&str> = request.path.trim_start_matches("/api/").split('/').filter(|s| !s.is_empty()).collect();
    if let Some((status, error)) = authorization_failure(&principal, required_role(&request.method, &segments)) {
        return write_json(&mut stream, status, &json!({ "ok": false, "error": error })).await;
    }
    // 上传的图片原样回给网页显示（只认上传目录里的文件）。
    if request.method == "GET" && segments.as_slice() == ["uploads", "raw"] {
        return match super::uploads::resolve(request.query.get("path").map(String::as_str).unwrap_or_default()) {
            Ok(path) => match tokio::fs::read(&path).await {
                Ok(bytes) => write_body(&mut stream, 200, super::uploads::content_type(&path), &bytes).await,
                Err(_) => write_json(&mut stream, 404, &json!({ "ok": false, "error": "文件不存在" })).await,
            },
            Err(error) => write_json(&mut stream, 400, &json!({ "ok": false, "error": error.to_string() })).await,
        };
    }
    // 会话消息里引用的本地图片（仅放行该会话实际出现过的图片文件或上传目录图片）。
    if request.method == "GET" && matches!(segments.as_slice(), ["threads", _, "image"]) {
        let id = match valid_thread_id(segments[1]) {
            Ok(id) => id,
            Err(error) => return write_json(&mut stream, 400, &json!({ "ok": false, "error": error.to_string() })).await,
        };
        let raw_path = request.query.get("path").map(String::as_str).unwrap_or_default();
        return match context.service.resolve_thread_image(&id, raw_path).await {
            Ok(path) => match tokio::fs::read(&path).await {
                Ok(bytes) => write_body(&mut stream, 200, super::uploads::content_type(&path), &bytes).await,
                Err(_) => write_json(&mut stream, 404, &json!({ "ok": false, "error": "图片不存在" })).await,
            },
            Err(error) => write_json(&mut stream, 404, &json!({ "ok": false, "error": error.to_string() })).await,
        };
    }
    // 加加的头像图片（<img> 带不了请求头，令牌走 ?token=）。
    if request.method == "GET" && segments.as_slice() == ["jiajia", "avatar"] {
        return match context.service.jiajia().avatar_image() {
            Some((bytes, content_type)) => write_body(&mut stream, 200, content_type, &bytes).await,
            None => write_json(&mut stream, 404, &json!({ "ok": false, "error": "没有设头像图片" })).await,
        };
    }
    if let ["threads", thread_id, "stream"] = segments.as_slice() {
        if request.header("upgrade").is_some_and(|value| value.eq_ignore_ascii_case("websocket")) {
            let thread_id = valid_thread_id(thread_id)?;
            return stream_thread(stream, &request, context, principal, thread_id).await;
        }
    }
    if segments.as_slice() == ["jiajia", "stream"] && request.header("upgrade").is_some_and(|value| value.eq_ignore_ascii_case("websocket")) {
        return stream_jiajia(stream, &request, context, principal).await;
    }
    if segments.as_slice() == ["mirror"] {
        if !request.header("upgrade").is_some_and(|value| value.eq_ignore_ascii_case("websocket")) {
            return write_json(&mut stream, 400, &json!({ "ok": false, "error": "桌面镜像要用 WebSocket 连接" })).await;
        }
        let socket = upgrade_websocket(stream, &request).await?;
        let _ = crate::diagnostic_log::append_diagnostic_log("remote_control.mirror_started", json!({ "by": principal.describe() }));
        let result = super::mirror::run(socket, context.service.debug_port(), || still_authorized(&principal, Role::Full)).await;
        let _ = crate::diagnostic_log::append_diagnostic_log(
            "remote_control.mirror_stopped",
            json!({ "by": principal.describe(), "error": result.as_ref().err().map(|error| error.to_string()) }),
        );
        return Ok(());
    }
    let (status, body) = dispatch_authorized(&request, &segments, &context, &principal).await;
    write_json(&mut stream, status, &body).await
}

fn action_allowed(role: Role, method: &str, segments: &[&str], body: &[u8]) -> bool {
    if role < required_role(method, segments) { return false; }
    if role == Role::Full { return true; }
    let allowed = match (method, segments) {
        ("POST", ["threads", _, "actions"]) => "fork",
        ("POST", ["threads", _, "queue"]) => "add",
        _ => return true,
    };
    serde_json::from_slice::<Value>(body).is_ok_and(|value| value["action"] == allowed)
}

#[derive(Debug)]
struct InitialMessageFailed {
    thread_id: String,
    reason: String,
}

impl std::fmt::Display for InitialMessageFailed {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "会话已创建，首条消息未确认：{}", self.reason)
    }
}

pub(super) async fn dispatch_authorized(request: &HttpRequest, segments: &[&str], context: &ServerContext, principal: &Principal) -> (u16, Value) {
    if let Some((status, error)) = authorization_failure(principal, required_role(&request.method, segments)) {
        return (status, json!({ "ok": false, "error": error }));
    }
    let current_principal = refreshed_principal(principal);
    let principal = &current_principal;
    // 多个操作共用同一路径时，再按正文限制写权限。HTTP 和 QUIC 都必须经过这里。
    if !action_allowed(principal.role(), &request.method, segments, &request.body) {
        return (403, json!({"ok":false,"error":"此操作需要完全控制权限"}));
    }
    let (status, body) = match route(request, segments, context, principal).await {
        Ok(value) => (200, json!({ "ok": true, "data": value })),
        Err(error) => {
            let mut body = json!({ "ok": false, "error": error.to_string() });
            if let Some(created) = error.downcast_ref::<InitialMessageFailed>() {
                let outcome = if error.is::<super::sidecar::RpcFailure>() { "rejected" } else { "unknown" };
                body["data"] = json!({ "threadId": created.thread_id, "firstMessage": outcome });
            }
            (400, body)
        }
    };
    if request.method == "POST" {
        let _ = crate::diagnostic_log::append_diagnostic_log(
            "remote_control.action",
            json!({ "path": request.path, "ok": status == 200, "error": body.get("error"), "by": principal.describe() }),
        );
    }
    (status, body)
}

/// 用配对码领取设备令牌。
async fn pair<S: Connection>(stream: &mut S, request: &HttpRequest, source: &str) -> anyhow::Result<()> {
    let (status, body) = pair_device(request, source);
    write_json(stream, status, &body).await
}

pub(super) fn pair_device(request: &HttpRequest, source: &str) -> (u16, Value) {
    let body = json_body(request).unwrap_or_else(|_| json!({}));
    let code = body.get("code").and_then(Value::as_str).unwrap_or_default();
    let name = body.get("name").and_then(Value::as_str).unwrap_or_default();
    let result = devices::redeem(code, name);
    let _ = crate::diagnostic_log::append_diagnostic_log(
        "remote_control.pair",
        json!({
            "ok": result.is_ok(),
            "from": source,
            "device": result.as_ref().ok().map(|(device, _)| device.id.clone()),
            "error": result.as_ref().err().map(|error| error.to_string()),
        }),
    );
    match result {
        Ok((device, token)) => (200, json!({ "ok": true, "data": { "token": token, "device": device.public() } })),
        Err(error) => (400, json!({ "ok": false, "error": error.to_string() })),
    }
}

/// 加加的工具调用（MCP 进程转回来的）。
async fn jiajia_tool<S: Connection>(stream: &mut S, request: &mut HttpRequest, context: &ServerContext) -> anyhow::Result<()> {
    let jiajia = context.service.jiajia();
    let authorized = context.scope == Scope::Loopback && provided_token(request).is_some_and(|token| token_matches(jiajia.tool_token(), &token));
    if !authorized {
        return write_json(stream, 401, &json!({ "ok": false, "error": "令牌无效" })).await;
    }
    if let Err(error) = read_body(stream, request, MAX_BODY_BYTES).await {
        return write_json(stream, 400, &json!({ "ok": false, "error": error.to_string() })).await;
    }
    let body = json_body(request).unwrap_or_else(|_| json!({}));
    let name = body.get("name").and_then(Value::as_str).unwrap_or_default().to_string();
    let arguments = body.get("arguments").cloned().unwrap_or_else(|| json!({}));
    let result = jiajia.call_tool(&name, &arguments).await;
    let _ = crate::diagnostic_log::append_diagnostic_log(
        "remote_control.jiajia_tool",
        json!({ "tool": name, "ok": result.is_ok(), "error": result.as_ref().err().map(|error| format!("{error:#}")) }),
    );
    match result {
        Ok(text) => write_json(stream, 200, &json!({ "ok": true, "data": { "text": text } })).await,
        Err(error) => write_json(stream, 200, &json!({ "ok": false, "error": format!("{error:#}") })).await,
    }
}

/// 设备名（加加的聊天记录里标「谁发的」）。
fn principal_name(principal: &Principal) -> Option<String> {
    match principal {
        Principal::Master => Some("本机浏览器".into()),
        Principal::Device { name, .. } => Some(name.clone()),
    }
}

pub(super) fn valid_thread_id(text: &str) -> anyhow::Result<String> {
    Ok(uuid::Uuid::parse_str(text).context("会话 ID 无效")?.to_string())
}

fn json_body(request: &HttpRequest) -> anyhow::Result<Value> {
    if request.body.is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_slice(&request.body).context("请求体不是 JSON")
}

fn text_field(body: &Value, key: &str) -> anyhow::Result<String> {
    let text = body.get(key).and_then(Value::as_str).unwrap_or_default().trim().to_string();
    if text.is_empty() {
        bail!("缺少 {key}");
    }
    Ok(text)
}

async fn route(request: &HttpRequest, segments: &[&str], context: &ServerContext, principal: &Principal) -> anyhow::Result<Value> {
    let service = &context.service;
    match (request.method.as_str(), segments) {
        ("GET", ["me"]) => {
            let mut me = principal.describe();
            me["host"] = json!(super::host_display_name());
            me["connection"] = json!(match context.scope {
                Scope::Loopback => "loopback",
                Scope::Lan => {
                    let host = request.header("host").unwrap_or_default().to_ascii_lowercase();
                    let name = host.split(':').next().unwrap_or_default();
                    if name.ends_with(".ts.net") || name.parse::<IpAddr>().is_ok_and(|ip| super::tls::is_tailscale(&ip)) {
                        "tailscale"
                    } else {
                        "lan"
                    }
                }
                Scope::Tunnel if context.tunnel.as_ref().is_some_and(super::tunnel::State::is_opentunnel) => "opentunnel",
                Scope::Tunnel => "cloudflare",
            });
            Ok(me)
        }
        ("GET", ["status"]) => Ok(service.status().await),
        ("GET", ["changes"]) => {
            // 手机可延长空闲长轮询；有事件仍立即返回，旧客户端保持原来的超时。
            let idle = request.query.get("idle").is_some_and(|v| v == "1");
            let mut changes = service.changes.wait(service, request.query.get("since").map(String::as_str), idle).await;
            // 认证快照来自长轮询开始时，唤醒后重新读取这台设备的权限。
            if let Principal::Device { id, .. } = principal {
                changes["viewerRole"] = json!(devices::current_role(id));
            }
            Ok(changes)
        }
        ("GET", ["automations"]) => service.automations_list().await,
        ("POST", ["automations"]) => service.automations_mutate(&json_body(request)?).await,
        ("GET", ["fs", "dirs"]) => service.folders(request.query.get("path").map(String::as_str)).await,
        ("GET", ["threads", id, kind @ ("file" | "files")]) => {
            service.project_files(&valid_thread_id(id)?, request.query.get("path").map_or("", String::as_str), *kind == "file").await
        }
        ("GET", ["threads", id, "queue"]) => service.queue_operation(&valid_thread_id(id)?, None).await,
        ("POST", ["threads", id, "queue"]) => service.queue_operation(&valid_thread_id(id)?, Some(&json_body(request)?)).await,
        ("POST", ["threads", id, "actions"]) => service.thread_action(&valid_thread_id(id)?, &json_body(request)?).await,
        ("POST", ["threads", id, "read-state"]) => service.set_read_state(&valid_thread_id(id)?, &json_body(request)?).await,
        ("POST", ["uploads"]) => {
            let name = request.header("x-file-name").map(percent_decode_lossy).unwrap_or_default();
            super::uploads::save(&name, request.header("content-type").unwrap_or_default(), &request.body)
        }
        ("GET", ["threads"]) => {
            let cursor = request.query.get("cursor").map(String::as_str);
            let query = request.query.get("query").map_or("", String::as_str);
            let archived = matches!(request.query.get("archived").map(String::as_str), Some("true" | "1"));
            if request.query.get("index").is_some_and(|v| v == "1") {
                service.mobile_threads(principal, cursor, query, archived, request.query.get("version").map(String::as_str)).await
            } else {
                service.find_threads(cursor, query, archived).await
            }
        },
        ("POST", ["threads"]) => {
            let body = json_body(request)?;
            let cwd = text_field(&body, "cwd")?;
            let explicit_name = body
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty());
            let text = body.get("text").and_then(Value::as_str).unwrap_or_default().trim().to_string();
            let attachments = super::uploads::attachments_from(&body)?;
            let thread_id = service
                .create_thread_with_options(&cwd, explicit_name, &text, &attachments)
                .await?;
            if !text.is_empty() || !attachments.is_empty() {
                if let Err(error) = service.send_with(&thread_id, &text, &attachments).await {
                    let reason = error.to_string();
                    return Err(error.context(InitialMessageFailed { thread_id, reason }));
                }
            }
            Ok(json!({ "threadId": thread_id }))
        }
        ("GET", ["threads", id]) => {
            let mut view = service.thread_view(&valid_thread_id(id)?).await?;
            if request.query.get("viewer").is_some_and(|v| v == "1") {
                view["viewerRole"] = json!(principal.role().as_str());
            }
            if request.query.get("sync").is_some_and(|s| s == "1") && view["live"] == true {
                view["prefix"] = json!(super::sync::prefix_id(&view));
            }
            Ok(view)
        }
        ("GET", ["threads", id, "earlier"]) => {
            let before = request.query.get("before").filter(|s| !s.is_empty()).context("缺少历史锚点")?;
            service.earlier_turns(&valid_thread_id(id)?, before, request.query.get("cursor").map(String::as_str)).await
        }
        ("POST", ["threads", id, "open"]) => service.open_desktop_view(&valid_thread_id(id)?).await,
        ("POST", ["threads", id, "messages"]) => {
            let body = json_body(request)?;
            let text = body.get("text").and_then(Value::as_str).unwrap_or_default().trim().to_string();
            let attachments = super::uploads::attachments_from(&body)?;
            if text.is_empty() && attachments.is_empty() {
                bail!("缺少 text");
            }
            service.send_with(&valid_thread_id(id)?, &text, &attachments).await
        }
        ("POST", ["threads", id, "interrupt"]) => service.interrupt(&valid_thread_id(id)?).await,
        ("GET", ["threads", id, "options"]) => service.options(&valid_thread_id(id)?).await,
        ("POST", ["threads", id, "settings"]) => service.update_settings(&valid_thread_id(id)?, &json_body(request)?).await,
        ("POST", ["threads", id, "requests", request_id]) => {
            let request_id: Value = serde_json::from_str(request_id).unwrap_or_else(|_| json!(request_id));
            service.respond(&valid_thread_id(id)?, &request_id, &json_body(request)?).await
        }
        // ---------- 加加 ----------
        ("GET", ["jiajia"]) if request.query.get("summary").is_some_and(|v| v == "1") => {
            Ok(json!({ "summary": service.jiajia().summary() }))
        }
        ("GET", ["jiajia"]) => Ok(service.jiajia().state()),
        ("GET", ["jiajia", "messages"]) => {
            let before = request.query.get("before").and_then(|value| value.parse::<u64>().ok());
            Ok(json!({ "messages": service.jiajia().page_before(before, 60) }))
        }
        ("GET", ["jiajia", "models"]) => Ok(json!({ "models": service.models().await? })),
        ("GET", ["jiajia", "memory"]) => Ok(service.jiajia().memory()),
        ("POST", ["jiajia", "messages"]) => {
            let body = json_body(request)?;
            let text = text_field(&body, "text")?;
            let origin = match principal {
                Principal::Master => super::jiajia::SenderOrigin::Local,
                Principal::Device { .. } => super::jiajia::SenderOrigin::Device,
            };
            service.jiajia().send_from(&text, principal_name(principal), principal.role(), origin).await
        }
        ("POST", ["jiajia", "interrupt"]) => service.jiajia().interrupt().await,
        ("POST", ["jiajia", "settings"]) => service.jiajia().update_settings(&json_body(request)?).await,
        // 头像图片：请求体就是图片本身（网页先缩成 256×256）。
        ("POST", ["jiajia", "avatar"]) => service.jiajia().set_avatar_image(&request.body),
        ("POST", ["jiajia", "read"]) => {
            let upto = json_body(request)?.get("upto").and_then(Value::as_u64).unwrap_or(0);
            let jiajia = service.jiajia();
            jiajia.mark_read(upto);
            Ok(jiajia.summary())
        }
        ("POST", ["jiajia", "clear"]) => service.jiajia().clear_chat().await,
        ("POST", ["jiajia", "memory"]) => service.jiajia().set_memory(&json_body(request)?).await,
        _ => bail!("不支持的接口：{} {}", request.method, request.path),
    }
}

pub fn websocket_accept(key: &str) -> String {
    let mut hasher = Sha1::new();
    hasher.update(key.as_bytes());
    hasher.update(b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
    base64::engine::general_purpose::STANDARD.encode(hasher.finalize())
}

pub(super) fn still_authorized(principal: &Principal, min_role: Role) -> bool {
    match principal {
        Principal::Master => true,
        Principal::Device { id, .. } => devices::device_has_role(id, min_role),
    }
}

fn authorization_failure(principal: &Principal, min_role: Role) -> Option<(u16, &'static str)> {
    if still_authorized(principal, min_role) {
        return None;
    }
    let revoked = match principal {
        Principal::Master => false,
        Principal::Device { id, .. } => !devices::device_exists(id),
    };
    Some(if revoked {
        (401, "这台设备已被移除，请重新扫码配对")
    } else {
        (403, "这台设备的权限已改变，无法执行此操作")
    })
}

fn refreshed_principal(principal: &Principal) -> Principal {
    match principal {
        Principal::Master => Principal::Master,
        Principal::Device { id, name, .. } => {
            let role = [Role::Full, Role::Message, Role::View]
                .into_iter()
                .find(|role| devices::device_has_role(id, *role))
                .unwrap_or(Role::View);
            Principal::Device { id: id.clone(), name: name.clone(), role }
        }
    }
}

fn websocket_config() -> WebSocketConfig {
    WebSocketConfig::default()
        .max_message_size(Some(MAX_WS_MESSAGE_BYTES))
        .max_frame_size(Some(MAX_WS_MESSAGE_BYTES))
}

/// 手写的 WebSocket 握手（请求头已经读过了，不能再交给 tungstenite 的 accept）。
async fn upgrade_websocket<S: Connection>(mut stream: S, request: &HttpRequest) -> anyhow::Result<WebSocketStream<S>> {
    let key = request.header("sec-websocket-key").context("缺少 Sec-WebSocket-Key")?;
    let handshake = format!(
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n",
        websocket_accept(key)
    );
    stream.write_all(handshake.as_bytes()).await?;
    Ok(WebSocketStream::from_raw_socket(stream, WebSocketRole::Server, Some(websocket_config())).await)
}

async fn stream_thread<S: Connection>(
    stream: S,
    request: &HttpRequest,
    context: Arc<ServerContext>,
    principal: Principal,
    thread_id: String,
) -> anyhow::Result<()> {
    let socket = upgrade_websocket(stream, request).await?;
    let (output, input) = socket.split();
    stream_updates(output, input, request, context, principal, thread_id, true).await
}

/// WebSocket 与手机 QUIC 流共享快照、增量、确认、撤权和背压逻辑。
pub(super) async fn stream_updates<S, R, E>(
    mut socket: S,
    mut input: R,
    request: &HttpRequest,
    context: Arc<ServerContext>,
    principal: Principal,
    thread_id: String,
    ws_keepalive: bool,
) -> anyhow::Result<()>
where
    S: futures_util::Sink<Message, Error = E> + Unpin,
    R: futures_util::Stream<Item = Result<Message, E>> + Unpin,
    E: std::error::Error + Send + Sync + 'static,
{
    let send = |value: Value| Message::Text(value.to_string().into());
    if !still_authorized(&principal, Role::View) {
        let _ = socket.send(send(json!({ "type": "revoked", "reason": "这台设备已被移除" }))).await;
        let _ = socket.close().await;
        return Ok(());
    }
    // 新版宿主管理器、旧版桌面跟随与后台执行共用同一条增量协议。
    let source = match context.service.stream_source(&thread_id).await {
        Ok(source) => source,
        Err(error) => {
            let _ = socket.send(send(json!({ "type": "error", "error": error.to_string() }))).await;
            return Ok(());
        }
    };
    let (mut updates, alive_reason) = match &source {
        StreamSource::Native(stream) => (stream.subscribe(), "桌面连接已变化"),
        StreamSource::Desktop(follower) => (follower.subscribe(), "桌面不再持有这个会话"),
        StreamSource::Background(session) => (session.subscribe(), "后台会话连接已变化"),
    };
    let current_view = || async {
        match &source {
            StreamSource::Native(stream) => stream.snapshot(),
            StreamSource::Desktop(follower) => follower.is_alive().then(|| follower.view()),
            StreamSource::Background(session) => match session.is_alive() {
                true => Some(session.view().await),
                false => None,
            },
        }
    };
    let mut sync = request.query.get("sync").is_some_and(|s| s == "1").then(super::sync::ViewStream::default);
    let frame = |sync: &mut Option<super::sync::ViewStream>, view: Value| {
        context.service.register_thread_images(&thread_id, &view);
        match sync {
            Some(session) if request.query.contains_key("resume") => send(session.resumable_frame(
                view,
                request.query.get("have").map(String::as_str),
                &request.query["resume"],
                request.query.get("lastSeq").map(String::as_str),
            )),
            Some(session) => send(session.frame(view, request.query.get("have").map(String::as_str))),
            None => send(json!({ "type": "view", "view": view })),
        }
    };
    match current_view().await {
        Some(view) => socket.send(frame(&mut sync, view)).await?,
        None => {
            socket.send(send(json!({ "type": "closed", "reason": alive_reason, "reconnect": true }))).await?;
            return Ok(());
        }
    }
    let mut revalidate = tokio::time::interval(REVALIDATE_EVERY);
    let mut ping_interval = tokio::time::interval_at(tokio::time::Instant::now() + WS_PING_INTERVAL, WS_PING_INTERVAL);
    let mut last_activity = tokio::time::Instant::now();
    loop {
        tokio::select! {
            changed = updates.changed(), if sync.as_ref().is_none_or(|s| s.ready()) => {
                if changed.is_err() {
                    break;
                }
                tokio::time::sleep(PUSH_COALESCE).await;
                updates.borrow_and_update();
                if !still_authorized(&principal, Role::View) {
                    let _ = socket.send(send(json!({ "type": "revoked", "reason": "这台设备已被移除" }))).await;
                    break;
                }
                match current_view().await {
                    Some(view) => socket.send(frame(&mut sync, view)).await?,
                    None => {
                        // reconnect：网页重新连一次，就会接到新的来源（例如转到桌面后的跟随）。
                        let _ = socket.send(send(json!({ "type": "closed", "reason": alive_reason, "reconnect": true }))).await;
                        break;
                    }
                }
            }
            _ = revalidate.tick() => {
                if !still_authorized(&principal, Role::View) {
                    let _ = socket.send(send(json!({ "type": "revoked", "reason": "这台设备已被移除" }))).await;
                    break;
                }
                // ACK 在途时会暂停消费更新，仍需及时通知旧后台来源失效。
                if matches!(&source, StreamSource::Background(session) if !session.is_alive()) {
                    let _ = socket.send(send(json!({ "type": "closed", "reason": alive_reason, "reconnect": true }))).await;
                    break;
                }
                if sync.as_ref().is_some_and(|s| s.stalled()) {
                    break;
                }
            }
            _ = ping_interval.tick(), if ws_keepalive => {
                if last_activity.elapsed() >= WS_IDLE_PONG_TIMEOUT {
                    break;
                }
                if socket.send(Message::Ping(Default::default())).await.is_err() {
                    break;
                }
            }
            incoming = input.next() => {
                match incoming {
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                    Some(Ok(Message::Pong(_))) => {
                        last_activity = tokio::time::Instant::now();
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        last_activity = tokio::time::Instant::now();
                        if ws_keepalive && socket.send(Message::Pong(payload)).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Text(text))) => {
                        last_activity = tokio::time::Instant::now();
                        if sync.is_some() && text.len() < 80 {
                            if text == "ping" {
                                socket.send(send(json!({"type":"pong"}))).await?;
                            } else if let Ok(value) = serde_json::from_str::<Value>(&text) {
                                if let (Some(s), Some(seq)) = (&mut sync, value["ack"].as_u64()) {
                                    s.ack(seq);
                                }
                            }
                        }
                    }
                    Some(Ok(Message::Binary(_))) => {
                        last_activity = tokio::time::Instant::now();
                    }
                    _ => {}
                }
            }
        }
    }
    let _ = SinkExt::close(&mut socket).await;
    Ok(())
}

/// 加加的推送：连上先给完整状态，之后每次变化推摘要和新增 / 改动的聊天记录。
async fn stream_jiajia<S: Connection>(stream: S, request: &HttpRequest, context: Arc<ServerContext>, principal: Principal) -> anyhow::Result<()> {
    if !still_authorized(&principal, Role::View) {
        return Ok(());
    }
    let socket = upgrade_websocket(stream, request).await?;
    let (output, input) = socket.split();
    stream_jiajia_channel(output, input, context, principal, true).await
}

/// WebSocket 与手机 QUIC 流共用的加加实时推送。
pub(super) async fn stream_jiajia_channel<O, I, E>(
    mut output: O,
    mut input: I,
    context: Arc<ServerContext>,
    principal: Principal,
    ws_keepalive: bool,
) -> anyhow::Result<()>
where
    O: futures_util::Sink<Message> + Unpin,
    I: futures_util::Stream<Item = Result<Message, E>> + Unpin,
{
    let send = |value: Value| Message::Text(value.to_string().into());
    if !still_authorized(&principal, Role::View) {
        let _ = output.send(send(json!({ "type": "revoked", "reason": "这台设备已被移除" }))).await;
        let _ = output.close().await;
        return Ok(());
    }
    let jiajia = context.service.jiajia();
    let mut updates = jiajia.subscribe();
    let state = jiajia.state();
    let mut last_rev = state.pointer("/summary/rev").and_then(Value::as_u64).unwrap_or(0);
    if output.send(send(json!({ "type": "state", "state": state }))).await.is_err() {
        return Ok(());
    }
    let mut revalidate = tokio::time::interval(REVALIDATE_EVERY);
    let mut ping_interval = tokio::time::interval_at(tokio::time::Instant::now() + WS_PING_INTERVAL, WS_PING_INTERVAL);
    let mut last_activity = tokio::time::Instant::now();
    loop {
        tokio::select! {
            changed = updates.changed() => {
                if changed.is_err() {
                    break;
                }
                tokio::time::sleep(PUSH_COALESCE).await;
                updates.borrow_and_update();
                if !still_authorized(&principal, Role::View) {
                    let _ = output.send(send(json!({ "type": "revoked", "reason": "这台设备已被移除" }))).await;
                    break;
                }
                let messages = jiajia.changed_since(last_rev);
                // 以发出去的记录为准推进：摘要和增量分两次取，中间新增的那条下次还会发。
                last_rev = messages.iter().map(|message| message.rev).max().unwrap_or(last_rev);
                let summary = jiajia.summary();
                if output.send(send(json!({ "type": "update", "summary": summary, "messages": messages }))).await.is_err() {
                    break;
                }
            }
            _ = revalidate.tick() => {
                if !still_authorized(&principal, Role::View) {
                    let _ = output.send(send(json!({ "type": "revoked", "reason": "这台设备已被移除" }))).await;
                    break;
                }
            }
            _ = ping_interval.tick(), if ws_keepalive => {
                if last_activity.elapsed() >= WS_IDLE_PONG_TIMEOUT {
                    break;
                }
                if output.send(Message::Ping(Default::default())).await.is_err() {
                    break;
                }
            }
            incoming = input.next() => {
                match incoming {
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                    Some(Ok(Message::Pong(_))) => {
                        last_activity = tokio::time::Instant::now();
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        last_activity = tokio::time::Instant::now();
                        if ws_keepalive && output.send(Message::Pong(payload)).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Text(_))) | Some(Ok(Message::Binary(_))) => {
                        last_activity = tokio::time::Instant::now();
                    }
                    _ => {}
                }
            }
        }
    }
    let _ = output.close().await;
    Ok(())
}

fn status_text(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        421 => "Misdirected Request",
        _ => "Error",
    }
}

async fn write_body<S: Connection>(stream: &mut S, status: u16, content_type: &str, body: &[u8]) -> anyhow::Result<()> {
    let head = format!(
        "HTTP/1.1 {status} {}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nX-Content-Type-Options: nosniff\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        status_text(status),
        body.len()
    );
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(body).await?;
    stream.shutdown().await?;
    Ok(())
}

async fn write_json<S: Connection>(stream: &mut S, status: u16, body: &Value) -> anyhow::Result<()> {
    write_body(stream, status, "application/json; charset=utf-8", &serde_json::to_vec(body)?).await
}

async fn write_page<S: Connection>(stream: &mut S, host: &str) -> anyhow::Result<()> {
    let csp = format!(
        "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; img-src 'self' data: blob:; manifest-src 'self'; connect-src 'self' ws://{host} wss://{host}; base-uri 'none'; form-action 'none'; frame-ancestors 'none'"
    );
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nContent-Security-Policy: {csp}\r\nReferrer-Policy: no-referrer\r\nX-Frame-Options: DENY\r\nConnection: close\r\n\r\n",
        PAGE.len()
    );
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(PAGE.as_bytes()).await?;
    stream.shutdown().await?;
    Ok(())
}
