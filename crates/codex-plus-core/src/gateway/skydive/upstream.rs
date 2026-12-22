//! 每次只发一次建连请求。错误不透传 URL、请求头、SDP、任务正文或上游返回的调试文本。
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use reqwest::{Method, Response, StatusCode, header::HeaderMap};
use serde_json::{Value, json};
use tokio::time::timeout;
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{
        Message,
        handshake::{client::generate_key, derive_accept_key},
        protocol::{Role, WebSocketConfig},
    },
};

use super::{
    Binding, Error, Result,
    protocol::{self, BAD_ANSWER, MAX_BODY, Protocol},
    provider::Upstream,
};

const NETWORK: Error = Error(502, "relay_unreachable");
const CONTROL: Error = Error(502, "control_failed");
const CONTROL_TTL: Duration = Duration::from_secs(3600);
type Control = WebSocketStream<reqwest::Upgraded>;

/// 上游信令成功响应：除规范化后的 JSON 应答外，仅白名单携带官方缓存过期与限流响应头。
#[derive(Debug, Clone)]
pub(super) struct SignalResponse {
    pub body: Value,
    pub cache_expires_at: Option<String>,
    pub retry_after: Option<String>,
}

/// 上游信令失败结果：保留状态码与错误码，以及上游 429/503 等可能返回的 `Retry-After`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SignalError {
    pub error: Error,
    pub retry_after: Option<String>,
}

impl From<Error> for SignalError {
    fn from(error: Error) -> Self {
        Self {
            error,
            retry_after: None,
        }
    }
}

fn sanitized_header(headers: &HeaderMap, name: &str) -> Option<String> {
    let value = headers.get(name)?.to_str().ok()?.trim();
    if value.is_empty()
        || value.len() > 128
        || value.bytes().any(|b| b < 0x20 || b == 0x7F)
    {
        return None;
    }
    Some(value.to_owned())
}

fn classify_reqwest_error(err: &reqwest::Error) -> &'static str {
    if err.is_timeout() {
        "timeout"
    } else if err.is_connect() {
        "connect"
    } else if err.is_request() {
        "request"
    } else if err.is_body() {
        "body"
    } else if err.is_decode() {
        "decode"
    } else {
        "other"
    }
}

fn rejected(status: StatusCode) -> Error {
    match status.as_u16() {
        401 => Error(401, "relay_unauthorized"),
        403 => Error(403, "relay_forbidden"),
        404 | 405 => Error(404, "relay_unsupported"),
        429 => Error(429, "relay_rate_limited"),
        400 | 413 | 415 | 422 => Error(422, "relay_rejected_offer"),
        _ if status.is_redirection() => Error(502, "redirect_blocked"),
        _ => Error(502, "relay_failed"),
    }
}

async fn bounded_body(mut response: Response) -> Result<Vec<u8>> {
    if response.content_length().is_some_and(|n| n > MAX_BODY as u64) {
        return Err(BAD_ANSWER);
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| NETWORK)? {
        if chunk.len() > MAX_BODY - body.len() {
            return Err(BAD_ANSWER);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

pub(super) async fn signal(
    binding: &Arc<Binding>,
    upstream: Upstream,
    (content_type, body): (String, Vec<u8>),
    forward_dcid_zero: bool,
) -> std::result::Result<SignalResponse, SignalError> {
    let started = Instant::now();
    let protocol = binding.info.protocol;
    let raw = protocol == Protocol::RawRoute;
    let signal_path = upstream.signal_path;
    let mut request = upstream.request(Method::POST, signal_path);
    if !raw && (protocol == Protocol::SkyBridge || forward_dcid_zero) {
        request = request.query(&[("dcid", "0")]);
    }
    let response = request
        .header("content-type", content_type)
        .header("accept", if raw { "application/sdp" } else { "application/json" })
        .body(body)
        .send()
        .await
        .map_err(|err| {
            let _ = crate::diagnostic_log::append_diagnostic_log(
                "skydive.upstream.network_error",
                json!({
                    "protocol": protocol,
                    "path": signal_path,
                    "error_kind": classify_reqwest_error(&err),
                    "elapsed_ms": started.elapsed().as_millis() as u64,
                }),
            );
            SignalError::from(NETWORK)
        })?;
    let status = response.status();
    let retry_after = sanitized_header(response.headers(), "retry-after");
    if !status.is_success() {
        let mapped = rejected(status);
        let _ = crate::diagnostic_log::append_diagnostic_log(
            "skydive.upstream.rejected",
            json!({
                "protocol": protocol,
                "path": signal_path,
                "upstream_status": status.as_u16(),
                "error_code": mapped.1,
                "has_retry_after": retry_after.is_some(),
                "elapsed_ms": started.elapsed().as_millis() as u64,
            }),
        );
        return Err(SignalError {
            error: mapped,
            retry_after,
        });
    }
    let cache_expires_at = sanitized_header(response.headers(), "openai-cache-expires-at");
    if !raw {
        let raw_bytes = bounded_body(response).await.map_err(|err| {
            let _ = crate::diagnostic_log::append_diagnostic_log(
                "skydive.upstream.bad_answer",
                json!({
                    "protocol": protocol,
                    "path": signal_path,
                    "upstream_status": status.as_u16(),
                    "stage": "read_body",
                    "error_code": err.1,
                    "elapsed_ms": started.elapsed().as_millis() as u64,
                }),
            );
            SignalError::from(err)
        })?;
        let answer = protocol::answer(&raw_bytes, protocol, None).map_err(|err| {
            let _ = crate::diagnostic_log::append_diagnostic_log(
                "skydive.upstream.bad_answer",
                json!({
                    "protocol": protocol,
                    "path": signal_path,
                    "upstream_status": status.as_u16(),
                    "stage": "parse_answer",
                    "error_code": err.1,
                    "elapsed_ms": started.elapsed().as_millis() as u64,
                }),
            );
            SignalError::from(err)
        })?;
        let _ = crate::diagnostic_log::append_diagnostic_log(
            "skydive.upstream.answered",
            json!({
                "protocol": protocol,
                "path": signal_path,
                "upstream_status": status.as_u16(),
                "has_cache_expires_at": cache_expires_at.is_some(),
                "elapsed_ms": started.elapsed().as_millis() as u64,
            }),
        );
        return Ok(SignalResponse {
            body: answer,
            cache_expires_at,
            retry_after,
        });
    }

    let location = response
        .headers()
        .get("location")
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| {
            let _ = crate::diagnostic_log::append_diagnostic_log(
                "skydive.upstream.bad_answer",
                json!({
                    "protocol": protocol,
                    "path": signal_path,
                    "upstream_status": status.as_u16(),
                    "stage": "missing_location",
                    "error_code": BAD_ANSWER.1,
                    "elapsed_ms": started.elapsed().as_millis() as u64,
                }),
            );
            SignalError::from(BAD_ANSWER)
        })?;
    let lease = Lease {
        id: protocol::call_id(location)
            .map_err(|err| {
                let _ = crate::diagnostic_log::append_diagnostic_log(
                    "skydive.upstream.bad_answer",
                    json!({
                        "protocol": protocol,
                        "path": signal_path,
                        "upstream_status": status.as_u16(),
                        "stage": "parse_location",
                        "error_code": err.1,
                        "elapsed_ms": started.elapsed().as_millis() as u64,
                    }),
                );
                SignalError::from(err)
            })?
            .to_owned(),
        upstream: Some(upstream),
        release: Some(binding.stop.subscribe()),
    };
    let raw_bytes = bounded_body(response).await.map_err(SignalError::from)?;
    let answer = protocol::answer(&raw_bytes, protocol, Some(&lease.id)).map_err(|err| {
        let _ = crate::diagnostic_log::append_diagnostic_log(
            "skydive.upstream.bad_answer",
            json!({
                "protocol": protocol,
                "path": signal_path,
                "upstream_status": status.as_u16(),
                "stage": "parse_sdp",
                "error_code": err.1,
                "elapsed_ms": started.elapsed().as_millis() as u64,
            }),
        );
        SignalError::from(err)
    })?;
    let socket = lease.connect().await.map_err(SignalError::from)?;
    binding.maintain(lease, socket).map_err(SignalError::from)?;
    let _ = crate::diagnostic_log::append_diagnostic_log(
        "skydive.upstream.answered",
        json!({
            "protocol": protocol,
            "path": signal_path,
            "upstream_status": status.as_u16(),
            "has_cache_expires_at": cache_expires_at.is_some(),
            "elapsed_ms": started.elapsed().as_millis() as u64,
        }),
    );
    Ok(SignalResponse {
        body: answer,
        cache_expires_at,
        retry_after,
    })
}

// 获取 Location 后即持有租约。包括解析失败、超时、撤销等提前返回路径都要通知中转释放。
struct Lease {
    id: String,
    upstream: Option<Upstream>,
    // 保持订阅直到挂断请求结束，正常退出时 helper 会短暂等候。
    release: Option<tokio::sync::watch::Receiver<bool>>,
}

impl Drop for Lease {
    fn drop(&mut self) {
        let Some(upstream) = self.upstream.take() else { return };
        let path = format!("/v1/realtime/calls/{}/hangup", self.id);
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let release = self.release.take();
            runtime.spawn(async move {
                let _ = upstream
                    .request(Method::POST, &path)
                    .timeout(Duration::from_secs(5))
                    .send()
                    .await;
                drop(release);
            });
        }
    }
}

impl Lease {
    // 同一 reqwest client 做 HTTP/1.1 升级，保留供应商代理/证书策略，不另走直连。
    async fn connect(&self) -> Result<Control> {
        let started = Instant::now();
        let key = generate_key();
        let response = self.upstream.as_ref().ok_or(CONTROL)?
            .request(Method::GET, "/v1/realtime")
            .query(&[("call_id", &self.id)])
            .version(reqwest::Version::HTTP_11)
            .header("connection", "Upgrade")
            .header("upgrade", "websocket")
            .header("sec-websocket-version", "13")
            .header("sec-websocket-key", &key)
            .send()
            .await
            .map_err(|err| {
                let _ = crate::diagnostic_log::append_diagnostic_log(
                    "skydive.rawroute.control_error",
                    json!({
                        "stage": "connect",
                        "error_kind": classify_reqwest_error(&err),
                        "elapsed_ms": started.elapsed().as_millis() as u64,
                    }),
                );
                CONTROL
            })?;
        let header = |name: &str| response.headers().get(name).and_then(|v| v.to_str().ok()).unwrap_or_default();
        let has_extensions = response.headers().contains_key("sec-websocket-extensions");
        let has_protocol = response.headers().contains_key("sec-websocket-protocol");
        if response.status() != StatusCode::SWITCHING_PROTOCOLS
            || !header("upgrade").eq_ignore_ascii_case("websocket")
            || !header("connection").split(',').any(|v| v.trim().eq_ignore_ascii_case("upgrade"))
            || header("sec-websocket-accept") != derive_accept_key(key.as_bytes())
            || has_extensions
            || has_protocol
        {
            let _ = crate::diagnostic_log::append_diagnostic_log(
                "skydive.rawroute.control_error",
                json!({
                    "stage": "handshake",
                    "upstream_status": response.status().as_u16(),
                    "has_ws_extensions": has_extensions,
                    "has_ws_protocol": has_protocol,
                    "elapsed_ms": started.elapsed().as_millis() as u64,
                }),
            );
            return Err(CONTROL);
        }
        let config = WebSocketConfig::default()
            .max_frame_size(Some(64 * 1024))
            .max_message_size(Some(64 * 1024));
        Ok(WebSocketStream::from_raw_socket(
            response.upgrade().await.map_err(|err| {
                let _ = crate::diagnostic_log::append_diagnostic_log(
                    "skydive.rawroute.control_error",
                    json!({
                        "stage": "upgrade",
                        "error_kind": classify_reqwest_error(&err),
                        "elapsed_ms": started.elapsed().as_millis() as u64,
                    }),
                );
                CONTROL
            })?,
            Role::Client,
            Some(config),
        ).await)
    }
}

impl Binding {
    fn maintain(self: &Arc<Self>, lease: Lease, mut socket: Control) -> Result<()> {
        let mut shutdown = self.stop.subscribe();
        let (stop, mut closed) = tokio::sync::watch::channel(false);
        let mut calls = self.calls.lock().unwrap_or_else(|e| e.into_inner());
        if calls.contains_key(&lease.id) || *shutdown.borrow() {
            return Err(CONTROL);
        }
        calls.insert(lease.id.clone(), stop);
        let binding = self.clone();
        tokio::spawn(async move {
            // 控制通道只管理租约。电脑操作归 WebRTC 客户端，绝不在这里执行消息。
            let lifetime = tokio::time::sleep(CONTROL_TTL);
            tokio::pin!(lifetime);
            loop {
                tokio::select! {
                    _ = shutdown.changed() => break,
                    _ = closed.changed() => break,
                    _ = &mut lifetime => break,
                    message = socket.next() => match message {
                        Some(Ok(Message::Ping(_))) => {
                            if !matches!(timeout(Duration::from_secs(5), socket.flush()).await, Ok(Ok(()))) {
                                break;
                            }
                        }
                        Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                        _ => {}
                    }
                }
            }
            binding.calls.lock().unwrap_or_else(|e| e.into_inner()).remove(&lease.id);
            let _ = timeout(Duration::from_secs(1), socket.close(None)).await;
            drop(lease);
        });
        Ok(())
    }
}
