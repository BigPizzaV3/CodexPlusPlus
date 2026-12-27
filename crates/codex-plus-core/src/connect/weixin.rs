use std::time::Duration;

use super::media::{self, AttachmentKind, DownloadedAttachments};
use anyhow::{Context, bail};
use base64::Engine;
use futures_util::StreamExt;
use reqwest::header::{HeaderMap, HeaderValue};
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

const CHANNEL_VERSION: &str = "codex-plus-weixin/1.0";
pub(super) const MAX_REPLY_CHARS: usize = 3_800;
const MAX_API_RESPONSE_BYTES: usize = 64 * 1024 * 1024;
const MAX_SMALL_RESPONSE_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone)]
pub struct WeixinClient {
    base_url: String,
    token: String,
    route_tag: String,
    client: reqwest::Client,
    media_client: media::MediaClient,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct WeixinQrCode {
    #[serde(rename = "qrcode")]
    pub qr_code: String,
    #[serde(rename = "qrcode_img_content")]
    pub qr_content: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct WeixinQrStatus {
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub bot_token: String,
    #[serde(default)]
    pub ilink_bot_id: String,
    #[serde(default)]
    pub baseurl: String,
    #[serde(default)]
    pub ilink_user_id: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct WeixinUpdates {
    #[serde(default)]
    pub ret: i64,
    #[serde(default)]
    pub errcode: i64,
    #[serde(default)]
    pub errmsg: String,
    #[serde(default, rename = "msgs")]
    pub messages: Vec<WeixinMessage>,
    #[serde(default)]
    pub get_updates_buf: String,
    #[serde(default)]
    pub longpolling_timeout_ms: u64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct WeixinMessage {
    #[serde(default)]
    pub seq: i64,
    #[serde(default)]
    pub message_id: i64,
    #[serde(default)]
    pub from_user_id: String,
    #[serde(default)]
    pub client_id: String,
    #[serde(default)]
    pub create_time_ms: i64,
    #[serde(default)]
    pub message_type: i64,
    #[serde(default)]
    pub message_state: i64,
    #[serde(default)]
    pub item_list: Vec<WeixinMessageItem>,
    #[serde(default)]
    pub context_token: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct WeixinMessageItem {
    #[serde(default, rename = "type")]
    pub item_type: i64,
    #[serde(default)]
    pub text_item: Option<WeixinTextItem>,
    #[serde(default)]
    pub voice_item: Option<WeixinVoiceItem>,
    #[serde(default)]
    pub image_item: Option<media::WeixinImageItem>,
    #[serde(default)]
    pub file_item: Option<media::WeixinFileItem>,
    #[serde(default)]
    pub ref_msg: Option<WeixinReferenceMessage>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct WeixinTextItem {
    #[serde(default)]
    pub text: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct WeixinVoiceItem {
    #[serde(default)]
    pub text: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct WeixinReferenceMessage {
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub message_item: Option<Box<WeixinMessageItem>>,
}

#[derive(Debug, Deserialize)]
struct WeixinSendResponse {
    #[serde(default)]
    ret: i64,
    #[serde(default)]
    errcode: i64,
    #[serde(default)]
    errmsg: String,
}

#[derive(Debug, Deserialize)]
struct WeixinTypingConfigResponse {
    #[serde(default)]
    ret: i64,
    #[serde(default)]
    errcode: i64,
    #[serde(default)]
    errmsg: String,
    #[serde(default)]
    typing_ticket: Option<String>,
}

#[derive(PartialEq)]
pub(super) enum MediaSource {
    Model(std::path::PathBuf, AttachmentKind),
    Desktop(std::path::PathBuf, AttachmentKind),
    InlineImage(String),
}

impl WeixinClient {
    pub(super) async fn send_workspace_attachment(
        &self,
        to_user_id: &str,
        path: &std::path::Path,
        kind: AttachmentKind,
        context_token: &str,
        permit: &super::outbound::OutboundPermit,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            !context_token.trim().is_empty(),
            "微信附件发送缺少 context_token"
        );
        let item = self
            .upload_media(
                to_user_id,
                MediaSource::Model(path.to_owned(), kind),
                permit,
            )
            .await?;
        self.send_uploaded(to_user_id, &item, context_token, permit)
            .await?
            .check_status()
    }

    pub(super) async fn upload_media(
        &self,
        to_user_id: &str,
        source: MediaSource,
        permit: &super::outbound::OutboundPermit,
    ) -> anyhow::Result<serde_json::Value> {
        permit.check_peer(to_user_id)?;
        permit.guard(async {
            let upload = match source {
                MediaSource::Model(path, kind) if permit.all_files() && path.is_absolute() => {
                    media::PreparedUpload::desktop_file(path, kind).await?
                }
                MediaSource::Model(path, kind) => {
                    media::PreparedUpload::read_workspace(&path, &permit.workspace, kind).await?
                }
                MediaSource::Desktop(path, kind) => media::PreparedUpload::desktop_file(path, kind).await?,
                MediaSource::InlineImage(url) => media::PreparedUpload::inline_image(url).await?,
            };
            let kind = upload.kind;
            permit.check_peer(to_user_id)?;
            let response = self.post_media_api("ilink/bot/getuploadurl", &json!({
                "filekey": upload.filekey,
                "media_type": match kind { AttachmentKind::Image => 1, AttachmentKind::File => 3 },
                "to_user_id": to_user_id,
                "rawsize": upload.plaintext_size,
                "rawfilemd5": upload.md5,
                "filesize": upload.ciphertext.len(),
                "no_need_thumb": true,
                "aeskey": upload.key_hex,
                "base_info": { "channel_version": CHANNEL_VERSION }
            })).await?;
            response.check_status()?;
            permit.check_peer(to_user_id)?;
            let download_param = self.media_client.upload(&upload, &response).await?;
            permit.check_peer(to_user_id)?;
            let media = json!({
                "encrypt_query_param": download_param,
                "aes_key": base64::engine::general_purpose::STANDARD.encode(&upload.key_hex),
                "encrypt_type": 1
            });
            let item = match kind {
                AttachmentKind::Image => json!({
                    "type": 2, "image_item": { "media": media, "mid_size": upload.ciphertext.len() }
                }),
                AttachmentKind::File => json!({
                    "type": 4, "file_item": {
                        "media": media, "file_name": upload.filename, "len": upload.plaintext_size.to_string()
                    }
                }),
            };
            Ok(item)
        }).await
    }

    pub(super) async fn send_uploaded(
        &self,
        to_user_id: &str,
        item: &serde_json::Value,
        context_token: &str,
        permit: &super::outbound::OutboundPermit,
    ) -> anyhow::Result<media::MediaApiResponse> {
        permit.check_peer(to_user_id)?;
        anyhow::ensure!(
            !context_token.trim().is_empty(),
            "微信附件发送缺少 context_token"
        );
        permit
            .guard(async {
                self.post_media_api(
                    "ilink/bot/sendmessage",
                    &json!({
                        "msg": {
                            "from_user_id": "", "to_user_id": to_user_id,
                            "client_id": Uuid::new_v4().to_string(),
                            "message_type": 2, "message_state": 2,
                            "item_list": [item], "context_token": context_token
                        },
                        "base_info": { "channel_version": CHANNEL_VERSION }
                    }),
                )
                .await
            })
            .await
    }

    async fn post_media_api(
        &self,
        path: &str,
        body: &serde_json::Value,
    ) -> anyhow::Result<media::MediaApiResponse> {
        let response = self
            .client
            .post(self.endpoint(path)?)
            .headers(self.auth_headers()?)
            .json(body)
            .timeout(Duration::from_secs(30))
            .send()
            .await
            .map_err(|_| anyhow::anyhow!("微信媒体 API 请求失败"))?;
        let (status, bytes) =
            read_response_limited(response, MAX_SMALL_RESPONSE_BYTES, "微信媒体 API").await?;
        if !status.is_success() {
            bail!("微信媒体 API 请求失败：HTTP {status}");
        }
        let result = if bytes.iter().all(u8::is_ascii_whitespace) {
            media::MediaApiResponse::default()
        } else {
            serde_json::from_slice::<media::MediaApiResponse>(&bytes)
                .map_err(|_| anyhow::anyhow!("微信媒体 API 响应格式无效"))?
        };
        Ok(result)
    }

    pub fn new(base_url: &str, token: &str, route_tag: &str) -> anyhow::Result<Self> {
        let base_url = normalize_base_url(base_url);
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .build()
            .context("无法创建微信 HTTP 客户端")?;
        Ok(Self {
            base_url,
            token: token.trim().to_string(),
            route_tag: route_tag.trim().to_string(),
            client,
            media_client: media::MediaClient::new(media::DEFAULT_CDN_BASE_URL)?,
        })
    }

    #[cfg(test)]
    pub(super) fn with_media_base_url(mut self, base_url: &str) -> anyhow::Result<Self> {
        self.media_client = media::MediaClient::new(base_url)?;
        Ok(self)
    }

    pub(super) async fn download_attachments(
        &self,
        message: &WeixinMessage,
        directory: &super::inbox::Inbox,
    ) -> DownloadedAttachments {
        self.media_client
            .download_attachments(message, directory)
            .await
    }

    pub async fn fetch_qr_code(base_url: &str, route_tag: &str) -> anyhow::Result<WeixinQrCode> {
        let client = Self::new(base_url, "", route_tag)?;
        let mut url = client.endpoint("ilink/bot/get_bot_qrcode")?;
        url.query_pairs_mut().append_pair("bot_type", "3");
        let response = client
            .client
            .get(url)
            .headers(client.route_headers(false)?)
            .timeout(Duration::from_secs(40))
            .send()
            .await
            .context("获取微信登录二维码失败")?;
        let (status, bytes) =
            read_response_limited(response, MAX_SMALL_RESPONSE_BYTES, "微信二维码").await?;
        if !status.is_success() {
            bail!("获取微信登录二维码失败：HTTP {status}");
        }
        let qr: WeixinQrCode = serde_json::from_slice(&bytes).context("微信二维码响应格式无效")?;
        if qr.qr_code.trim().is_empty() || qr.qr_content.trim().is_empty() {
            bail!("微信二维码响应缺少必要字段");
        }
        Ok(qr)
    }

    pub async fn poll_qr_status(
        base_url: &str,
        route_tag: &str,
        qr_code: &str,
    ) -> anyhow::Result<WeixinQrStatus> {
        let client = Self::new(base_url, "", route_tag)?;
        let mut url = client.endpoint("ilink/bot/get_qrcode_status")?;
        url.query_pairs_mut().append_pair("qrcode", qr_code);
        let response = client
            .client
            .get(url)
            .headers(client.route_headers(true)?)
            .timeout(Duration::from_secs(40))
            .send()
            .await;
        let response = match response {
            Ok(response) => response,
            Err(error) if error.is_timeout() => {
                return Ok(WeixinQrStatus {
                    status: "wait".to_string(),
                    ..WeixinQrStatus::default()
                });
            }
            Err(error) => return Err(error).context("查询微信扫码状态失败"),
        };
        let (status, bytes) =
            read_response_limited(response, MAX_SMALL_RESPONSE_BYTES, "微信扫码状态").await?;
        if !status.is_success() {
            bail!("查询微信扫码状态失败：HTTP {status}");
        }
        serde_json::from_slice(&bytes).context("微信扫码状态响应格式无效")
    }

    pub async fn get_updates(
        &self,
        get_updates_buf: &str,
        timeout_ms: u64,
    ) -> anyhow::Result<Option<WeixinUpdates>> {
        let request_body = json!({
            "get_updates_buf": get_updates_buf,
            "base_info": { "channel_version": CHANNEL_VERSION }
        });
        let timeout_ms = timeout_ms.clamp(1_000, 60_000);
        let response = self
            .client
            .post(self.endpoint("ilink/bot/getupdates")?)
            .headers(self.auth_headers()?)
            .json(&request_body)
            .timeout(Duration::from_millis(timeout_ms + 5_000))
            .send()
            .await;
        let response = match response {
            Ok(response) => response,
            Err(error) if error.is_timeout() && !error.is_connect() => return Ok(None),
            Err(error) => return Err(error).context("微信长轮询请求失败"),
        };
        let (http_status, bytes) =
            read_response_limited(response, MAX_API_RESPONSE_BYTES, "微信长轮询").await?;
        if !http_status.is_success() {
            bail!("微信长轮询请求失败：HTTP {http_status}");
        }
        let updates: WeixinUpdates =
            serde_json::from_slice(&bytes).context("微信长轮询响应格式无效")?;
        if updates.ret != 0 || updates.errcode != 0 {
            bail!(
                "微信长轮询被拒绝：ret={} errcode={} {}",
                updates.ret,
                updates.errcode,
                updates.errmsg
            );
        }
        Ok(Some(updates))
    }

    pub async fn send_text_chunks(
        &self,
        to_user_id: &str,
        mut text: &str,
        context_token: &str,
    ) -> anyhow::Result<()> {
        self.send_remaining(to_user_id, &mut text, context_token)
            .await
    }

    /// 只在网关确认成功后推进，失败时调用方可直接保存尚未送达的后缀。
    pub(super) async fn send_remaining(
        &self,
        to_user_id: &str,
        text: &mut &str,
        context_token: &str,
    ) -> anyhow::Result<()> {
        if context_token.trim().is_empty() {
            bail!("微信回复缺少 context_token");
        }
        for chunk in chunk_text(text, MAX_REPLY_CHARS) {
            self.send_text(
                to_user_id,
                &chunk,
                context_token,
                &Uuid::new_v4().to_string(),
            )
            .await?;
            *text = &text[chunk.len()..];
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        Ok(())
    }

    pub(super) async fn start_typing(
        &self,
        to_user_id: &str,
        context_token: &str,
    ) -> anyhow::Result<String> {
        if context_token.trim().is_empty() {
            bail!("微信输入状态缺少 context_token");
        }
        let response = self
            .post_small_api(
                "ilink/bot/getconfig",
                &json!({
                    "ilink_user_id": to_user_id,
                    "context_token": context_token,
                    "base_info": { "channel_version": CHANNEL_VERSION }
                }),
                "获取微信输入状态配置",
            )
            .await?;
        let result: WeixinTypingConfigResponse =
            serde_json::from_slice(&response).context("微信输入状态配置响应格式无效")?;
        if result.ret != 0 || result.errcode != 0 {
            bail!(
                "获取微信输入状态配置被拒绝：ret={} errcode={} {}",
                result.ret,
                result.errcode,
                result.errmsg
            );
        }
        let typing_ticket = result
            .typing_ticket
            .filter(|ticket| !ticket.trim().is_empty())
            .context("微信输入状态配置缺少 typing_ticket")?;
        self.send_typing_status(to_user_id, &typing_ticket, 1)
            .await?;
        Ok(typing_ticket)
    }

    pub(super) async fn stop_typing(
        &self,
        to_user_id: &str,
        typing_ticket: &str,
    ) -> anyhow::Result<()> {
        self.send_typing_status(to_user_id, typing_ticket, 2).await
    }

    async fn send_typing_status(
        &self,
        to_user_id: &str,
        typing_ticket: &str,
        status: i64,
    ) -> anyhow::Result<()> {
        if typing_ticket.trim().is_empty() {
            bail!("微信输入状态缺少 typing_ticket");
        }
        let response = self
            .post_small_api(
                "ilink/bot/sendtyping",
                &json!({
                    "ilink_user_id": to_user_id,
                    "typing_ticket": typing_ticket,
                    "status": status,
                    "base_info": { "channel_version": CHANNEL_VERSION }
                }),
                "发送微信输入状态",
            )
            .await?;
        if response.iter().all(u8::is_ascii_whitespace) {
            return Ok(());
        }
        let result: WeixinSendResponse =
            serde_json::from_slice(&response).context("微信输入状态响应格式无效")?;
        if result.ret != 0 || result.errcode != 0 {
            bail!(
                "发送微信输入状态被拒绝：ret={} errcode={} {}",
                result.ret,
                result.errcode,
                result.errmsg
            );
        }
        Ok(())
    }

    async fn post_small_api(
        &self,
        path: &str,
        body: &serde_json::Value,
        label: &str,
    ) -> anyhow::Result<Vec<u8>> {
        let response = self
            .client
            .post(self.endpoint(path)?)
            .headers(self.auth_headers()?)
            .json(body)
            .timeout(Duration::from_secs(15))
            .send()
            .await
            .with_context(|| format!("{label}请求失败"))?;
        let (status, bytes) =
            read_response_limited(response, MAX_SMALL_RESPONSE_BYTES, label).await?;
        if !status.is_success() {
            bail!("{label}失败：HTTP {status}");
        }
        Ok(bytes)
    }

    pub(super) async fn send_text(
        &self,
        to_user_id: &str,
        text: &str,
        context_token: &str,
        client_id: &str,
    ) -> anyhow::Result<()> {
        let request_body = json!({
            "msg": {
                "from_user_id": "",
                "to_user_id": to_user_id,
                "client_id": client_id,
                "message_type": 2,
                "message_state": 2,
                "item_list": [{
                    "type": 1,
                    "text_item": { "text": text }
                }],
                "context_token": context_token
            },
            "base_info": { "channel_version": CHANNEL_VERSION }
        });
        let response = self
            .client
            .post(self.endpoint("ilink/bot/sendmessage")?)
            .headers(self.auth_headers()?)
            .json(&request_body)
            .timeout(Duration::from_secs(15))
            .send()
            .await
            .context("发送微信回复失败")?;
        let (http_status, bytes) =
            read_response_limited(response, MAX_SMALL_RESPONSE_BYTES, "微信发送响应").await?;
        if !http_status.is_success() {
            bail!("发送微信回复失败：HTTP {http_status}");
        }
        if bytes.iter().all(u8::is_ascii_whitespace) {
            return Ok(());
        }
        let result: WeixinSendResponse =
            serde_json::from_slice(&bytes).context("微信发送响应格式无效")?;
        if result.ret != 0 || result.errcode != 0 {
            bail!(
                "发送微信回复被拒绝：ret={} errcode={} {}",
                result.ret,
                result.errcode,
                result.errmsg
            );
        }
        Ok(())
    }

    fn endpoint(&self, path: &str) -> anyhow::Result<reqwest::Url> {
        let base = format!("{}/", self.base_url.trim_end_matches('/'));
        reqwest::Url::parse(&base)?
            .join(path.trim_start_matches('/'))
            .context("微信 API 地址无效")
    }

    fn auth_headers(&self) -> anyhow::Result<HeaderMap> {
        let mut headers = self.route_headers(false)?;
        headers.insert(
            "authorizationtype",
            HeaderValue::from_static("ilink_bot_token"),
        );
        headers.insert(
            "authorization",
            HeaderValue::from_str(&format!("Bearer {}", self.token))?,
        );
        headers.insert("x-wechat-uin", HeaderValue::from_str(&random_wechat_uin())?);
        Ok(headers)
    }

    fn route_headers(&self, qr_status: bool) -> anyhow::Result<HeaderMap> {
        let mut headers = HeaderMap::new();
        if qr_status {
            headers.insert("ilink-app-clientversion", HeaderValue::from_static("1"));
        }
        if !self.route_tag.is_empty() {
            headers.insert("skroutetag", HeaderValue::from_str(&self.route_tag)?);
        }
        Ok(headers)
    }
}

pub fn render_qr_svg(content: &str) -> anyhow::Result<String> {
    let code = qrcode::QrCode::new(content.trim().as_bytes()).context("无法编码微信登录二维码")?;
    Ok(code
        .render::<qrcode::render::svg::Color>()
        .min_dimensions(320, 320)
        .dark_color(qrcode::render::svg::Color("#111827"))
        .light_color(qrcode::render::svg::Color("#ffffff"))
        .build())
}

async fn read_response_limited(
    response: reqwest::Response,
    max_bytes: usize,
    label: &str,
) -> anyhow::Result<(reqwest::StatusCode, Vec<u8>)> {
    let status = response.status();
    let mut stream = response.bytes_stream();
    let mut bytes = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.with_context(|| format!("读取{label}失败"))?;
        if bytes.len().saturating_add(chunk.len()) > max_bytes {
            bail!("{label}超过大小限制");
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok((status, bytes))
}

impl WeixinMessage {
    pub fn has_attachments(&self) -> bool {
        media::has_attachments(self)
    }

    pub fn is_finished_user_message(&self) -> bool {
        self.message_type == 1 && self.message_state == 2 && !self.from_user_id.trim().is_empty()
    }

    pub fn text(&self) -> Option<String> {
        self.item_list
            .iter()
            .find_map(|item| message_item_text(item, 0))
    }

    pub fn dedup_key(&self) -> String {
        format!(
            "{}|{}|{}|{}|{}",
            self.from_user_id.trim(),
            self.message_id,
            self.seq,
            self.create_time_ms,
            self.client_id.trim()
        )
    }

    pub fn is_older_than(&self, now_ms: u64, max_age_ms: u64) -> bool {
        self.create_time_ms > 0 && now_ms.saturating_sub(self.create_time_ms as u64) > max_age_ms
    }
}

fn message_item_text(item: &WeixinMessageItem, depth: usize) -> Option<String> {
    let body = match item.item_type {
        1 => item.text_item.as_ref().map(|item| item.text.trim()),
        3 => item.voice_item.as_ref().map(|item| item.text.trim()),
        _ => None,
    }?;
    if body.is_empty() {
        return None;
    }
    let Some(reference) = item.ref_msg.as_ref() else {
        return Some(body.to_string());
    };
    let mut reference_parts = Vec::new();
    if !reference.title.trim().is_empty() {
        reference_parts.push(reference.title.trim().to_string());
    }
    if depth < media::MAX_REFERENCE_DEPTH
        && let Some(reference_item) = reference.message_item.as_deref()
        && let Some(reference_text) = message_item_text(reference_item, depth + 1)
    {
        reference_parts.push(reference_text);
    }
    if reference_parts.is_empty() {
        Some(body.to_string())
    } else {
        Some(format!("[引用: {}]\n{body}", reference_parts.join(" | ")))
    }
}

fn normalize_base_url(value: &str) -> String {
    let value = value.trim().trim_end_matches('/');
    if value.is_empty() {
        super::DEFAULT_WEIXIN_BASE_URL.to_string()
    } else {
        value.to_string()
    }
}

fn random_wechat_uin() -> String {
    let bytes = Uuid::new_v4().into_bytes();
    let number = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    base64::engine::general_purpose::STANDARD.encode(number.to_string())
}

pub(super) fn chunk_text(text: &str, max_chars: usize) -> Vec<String> {
    if max_chars == 0 || text.is_empty() {
        return Vec::new();
    }
    let chars = text.chars().collect::<Vec<_>>();
    chars
        .chunks(max_chars)
        .map(|chunk| chunk.iter().collect::<String>())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoted_text_recursion_uses_the_same_bound_as_media() {
        let mut item = json!({"type":1,"text_item":{"text":"too-deep"}});
        for depth in (0..8).rev() {
            item = json!({
                "type":1,"text_item":{"text":format!("level-{depth}")},
                "ref_msg":{"message_item":item}
            });
        }
        let message: WeixinMessage = serde_json::from_value(json!({"item_list":[item]})).unwrap();
        let text = message.text().unwrap();
        assert!(text.contains("level-0") && text.contains("level-4"));
        assert!(!text.contains("level-5") && !text.contains("too-deep"));
    }

    #[test]
    fn extracts_text_and_voice_transcription() {
        let text: WeixinMessage = serde_json::from_value(json!({
            "message_type": 1,
            "message_state": 2,
            "from_user_id": "peer",
            "item_list": [{"type": 1, "text_item": {"text": " hello "}}]
        }))
        .unwrap();
        assert_eq!(text.text().as_deref(), Some("hello"));

        let voice: WeixinMessage = serde_json::from_value(json!({
            "message_type": 1,
            "message_state": 2,
            "from_user_id": "peer",
            "item_list": [{"type": 3, "voice_item": {"text": "语音文字"}}]
        }))
        .unwrap();
        assert_eq!(voice.text().as_deref(), Some("语音文字"));
    }

    #[test]
    fn chunks_unicode_by_character_count() {
        assert_eq!(chunk_text("一二三四五", 2), vec!["一二", "三四", "五"]);
    }

    #[test]
    fn dedup_key_distinguishes_zero_message_ids() {
        let first: WeixinMessage = serde_json::from_value(json!({
            "from_user_id": "peer",
            "message_id": 0,
            "seq": 0,
            "create_time_ms": 100,
            "client_id": "client-a"
        }))
        .unwrap();
        let second: WeixinMessage = serde_json::from_value(json!({
            "from_user_id": "peer",
            "message_id": 0,
            "seq": 0,
            "create_time_ms": 101,
            "client_id": "client-b"
        }))
        .unwrap();
        assert_ne!(first.dedup_key(), second.dedup_key());
    }

    #[test]
    fn renders_qr_as_svg_without_remote_service() {
        let svg = render_qr_svg("https://example.test/login").unwrap();
        assert!(svg.starts_with("<?xml"));
        assert!(svg.contains("<svg"));
    }

    #[tokio::test]
    async fn long_poll_timeout_is_not_a_successful_gateway_response() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/ilink/bot/getupdates"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(json!({"ret": 0, "msgs": []}))
                    .set_delay(Duration::from_secs(7)),
            )
            .mount(&server)
            .await;
        let client = WeixinClient::new(&server.uri(), "test-token", "").unwrap();
        let result = client.get_updates("", 1_000).await.unwrap();
        assert!(result.is_none());
    }

    #[tokio::test]
    async fn typing_indicator_fetches_ticket_then_sends_start_and_stop() {
        use wiremock::{
            Mock, MockServer, ResponseTemplate,
            matchers::{method, path},
        };

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/ilink/bot/getconfig"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"typing_ticket":"typing-secret"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/ilink/bot/sendtyping"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"ret":0})))
            .expect(2)
            .mount(&server)
            .await;
        let client = WeixinClient::new(&server.uri(), "bot-secret", "route-secret").unwrap();

        let ticket = client.start_typing("peer", "context-secret").await.unwrap();
        client.stop_typing("peer", &ticket).await.unwrap();

        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 3);
        let config: serde_json::Value = serde_json::from_slice(&requests[0].body).unwrap();
        assert_eq!(config["ilink_user_id"], "peer");
        assert_eq!(config["context_token"], "context-secret");
        for (request, expected_status) in [(&requests[1], 1), (&requests[2], 2)] {
            let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
            assert_eq!(body["ilink_user_id"], "peer");
            assert_eq!(body["typing_ticket"], "typing-secret");
            assert_eq!(body["status"], expected_status);
            assert_eq!(body["base_info"]["channel_version"], CHANNEL_VERSION);
        }
    }

    #[tokio::test]
    async fn typing_indicator_rejects_missing_ticket_before_status_request() {
        use wiremock::{
            Mock, MockServer, ResponseTemplate,
            matchers::{method, path},
        };

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/ilink/bot/getconfig"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"ret":0})))
            .expect(1)
            .mount(&server)
            .await;
        let client = WeixinClient::new(&server.uri(), "bot-secret", "").unwrap();

        let error = client
            .start_typing("peer", "context-secret")
            .await
            .unwrap_err();

        assert!(error.to_string().contains("typing_ticket"));
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }
}
