//! 共享供应商的「测试」：给一家供应商发一条很短的请求，看它能不能答、多快答。
//!
//! 走网关真实请求的同一条路：账号类供应商先换 token（[`accounts::prepare_relay`]）、
//! OpenCode 按模型换协议和地址，再交给候选循环用的 [`pipeline::attempt_once`]——
//! ChatGPT 后端的请求整理、Responses → Chat / Anthropic 的协议转换、供应商自己的代理（含直连）
//! 和认证都与真实请求一致，这里不另拼一套协议。
//!
//! 和真实请求不同的地方：不占限速名额（RPM / 并发）、不记 Key 冷却 / 停用 / 熔断、不记测速、
//! 不改会话固定、不写路由动态、不记额度；也不经过网关的 HTTP 入口，
//! 所以请求日志和用量统计里都没有这次测试。只有本机单独选择复测恢复，才可能解除旧的模型限流。

use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use base64::Engine;
use serde::Serialize;
use serde_json::{Value, json};

use crate::gateway::accounts;
use crate::gateway::apply;
use crate::gateway::key_pool::{self, FailureClass, KeyLimits, KeyRef};
use crate::gateway::opencode;
use crate::gateway::pipeline::{self, GatewayRequest};
use crate::gateway::route::{self, GatewayCandidate};
use crate::gateway::store::GatewaySettings;
use crate::protocol_proxy::{ProxySessionHeaders, UpstreamProxyResponse, UpstreamWireApi};
use crate::settings::{BackendSettings, RelayProfile, RelayProtocol};

/// 一次测试最多等多久（含换 token、等响应头和读完回复）。
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(60);
/// 让模型只回一个词：输出很短，花不了几个 token。
const PROBE_PROMPT: &str = "Reply with the single word: OK";
/// 输出上限。Responses 接口的下限是 16；推理模型会先花掉一些在思考上，留一点余量。
const PROBE_MAX_OUTPUT_TOKENS: u64 = 32;
/// 回复、错误原文给界面看的长度上限（字符）。
const REPLY_LIMIT: usize = 200;
const ERROR_LIMIT: usize = 600;
/// 最多读多少响应字节：测试的回复本来就很短，读到这么多还没完就不读了。
const BODY_LIMIT: usize = 512 * 1024;

/// 一次测试的结果。Key 原文不在里面，只有标识、名称和末 4 位。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProbeResult {
    pub ok: bool,
    /// 失败的大类，界面按它给排查提示；成功时为空。
    /// `auth` / `not_found` / `rate_limited` / `quota` / `timeout` / `connect` / `server` /
    /// `client` / `stream` / `other`。
    pub category: String,
    /// 上游的 HTTP 状态码；请求没发出去或没收到响应时为空。
    pub http_status: Option<u16>,
    /// 发给上游的模型名。
    pub model: String,
    /// 仅记录上游实际返回的标识；不要用请求模型名兜底。
    pub reported_models: Vec<ReportedModel>,
    pub audio: bool,
    /// 实际和上游说的协议：`responses` / `chat` / `anthropic`。
    pub wire_api: String,
    /// 从开始测试到收到第一段输出（文字或思考）的毫秒数；没收到输出时为空。
    pub first_token_ms: Option<u64>,
    /// 从开始测试到读完回复（或失败、超时）的毫秒数。
    pub total_ms: u64,
    /// 回复的文字（截断）。
    pub reply: String,
    pub reply_truncated: bool,
    /// 流里出现过思考增量（Responses 的 reasoning delta、Chat 的 `reasoning_content`、
    /// Anthropic 的 thinking delta）。推理档位验证用它判断「这一档有没有真的思考」。
    pub saw_reasoning: bool,
    /// 上游报的思考 token 数；协议里没有这个字段（Anthropic）时为 `None`。
    pub reasoning_tokens: Option<u64>,
    /// 探测绕过本地冷却。成功后只读本次实际凭据与模型的剩余时间，避免误判为对话已恢复。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cooldown_seconds: Option<u64>,
    pub can_recover_rate_limit: bool,
    pub rate_limit_recovered: bool,
    #[serde(skip)]
    pub completed: bool,
    /// 失败时上游的错误原文或本地错误（截断）。
    pub error: String,
    /// 本次用的 Key 的标识（同供应商详情里 Key 列表的标识）；不用 Key 的供应商为空。
    pub key_id: String,
    /// 本次用的 Key 的名称（有多个 Key 时才有）。
    pub key_name: String,
    /// 本次用的 Key 的末 4 位（Key 太短时不给）。
    pub key_tail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReportedModel {
    pub source: &'static str,
    pub model: String,
}

pub(super) fn observe_model(models: &mut Vec<ReportedModel>, source: &'static str, model: &str) {
    let model = model.trim();
    if model.is_empty() || model.len() > 512 || model.chars().any(char::is_control)
        || models.len() >= 12 || models.iter().any(|item| item.source == source && item.model == model)
    {
        return;
    }
    models.push(ReportedModel { source, model: model.to_owned() });
}

pub(super) fn observe_payload(models: &mut Vec<ReportedModel>, value: &Value) {
    for (source, pointer) in [("response.headers", "/response/headers"), ("headers", "/headers")] {
        if let Some(headers) = value.pointer(pointer).and_then(Value::as_object) {
            for (name, header) in headers {
                if (name.eq_ignore_ascii_case("openai-model") || name.eq_ignore_ascii_case("x-openai-model"))
                    && let Some(model) = header.as_str().or_else(|| header.get(0)?.as_str())
                {
                    observe_model(models, source, model);
                }
            }
        }
    }
    for (source, pointer) in [
        ("response.model", "/response/model"), ("model", "/model"),
        ("message.model", "/message/model"), ("modelVersion", "/modelVersion"),
    ] {
        if let Some(model) = value.pointer(pointer).and_then(Value::as_str) {
            observe_model(models, source, model);
        }
    }
}

#[derive(Default)]
pub struct ProbeOptions<'a> {
    pub key_id: Option<&'a str>,
    pub account_id: Option<&'a str>,
    pub audio: bool,
    /// 仅本机管理器明确点「复测并恢复」时置位。
    pub recover_rate_limit: bool,
}

/// 测试池里的一家供应商：`model` 为空时用它的默认模型；`key_id` 给了就只用这个 Key。
///
/// `Err` 只表示没法测（供应商或 Key 不在了、没有模型）；上游答不上来、超时等都在结果里。
pub async fn probe_provider(
    settings: &BackendSettings,
    gateway: &GatewaySettings,
    relay_id: &str,
    model: &str,
    key_id: Option<&str>,
) -> anyhow::Result<ProbeResult> {
    probe_provider_with_timeout(settings, gateway, relay_id, model, key_id, PROBE_TIMEOUT).await
}

/// 同 [`probe_provider`]，超时由调用方给。
pub async fn probe_provider_with_timeout(
    settings: &BackendSettings,
    gateway: &GatewaySettings,
    relay_id: &str,
    model: &str,
    key_id: Option<&str>,
    timeout: Duration,
) -> anyhow::Result<ProbeResult> {
    probe_with_options(
        settings, gateway, relay_id, model, ProbeOptions { key_id, ..Default::default() }, timeout,
    ).await
}

pub async fn probe_with_options(
    settings: &BackendSettings,
    gateway: &GatewaySettings,
    relay_id: &str,
    model: &str,
    options: ProbeOptions<'_>,
    timeout: Duration,
) -> anyhow::Result<ProbeResult> {
    let provider = gateway
        .provider(relay_id)
        .with_context(|| format!("供应商不存在：{relay_id}"))?;
    let mut relay = provider.relay.clone();
    let model = pick_model(&relay, model)?;
    let used_key = if let Some(id) = options.account_id {
        if options.key_id.is_some() || !crate::official_login::member_uses_official_login_transport(&relay) {
            bail!("仅 ChatGPT 订阅支持指定账号测试");
        }
        relay = key_pool::expand_keys(&relay).into_iter()
            .find(|candidate| candidate.key.key_id == id)
            .context("测试账号已变更，请刷新供应商列表")?.relay;
        String::new()
    } else {
        select_key(&mut relay, options.key_id)?
    };
    if options.audio && (!model.eq_ignore_ascii_case("gpt-6.3-astra")
        || !crate::official_login::member_uses_official_login_transport(&relay)
        || relay.protocol_for_model(&model) != RelayProtocol::Responses)
    {
        bail!("音频测试仅适用于 ChatGPT 订阅的 GPT-6.3-Astra");
    }
    let mut result = ProbeResult {
        model: model.clone(),
        audio: options.audio,
        wire_api: protocol_label(&relay).to_string(),
        ..ProbeResult::default()
    };
    if !used_key.is_empty() {
        result.key_id = used_key;
        if let Some((name, tail)) = crate::relay_config::relay_test_key_identity(&relay) {
            result.key_name = name.unwrap_or_default();
            result.key_tail = tail;
        }
    }
    let started = Instant::now();
    if let Err(error) = super::quota::dispatch_decision(gateway, &relay) {
        fail(&mut result, "subscription_policy", &error.to_string());
        result.total_ms = elapsed_ms(started);
        return Ok(result);
    }
    let finished =
        tokio::time::timeout(timeout, run(settings, &relay, &model, started, &mut result)).await;
    if finished.is_err() {
        result.ok = false;
        result.category = "timeout".to_string();
        result.error = format!("{} 秒内没有完成，已放弃这次测试", timeout.as_secs());
    }
    if result.ok {
        if let Some(selected) = key_pool::expand_keys(&relay).first() {
            if !options.audio && result.completed && !result.reply.trim().is_empty()
                && key_pool::probe_rate_limit(&selected.key, &model, started, options.recover_rate_limit)
            {
                result.rate_limit_recovered = options.recover_rate_limit;
                result.can_recover_rate_limit = !options.recover_rate_limit;
            }
            result.cooldown_seconds = key_pool::cooling_remaining(&selected.key, &model, Instant::now())
                .map(|remaining| remaining.as_secs() + u64::from(remaining.subsec_nanos() > 0));
        }
    }
    result.total_ms = elapsed_ms(started);
    Ok(result)
}

/// 测哪个模型：没指定时用默认模型（模型列表的第一个能聊天的）。
pub(super) fn pick_model(relay: &RelayProfile, model: &str) -> anyhow::Result<String> {
    let model = model.trim();
    if !model.is_empty() {
        return Ok(model.to_string());
    }
    match route::chat_models(relay).into_iter().next() {
        Some(model) => Ok(model),
        None => bail!("这个供应商还没有模型，先在「模型」一行添加"),
    }
}

/// 把 `relay` 换成这次要用的 Key，返回它的标识（不用 Key 的供应商返回空串）。
///
/// 指定了标识就只用那个 Key；没指定时和网关排第一的一样：当前选中的 Key
/// （不看冷却、不推进轮询，测试本身就是为了看它现在能不能用）。
pub(super) fn select_key(relay: &mut RelayProfile, key_id: Option<&str>) -> anyhow::Result<String> {
    let keys = apply::provider_keys(relay);
    if let Some(id) = key_id.map(str::trim).filter(|id| !id.is_empty()) {
        if keys.is_empty() {
            bail!("这个供应商不用 API Key，不能按 Key 测试");
        }
        if !keys.iter().any(|key| key.id == id) {
            bail!("这个 Key 已经不在了，刷新后再试");
        }
        // 旧数据只有 `api_key`、没有命名 Key 时，唯一的那个 Key（标识 default）就是它本身。
        if let Some(entry) = relay.api_keys.iter().find(|entry| entry.id == id) {
            relay.api_key = entry.api_key.trim().to_string();
            relay.active_api_key_id = id.to_string();
        }
        return Ok(id.to_string());
    }
    if let Some(first) = key_pool::expand_keys(relay).into_iter().next() {
        *relay = first.relay;
    }
    if keys.is_empty() {
        return Ok(String::new());
    }
    let current = relay
        .api_keys
        .iter()
        .find(|entry| {
            !relay.api_key.trim().is_empty() && entry.api_key.trim() == relay.api_key.trim()
        })
        .map(|entry| entry.id.clone());
    match current {
        Some(id) => {
            relay.active_api_key_id = id.clone();
            Ok(id)
        }
        None => Ok(keys[0].id.clone()),
    }
}

async fn run(
    settings: &BackendSettings,
    relay: &RelayProfile,
    model: &str,
    started: Instant,
    result: &mut ProbeResult,
) {
    // 账号类供应商（Copilot、Grok、ChatGPT API）先换好短期 token，和真实请求一样。
    let mut prepared = match accounts::prepare_relay(relay).await {
        Ok(prepared) => prepared,
        Err(error) => {
            fail(result, "auth", &crate::protocol_proxy::error_chain(&error));
            return;
        }
    };
    // OpenCode Go / Zen：按模型换成它所在的协议和地址。
    if let Err(reason) = opencode::prepare(&mut prepared, model, None) {
        fail(result, "not_found", &reason);
        return;
    }
    prepared.protocol = prepared.protocol_for_model(model);
    result.wire_api = protocol_label(&prepared).to_string();
    let candidate = GatewayCandidate {
        key: KeyRef {
            relay_id: prepared.id.clone(),
            key_id: if relay.account_id.is_empty() { result.key_id.clone() } else { relay.account_id.clone() },
            purpose: Default::default(),
            fingerprint: 0,
        },
        relay: prepared,
        upstream_model: model.to_string(),
        window: None,
        max_output_tokens: None,
        limits: KeyLimits::default(),
    };
    let request = GatewayRequest {
        responses_body: if result.audio { audio_probe_body(model) } else { probe_body(model) },
        anthropic: None,
        user_agent: None,
        session_headers: ProxySessionHeaders::default(),
        live_request_id: None,
        // 不做「请求避震」重试：测试要看上游第一次的真实答复。
        auto_retry: false,
        is_stream: true,
        upstream_path: "/responses",
        client: None,
        queue_timeout: Duration::ZERO,
    };
    match pipeline::attempt_once(settings, &candidate, &request).await {
        Err(error) => {
            fail(
                result,
                transport_category(&error),
                &crate::protocol_proxy::error_chain(&error),
            );
        }
        Ok((mut response, class)) => {
            if let Some(inner) = response.response.as_ref() {
                for name in ["openai-model", "x-openai-model"] {
                    if let Some(model) = inner.headers().get(name).and_then(|value| value.to_str().ok()) {
                        observe_model(&mut result.reported_models, name, model);
                    }
                }
            }
            result.http_status = Some(response.status_code);
            result.wire_api = wire_label(response.wire_api).to_string();
            if super::copilot_auto::is_alias(model)
                && accounts::relay_account_kind(relay).as_deref() == Some("copilot")
                && let Some(trace) = response.request_trace.as_ref()
                && trace.upstream_model_bound && !trace.upstream_model.is_empty()
            {
                observe_model(&mut result.reported_models, "Copilot Auto", &trace.upstream_model);
            }
            if class.is_some() || !response.is_success() {
                let body = response.read_body().await.unwrap_or_default();
                if let Ok(value) = serde_json::from_slice::<Value>(&body) {
                    observe_payload(&mut result.reported_models, &value);
                }
                let category = failure_category(response.status_code, class.as_ref(), &body);
                let text = String::from_utf8_lossy(&body);
                let text = if text.trim().is_empty() {
                    format!("上游返回 HTTP {}，没有错误内容", response.status_code)
                } else {
                    text.trim().to_string()
                };
                fail(result, category, &text);
                return;
            }
            let read = read_reply(&mut response, started).await;
            result.reported_models.extend(read.reported_models);
            result.first_token_ms = read.first_token_ms;
            result.saw_reasoning = read.saw_reasoning;
            result.reasoning_tokens = read.reasoning_tokens;
            if let Some(error) = read.error {
                fail(result, stream_error_category(&error), &error);
                return;
            }
            if result.audio && !read.completed {
                fail(result, "stream", "未收到完整的音频测试响应");
                return;
            }
            result.ok = true;
            result.category.clear();
            result.completed = read.completed;
            result.reply = read.reply;
            result.reply_truncated = read.reply_truncated;
        }
    }
}

/// 与普通可用性测试互斥。仅使用本地合成的半秒单音，不读取录音或会话内容。
fn audio_probe_body(model: &str) -> Value {
    let pcm: Vec<u8> = (0..8000)
        .flat_map(|i| {
            let phase = std::f32::consts::TAU * 440.0 * i as f32 / 16000.0;
            ((phase.sin() * 4096.0) as i16).to_le_bytes()
        })
        .collect();
    let wav = crate::dictation::pcm16_mono_16khz_wav(&pcm);
    let encoded = base64::engine::general_purpose::STANDARD.encode(wav);
    let mut body = probe_body(model);
    body["input"][0]["content"].as_array_mut().expect("probe content array").push(json!({
        "type": "input_audio", "audio_url": format!("data:audio/wav;base64,{encoded}")
    }));
    body
}

/// 测试请求体（Responses 格式，网关按供应商协议转换）：一句话、流式、输出上限很小。
fn probe_body(model: &str) -> Value {
    json!({
        "model": model,
        "input": [{
            "type": "message",
            "role": "user",
            "content": [{ "type": "input_text", "text": PROBE_PROMPT }]
        }],
        "max_output_tokens": PROBE_MAX_OUTPUT_TOKENS,
        "stream": true
    })
}

/// 读完一条回复得到的全部东西：文字、首字时间、思考信号的痕迹与用量。
#[derive(Default)]
pub(super) struct ReplyRead {
    pub(super) reported_models: Vec<ReportedModel>,
    pub(super) completed: bool,
    pub(super) reply: String,
    pub(super) reply_truncated: bool,
    pub(super) first_token_ms: Option<u64>,
    /// 读流时出错（错误原文）；有值时这条请求算失败。
    pub(super) error: Option<String>,
    pub(super) saw_reasoning: bool,
    pub(super) reasoning_tokens: Option<u64>,
    pub(super) reasoning_chars: usize,
    pub(super) input_tokens: Option<u64>,
    pub(super) output_tokens: Option<u64>,
}

fn successful_stop(value: &Value) -> bool {
    value.pointer("/choices/0/finish_reason").is_some_and(|r| r == "stop")
        || value.pointer("/candidates/0/finishReason").is_some_and(|r| r == "STOP")
        || value.get("stop_reason").is_some_and(|r| r == "end_turn")
}

/// 读完成功的回复：记首字时间、拼出回复文字；流里报错也算失败。
async fn read_reply(response: &mut UpstreamProxyResponse, started: Instant) -> ReplyRead {
    read_reply_with_limit(response, started, REPLY_LIMIT).await
}

/// 同 [`read_reply`]，允许调用方自定义回复字符截断上限（例如指纹测试需保留完整数字序列）。
pub(super) async fn read_reply_with_limit(
    response: &mut UpstreamProxyResponse,
    started: Instant,
    reply_limit: usize,
) -> ReplyRead {
    let mut text = StreamText::default();
    let mut first: Option<u64> = None;
    let prefix = std::mem::take(&mut response.stream_prefix);
    if let Some(body) = response.buffered_body.take() {
        text.feed(&prefix);
        text.feed(&body);
    } else if let Some(mut inner) = response.response.take() {
        text.feed(&prefix);
        if text.saw_output {
            first = Some(elapsed_ms(started));
        }
        while text.raw.len() < BODY_LIMIT {
            match inner.chunk().await {
                Ok(Some(chunk)) => {
                    text.feed(&chunk);
                    if first.is_none() && text.saw_output {
                        first = Some(elapsed_ms(started));
                    }
                }
                Ok(None) => break,
                Err(error) => {
                    let error = anyhow::Error::new(error);
                    return ReplyRead {
                        reported_models: text.reported_models,
                        first_token_ms: first,
                        error: Some(format!(
                            "回复读到一半断开：{}",
                            crate::protocol_proxy::error_chain(&error)
                        )),
                        saw_reasoning: text.saw_reasoning,
                        reasoning_tokens: text.reasoning_tokens,
                        reasoning_chars: text.reasoning_chars,
                        input_tokens: text.input_tokens,
                        output_tokens: text.output_tokens,
                        ..ReplyRead::default()
                    };
                }
            }
        }
    }
    text.finish();
    // 上游没按流式答（整段 JSON）：按网关的非流式转换读出回复。
    if !text.saw_event {
        let raw = std::mem::take(&mut text.raw);
        if let Ok(value) = serde_json::from_slice::<Value>(&raw) {
            observe_payload(&mut text.reported_models, &value);
            text.completed = value["status"] == "completed"
                || successful_stop(&value);
        }
        match crate::launcher::non_stream_body_to_responses(response.wire_api, &raw, None) {
            Ok((value, _usage)) => {
                if let Some(message) = error_message(&value) {
                    text.error = Some(message);
                } else {
                    text.reply = output_text(&value);
                    text.saw_output = !text.reply.is_empty();
                    // 非流式回答里的 reasoning item 同样是「真的思考了」的证据；
                    // 用量里的思考 token 也保住（缺失即 None，不能当成 0）。
                    if response_has_reasoning(&value) {
                        text.saw_reasoning = true;
                    }
                    if let Some(usage) = value.pointer("/usage") {
                        if let Some(tokens) = usage_reasoning_tokens(usage) {
                            text.reasoning_tokens = Some(tokens);
                        }
                        if let Some(tokens) = usage_input_tokens(usage) {
                            text.input_tokens = Some(tokens);
                        }
                        if let Some(tokens) = usage_output_tokens(usage) {
                            text.output_tokens = Some(tokens);
                        }
                    }
                }
            }
            Err(_) => {
                let raw = String::from_utf8_lossy(&raw).trim().to_string();
                text.error = Some(if raw.is_empty() {
                    "上游返回了成功状态，但没有任何内容".to_string()
                } else {
                    format!("上游的回复无法解析：{raw}")
                });
            }
        }
        if text.saw_output && first.is_none() {
            first = Some(elapsed_ms(started));
        }
    }
    let (reply, truncated) = truncate(text.reply.trim(), reply_limit);
    ReplyRead {
        reported_models: text.reported_models,
        completed: text.completed,
        reply,
        reply_truncated: truncated,
        first_token_ms: first,
        error: text.error,
        saw_reasoning: text.saw_reasoning,
        reasoning_tokens: text.reasoning_tokens,
        reasoning_chars: text.reasoning_chars,
        input_tokens: text.input_tokens,
        output_tokens: text.output_tokens,
    }
}

/// 验证档位用的提示：留一点思考余地，但不要写长回答。
const REASONING_PROBE_PROMPT: &str = "Think briefly, then reply with the single word: OK";
/// 思考也会吃掉输出额度，所以比普通测试给得宽一些。
const REASONING_PROBE_MAX_OUTPUT_TOKENS: u64 = 512;
/// 单个档位最多等多久。档位是串行探的，卡住一个不该拖死整轮。
pub const REASONING_LEVEL_PROBE_TIMEOUT: Duration = Duration::from_secs(45);
/// 整轮最多等多久：8 档 × 45 秒最坏能挂 6 分钟，这里封顶。
pub const REASONING_PROBE_TOTAL_TIMEOUT: Duration = Duration::from_secs(180);
/// 换 token / OpenCode 换协议的等待上限（和供应商「测试」一致）。
const REASONING_PROBE_PREPARE_TIMEOUT: Duration = Duration::from_secs(30);
/// 一轮最多探几个档位（Codex 侧最多 8 档，重复的档位会先去重）。
const REASONING_PROBE_MAX_LEVELS: usize = 8;
/// 档位之间歇一下，降低瞬时 RPM 与限流概率。
const REASONING_PROBE_LEVEL_GAP: Duration = Duration::from_millis(100);
/// 没有 token 计数时，用思考文本长度判断「有没有区别」的最小差值（字符）。
const REASONING_CHARS_DIFFERENCE: usize = 24;

/// 单个档位的验证结果。
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReasoningLevelProbe {
    pub level: String,
    /// `effective`（接受且观察到思考）/ `accepted`（接受但没观察到思考）/ `rejected`（拒收）。
    pub status: String,
    /// 上游的 HTTP 状态码；请求没发出去时为空。
    pub http_status: Option<u16>,
    pub total_ms: u64,
    /// 上游报的思考 token 数；协议里没有这个字段（如 Anthropic）时为空，
    /// 显式为 0 才是 `Some(0)`——两者不能混。
    pub reasoning_tokens: Option<u64>,
    /// 流里出现过思考增量。
    pub saw_reasoning: bool,
    /// 观察到的思考文本长度（字符）。没有 token 计数时用它判断档位有没有差别。
    pub reasoning_chars: usize,
    /// 失败原因（上游错误原文或本地错误，截断）。
    pub error: String,
}

/// 一轮推理档位验证的结果。
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReasoningProbeReport {
    /// 实际发给上游的模型名。
    pub model: String,
    /// 实际和上游说的协议：`responses` / `chat` / `anthropic`。
    pub wire_api: String,
    pub levels: Vec<ReasoningLevelProbe>,
    /// 熔断原因；空串表示所有档位都探完了。
    pub stopped: String,
    /// `differentiated` / `uniform` / `inconclusive`，见 [`reasoning_signal_verdict`]。
    pub verdict: String,
    /// 这一轮的总耗时。
    pub total_ms: u64,
}

/// 逐个档位发最小请求，看上游接受不接受、思考有没有跟着变。
///
/// 走的是和真实请求同一条出站路径（[`pipeline::attempt_once`]，由网关按供应商协议
/// 转换、带上供应商自己的代理与认证），所以这里看到的就是 Codex 选中该档位时上游
/// 会收到的东西——包括「这台中转根本不认 reasoning_effort」这种静默忽略。
///
/// 和真实请求一样不占限速名额、不记 Key 冷却 / 熔断 / 测速；串行发送，遇到
/// 401/403 或连不上立即熔断，剩余档位不再发。
pub async fn probe_reasoning_levels(
    settings: &BackendSettings,
    gateway: &GatewaySettings,
    relay_id: &str,
    model: &str,
    levels: &[String],
    key_id: Option<&str>,
) -> anyhow::Result<ReasoningProbeReport> {
    let provider = gateway
        .provider(relay_id)
        .with_context(|| format!("供应商不存在：{relay_id}"))?;
    let mut relay = provider.relay.clone();
    let model = pick_model(&relay, model)?;
    let used_key = select_key(&mut relay, key_id)?;
    let started_all = Instant::now();
    let mut report = ReasoningProbeReport {
        model: model.clone(),
        wire_api: protocol_label(&relay).to_string(),
        ..ReasoningProbeReport::default()
    };
    if let Err(error) = super::quota::dispatch_decision(gateway, &relay) {
        report.stopped = error.to_string();
        report.total_ms = elapsed_ms(started_all);
        return Ok(report);
    }
    // 账号类供应商换 token、OpenCode 换协议：只做一次，所有档位复用同一条通道。
    // 换 token 本身可能卡住，单独给个上限，不要让它吃掉整轮验证的预算。
    let mut prepared = match tokio::time::timeout(
        REASONING_PROBE_PREPARE_TIMEOUT,
        accounts::prepare_relay(&relay),
    )
    .await
    {
        Ok(Ok(prepared)) => prepared,
        Ok(Err(error)) => {
            report.stopped = format!(
                "准备认证失败：{}",
                crate::protocol_proxy::error_chain(&error)
            );
            report.total_ms = elapsed_ms(started_all);
            return Ok(report);
        }
        Err(_) => {
            report.stopped = format!(
                "准备认证超过 {} 秒，已放弃",
                REASONING_PROBE_PREPARE_TIMEOUT.as_secs()
            );
            report.total_ms = elapsed_ms(started_all);
            return Ok(report);
        }
    };
    if let Err(reason) = opencode::prepare(&mut prepared, &model, None) {
        report.stopped = reason;
        report.total_ms = elapsed_ms(started_all);
        return Ok(report);
    }
    prepared.protocol = prepared.protocol_for_model(&model);
    report.wire_api = protocol_label(&prepared).to_string();
    // 去重 + 上限：重复档位会撞 React key，档位过多也会放大请求数。
    let levels = normalized_probe_levels(levels);
    if levels.is_empty() {
        report.stopped = "没有可验证的档位。".to_string();
        report.total_ms = elapsed_ms(started_all);
        return Ok(report);
    }
    let candidate = GatewayCandidate {
        key: KeyRef {
            relay_id: prepared.id.clone(),
            key_id: used_key,
            purpose: Default::default(),
            fingerprint: 0,
        },
        relay: prepared,
        upstream_model: model.clone(),
        window: None,
        max_output_tokens: None,
        limits: KeyLimits::default(),
    };
    for (index, level) in levels.iter().enumerate() {
        // 整轮总预算：单档超时之外再封一个顶，避免 8 档串行拖到几分钟。
        if elapsed_ms(started_all) >= REASONING_PROBE_TOTAL_TIMEOUT.as_millis() as u64 {
            report.stopped = format!(
                "整轮超过 {} 秒，已中止剩余档位",
                REASONING_PROBE_TOTAL_TIMEOUT.as_secs()
            );
            break;
        }
        if index > 0 {
            tokio::time::sleep(REASONING_PROBE_LEVEL_GAP).await;
        }
        let level_started = Instant::now();
        let attempt = match tokio::time::timeout(
            REASONING_LEVEL_PROBE_TIMEOUT,
            attempt_level(settings, &candidate, &model, level, level_started),
        )
        .await
        {
            Ok(attempt) => attempt,
            Err(_) => LevelAttempt {
                status: "rejected",
                error: format!(
                    "{} 秒内没有完成，已放弃这一档",
                    REASONING_LEVEL_PROBE_TIMEOUT.as_secs()
                ),
                // 连不上 / 太慢时后面的档位多半也一样，直接收工。
                breaker: true,
                ..LevelAttempt::default()
            },
        };
        if let Some(wire_api) = attempt.wire_api {
            report.wire_api = wire_api.to_string();
        }
        report.levels.push(ReasoningLevelProbe {
            level: level.clone(),
            status: attempt.status.to_string(),
            http_status: attempt.http_status,
            total_ms: elapsed_ms(level_started),
            reasoning_tokens: attempt.reasoning_tokens,
            saw_reasoning: attempt.saw_reasoning,
            reasoning_chars: attempt.reasoning_chars,
            error: attempt.error.clone(),
        });
        if attempt.breaker {
            report.stopped = attempt.error;
            break;
        }
    }
    report.verdict = reasoning_signal_verdict(&report.levels);
    report.total_ms = elapsed_ms(started_all);
    Ok(report)
}

/// 单独一档的探测结果（组装成 [`ReasoningLevelProbe`] 前的中转结构）。
#[derive(Default)]
struct LevelAttempt {
    status: &'static str,
    http_status: Option<u16>,
    saw_reasoning: bool,
    reasoning_tokens: Option<u64>,
    reasoning_chars: usize,
    /// 实际和上游说的协议（收到响应后才知道）。
    wire_api: Option<&'static str>,
    error: String,
    /// 这一档之后是否要中止剩余档位（401/403、连不上、超时、订阅策略）。
    breaker: bool,
}

async fn attempt_level(
    settings: &BackendSettings,
    candidate: &GatewayCandidate,
    model: &str,
    level: &str,
    started: Instant,
) -> LevelAttempt {
    let request = GatewayRequest {
        responses_body: reasoning_probe_body(model, level),
        anthropic: None,
        user_agent: None,
        session_headers: ProxySessionHeaders::default(),
        live_request_id: None,
        // 验证要看上游第一次的真实答复，不做「请求避震」重试。
        auto_retry: false,
        is_stream: true,
        upstream_path: "/responses",
        client: None,
        queue_timeout: Duration::ZERO,
    };
    let (mut response, class) = match pipeline::attempt_once(settings, candidate, &request).await {
        Ok(pair) => pair,
        Err(error) => {
            let category = transport_category(&error);
            return LevelAttempt {
                status: "rejected",
                error: crate::protocol_proxy::error_chain(&error),
                // 认证 / 连不上 / 超时 / 订阅策略挡住：后面的档位不用再试。
                breaker: matches!(
                    category,
                    "auth" | "connect" | "timeout" | "subscription_policy"
                ),
                ..LevelAttempt::default()
            };
        }
    };
    let http_status = response.status_code;
    let wire_api = wire_label(response.wire_api);
    if class.is_some() || !response.is_success() {
        let body = response.read_body().await.unwrap_or_default();
        let category = failure_category(http_status, class.as_ref(), &body);
        return LevelAttempt {
            status: "rejected",
            http_status: Some(http_status),
            wire_api: Some(wire_api),
            error: error_text(http_status, &body),
            breaker: matches!(http_status, 401 | 403) || category == "auth",
            ..LevelAttempt::default()
        };
    }
    let read = read_reply(&mut response, started).await;
    if let Some(error) = read.error {
        return LevelAttempt {
            status: "rejected",
            http_status: Some(http_status),
            saw_reasoning: read.saw_reasoning,
            reasoning_tokens: read.reasoning_tokens,
            reasoning_chars: read.reasoning_chars,
            wire_api: Some(wire_api),
            error,
            breaker: false,
        };
    }
    let effective = read.saw_reasoning || read.reasoning_tokens.unwrap_or(0) > 0;
    LevelAttempt {
        status: if effective { "effective" } else { "accepted" },
        http_status: Some(http_status),
        saw_reasoning: read.saw_reasoning,
        reasoning_tokens: read.reasoning_tokens,
        reasoning_chars: read.reasoning_chars,
        wire_api: Some(wire_api),
        error: String::new(),
        breaker: false,
    }
}

/// 档位去重 + 上限：保留用户勾选顺序，忽略空白与重复（大小写不敏感）。
fn normalized_probe_levels(levels: &[String]) -> Vec<String> {
    let mut normalized: Vec<String> = Vec::new();
    for level in levels {
        let level = level.trim();
        if level.is_empty() {
            continue;
        }
        if normalized
            .iter()
            .any(|seen| seen.eq_ignore_ascii_case(level))
        {
            continue;
        }
        normalized.push(level.to_string());
        if normalized.len() == REASONING_PROBE_MAX_LEVELS {
            break;
        }
    }
    normalized
}

/// 单档验证的请求体：比普通测试多带 `reasoning.effort`。
fn reasoning_probe_body(model: &str, level: &str) -> Value {
    let mut body = probe_body(model);
    body["max_output_tokens"] = json!(REASONING_PROBE_MAX_OUTPUT_TOKENS);
    body["input"][0]["content"][0]["text"] = json!(REASONING_PROBE_PROMPT);
    body["reasoning"] = json!({ "effort": level });
    body
}

/// 上游错误原文（没有内容时给一句兜底说明，和「测试」的措辞一致）。
fn error_text(status: u16, body: &[u8]) -> String {
    let text = String::from_utf8_lossy(body);
    if text.trim().is_empty() {
        format!("上游返回 HTTP {status}，没有错误内容")
    } else {
        truncate(text.trim(), ERROR_LIMIT).0
    }
}

/// 各档位的思考信号有没有差别。
///
/// - `uniform`：所有成功档位的思考信号完全一样，上游可能没按档位调（或这一档本来就不思考）；
/// - `differentiated`：至少两个档位不同，说明档位确实被上游区分了；
/// - `inconclusive`：成功档位不足两个，看不出规律。
///
/// 这是启发式：最小请求下模型可能本来就不思考，所以界面按「提示」而不是「结论」展示。
fn reasoning_signal_verdict(levels: &[ReasoningLevelProbe]) -> String {
    let successful: Vec<&ReasoningLevelProbe> = levels
        .iter()
        .filter(|probe| probe.status != "rejected")
        .collect();
    if successful.len() < 2 {
        return "inconclusive".to_string();
    }
    // 只有每个成功档位都真的报了 token 才按 token 数比较。Anthropic 这类上游不报
    // reasoning_tokens，拿 `(true, 0)` 硬比会把所有档位判成 uniform。
    if successful
        .iter()
        .all(|probe| probe.reasoning_tokens.is_some())
    {
        let signature = |probe: &ReasoningLevelProbe| {
            (
                probe.saw_reasoning,
                probe.reasoning_tokens.unwrap_or(0),
            )
        };
        let first = signature(successful[0]);
        return if successful.iter().all(|probe| signature(probe) == first) {
            "uniform".to_string()
        } else {
            "differentiated".to_string()
        };
    }
    // 没有 token 计数时退一步看思考文本长度：差得明显才算区分，否则不下结论。
    let chars: Vec<usize> = successful.iter().map(|probe| probe.reasoning_chars).collect();
    let min = chars.iter().copied().min().unwrap_or(0);
    let max = chars.iter().copied().max().unwrap_or(0);
    if max.saturating_sub(min) >= REASONING_CHARS_DIFFERENCE {
        "differentiated".to_string()
    } else {
        "inconclusive".to_string()
    }
}

/// 上游报的输入 token 数（Responses `input_tokens` / Chat `prompt_tokens`）。
fn usage_input_tokens(usage: &Value) -> Option<u64> {
    usage
        .get("input_tokens")
        .or_else(|| usage.get("prompt_tokens"))
        .and_then(Value::as_u64)
}

/// 上游报的输出 token 数（Responses `output_tokens` / Chat `completion_tokens`）。
fn usage_output_tokens(usage: &Value) -> Option<u64> {
    usage
        .get("output_tokens")
        .or_else(|| usage.get("completion_tokens"))
        .and_then(Value::as_u64)
}

/// 上游真的报了的思考 token 数：缺失返回 `None`，显式 0 返回 `Some(0)`。
/// Chat 与 Responses 两套字段都认（Responses 用 `output_tokens_details`）。
fn usage_reasoning_tokens(usage: &Value) -> Option<u64> {
    usage
        .pointer("/output_tokens_details/reasoning_tokens")
        .or_else(|| usage.pointer("/completion_tokens_details/reasoning_tokens"))
        .and_then(Value::as_u64)
}

/// Responses 结果里有没有 reasoning item（非流式回答的思考痕迹）。
fn response_has_reasoning(response: &Value) -> bool {
    response
        .get("output")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .any(|item| item.get("type").and_then(Value::as_str) == Some("reasoning"))
}

fn fail(result: &mut ProbeResult, category: &str, error: &str) {
    result.ok = false;
    result.category = if result.audio && matches!(result.http_status, Some(400 | 200))
        && error.to_ascii_lowercase().contains("audio input is not supported by this model")
    {
        "audio_unsupported".to_string()
    } else {
        category.to_string()
    };
    result.error = truncate(error.trim(), ERROR_LIMIT).0;
}

pub(super) fn elapsed_ms(started: Instant) -> u64 {
    started.elapsed().as_millis() as u64
}

pub(super) fn truncate(text: &str, limit: usize) -> (String, bool) {
    let mut chars = text.chars();
    let head: String = chars.by_ref().take(limit).collect();
    let truncated = chars.next().is_some();
    (head, truncated)
}

pub(super) fn protocol_label(relay: &RelayProfile) -> &'static str {
    if crate::official_login::member_uses_official_login_transport(relay) {
        return "responses";
    }
    match relay.protocol {
        RelayProtocol::Responses => "responses",
        RelayProtocol::ChatCompletions => "chat",
        RelayProtocol::AnthropicMessages => "anthropic",
        RelayProtocol::Gemini => "gemini",
    }
}

pub(super) fn wire_label(wire: UpstreamWireApi) -> &'static str {
    match wire {
        UpstreamWireApi::ChatCompletions => "chat",
        UpstreamWireApi::AnthropicMessages => "anthropic",
        UpstreamWireApi::Gemini => "gemini",
        _ => "responses",
    }
}

/// 上游错误里提到模型不存在 / 不支持的说法（各家措辞不一）。
fn mentions_missing_model(text: &str) -> bool {
    let text = text.to_ascii_lowercase();
    [
        "model_not_found",
        "model not found",
        "no such model",
        "unknown model",
        "invalid model",
        "unsupported model",
        "model is not supported",
        "model not supported",
        "not a valid model",
        "does not exist",
        "模型不存在",
        "不支持的模型",
        "无可用渠道",
    ]
    .iter()
    .any(|hint| text.contains(hint))
}

/// 上游报错（HTTP 非 2xx）怎么归类：按网关的失败分类，再细分出「模型不对」。
pub(super) fn failure_category(status: u16, class: Option<&FailureClass>, body: &[u8]) -> &'static str {
    let text = String::from_utf8_lossy(&body[..body.len().min(16 * 1024)]);
    let class = class
        .cloned()
        .unwrap_or_else(|| key_pool::classify_failure(status, &Default::default(), body));
    match class {
        FailureClass::AuthInvalid => "auth",
        FailureClass::QuotaExhausted { .. } => "quota",
        FailureClass::RateLimited { .. } => "rate_limited",
        _ if matches!(status, 401 | 403) => "auth",
        _ if status == 404 || mentions_missing_model(&text) => "not_found",
        FailureClass::ServerError => "server",
        _ => "client",
    }
}

/// HTTP 200 但流里报错时的归类。
pub(super) fn stream_error_category(text: &str) -> &'static str {
    let lower = text.to_ascii_lowercase();
    if mentions_missing_model(text) {
        "not_found"
    } else if [
        "insufficient_quota",
        "usage_limit_reached",
        "quota",
        "insufficient balance",
        "insufficient_balance",
    ]
    .iter()
    .any(|hint| lower.contains(hint))
    {
        "quota"
    } else if lower.contains("rate limit") || lower.contains("rate_limit") {
        "rate_limited"
    } else {
        "stream"
    }
}

/// 没收到上游响应的错误：超时、连不上（含代理），其余归「其它」。
pub(super) fn transport_category(error: &anyhow::Error) -> &'static str {
    for cause in error.chain() {
        if cause.is::<super::quota::SubscriptionBlocked>() {
            return "subscription_policy";
        }
        if let Some(error) = cause.downcast_ref::<reqwest::Error>() {
            if error.is_timeout() {
                return "timeout";
            }
            return "connect";
        }
    }
    let text = format!("{error:#}").to_ascii_lowercase();
    if text.contains("超时") || text.contains("timed out") || text.contains("timeout") {
        "timeout"
    } else {
        "other"
    }
}

/// 从流式回复里拼出文字。三种协议（Responses / Chat / Anthropic）的事件都认：
/// 网关把 Chat、Anthropic 上游的流原样交回，转换在转发给 Agent 时才做。
#[derive(Default)]
struct StreamText {
    reported_models: Vec<ReportedModel>,
    completed: bool,
    raw: Vec<u8>,
    pending: Vec<u8>,
    reply: String,
    /// 收到过文字或思考的增量（算首字）。
    saw_output: bool,
    /// 认出过 SSE 的 `data:` 事件；一个都没有时按整段 JSON 读。
    saw_event: bool,
    error: Option<String>,
    /// 出现过思考增量（三条协议的字段名不同，见 [`StreamText::event`]）。
    saw_reasoning: bool,
    /// 观察到的思考文本长度（字符）：没有 token 计数时用它比较档位。
    reasoning_chars: usize,
    /// 上游报的思考 token 数：只有协议里真有这个字段才是 `Some`（缺失 ≠ 显式 0）。
    reasoning_tokens: Option<u64>,
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
}

impl StreamText {
    fn feed(&mut self, bytes: &[u8]) {
        if self.raw.len() < BODY_LIMIT {
            self.raw.extend_from_slice(bytes);
        }
        self.pending.extend_from_slice(bytes);
        while let Some(position) = self.pending.iter().position(|byte| *byte == b'\n') {
            let line: Vec<u8> = self.pending.drain(..=position).collect();
            self.line(&String::from_utf8_lossy(&line));
        }
    }

    fn finish(&mut self) {
        let rest = std::mem::take(&mut self.pending);
        if !rest.is_empty() {
            self.line(&String::from_utf8_lossy(&rest));
        }
    }

    fn line(&mut self, line: &str) {
        let Some(data) = line.trim_end().strip_prefix("data:") else {
            return;
        };
        let data = data.trim();
        if data.is_empty() {
            return;
        }
        self.saw_event = true;
        if data == "[DONE]" {
            return;
        }
        if let Ok(value) = serde_json::from_str::<Value>(data) {
            self.event(&value);
        }
    }

    fn push(&mut self, text: &str) {
        if !text.is_empty() {
            self.saw_output = true;
            self.reply.push_str(text);
        }
    }

    fn event(&mut self, value: &Value) {
        observe_payload(&mut self.reported_models, value);
        self.completed |= successful_stop(value) || value["type"] == "message_stop";
        let kind = value
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        match kind {
            // Responses
            "response.output_text.delta" => {
                self.push(
                    value
                        .get("delta")
                        .and_then(Value::as_str)
                        .unwrap_or_default(),
                );
            }
            "response.output_text.done" if self.reply.is_empty() => {
                self.push(
                    value
                        .get("text")
                        .and_then(Value::as_str)
                        .unwrap_or_default(),
                );
            }
            "response.completed" | "response.incomplete" | "response.done" => {
                self.completed = kind != "response.incomplete"
                    && value.pointer("/response/status").is_none_or(|status| status == "completed");
                if self.reply.is_empty()
                    && let Some(response) = value.get("response")
                {
                    let text = output_text(response);
                    self.push(&text);
                }
            }
            "response.failed" => {
                let message = value
                    .get("response")
                    .and_then(error_message)
                    .unwrap_or_else(|| value.to_string());
                self.error.get_or_insert(message);
            }
            "error" => {
                let message = error_message(value).unwrap_or_else(|| value.to_string());
                self.error.get_or_insert(message);
            }
            // Anthropic
            "content_block_delta" => {
                let delta = value.get("delta");
                if let Some(text) = delta
                    .and_then(|delta| delta.get("text"))
                    .and_then(Value::as_str)
                {
                    self.push(text);
                } else if let Some(thinking) = delta
                    .and_then(|delta| delta.get("thinking"))
                    .and_then(Value::as_str)
                    .filter(|text| !text.is_empty())
                {
                    self.saw_output = true;
                    self.saw_reasoning = true;
                    self.reasoning_chars += thinking.chars().count();
                }
            }
            _ if kind.starts_with("response.reasoning") && kind.ends_with(".delta") => {
                self.saw_output = true;
                self.saw_reasoning = true;
                self.reasoning_chars += value
                    .get("delta")
                    .and_then(Value::as_str)
                    .map(|delta| delta.chars().count())
                    .unwrap_or_default();
            }
            _ => {}
        }
        // Chat Completions
        if let Some(choices) = value.get("choices").and_then(Value::as_array) {
            for choice in choices {
                let delta = choice.get("delta").or_else(|| choice.get("message"));
                let Some(delta) = delta else { continue };
                if let Some(text) = delta.get("content").and_then(Value::as_str) {
                    self.push(text);
                }
                if let Some(reasoning) = ["reasoning_content", "reasoning"]
                    .iter()
                    .find_map(|field| delta.get(*field).and_then(Value::as_str))
                    .filter(|text| !text.is_empty())
                {
                    self.saw_output = true;
                    self.saw_reasoning = true;
                    self.reasoning_chars += reasoning.chars().count();
                }
            }
        }
        // 用量：Chat 在最后一块的 `usage`，Responses 在 `response.completed` 的
        // `response.usage`，Anthropic 在 `message_start`/`message_delta`，Gemini 在 `usageMetadata`。
        if let Some(usage) = value
            .get("usage")
            .or_else(|| value.pointer("/response/usage"))
            .or_else(|| value.pointer("/message/usage"))
        {
            if let Some(tokens) = usage_reasoning_tokens(usage) {
                self.reasoning_tokens = Some(tokens);
            }
            if let Some(tokens) = usage_input_tokens(usage) {
                self.input_tokens = Some(tokens);
            }
            if let Some(tokens) = usage_output_tokens(usage) {
                self.output_tokens = Some(tokens);
            }
        }
        if let Some(tokens) = value
            .pointer("/usageMetadata/promptTokenCount")
            .and_then(Value::as_u64)
        {
            self.input_tokens = Some(tokens);
        }
        if let Some(tokens) = value
            .pointer("/usageMetadata/candidatesTokenCount")
            .and_then(Value::as_u64)
        {
            self.output_tokens = Some(tokens);
        }
        if let Some(tokens) = value
            .pointer("/usageMetadata/thoughtsTokenCount")
            .and_then(Value::as_u64)
        {
            self.reasoning_tokens = Some(tokens);
        }
        // Gemini 原生：思考块在 `candidates[].content.parts[]`，带 `thought: true`。
        if let Some(candidates) = value.get("candidates").and_then(Value::as_array) {
            for candidate in candidates {
                let Some(parts) = candidate
                    .pointer("/content/parts")
                    .and_then(Value::as_array)
                else {
                    continue;
                };
                for part in parts {
                    let text = part.get("text").and_then(Value::as_str).unwrap_or_default();
                    if text.is_empty() {
                        continue;
                    }
                    if part.get("thought").and_then(Value::as_bool) == Some(true) {
                        self.saw_output = true;
                        self.saw_reasoning = true;
                        self.reasoning_chars += text.chars().count();
                    } else {
                        self.push(text);
                    }
                }
            }
        }
        if kind.is_empty()
            && value.get("error").is_some_and(|error| !error.is_null())
            && let Some(message) = error_message(value)
        {
            self.error.get_or_insert(message);
        }
    }
}

/// 取出错误说明：`error.message`、`error`（字符串）或 `message`。
fn error_message(value: &Value) -> Option<String> {
    match value.get("error").filter(|error| !error.is_null()) {
        Some(Value::String(message)) => Some(message.clone()),
        Some(error) => Some(
            error
                .get("message")
                .and_then(Value::as_str)
                .map_or_else(|| error.to_string(), str::to_string),
        ),
        None => value
            .get("message")
            .and_then(Value::as_str)
            .map(str::to_string),
    }
}

/// Responses 结果里的文字（`output[].content[].text`）。
fn output_text(response: &Value) -> String {
    response
        .get("output")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|item| item.get("type").and_then(Value::as_str) == Some("message"))
        .filter_map(|item| item.get("content").and_then(Value::as_array))
        .flatten()
        .filter_map(|part| part.get("text").and_then(Value::as_str))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn zero_cap_official_probe_stops_before_credentials_are_prepared() {
        let relay = RelayProfile {
            id: "unpermitted-probe".into(),
            name: "Synthetic account".into(),
            model: "fixture-model".into(),
            relay_mode: crate::settings::RelayMode::Official,
            protocol: crate::settings::RelayProtocol::Responses,
            auth_contents: serde_json::json!({
                "auth_mode": "chatgpt",
                "tokens": {
                    "account_id": "fixture", "access_token": "fixture-access",
                    "refresh_token": "never-use-this-fixture"
                }
            }).to_string(),
            ..RelayProfile::default()
        };
        let provider = serde_json::from_value(serde_json::json!({
            "relay": relay, "subscriptionPolicy": { "defaultUsedPercentLimit": 0 }
        })).unwrap();
        let gateway = GatewaySettings {
            providers: vec![provider],
            ..GatewaySettings::default()
        };
        let result = probe_provider_with_timeout(
            &BackendSettings::default(), &gateway, "unpermitted-probe", "fixture-model",
            None, Duration::from_millis(20),
        ).await.unwrap();
        assert!(!result.ok);
        assert_eq!(result.category, "subscription_policy");
        assert!(result.error.contains("上限设为 0%"));
        assert_eq!(result.http_status, None);
    }

    #[test]
    fn policy_rejection_remains_distinct_from_network_and_auth_errors() {
        let error = anyhow::Error::new(super::super::quota::SubscriptionBlocked {
            action: super::super::store::SubscriptionLimitAction::Stop,
            status: 429,
            message: "Synthetic usage cap".into(),
        }).context("Admission recheck");
        assert_eq!(transport_category(&error), "subscription_policy");
        assert_eq!(transport_category(&anyhow::anyhow!("fixture timeout")), "timeout");
    }

    fn parse(body: &str) -> StreamText {
        let mut text = StreamText::default();
        // 故意从中间切开，验证跨块的行能拼回来。
        let (left, right) = body.as_bytes().split_at(body.len() / 2);
        text.feed(left);
        text.feed(right);
        text.finish();
        text
    }

    #[test]
    fn probe_keeps_reported_variants_without_guessing_from_the_request() {
        let read = parse(concat!(
            "data: {\"type\":\"response.created\",\"response\":{\"model\":\"alias\"}}\n\n",
            "data: {\"type\":\"response.metadata\",\"headers\":{\"X-OpenAI-Model\":[\"variant-A\"]}}\n\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"model\":\"alias\",\"headers\":{\"OpenAI-Model\":\"variant-B\"}}}\n\n"
        ));
        assert!(read.completed);
        assert_eq!(read.reported_models.iter().map(|m| m.model.as_str()).collect::<Vec<_>>(),
            ["alias", "variant-A", "variant-B"]);
        let empty = parse("data: [DONE]\n\n");
        assert!(empty.reported_models.is_empty() && !empty.completed);
        assert!(!parse("data: {\"type\":\"response.incomplete\"}\n\n").completed);
    }

    #[test]
    fn audio_probe_sends_only_a_short_synthetic_wav_and_requires_specific_rejection() {
        let model = "gpt-6.3-astra";
        let plain = probe_body(model);
        assert_eq!(plain["input"][0]["content"].as_array().unwrap().len(), 1);
        let audio = audio_probe_body(model);
        let url = audio["input"][0]["content"][1]["audio_url"].as_str().unwrap();
        let wav = base64::engine::general_purpose::STANDARD
            .decode(url.strip_prefix("data:audio/wav;base64,").unwrap()).unwrap();
        assert_eq!(wav.len(), 16044);
        assert_eq!(&wav[..4], b"RIFF");
        let mut result = ProbeResult { audio: true, http_status: Some(400), ..Default::default() };
        fail(&mut result, "client", "Invalid audio format");
        assert_eq!(result.category, "client");
        fail(&mut result, "client", "Audio input is not supported by this model.");
        assert_eq!(result.category, "audio_unsupported");
        result.http_status = Some(429);
        fail(&mut result, "rate_limited", "Audio input is not supported by this model.");
        assert_eq!(result.category, "rate_limited");
    }

    #[test]
    fn reads_text_from_all_three_stream_formats() {
        let responses = "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"O\"}\n\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"K\"}\n\n";
        assert_eq!(parse(responses).reply, "OK");
        let chat = "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"想\"}}]}\n\ndata: {\"choices\":[{\"delta\":{\"content\":\"好\"}}]}\n\ndata: [DONE]\n\n";
        let chat = parse(chat);
        assert_eq!(chat.reply, "好");
        assert!(chat.saw_output && chat.saw_event);
        let anthropic = "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"OK\"}}\n\n";
        assert_eq!(parse(anthropic).reply, "OK");
    }

    #[test]
    fn stream_errors_and_reasoning_only_streams() {
        let failed = "data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"message\":\"The model `x` does not exist\"}}}\n\n";
        let failed = parse(failed);
        assert_eq!(
            failed.error.as_deref(),
            Some("The model `x` does not exist")
        );
        assert_eq!(
            stream_error_category(failed.error.as_deref().unwrap()),
            "not_found"
        );
        let thinking =
            "data: {\"type\":\"response.reasoning_summary_text.delta\",\"delta\":\"…\"}\n\n";
        let thinking = parse(thinking);
        assert!(thinking.saw_output, "只有思考也算收到首字");
        assert!(thinking.reply.is_empty());
    }

    #[test]
    fn reasoning_signals_are_read_from_all_three_stream_formats() {
        // Chat：思考增量 + 最后一块的 usage（reasoning_tokens 在 completion_tokens_details 里）。
        let chat = "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"think\"}}]}\n\ndata: {\"choices\":[{\"delta\":{\"content\":\"OK\"}}],\"usage\":{\"prompt_tokens\":9,\"completion_tokens\":30,\"completion_tokens_details\":{\"reasoning_tokens\":21}}}\n\ndata: [DONE]\n\n";
        let chat = parse(chat);
        assert!(chat.saw_reasoning, "Chat 的 reasoning_content 算思考");
        assert_eq!(chat.reasoning_tokens, Some(21));
        assert_eq!(chat.reasoning_chars, 5);
        // Responses：reasoning delta + response.completed 里的 usage。
        let responses = "data: {\"type\":\"response.reasoning_summary_text.delta\",\"delta\":\"...\"}\n\ndata: {\"type\":\"response.completed\",\"response\":{\"output\":[],\"usage\":{\"input_tokens\":9,\"output_tokens\":30,\"output_tokens_details\":{\"reasoning_tokens\":21}}}}\n\n";
        let responses = parse(responses);
        assert!(responses.saw_reasoning);
        assert_eq!(responses.reasoning_tokens, Some(21));
        // 显式 0 与「字段缺失」不能混。
        let zero = parse("data: {\"choices\":[{\"delta\":{\"content\":\"OK\"}}],\"usage\":{\"completion_tokens_details\":{\"reasoning_tokens\":0}}}\n\n");
        assert_eq!(zero.reasoning_tokens, Some(0));
        assert!(!zero.saw_reasoning);
        // Anthropic：thinking delta 算思考，但协议里没有 reasoning token 字段。
        let anthropic = "data: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"think\"}}\n\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"OK\"}}\n\n";
        let anthropic = parse(anthropic);
        assert!(anthropic.saw_reasoning);
        assert_eq!(anthropic.reasoning_tokens, None, "缺失不能当 0");
        assert_eq!(anthropic.reasoning_chars, 5);
        // Gemini 原生：思考块在 parts[].thought，用量在 usageMetadata.thoughtsTokenCount。
        let gemini = "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"think\",\"thought\":true}]}}]}\n\ndata: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"OK\"}]}}],\"usageMetadata\":{\"thoughtsTokenCount\":12}}\n\n";
        let gemini = parse(gemini);
        assert!(gemini.saw_reasoning);
        assert_eq!(gemini.reply, "OK");
        assert_eq!(gemini.reasoning_chars, 5);
        assert_eq!(gemini.reasoning_tokens, Some(12));
        // 只回文字、没有思考：不该被误判成「真的思考了」。
        let plain = parse("data: {\"choices\":[{\"delta\":{\"content\":\"OK\"}}]}\n\n");
        assert!(!plain.saw_reasoning);
    }

    #[test]
    fn verdict_does_not_claim_uniform_when_tokens_are_missing() {
        let level = |status: &str, tokens: Option<u64>, chars: usize| ReasoningLevelProbe {
            level: "x".to_string(),
            status: status.to_string(),
            saw_reasoning: chars > 0,
            reasoning_tokens: tokens,
            reasoning_chars: chars,
            ..ReasoningLevelProbe::default()
        };
        // 每个成功档位都报了 token 且完全一致 → uniform。
        assert_eq!(
            reasoning_signal_verdict(&[level("effective", Some(9), 3), level("effective", Some(9), 3)]),
            "uniform"
        );
        // 不报 token（Anthropic 之类）且思考长度差不多 → 不下结论，绝不能判 uniform。
        assert_eq!(
            reasoning_signal_verdict(&[
                level("effective", None, 40),
                level("effective", None, 42)
            ]),
            "inconclusive"
        );
        // 思考长度差得明显 → 上游确实区分了档位。
        assert_eq!(
            reasoning_signal_verdict(&[
                level("effective", None, 10),
                level("effective", None, 90)
            ]),
            "differentiated"
        );
        // 成功档位不足两个 → inconclusive。
        assert_eq!(
            reasoning_signal_verdict(&[level("effective", Some(9), 3), level("rejected", None, 0)]),
            "inconclusive"
        );
    }

    #[test]
    fn failure_categories_follow_status_and_body() {
        assert_eq!(
            failure_category(401, Some(&FailureClass::AuthInvalid), b"{}"),
            "auth"
        );
        assert_eq!(
            failure_category(403, Some(&FailureClass::Failover), b"{}"),
            "auth"
        );
        assert_eq!(
            failure_category(404, Some(&FailureClass::Failover), b"{}"),
            "not_found"
        );
        assert_eq!(
            failure_category(
                400,
                Some(&FailureClass::ClientError),
                b"{\"error\":{\"code\":\"model_not_found\"}}"
            ),
            "not_found"
        );
        assert_eq!(
            failure_category(
                429,
                Some(&FailureClass::RateLimited { retry_after: None }),
                b"{}"
            ),
            "rate_limited"
        );
        assert_eq!(
            failure_category(429, None, b"{\"error\":{\"code\":\"insufficient_quota\"}}"),
            "quota"
        );
        assert_eq!(
            failure_category(502, Some(&FailureClass::ServerError), b""),
            "server"
        );
        assert_eq!(
            failure_category(422, Some(&FailureClass::ClientError), b"bad"),
            "client"
        );
    }

    #[test]
    fn truncates_by_characters() {
        assert_eq!(truncate("你好世界", 2), ("你好".to_string(), true));
        assert_eq!(truncate("ok", 2), ("ok".to_string(), false));
    }
}
