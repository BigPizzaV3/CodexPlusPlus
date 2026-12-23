//! 手机专用跨网入口。独立开关，复用远程控制的设备注册表，不接收本机主令牌。
//! 每条 QUIC 双向流承载一个请求。每帧以 4 字节大端长度开头，首帧为 JSON，
//! 附件协商 binary 后在同一流追加一帧原始字节，旧端仍只收发 JSON。
//! 只允许手机实际使用的业务接口，不提供任意主机转发、桌面镜像或设置管理入口。

use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, ensure};
use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use hmac::{Hmac, Mac};
use iroh::{Endpoint, SecretKey, endpoint::presets};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::task::JoinSet;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;
use tokio_util::{bytes::Bytes, codec::{Framed, LengthDelimitedCodec}};

use super::{devices, server::{self, Scope, ServerContext}};

pub const ALPN: &[u8] = b"codex-plus/mobile/1";
const INITIAL_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_REQUEST_LIMIT: usize = 1024 * 1024;
/// 只有旧版 Base64 上传需要放宽 JSON 帧大小。两种格式均限制原文件为 16 MiB。
const REQUEST_LIMIT: usize = 24 * 1024 * 1024;
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(60);
const QUIC_UPLOAD_LIMIT: usize = 16 * 1024 * 1024;
const RESPONSE_LIMIT: usize = 32 * 1024 * 1024;

#[derive(Clone, Default)]
pub(super) struct State(Arc<Mutex<Option<Endpoint>>>);

impl State {
    pub fn online(&self) -> bool {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).as_ref()
            .is_some_and(|ep| !ep.is_closed() && ep.addr().relay_urls().next().is_some())
    }

    pub async fn monitor(&self, mut changes: tokio::sync::watch::Receiver<Option<String>>, context: Arc<ServerContext>) {
        loop {
            let current = changes.borrow_and_update().clone();
            let changed = if let Some(seed) = current {
                tokio::select! {
                    biased;
                    result = changes.changed() => result,
                    _ = self.run(&seed, context.clone()) => break,
                }
            } else {
                changes.changed().await
            };
            // 丢弃 serve 的 JoinSet 会取消所有此入口上的连接和订阅。
            let old = self.0.lock().unwrap_or_else(|e| e.into_inner()).take();
            if let Some(ep) = old { ep.close().await; }
            if changed.is_err() { break; }
        }
    }

    async fn run(&self, seed: &str, context: Arc<ServerContext>) {
        loop {
            // 仅显式开启后接入 n0 发现与中继；不启用路由器自动端口映射。
            let endpoint = Endpoint::builder(presets::N0)
                .secret_key(key(seed)).alpns(vec![ALPN.to_vec()]).bind().await;
            if let Ok(ep) = endpoint {
                *self.0.lock().unwrap_or_else(|e| e.into_inner()) = Some(ep.clone());
                serve(ep, context.clone(), seed.to_owned()).await;
                *self.0.lock().unwrap_or_else(|e| e.into_inner()) = None;
            }
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
    }
}

pub(super) fn key(seed: &str) -> SecretKey {
    SecretKey::from_bytes(&Sha256::digest(seed.as_bytes()).into())
}

// 远程扫码还需联合校验 128 位的一次性凭据，错误请求不消耗局域网配对次数。
pub(super) fn ticket(seed: &str, code: &str) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(seed.as_bytes()).expect("HMAC accepts any key length");
    mac.update(b"codex-plus/mobile/pair/1:");
    mac.update(code.as_bytes());
    mac.finalize().into_bytes()[..16].iter().map(|b| format!("{b:02x}")).collect()
}

#[derive(Deserialize)]
struct Request {
    path: String,
    #[serde(default)]
    token: String,
    #[serde(default)]
    ticket: String,
    body: Option<Value>,
    #[serde(default)]
    binary: bool,
}

fn deny(status: u16, reason: &str) -> (u16, Value) {
    (status, json!({"ok":false,"error":reason}))
}

async fn read_upload<S: tokio::io::AsyncRead + Unpin>(
    frames: &mut Framed<S, LengthDelimitedCodec>, body: &Value, binary: bool,
) -> Result<Bytes, &'static str> {
    if !binary {
        let raw = body.get("dataBase64").and_then(Value::as_str).unwrap_or_default();
        let bytes = base64::engine::general_purpose::STANDARD.decode(raw).map_err(|_| "上传内容编码无效")?;
        return if bytes.len() <= QUIC_UPLOAD_LIMIT { Ok(bytes.into()) } else { Err("跨网单文件上限 16 MB") };
    }
    if body.get("dataBase64").is_some() { return Err("上传格式冲突"); }
    // 沿用首帧的读缓冲，避免丢失与元数据一同到达的文件头。只接受一帧，收到 FIN 才允许落盘。
    frames.codec_mut().set_max_frame_length(QUIC_UPLOAD_LIMIT);
    let Some(Ok(bytes)) = frames.next().await else { return Err("附件过大或传输不完整") };
    if bytes.is_empty() { return Err("文件是空的"); }
    frames.codec_mut().set_max_frame_length(0);
    if frames.next().await.is_some() { return Err("附件有多余数据"); }
    Ok(bytes.freeze())
}

/// 调用方须先通过上传目录或会话图片白名单校验。两种格式共用同一个有界读取。
async fn preview(path: &std::path::Path, kind: &str, binary: bool, payload: &mut Option<Vec<u8>>) -> (u16, Value) {
    let missing = || deny(404, &format!("{kind}不存在"));
    let too_large = || deny(400, &format!("{kind}过大，暂不支持跨网预览"));
    let Ok(file) = tokio::fs::File::open(path).await else { return missing() };
    let Ok(meta) = file.metadata().await else { return missing() };
    if !meta.is_file() { return missing(); }
    if meta.len() > QUIC_UPLOAD_LIMIT as u64 { return too_large(); }
    // 先按文件长度预留空间，读取时仍限制总量，避免检查后文件增长越界。
    let mut bytes = Vec::with_capacity(meta.len() as usize + 1);
    if file.take(QUIC_UPLOAD_LIMIT as u64 + 1).read_to_end(&mut bytes).await.is_err() { return missing(); }
    if bytes.len() > QUIC_UPLOAD_LIMIT { return too_large(); }
    if binary && bytes.is_empty() { return deny(400, "文件是空的"); }
    let mut data = json!({"contentType": super::uploads::content_type(path)});
    if binary {
        data["binary"] = json!(true);
        *payload = Some(bytes);
    } else {
        data["dataBase64"] = Value::String(base64::engine::general_purpose::STANDARD.encode(bytes));
    }
    (200, json!({"ok":true,"data":data}))
}

fn allowed(method: &str, path: &[&str]) -> bool {
    matches!((method, path),
        ("GET",
            ["me"] | ["changes"] | ["fs", "dirs"] | ["uploads", "raw"] | ["mirror"] | ["automations"]
            | ["threads"] | ["threads", _]
            | ["threads", _, "earlier" | "options" | "stream" | "queue" | "files" | "file" | "image"]
            | ["jiajia"] | ["jiajia", "messages" | "models" | "memory" | "stream"])
        | ("POST",
            ["uploads"] | ["threads"] | ["automations"]
            | ["threads", _, "messages" | "interrupt" | "settings" | "actions" | "queue" | "read-state"]
            | ["threads", _, "requests", _]
            | ["jiajia", "messages" | "interrupt" | "settings" | "read" | "clear" | "memory"]))
}

/// 与隔离联调服务共用，测试传入的端点仅有回环地址。
#[doc(hidden)]
pub async fn serve(endpoint: Endpoint, context: Arc<ServerContext>, seed: String) {
    let seed = Arc::new(seed);
    let mut peers = JoinSet::new();
    loop {
        tokio::select! {
            _ = peers.join_next(), if !peers.is_empty() => {},
            incoming = endpoint.accept() => {
                let Some(incoming) = incoming else { break };
                if peers.len() >= 32 { incoming.refuse(); continue; }
                let context = context.clone();
                let seed = seed.clone();
                peers.spawn(async move {
                    let Ok(Ok(conn)) = timeout(INITIAL_TIMEOUT, async { incoming.await }).await else { return };
                    if conn.alpn() != ALPN { return; }
                    let mut streams = JoinSet::new();
                    loop {
                        tokio::select! {
                            _ = streams.join_next(), if !streams.is_empty() => {},
                            stream = conn.accept_bi(), if streams.len() < 12 => {
                                let Ok((send, recv)) = stream else { break };
                                let context = context.clone();
                                let seed = seed.clone();
                                streams.spawn(async move {
                                    let _ = handle(tokio::io::join(recv, send), context, &seed).await;
                                });
                            }
                        }
                    }
                });
            }
        }
    }
}

async fn handle<S>(stream: S, context: Arc<ServerContext>, seed: &str) -> anyhow::Result<()>
where S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send {
    ensure!(context.scope == Scope::Lan);
    let mut frames = Framed::new(stream, LengthDelimitedCodec::builder().max_frame_length(REQUEST_LIMIT).new_codec());
    let first = timeout(INITIAL_TIMEOUT, frames.next()).await?.context("没有收到手机请求")??;
    let first_len = first.len();
    let msg: Request = serde_json::from_slice(&first)?;
    ensure!(msg.path.starts_with('/') && msg.path.len() <= 16384 && !msg.path.chars().any(char::is_whitespace));
    let method = if msg.body.is_some() { "POST" } else { "GET" };
    let mut req = server::parse_head(&format!("{method} /api{} HTTP/1.1", msg.path))?;
    let segments: Vec<_> = req.path[5..].split('/').collect();
    let is_upload = method == "POST" && segments == ["uploads"];
    ensure!((is_upload && !msg.binary) || first_len <= DEFAULT_REQUEST_LIMIT, "请求体过大");
    if let Some(body) = &msg.body {
        if !is_upload {
            req.body = serde_json::to_vec(body)?;
            req.content_length = req.body.len();
        }
    }
    let mut payload = None;
    let (status, mut response) = if method == "POST" && segments == ["pair"] {
        let code = msg.body.as_ref().and_then(|v| v["code"].as_str()).unwrap_or_default();
        if seed.is_empty() || !server::token_matches(&ticket(seed, code), &msg.ticket) {
            deny(403, "请重新扫描电脑端配对码")
        } else {
            server::pair_device(&req, "QUIC")
        }
    } else if !allowed(method, &segments) {
        deny(403, "手机端不支持此操作")
    } else if let Some(principal) = devices::authorize_device(&msg.token, Some("QUIC")) {
        if principal.role() < server::required_role(method, &segments) {
            deny(403, "此设备权限不足")
        } else if is_upload {
            let body = msg.body.as_ref().context("缺少上传数据")?;
            let name = body.get("name").and_then(Value::as_str).unwrap_or_default();
            let content_type = body.get("contentType").and_then(Value::as_str).unwrap_or_default();
            match timeout(TRANSFER_TIMEOUT, read_upload(&mut frames, body, msg.binary)).await? {
                // 接收文件期间可能已被撤销或降权，保存前再核实一次。
                Ok(bytes) => match devices::authorize_device(&msg.token, Some("QUIC")) {
                    None => deny(401, "配对已失效，请重新扫码"),
                    Some(current) if current.role() < server::required_role(method, &segments) => deny(403, "此设备权限不足"),
                    Some(_) => match super::uploads::save(name, content_type, &bytes) {
                        Ok(saved) => (200, json!({ "ok": true, "data": saved })),
                        Err(error) => deny(400, &error.to_string()),
                    },
                },
                Err(error) => deny(400, error),
            }
        } else if method == "GET" && segments == ["uploads", "raw"] {
            match super::uploads::resolve(req.query.get("path").map(String::as_str).unwrap_or_default()) {
                Ok(path) => preview(&path, "文件", msg.binary, &mut payload).await,
                Err(error) => deny(400, &error.to_string()),
            }
        } else if let ("GET", ["threads", id, "image"]) = (method, segments.as_slice()) {
            match server::valid_thread_id(id) {
                Ok(id) => {
                    let raw_path = req.query.get("path").map(String::as_str).unwrap_or_default();
                    match context.service.resolve_thread_image(&id, raw_path).await {
                        Ok(path) => preview(&path, "图片", msg.binary, &mut payload).await,
                        Err(error) => deny(404, &error.to_string()),
                    }
                }
                Err(error) => deny(400, &error.to_string()),
            }
        } else if let ["threads", id, "stream"] = segments.as_slice() {
            let id = server::valid_thread_id(id)?;
            // 用单独的读写长度限制；订阅建立后客户端只需回 ACK。
            let (read, write) = tokio::io::split(frames.into_inner());
            let input = tokio_util::codec::FramedRead::new(read, LengthDelimitedCodec::builder().max_frame_length(128).new_codec())
                .map(|frame| frame.and_then(|bytes| String::from_utf8(bytes.to_vec()).map(|s| Message::Text(s.into())).map_err(std::io::Error::other)));
            let output = tokio_util::codec::FramedWrite::new(write, LengthDelimitedCodec::builder().max_frame_length(RESPONSE_LIMIT).new_codec())
                .with(|msg: Message| std::future::ready(Ok::<Bytes, std::io::Error>(msg.into_data())));
            return server::stream_updates(output, input, &req, context, principal, id, false).await;
        } else if segments == ["jiajia", "stream"] {
            let (read, write) = tokio::io::split(frames.into_inner());
            let input = tokio_util::codec::FramedRead::new(read, LengthDelimitedCodec::builder().max_frame_length(128).new_codec())
                .map(|frame| frame.and_then(|bytes| String::from_utf8(bytes.to_vec()).map(|s| Message::Text(s.into())).map_err(std::io::Error::other)));
            let output = tokio_util::codec::FramedWrite::new(write, LengthDelimitedCodec::builder().max_frame_length(RESPONSE_LIMIT).new_codec())
                .with(|msg: Message| std::future::ready(Ok::<Bytes, std::io::Error>(msg.into_data())));
            return server::stream_jiajia_channel(output, input, context, principal, false).await;
        } else if segments == ["mirror"] {
            let (read, write) = tokio::io::split(frames.into_inner());
            let input = tokio_util::codec::FramedRead::new(read, LengthDelimitedCodec::builder().max_frame_length(64 * 1024).new_codec())
                .map(|frame| frame.and_then(|bytes| String::from_utf8(bytes.to_vec()).map(|s| Message::Text(s.into())).map_err(std::io::Error::other)));
            let output = tokio_util::codec::FramedWrite::new(write, LengthDelimitedCodec::builder().max_frame_length(RESPONSE_LIMIT).new_codec())
                .with(|msg: Message| std::future::ready(Ok::<Bytes, std::io::Error>(msg.into_data())));
            let _ = crate::diagnostic_log::append_diagnostic_log("remote_control.mirror_started", json!({ "by": principal.describe() }));
            let result = super::mirror::run_channel(output, input, context.service.debug_port(), || server::still_authorized(&principal, devices::Role::Full)).await;
            let _ = crate::diagnostic_log::append_diagnostic_log(
                "remote_control.mirror_stopped",
                json!({ "by": principal.describe(), "error": result.as_ref().err().map(|error| error.to_string()) }),
            );
            return Ok(());
        } else {
            server::dispatch_authorized(&req, &segments, &context, &principal).await
        }
    } else {
        deny(401, "配对已失效，请重新扫码")
    };
    if status == 200 && method == "GET" && segments == ["me"] {
        response["data"]["binaryAttachments"] = json!(true);
        response["data"]["connection"] = json!("iroh");
    }
    response["status"] = json!(status);
    frames.codec_mut().set_max_frame_length(RESPONSE_LIMIT);
    timeout(INITIAL_TIMEOUT, frames.send(Bytes::from(serde_json::to_vec(&response)?))).await??;
    if let Some(bytes) = payload {
        // 元数据已刷出，直接写第二帧，避免再复制整个文件到编码器缓冲。
        let stream = frames.get_mut();
        timeout(TRANSFER_TIMEOUT, async {
            stream.write_u32(bytes.len() as u32).await?;
            stream.write_all(&bytes).await
        }).await??;
    }
    frames.close().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mobile_routes_are_explicit_and_do_not_grant_desktop_admin() {
        for blocked in [&["status"][..], &["jiajia", "tool"], &["settings"], &["devices"], &["jiajia", "avatar"]] {
            assert!(!allowed("GET", blocked));
            assert!(!allowed("POST", blocked));
        }
        assert!(allowed("GET", &["threads", "id", "stream"]));
        assert!(allowed("POST", &["threads", "id", "messages"]));
        assert!(allowed("POST", &["uploads"]));
        assert!(!allowed("GET", &["uploads"]));
        assert!(allowed("GET", &["uploads", "raw"]));
        assert!(allowed("GET", &["mirror"]));
        assert!(!allowed("POST", &["mirror"]));
        assert!(allowed("GET", &["jiajia"]));
        assert!(allowed("GET", &["jiajia", "stream"]));
        assert!(allowed("POST", &["jiajia", "messages"]));
        assert!(!allowed("POST", &["threads", "id", "stream"]));
        assert!(!allowed("POST", &["threads", "id", "messages", "other"]));
    }

    #[tokio::test]
    async fn attachment_frames_preserve_read_ahead_and_legacy_json() {
        let bytes = [0, 255, b'{', 128];
        for binary in [false, true] {
            let mut request = json!({"path":"/uploads","body":{"name":"a.png"}});
            if binary {
                request["binary"] = json!(true);
            } else {
                request["body"]["dataBase64"] = json!(base64::engine::general_purpose::STANDARD.encode(bytes));
            }
            let header = serde_json::to_vec(&request).unwrap();
            let mut wire = (header.len() as u32).to_be_bytes().to_vec();
            wire.extend(header);
            if binary {
                wire.extend((bytes.len() as u32).to_be_bytes());
                wire.extend(bytes);
            }
            let mut frames = Framed::new(wire.as_slice(), LengthDelimitedCodec::new());
            let msg: Request = serde_json::from_slice(&frames.next().await.unwrap().unwrap()).unwrap();
            assert_eq!(msg.binary, binary);
            let result = read_upload(&mut frames, msg.body.as_ref().unwrap(), msg.binary).await.unwrap();
            assert_eq!(result.as_ref(), &bytes);
        }
    }

    #[tokio::test]
    async fn binary_upload_requires_one_complete_bounded_frame() {
        for wire in [
            vec![],
            vec![0, 0, 0, 0],
            vec![0, 0, 0, 2, 1],
            vec![0, 0, 0, 1, 1, 2],
            vec![0, 0, 0, 1, 1, 0, 0, 0, 1, 2],
            ((QUIC_UPLOAD_LIMIT + 1) as u32).to_be_bytes().to_vec(),
        ] {
            let mut frames = Framed::new(wire.as_slice(), LengthDelimitedCodec::new());
            assert!(read_upload(&mut frames, &json!({}), true).await.is_err());
        }
        let mut frames = Framed::new(&[0u8, 0, 0, 1, 7][..], LengthDelimitedCodec::new());
        assert!(read_upload(&mut frames, &json!({"dataBase64":"AQ=="}), true).await.is_err());
    }

    #[tokio::test]
    async fn previews_negotiate_encoding_and_keep_the_quic_limit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.png");
        std::fs::write(&path, [0, 255, 128]).unwrap();
        let mut payload = None;
        let (status, legacy) = preview(&path, "文件", false, &mut payload).await;
        assert_eq!(status, 200);
        assert_eq!(legacy["data"]["dataBase64"], "AP+A");
        assert!(payload.is_none());
        let (status, header) = preview(&path, "图片", true, &mut payload).await;
        assert_eq!(status, 200);
        assert_eq!(header["data"], json!({"contentType":"image/png","binary":true}));
        assert_eq!(payload.take().unwrap(), [0, 255, 128]);

        let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.set_len(QUIC_UPLOAD_LIMIT as u64).unwrap();
        assert_eq!(preview(&path, "图片", true, &mut payload).await.0, 200);
        assert_eq!(payload.take().unwrap().len(), QUIC_UPLOAD_LIMIT);
        file.set_len(QUIC_UPLOAD_LIMIT as u64 + 1).unwrap();
        for binary in [true, false] {
            assert_eq!(preview(&path, "图片", binary, &mut payload).await.0, 400);
            assert!(payload.is_none());
        }
    }

    #[test]
    fn pairing_proof_is_bound_to_this_identity_and_this_code() {
        let seed = super::super::generate_token();
        let other = super::super::generate_token();
        let proof = ticket(&seed, "ABCDEF23");
        assert_eq!(proof.len(), 32);
        assert_ne!(proof, ticket(&other, "ABCDEF23"));
        assert_ne!(proof, ticket(&seed, "ABCDEF24"));
        assert_eq!(key(&seed).public(), key(&seed).public());
        assert_ne!(key(&seed).public(), key(&other).public());
    }
}
