//! 每次只发一次建连请求。错误不透传 URL、请求头、SDP、任务正文或上游返回的调试文本。
use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use reqwest::{Method, Response, StatusCode};
use serde_json::Value;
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
) -> Result<Value> {
    let protocol = binding.info.protocol;
    let raw = protocol == Protocol::RawRoute;
    let mut request = upstream.request(Method::POST, upstream.signal_path);
    if protocol == Protocol::SkyBridge {
        request = request.query(&[("dcid", "0")]);
    }
    let response = request
        .header("content-type", content_type)
        .header("accept", if raw { "application/sdp" } else { "application/json" })
        .body(body)
        .send()
        .await
        .map_err(|_| NETWORK)?;
    if !response.status().is_success() {
        return Err(rejected(response.status()));
    }
    if !raw {
        return protocol::answer(&bounded_body(response).await?, protocol, None);
    }

    let location = response
        .headers()
        .get("location")
        .and_then(|v| v.to_str().ok())
        .ok_or(BAD_ANSWER)?;
    let lease = Lease {
        id: protocol::call_id(location)?.to_owned(),
        upstream: Some(upstream),
        release: Some(binding.stop.subscribe()),
    };
    let answer = protocol::answer(&bounded_body(response).await?, protocol, Some(&lease.id))?;
    let socket = lease.connect().await?;
    binding.maintain(lease, socket)?;
    Ok(answer)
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
            .map_err(|_| CONTROL)?;
        let header = |name: &str| response.headers().get(name).and_then(|v| v.to_str().ok()).unwrap_or_default();
        if response.status() != StatusCode::SWITCHING_PROTOCOLS
            || !header("upgrade").eq_ignore_ascii_case("websocket")
            || !header("connection").split(',').any(|v| v.trim().eq_ignore_ascii_case("upgrade"))
            || header("sec-websocket-accept") != derive_accept_key(key.as_bytes())
            || response.headers().contains_key("sec-websocket-extensions")
            || response.headers().contains_key("sec-websocket-protocol")
        {
            return Err(CONTROL);
        }
        let config = WebSocketConfig::default()
            .max_frame_size(Some(64 * 1024))
            .max_message_size(Some(64 * 1024));
        Ok(WebSocketStream::from_raw_socket(
            response.upgrade().await.map_err(|_| CONTROL)?, Role::Client, Some(config),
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
