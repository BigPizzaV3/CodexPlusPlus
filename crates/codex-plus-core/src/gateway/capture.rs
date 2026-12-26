//! 网关请求体实时采集与一键重放（内存环形缓冲区，默认关闭，零持久化）。
//!
//! - 默认关闭：[`CAPTURE_ENABLED`] 为 `false` 时，所有记录入口在首行即返回，不做内存分配与加锁；
//! - 仅存内存：最多保留最近 [`MAX_CAPTURES`] 条请求，每阶段上限 [`MAX_STAGE_BYTES`] 字节，
//!   超限按 UTF-8 字符边界安全截断；
//! - 严禁落盘与凭据留存：入站请求头仅保留安全白名单，URL / 路径中的 `?key=` 等敏感查询参数在写入前剥离；
//! - 支持两种重放模式：
//!   - [`ReplayTarget::Gateway`]：向本地回环网关地址重放，由服务端自动注入对应路径格式的认证头；
//!   - [`ReplayTarget::Direct`]：直接向指定共享供应商与模型发起单次请求（走 [`pipeline::attempt_once`]），
//!     不占限速名额、不写 Key 冷却 / 熔断、不改会话固定。

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::gateway::accounts;
use crate::gateway::anthropic_inbound;
use crate::gateway::apply;
use crate::gateway::chat_inbound;
use crate::gateway::gemini_inbound::{self, GeminiAction};
use crate::gateway::key_pool::{self, KeyLimits, KeyRef};
use crate::gateway::opencode;
use crate::gateway::pipeline::{self, GatewayRequest};
use crate::gateway::route::{self, GatewayCandidate};
use crate::gateway::server::split_gateway_path;
use crate::gateway::store::GatewaySettings;
use crate::protocol_proxy::{ProxySessionHeaders, UpstreamProxyResponse};
use crate::settings::{BackendSettings, RelayProfile};

/// 内存环形缓冲区最多保留的请求条数。
pub const MAX_CAPTURES: usize = 80;
/// 单个阶段（入站请求 / 出站请求 / 上游响应 / 下游响应）最多保留的字节数（192 KiB）。
pub const MAX_STAGE_BYTES: usize = 192 * 1024;
/// 重放读取响应体的最大字节数（1 MiB）。
pub const REPLAY_MAX_RESPONSE_BYTES: usize = 1024 * 1024;

/// 重放连接超时。
const REPLAY_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// 重放总超时（含建连、等待响应头与读取响应体）。
const REPLAY_TIMEOUT: Duration = Duration::from_secs(90);

/// 采集总开关：默认关闭，关闭状态下记录入口零开销直接返回。
static CAPTURE_ENABLED: AtomicBool = AtomicBool::new(false);

/// 允许保留在 `inbound_headers` 中的安全非敏感请求头白名单（全小写）。
const SAFE_INBOUND_HEADERS: &[&str] = &[
    "accept",
    "anthropic-beta",
    "anthropic-dangerous-direct-browser-access",
    "anthropic-version",
    "content-type",
    "http-referer",
    "openai-beta",
    "openai-organization",
    "openai-project",
    "originator",
    "session_id",
    "user-agent",
    "version",
    "x-client-request-id",
    "x-codex-beta-features",
    "x-codex-installation-id",
    "x-codex-parent-thread-id",
    "x-codex-plus-replay",
    "x-codex-turn-metadata",
    "x-codex-window-id",
    "x-openai-subagent",
    "x-stainless-arch",
    "x-stainless-lang",
    "x-stainless-os",
    "x-stainless-package-version",
    "x-stainless-runtime",
    "x-stainless-runtime-version",
    "x-title",
];

/// 查询参数中需要剥离的敏感键名（全小写）。
const SENSITIVE_QUERY_KEYS: &[&str] = &[
    "key",
    "api_key",
    "apikey",
    "token",
    "access_token",
    "auth",
    "secret",
    "x-api-key",
    "x-goog-api-key",
];

/// 返回当前是否开启了请求体采集。
pub fn is_enabled() -> bool {
    CAPTURE_ENABLED.load(Ordering::Relaxed)
}

/// 切换请求体采集开关。
pub fn set_enabled(enabled: bool) {
    CAPTURE_ENABLED.store(enabled, Ordering::Relaxed);
}

/// 单个阶段采集到的报文内容及截断信息。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CapturedBody {
    pub content: String,
    pub bytes: usize,
    pub truncated: bool,
}

/// 一条网关请求的完整四阶段请求/响应体快照。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestBodyCapture {
    pub id: String,
    pub timestamp_ms: u64,
    pub agent: String,
    pub method: String,
    pub path: String,
    pub wire_api: String,
    pub relay_id: String,
    pub relay_name: String,
    pub model: String,
    pub upstream_model: String,
    pub stream: bool,
    pub status_code: Option<u16>,
    pub upstream_status: Option<u16>,
    pub outbound_url: Option<String>,
    pub inbound_headers: BTreeMap<String, String>,
    pub inbound_request: Option<CapturedBody>,
    pub outbound_request: Option<CapturedBody>,
    pub upstream_response: Option<CapturedBody>,
    pub downstream_response: Option<CapturedBody>,
}

/// 重放目标模式。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "camelCase")]
pub enum ReplayTarget {
    /// 通过本地回环网关地址端到端重放（自动注入对应绑定 token）。
    Gateway,
    /// 直接向指定共享供应商与模型发起单次上游请求（无 Key 池 / 粘性副作用）。
    #[serde(rename_all = "camelCase")]
    Direct {
        relay_id: String,
        upstream_model: String,
    },
}

/// 一键重放请求参数。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReplayRequest {
    pub id: String,
    pub target: ReplayTarget,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub override_body: Option<String>,
}

/// 一键重放执行结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReplayResult {
    pub status_code: u16,
    pub duration_ms: u64,
    pub response_body: String,
    pub truncated: bool,
    pub target_label: String,
    pub replayed_path: String,
}

#[derive(Default)]
struct CaptureRingBuffer {
    order: VecDeque<String>,
    entries: HashMap<String, RequestBodyCapture>,
}

fn store() -> &'static Mutex<CaptureRingBuffer> {
    static STORE: OnceLock<Mutex<CaptureRingBuffer>> = OnceLock::new();
    STORE.get_or_init(Default::default)
}

fn lock_store() -> std::sync::MutexGuard<'static, CaptureRingBuffer> {
    store()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 开始记录一条新的网关请求（入站阶段）。未开启采集时直接返回。
#[allow(clippy::too_many_arguments)]
pub fn begin_capture(
    id: &str,
    agent: &str,
    method: &str,
    path: &str,
    model: &str,
    stream: bool,
    headers: &[(String, String)],
    body: &[u8],
) {
    if !is_enabled() {
        return;
    }
    let id = id.trim();
    if id.is_empty() {
        return;
    }
    let capture = RequestBodyCapture {
        id: id.to_string(),
        timestamp_ms: crate::launcher::current_time_ms(),
        agent: agent.to_string(),
        method: method.to_string(),
        path: sanitize_url_query(path),
        wire_api: String::new(),
        relay_id: String::new(),
        relay_name: String::new(),
        model: model.to_string(),
        upstream_model: String::new(),
        stream,
        status_code: None,
        upstream_status: None,
        outbound_url: None,
        inbound_headers: sanitize_inbound_headers(headers),
        inbound_request: Some(capture_body_from_bytes(body, MAX_STAGE_BYTES)),
        outbound_request: None,
        upstream_response: None,
        downstream_response: None,
    };
    let mut guard = lock_store();
    if guard.entries.contains_key(id) {
        guard.order.retain(|existing| existing != id);
    }
    while guard.order.len() >= MAX_CAPTURES {
        if let Some(evicted) = guard.order.pop_front() {
            guard.entries.remove(&evicted);
        }
    }
    guard.order.push_back(id.to_string());
    guard.entries.insert(id.to_string(), capture);
}

/// 记录发往上游的出站请求信息与请求体。未开启采集时直接返回。
pub fn record_outbound(
    id: &str,
    outbound_url: &str,
    wire_api: &str,
    relay_id: &str,
    relay_name: &str,
    upstream_model: &str,
    body: &[u8],
) {
    if !is_enabled() {
        return;
    }
    let id = id.trim();
    if id.is_empty() {
        return;
    }
    let mut guard = lock_store();
    let Some(entry) = guard.entries.get_mut(id) else {
        return;
    };
    entry.outbound_url = Some(sanitize_url_query(outbound_url));
    entry.wire_api = wire_api.to_string();
    entry.relay_id = relay_id.to_string();
    entry.relay_name = relay_name.to_string();
    entry.upstream_model = upstream_model.to_string();
    entry.outbound_request = Some(capture_body_from_bytes(body, MAX_STAGE_BYTES));
}

/// 一次性设置上游完整响应体与状态码。未开启采集时直接返回。
pub fn set_upstream_response(id: &str, status: u16, body: &[u8]) {
    if !is_enabled() {
        return;
    }
    let id = id.trim();
    if id.is_empty() {
        return;
    }
    let mut guard = lock_store();
    let Some(entry) = guard.entries.get_mut(id) else {
        return;
    };
    entry.upstream_status = Some(status);
    entry.upstream_response = Some(capture_body_from_bytes(body, MAX_STAGE_BYTES));
}

/// 追加上游流式响应分片：内容最多保留 [`MAX_STAGE_BYTES`] 字节，总字节数持续累计。
pub fn append_upstream_response(id: &str, status: Option<u16>, chunk: &[u8]) {
    if !is_enabled() {
        return;
    }
    let id = id.trim();
    if id.is_empty() {
        return;
    }
    let mut guard = lock_store();
    let Some(entry) = guard.entries.get_mut(id) else {
        return;
    };
    if let Some(code) = status {
        entry.upstream_status = Some(code);
    }
    let body = entry.upstream_response.get_or_insert_with(|| CapturedBody {
        content: String::new(),
        bytes: 0,
        truncated: false,
    });
    append_chunk(body, chunk, MAX_STAGE_BYTES);
}

/// 一次性设置回给客户端的下游完整响应体与状态码。未开启采集时直接返回。
pub fn set_downstream_response(id: &str, status: u16, body: &[u8]) {
    if !is_enabled() {
        return;
    }
    let id = id.trim();
    if id.is_empty() {
        return;
    }
    let mut guard = lock_store();
    let Some(entry) = guard.entries.get_mut(id) else {
        return;
    };
    entry.status_code = Some(status);
    entry.downstream_response = Some(capture_body_from_bytes(body, MAX_STAGE_BYTES));
}

/// 追加下游流式响应分片：内容最多保留 [`MAX_STAGE_BYTES`] 字节，总字节数持续累计。
pub fn append_downstream_response(id: &str, status: Option<u16>, chunk: &[u8]) {
    if !is_enabled() {
        return;
    }
    let id = id.trim();
    if id.is_empty() {
        return;
    }
    let mut guard = lock_store();
    let Some(entry) = guard.entries.get_mut(id) else {
        return;
    };
    if let Some(code) = status {
        entry.status_code = Some(code);
    }
    let body = entry.downstream_response.get_or_insert_with(|| CapturedBody {
        content: String::new(),
        bytes: 0,
        truncated: false,
    });
    append_chunk(body, chunk, MAX_STAGE_BYTES);
}

/// 按请求 id 读取已采集的请求体快照。
pub fn get_capture(id: &str) -> Option<RequestBodyCapture> {
    let id = id.trim();
    if id.is_empty() {
        return None;
    }
    lock_store().entries.get(id).cloned()
}

/// 判断指定请求 id 是否有已采集的请求体快照。
pub fn has_capture(id: &str) -> bool {
    let id = id.trim();
    if id.is_empty() {
        return false;
    }
    lock_store().entries.contains_key(id)
}

/// 返回当前缓冲区里全部已采集的请求 id 集合。
pub fn captured_ids() -> HashSet<String> {
    lock_store().entries.keys().cloned().collect()
}

/// 清空内存中全部已采集的请求体快照。
pub fn clear() {
    *lock_store() = CaptureRingBuffer::default();
}

/// 调用方已取得日志锁。删除文件期间暂停写入报文，提交失败时保留整批快照。
pub(crate) fn clear_after_log_removal(remove: impl FnOnce() -> std::io::Result<()>) -> std::io::Result<()> {
    let mut guard = lock_store();
    remove()?;
    *guard = CaptureRingBuffer::default();
    Ok(())
}

/// 通过本地网关地址端到端重放一条已采集的请求。
///
/// 由服务端根据目标路径自动注入认证头（Gemini 走 `x-goog-api-key`，Anthropic `/messages`
/// 走 `x-api-key`，其余走 `Authorization: Bearer <token>`），并附带 `x-codex-plus-replay: 1`。
pub async fn replay_via_gateway_url(
    base_origin: &str,
    capture: &RequestBodyCapture,
    token: &str,
    override_body: Option<&str>,
) -> anyhow::Result<ReplayResult> {
    validate_replayable(capture)?;
    let (body_bytes, _) = resolve_replay_json_body(capture, override_body)?;
    let base = base_origin.trim().trim_end_matches('/');
    if base.is_empty() {
        bail!("本地网关地址为空，无法执行重放");
    }
    let replayed_path = sanitize_url_query(&capture.path);
    let url = format!("{base}{replayed_path}");
    let client = build_replay_http_client(&url)?;

    let mut builder = client
        .post(&url)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .header("x-codex-plus-replay", "1");

    // 保留采集到的安全入站头（跳过 content-type 与 x-codex-plus-replay 避免重复）。
    for (name, value) in &capture.inbound_headers {
        let lower = name.trim().to_ascii_lowercase();
        if lower == "content-type"
            || lower == "x-codex-plus-replay"
            || !is_safe_inbound_header(&lower)
            || is_sensitive_header_name(&lower)
        {
            continue;
        }
        if !value.trim().is_empty() {
            builder = builder.header(lower.as_str(), value.trim());
        }
    }

    let token = token.trim();
    if !token.is_empty() {
        if is_gemini_path(&replayed_path) {
            builder = builder.header("x-goog-api-key", token);
        } else if is_anthropic_messages_path(&replayed_path) {
            builder = builder.header("x-api-key", token);
        } else {
            builder = builder.header(reqwest::header::AUTHORIZATION, format!("Bearer {token}"));
        }
    }

    let started = Instant::now();
    let (status_code, response_body, truncated) = tokio::time::timeout(REPLAY_TIMEOUT, async {
        let mut response = builder
            .body(body_bytes)
            .send()
            .await
            .with_context(|| format!("向本地网关重放请求失败：{url}"))?;
        let status = response.status().as_u16();
        let (text, truncated) =
            read_reqwest_body_bounded(&mut response, REPLAY_MAX_RESPONSE_BYTES).await?;
        Ok::<_, anyhow::Error>((status, text, truncated))
    })
    .await
    .map_err(|_| anyhow::anyhow!("重放请求超过 {} 秒未完成，已中止", REPLAY_TIMEOUT.as_secs()))??;

    let target_label = if capture.agent.trim().is_empty() {
        "本地网关".to_string()
    } else {
        format!("本地网关 ({})", capture.agent.trim())
    };

    Ok(ReplayResult {
        status_code,
        duration_ms: started.elapsed().as_millis() as u64,
        response_body,
        truncated,
        target_label,
        replayed_path,
    })
}

/// 直接向指定的网关共享供应商与上游模型重放一条请求（走 [`pipeline::attempt_once`]）。
///
/// 不占限速名额、不记 Key 冷却 / 熔断 / 测速、不修改会话固定，仅用于对照排查。
pub async fn replay_direct_to_provider(
    settings: &BackendSettings,
    gateway: &GatewaySettings,
    capture: &RequestBodyCapture,
    relay_id: &str,
    upstream_model: &str,
    override_body: Option<&str>,
) -> anyhow::Result<ReplayResult> {
    validate_replayable(capture)?;
    let (_, raw_json) = resolve_replay_json_body(capture, override_body)?;

    let provider = gateway
        .provider(relay_id)
        .with_context(|| format!("供应商不存在：{relay_id}"))?;
    let mut relay = provider.relay.clone();
    if relay.gateway_proxy.is_none() && !provider.proxy.trim().is_empty() {
        relay.gateway_proxy = Some(provider.proxy.clone());
    }
    let key_id = select_first_key(&mut relay);
    let model = resolve_direct_model(&relay, capture, upstream_model)?;

    let started = Instant::now();
    let (prepared, responses_body, upstream_path, is_stream) =
        tokio::time::timeout(REPLAY_TIMEOUT, async {
            let mut prepared = accounts::prepare_relay(&relay)
                .await
                .with_context(|| format!("准备供应商「{}」认证失败", relay.name))?;
            if let Err(reason) = opencode::prepare(&mut prepared, &model, None) {
                bail!("{reason}");
            }
            prepared.protocol = prepared.protocol_for_model(&model);
            let (mut responses_body, upstream_path) =
                build_direct_responses_body(capture, &raw_json, &model)?;
            responses_body["model"] = Value::String(model.clone());
            let is_stream = responses_body
                .get("stream")
                .and_then(Value::as_bool)
                .unwrap_or(capture.stream);
            Ok::<_, anyhow::Error>((prepared, responses_body, upstream_path, is_stream))
        })
        .await
        .map_err(|_| anyhow::anyhow!("准备直连重放超过 {} 秒，已中止", REPLAY_TIMEOUT.as_secs()))??;

    let provider_label = if prepared.name.trim().is_empty() {
        prepared.id.clone()
    } else {
        prepared.name.trim().to_string()
    };

    let candidate = GatewayCandidate {
        key: KeyRef {
            relay_id: prepared.id.clone(),
            key_id,
            purpose: Default::default(),
            fingerprint: 0,
        },
        relay: prepared,
        upstream_model: model.clone(),
        window: None,
        max_output_tokens: None,
        limits: KeyLimits::default(),
    };
    let request = GatewayRequest {
        responses_body,
        anthropic: None,
        user_agent: capture.inbound_headers.get("user-agent").map(String::as_str),
        session_headers: ProxySessionHeaders::default(),
        live_request_id: None,
        auto_retry: false,
        is_stream,
        upstream_path,
        client: None,
        queue_timeout: Duration::ZERO,
    };

    let remaining = REPLAY_TIMEOUT.saturating_sub(started.elapsed());
    let (status_code, response_body, truncated) = tokio::time::timeout(remaining, async {
        let (mut response, _class) = pipeline::attempt_once(settings, &candidate, &request).await?;
        let status = response.status_code;
        let (text, truncated) =
            read_upstream_proxy_body_bounded(&mut response, REPLAY_MAX_RESPONSE_BYTES).await?;
        Ok::<_, anyhow::Error>((status, text, truncated))
    })
    .await
    .map_err(|_| anyhow::anyhow!("直连重放超过 {} 秒未完成，已中止", REPLAY_TIMEOUT.as_secs()))??;

    Ok(ReplayResult {
        status_code,
        duration_ms: started.elapsed().as_millis() as u64,
        response_body,
        truncated,
        target_label: format!("直连 {provider_label} / {model}"),
        replayed_path: upstream_path.to_string(),
    })
}

/// 校验采集记录是否支持 JSON 重放。
fn validate_replayable(capture: &RequestBodyCapture) -> anyhow::Result<()> {
    let method = capture.method.trim();
    if !method.is_empty() && !method.eq_ignore_ascii_case("POST") {
        bail!("当前请求方法 {method} 不支持重放，仅支持 POST JSON 请求");
    }
    let clean_path = strip_query_and_fragment(&capture.path);
    if clean_path.is_empty() || !clean_path.starts_with('/') {
        bail!("缺少可重放的请求路径");
    }
    let lower = clean_path.to_ascii_lowercase();
    if lower.contains("/images/edits") {
        bail!("不支持重放 /images/edits（multipart 图像编辑请求无法按 JSON 重放）");
    }
    if lower.contains("/audio/") {
        bail!("不支持重放音频上传类接口（{clean_path}）");
    }
    Ok(())
}

/// 解析重放请求体（优先使用 `override_body`，否则取已采集的 `inbound_request`），并校验为合法 JSON。
fn resolve_replay_json_body(
    capture: &RequestBodyCapture,
    override_body: Option<&str>,
) -> anyhow::Result<(Vec<u8>, Value)> {
    if let Some(raw) = override_body {
        let parsed: Value =
            serde_json::from_str(raw).context("编辑后的重放请求体不是有效的 JSON")?;
        return Ok((raw.as_bytes().to_vec(), parsed));
    }
    let Some(inbound) = capture.inbound_request.as_ref() else {
        bail!("该请求没有记录入站请求体，无法重放");
    };
    if inbound.truncated {
        bail!("原始请求体超出采集上限已被截断，无法直接重放；请编辑为完整 JSON 后重试");
    }
    let parsed: Value = serde_json::from_str(&inbound.content)
        .context("采集到的原始请求体不是有效的 JSON，无法重放")?;
    Ok((inbound.content.as_bytes().to_vec(), parsed))
}

/// 将采集到的不同入站协议请求体转换为 Responses 格式，供直连 `pipeline::attempt_once` 使用。
fn build_direct_responses_body(
    capture: &RequestBodyCapture,
    raw_json: &Value,
    target_model: &str,
) -> anyhow::Result<(Value, &'static str)> {
    let clean_path = strip_query_and_fragment(&capture.path);
    let tail = split_gateway_path(clean_path)
        .map(|(_, tail)| tail)
        .unwrap_or_else(|| clean_path.to_string());

    if let Some((path_model, action)) = gemini_inbound::parse_gemini_path(&tail) {
        if raw_json.get("contents").is_some() || raw_json.get("input").is_none() {
            let stream = matches!(action, GeminiAction::StreamGenerate);
            let source_model = if path_model.trim().is_empty() {
                target_model
            } else {
                path_model.as_str()
            };
            let converted = gemini_inbound::gemini_to_responses(source_model, raw_json, stream)?;
            return Ok((converted, "/responses"));
        }
        return Ok((raw_json.clone(), "/responses"));
    }

    if is_anthropic_messages_path(clean_path) {
        if raw_json.get("messages").is_some() || raw_json.get("input").is_none() {
            let converted = anthropic_inbound::anthropic_to_responses(raw_json)?;
            return Ok((converted, "/responses"));
        }
        return Ok((raw_json.clone(), "/responses"));
    }

    if tail.eq_ignore_ascii_case("/chat/completions")
        || clean_path.to_ascii_lowercase().ends_with("/chat/completions")
    {
        if raw_json.get("messages").is_some() || raw_json.get("input").is_none() {
            let converted = chat_inbound::chat_to_responses(raw_json)?;
            return Ok((converted, "/responses"));
        }
        return Ok((raw_json.clone(), "/responses"));
    }

    let upstream_path = if tail.eq_ignore_ascii_case("/responses/compact")
        || clean_path
            .to_ascii_lowercase()
            .ends_with("/responses/compact")
    {
        "/responses/compact"
    } else {
        "/responses"
    };
    Ok((raw_json.clone(), upstream_path))
}

fn resolve_direct_model(
    relay: &RelayProfile,
    capture: &RequestBodyCapture,
    upstream_model: &str,
) -> anyhow::Result<String> {
    let requested = upstream_model.trim();
    if !requested.is_empty() {
        return Ok(requested.to_string());
    }
    let captured = capture.upstream_model.trim();
    if !captured.is_empty() {
        return Ok(captured.to_string());
    }
    if let Some(first) = route::chat_models(relay).into_iter().next() {
        return Ok(first);
    }
    bail!("未指定上游模型，且供应商「{}」还没有配置可用模型", relay.name)
}

/// 选择该供应商当前排第一的 Key（不看冷却、不推进轮询，和 `probe::select_key` 一致）。
fn select_first_key(relay: &mut RelayProfile) -> String {
    let keys = apply::provider_keys(relay);
    if let Some(first) = key_pool::expand_keys(relay).into_iter().next() {
        *relay = first.relay;
    }
    if keys.is_empty() {
        return String::new();
    }
    let current = relay
        .api_keys
        .iter()
        .find(|entry| !relay.api_key.trim().is_empty() && entry.api_key.trim() == relay.api_key.trim())
        .map(|entry| entry.id.clone());
    match current {
        Some(id) => {
            relay.active_api_key_id = id.clone();
            id
        }
        None => keys[0].id.clone(),
    }
}

fn build_replay_http_client(target_url: &str) -> anyhow::Result<reqwest::Client> {
    let ua = format!("CodexPlusPlus-Replay/{}", env!("CARGO_PKG_VERSION"));
    if is_loopback_url(target_url) {
        let builder = reqwest::Client::builder()
            .user_agent(ua)
            .connect_timeout(REPLAY_CONNECT_TIMEOUT)
            .timeout(REPLAY_TIMEOUT);
        crate::http_client::build_with_relay_proxy(builder, Some("direct"))
    } else {
        crate::http_client::proxied_client_for_url_with_timeouts(
            &ua,
            target_url,
            REPLAY_CONNECT_TIMEOUT,
            REPLAY_TIMEOUT,
        )
    }
}

fn is_loopback_url(url: &str) -> bool {
    let Some((_, rest)) = url.split_once("://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host = if let Some(bracketed) = authority.strip_prefix('[') {
        bracketed.split(']').next().unwrap_or_default()
    } else {
        authority.split(':').next().unwrap_or_default()
    };
    host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1" || host == "::1"
}

fn is_gemini_path(path: &str) -> bool {
    let clean = strip_query_and_fragment(path);
    if let Some((_, tail)) = split_gateway_path(clean)
        && gemini_inbound::parse_gemini_path(&tail).is_some()
    {
        return true;
    }
    if gemini_inbound::parse_gemini_path(clean).is_some() {
        return true;
    }
    let lower = clean.to_ascii_lowercase();
    lower.contains("/v1beta/models/")
        || lower.contains(":generatecontent")
        || lower.contains(":streamgeneratecontent")
        || lower.contains(":counttokens")
}

fn is_anthropic_messages_path(path: &str) -> bool {
    let clean = strip_query_and_fragment(path).trim_end_matches('/');
    let lower = clean.to_ascii_lowercase();
    lower.ends_with("/messages") || lower.ends_with("/messages/count_tokens")
}

fn strip_query_and_fragment(path: &str) -> &str {
    path.split(['?', '#']).next().unwrap_or(path)
}

/// 剥离路径或 URL 查询串里的敏感参数（如 `?key=...`），保留其他无害参数（如 `?alt=sse`）。
fn sanitize_url_query(raw: &str) -> String {
    let (without_fragment, fragment) = match raw.split_once('#') {
        Some((before, frag)) => (before, Some(frag)),
        None => (raw, None),
    };
    let Some((base, query)) = without_fragment.split_once('?') else {
        return raw.to_string();
    };
    let kept: Vec<&str> = query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .filter(|pair| {
            let key = pair
                .split_once('=')
                .map_or(*pair, |(k, _)| k)
                .trim()
                .to_ascii_lowercase();
            !is_sensitive_query_key(&key)
        })
        .collect();
    let mut sanitized = if kept.is_empty() {
        base.to_string()
    } else {
        format!("{base}?{}", kept.join("&"))
    };
    if let Some(frag) = fragment {
        sanitized.push('#');
        sanitized.push_str(frag);
    }
    sanitized
}

fn is_sensitive_query_key(lower_key: &str) -> bool {
    SENSITIVE_QUERY_KEYS.contains(&lower_key)
        || lower_key.contains("secret")
        || lower_key.contains("token")
        || lower_key.ends_with("_key")
        || lower_key.ends_with("-key")
}

/// 仅保留安全白名单中的入站请求头，彻底过滤所有凭据、Cookie 与未知敏感头。
fn sanitize_inbound_headers(headers: &[(String, String)]) -> BTreeMap<String, String> {
    let mut sanitized = BTreeMap::new();
    for (name, value) in headers {
        let key = name.trim().to_ascii_lowercase();
        let value = value.trim();
        if key.is_empty() || value.is_empty() {
            continue;
        }
        if !is_safe_inbound_header(&key) || is_sensitive_header_name(&key) {
            continue;
        }
        sanitized.insert(key, value.to_string());
    }
    sanitized
}

fn is_safe_inbound_header(lower_name: &str) -> bool {
    SAFE_INBOUND_HEADERS.contains(&lower_name)
}

fn is_sensitive_header_name(lower_name: &str) -> bool {
    matches!(
        lower_name,
        "authorization"
            | "proxy-authorization"
            | "x-api-key"
            | "x-goog-api-key"
            | "cookie"
            | "set-cookie"
            | "x-auth-token"
    ) || lower_name.contains("secret")
        || lower_name.contains("token")
        || lower_name.contains("key")
        || lower_name.contains("cookie")
        || lower_name.contains("password")
        || lower_name.contains("credential")
}

fn capture_body_from_bytes(bytes: &[u8], max_bytes: usize) -> CapturedBody {
    let (content, truncated) = lossy_truncated_utf8(bytes, max_bytes);
    CapturedBody {
        content,
        bytes: bytes.len(),
        truncated,
    }
}

fn append_chunk(body: &mut CapturedBody, chunk: &[u8], max_bytes: usize) {
    body.bytes = body.bytes.saturating_add(chunk.len());
    if chunk.is_empty() || body.truncated {
        return;
    }
    let remaining = max_bytes.saturating_sub(body.content.len());
    if remaining == 0 {
        body.truncated = true;
        return;
    }
    let (piece, truncated) = lossy_truncated_utf8(chunk, remaining);
    if body.content.len() + piece.len() <= max_bytes {
        body.content.push_str(&piece);
        if truncated {
            body.truncated = true;
        }
    } else {
        let allow = max_bytes.saturating_sub(body.content.len());
        let cut = floor_char_boundary(&piece, allow);
        body.content.push_str(&piece[..cut]);
        body.truncated = true;
    }
}

/// 将任意字节序列按 `max_bytes` 上限安全转为 UTF-8 字符串，避免在多字节字符中间截断。
fn lossy_truncated_utf8(bytes: &[u8], max_bytes: usize) -> (String, bool) {
    if bytes.len() <= max_bytes {
        let lossy = String::from_utf8_lossy(bytes);
        if lossy.len() <= max_bytes {
            return (lossy.into_owned(), false);
        }
        let cut = floor_char_boundary(&lossy, max_bytes);
        return (lossy[..cut].to_string(), true);
    }
    let slice = &bytes[..max_bytes];
    let safe_slice = match std::str::from_utf8(slice) {
        Ok(valid) => return (valid.to_string(), true),
        Err(err) if err.error_len().is_none() => &slice[..err.valid_up_to()],
        Err(_) => trim_incomplete_utf8_tail(slice),
    };
    let lossy = String::from_utf8_lossy(safe_slice);
    if lossy.len() <= max_bytes {
        (lossy.into_owned(), true)
    } else {
        let cut = floor_char_boundary(&lossy, max_bytes);
        (lossy[..cut].to_string(), true)
    }
}

/// 如果字节切片末尾被截断在多字节 UTF-8 字符的中间，裁掉这段不完整的尾字节。
fn trim_incomplete_utf8_tail(slice: &[u8]) -> &[u8] {
    if slice.is_empty() {
        return slice;
    }
    let lookback = slice.len().min(4);
    let tail_start = slice.len() - lookback;
    for offset in (tail_start..slice.len()).rev() {
        let byte = slice[offset];
        // 续字节（10xxxxxx），继续往前找首字节。
        if (byte & 0xC0) == 0x80 {
            continue;
        }
        let expected_len = if byte < 0x80 {
            1
        } else if (byte & 0xE0) == 0xC0 {
            2
        } else if (byte & 0xF0) == 0xE0 {
            3
        } else if (byte & 0xF8) == 0xF0 {
            4
        } else {
            return slice;
        };
        let available = slice.len() - offset;
        return if available < expected_len {
            &slice[..offset]
        } else {
            slice
        };
    }
    slice
}

fn floor_char_boundary(text: &str, mut index: usize) -> usize {
    if index >= text.len() {
        return text.len();
    }
    while index > 0 && !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

fn push_bounded(buf: &mut Vec<u8>, truncated: &mut bool, slice: &[u8], limit: usize) -> bool {
    if slice.is_empty() {
        return false;
    }
    if buf.len() >= limit {
        *truncated = true;
        return true;
    }
    let remaining = limit - buf.len();
    if slice.len() > remaining {
        buf.extend_from_slice(&slice[..remaining]);
        *truncated = true;
        return true;
    }
    buf.extend_from_slice(slice);
    false
}

async fn read_reqwest_body_bounded(
    response: &mut reqwest::Response,
    limit: usize,
) -> anyhow::Result<(String, bool)> {
    let mut buf = Vec::new();
    let mut truncated = false;
    while let Some(chunk) = response.chunk().await.context("读取重放响应体失败")? {
        if push_bounded(&mut buf, &mut truncated, &chunk, limit) {
            break;
        }
    }
    let text = if truncated {
        let safe = trim_incomplete_utf8_tail(&buf);
        String::from_utf8_lossy(safe).into_owned()
    } else {
        String::from_utf8_lossy(&buf).into_owned()
    };
    Ok((text, truncated))
}

async fn read_upstream_proxy_body_bounded(
    response: &mut UpstreamProxyResponse,
    limit: usize,
) -> anyhow::Result<(String, bool)> {
    let prefix = std::mem::take(&mut response.stream_prefix);
    let mut buf = Vec::new();
    let mut truncated = false;

    let mut reached_limit = push_bounded(&mut buf, &mut truncated, &prefix, limit);

    if let Some(buffered) = response.buffered_body.take() {
        if !reached_limit {
            push_bounded(&mut buf, &mut truncated, &buffered, limit);
        }
    } else if let Some(mut inner) = response.response.take() {
        while !reached_limit {
            match inner.chunk().await.context("读取直连上游响应体失败")? {
                Some(chunk) => {
                    reached_limit = push_bounded(&mut buf, &mut truncated, &chunk, limit);
                }
                None => break,
            }
        }
    }

    let text = if truncated {
        let safe = trim_incomplete_utf8_tail(&buf);
        String::from_utf8_lossy(safe).into_owned()
    } else {
        String::from_utf8_lossy(&buf).into_owned()
    };
    Ok((text, truncated))
}
