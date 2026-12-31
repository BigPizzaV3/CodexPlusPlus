//! 动态路由：根据请求特征（上下文长度、思考开关、工具数、图片、后台任务、关键词）
//! 做确定性规则路由，并可选通过轻量模型执行意图分类，将请求改派到更合适的目标模型。
//!
//! 设计原则：
//! - 规则评估完全纯函数、零 I/O，可直接用于干跑预览（Dry-Run UI）；
//! - 意图分类只在确定性规则未命中且显式开启时执行，带严格超时上限，任何错误或超时
//!   都静默回退到原模型，不阻断主请求；
//! - 防自环：目标模型与当前来源模型相同时跳过，不触发无意义改写；
//! - WS 增量续接（带 `previous_response_id`）必须留在原连接，不改派模型。

use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::gateway::accounts;
use crate::gateway::anthropic_inbound;
use crate::gateway::compaction_model;
use crate::gateway::key_pool;
use crate::gateway::opencode;
use crate::gateway::pipeline::{self, GatewayRequest};
use crate::gateway::route::{self, GatewayCandidate};
use crate::gateway::store::GatewaySettings;
use crate::protocol_proxy::{ProxySessionHeaders, UpstreamProxyResponse};
use crate::settings::BackendSettings;
use crate::tools::ToolId;

/// 意图分类默认超时（毫秒）。
pub const DEFAULT_INTENT_TIMEOUT_MS: u64 = 2_500;
/// 意图分类允许的最小超时（毫秒）。
pub const MIN_INTENT_TIMEOUT_MS: u64 = 500;
/// 意图分类允许的最大超时（毫秒）。
pub const MAX_INTENT_TIMEOUT_MS: u64 = 15_000;

/// 意图分类截取用户文本的默认字符数上限。
pub const DEFAULT_INTENT_MAX_PROMPT_CHARS: usize = 1_500;
/// 意图分类截取用户文本的最小字符数上限。
pub const MIN_INTENT_MAX_PROMPT_CHARS: usize = 200;
/// 意图分类截取用户文本的最大字符数上限。
pub const MAX_INTENT_MAX_PROMPT_CHARS: usize = 8_000;

/// 探活 / 极小输出请求的 max_tokens 判定阈值。
const BACKGROUND_TINY_MAX_TOKENS: u64 = 32;

/// 后台标题 / 摘要类系统提示词特征（小写）。
const BACKGROUND_SYSTEM_MARKERS: &[&str] = &[
    "please write a 5-10 word title",
    "write a 5-10 word title",
    "provide a short title for a task",
    "generate a concise, single-line task title",
    "analyze if this message indicates a new conversation topic",
    "extract any file paths that this command reads or modifies",
    "summarize this coding session",
    "generate a concise title for this conversation",
    "generate a short title for this conversation",
];

/// 后台标题 / 摘要类单轮用户提示词前缀（小写）。
const BACKGROUND_USER_PREFIXES: &[&str] = &[
    "please write a 5-10 word title",
    "write a short title",
    "generate a short title",
    "generate a concise title",
    "generate a title for",
    "summarize this conversation",
    "summarize the conversation",
    "summarize the following conversation",
];

fn default_true() -> bool {
    true
}

fn default_intent_timeout_ms() -> u64 {
    DEFAULT_INTENT_TIMEOUT_MS
}

fn default_intent_max_prompt_chars() -> usize {
    DEFAULT_INTENT_MAX_PROMPT_CHARS
}

/// 确定性动态路由规则的匹配条件。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum DynamicRouteCondition {
    /// 请求估算上下文 token 数达到或超过阈值。
    ContextTokensOver { min_tokens: u64 },
    /// 请求显式开启了思考 / 推理模式。
    ThinkingEnabled,
    /// 请求携带的工具数量达到下限（缺省至少 1 个）。
    HasTools {
        #[serde(default)]
        min_tools: Option<u32>,
    },
    /// 请求上下文中包含图片。
    HasImages,
    /// 后台任务（起名、压缩、自动审批、极小 max_tokens 探活、单轮摘要等）。
    BackgroundTask,
    /// 最新一条用户消息文本命中任一关键词。
    KeywordMatch {
        keywords: Vec<String>,
        #[serde(default)]
        case_sensitive: bool,
    },
}

/// 单条确定性动态路由规则，按顺序优先匹配第一条命中的规则。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DynamicRouteRule {
    pub id: String,
    pub name: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// 生效的 Agent 列表（如 `"codex"` / `"claude"`）；为空表示所有 Agent 生效。
    #[serde(default)]
    pub agents: Vec<String>,
    /// 生效的来源模型匹配模式（支持 `*` 通配符，不区分大小写）；为空表示任意模型。
    #[serde(default)]
    pub source_models: Vec<String>,
    pub condition: DynamicRouteCondition,
    /// 命中后改派的目标模型（如 `"provider/model"`、`"group/fast"` 或裸模型名）。
    pub target_model: String,
}

/// 意图分类路由表项：将分类标签映射到目标模型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IntentRouteEntry {
    /// 分类器输出的意图键（如 `"simple_qa"`、`"deep_coding"`、`"translation"`）。
    pub intent: String,
    /// 提供给分类器的简短意图说明。
    pub description: String,
    /// 命中该意图后改派的目标模型。
    pub target_model: String,
}

/// 可选的轻量 LLM 意图分类器配置。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IntentRouterConfig {
    #[serde(default)]
    pub enabled: bool,
    /// 执行意图分类的轻量模型名（按网关路由规则解析）。
    #[serde(default)]
    pub classifier_model: String,
    /// 分类请求总超时（毫秒，默认 2500，范围限制在 500..=15000）。
    #[serde(default = "default_intent_timeout_ms")]
    pub timeout_ms: u64,
    /// 送入分类器的最大用户文本字符数（默认 1500，范围限制在 200..=8000）。
    #[serde(default = "default_intent_max_prompt_chars")]
    pub max_prompt_chars: usize,
    /// 生效的 Agent 列表；为空表示所有 Agent 生效。
    #[serde(default)]
    pub agents: Vec<String>,
    /// 意图到目标模型的映射表。
    #[serde(default)]
    pub routes: Vec<IntentRouteEntry>,
}

impl Default for IntentRouterConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            classifier_model: String::new(),
            timeout_ms: default_intent_timeout_ms(),
            max_prompt_chars: default_intent_max_prompt_chars(),
            agents: Vec::new(),
            routes: Vec::new(),
        }
    }
}

impl IntentRouterConfig {
    /// 钳位后的有效超时时间（毫秒）。
    pub fn effective_timeout_ms(&self) -> u64 {
        self.timeout_ms
            .clamp(MIN_INTENT_TIMEOUT_MS, MAX_INTENT_TIMEOUT_MS)
    }

    /// 钳位后的最大用户提示词字符数。
    pub fn effective_max_prompt_chars(&self) -> usize {
        self.max_prompt_chars
            .clamp(MIN_INTENT_MAX_PROMPT_CHARS, MAX_INTENT_MAX_PROMPT_CHARS)
    }
}

/// 网关动态路由总设置（规则路由 + 可选意图分类）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DynamicRoutingSettings {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub rules: Vec<DynamicRouteRule>,
    #[serde(default)]
    pub intent: IntentRouterConfig,
}

impl DynamicRoutingSettings {
    /// 是否仍处于未配置的默认空状态（供序列化 `skip_serializing_if` 使用）。
    pub fn is_default(&self) -> bool {
        self == &Self::default()
    }
}

/// 从入站请求体（Responses / Anthropic / Chat / Gemini）提取的统一路由特征。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestSignals {
    pub estimated_tokens: u64,
    pub thinking_enabled: bool,
    pub tool_count: u32,
    pub has_images: bool,
    pub is_background: bool,
    pub last_user_text: String,
}

impl RequestSignals {
    /// 从任意入站格式（Responses / Anthropic / Chat Completions / Gemini）提取路由信号。
    pub fn extract(request: &Value, path: &str, model: &str) -> Self {
        let estimated_tokens = pipeline::estimate_body_tokens(request);
        let has_images = route::request_has_images(request);
        let thinking_enabled = detect_thinking_enabled(request);
        let tool_count = detect_tool_count(request);
        let last_user_text = extract_last_user_text(request);
        let is_background = detect_background_task(
            request,
            path,
            model,
            tool_count,
            &last_user_text,
        );
        Self {
            estimated_tokens,
            thinking_enabled,
            tool_count,
            has_images,
            is_background,
            last_user_text,
        }
    }
}

/// 动态路由的命中结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DynamicRouteMatch {
    pub target_model: String,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule_id: Option<String>,
    pub rule_name: String,
    pub via_intent: bool,
}

/// 判断请求是否为 Responses WebSocket / 增量续接请求（携带非空 `previous_response_id`）。
pub fn is_websocket_continuation(request: &Value) -> bool {
    request
        .get("previous_response_id")
        .and_then(Value::as_str)
        .is_some_and(|id| !id.trim().is_empty())
}

/// 按规则顺序评估确定性动态路由，返回第一条命中的目标模型与原因。
pub fn evaluate_rules(
    settings: &DynamicRoutingSettings,
    agent: &str,
    source_model: &str,
    signals: &RequestSignals,
) -> Option<DynamicRouteMatch> {
    if !settings.enabled {
        return None;
    }
    for rule in &settings.rules {
        if !rule.enabled {
            continue;
        }
        let target = rule.target_model.trim();
        if target.is_empty() || same_model(target, source_model) {
            continue;
        }
        if !rule.agents.is_empty() && !matches_agent(&rule.agents, agent) {
            continue;
        }
        if !rule.source_models.is_empty() && !matches_source_models(&rule.source_models, source_model)
        {
            continue;
        }
        if condition_matches(&rule.condition, signals) {
            return Some(DynamicRouteMatch {
                target_model: target.to_string(),
                reason: format!("dynamic_rule:{}", rule.name),
                rule_id: Some(rule.id.clone()),
                rule_name: rule.name.clone(),
                via_intent: false,
            });
        }
    }
    None
}

/// 构造发送给意图分类模型的紧凑 Responses API 请求体。
pub fn build_intent_classifier_body(intent_cfg: &IntentRouterConfig, user_text: &str) -> Value {
    let max_chars = intent_cfg.effective_max_prompt_chars();
    let truncated = truncate_chars(user_text.trim(), max_chars);

    let mut lines = Vec::with_capacity(intent_cfg.routes.len());
    for entry in &intent_cfg.routes {
        let intent = entry.intent.trim();
        if intent.is_empty() {
            continue;
        }
        let desc = entry.description.trim();
        if desc.is_empty() {
            lines.push(format!("- {intent}"));
        } else {
            lines.push(format!("- {intent}: {desc}"));
        }
    }

    let instructions = format!(
        "Classify the user's message into exactly one of the following intents:\n{}\n\
         Reply with ONLY the single intent key from the list above, or `default` if none fit. \
         Do not include any explanation or extra text.",
        lines.join("\n")
    );

    json!({
        "model": intent_cfg.classifier_model.trim(),
        "instructions": instructions,
        "input": [{
            "type": "message",
            "role": "user",
            "content": [{ "type": "input_text", "text": truncated }]
        }],
        "max_output_tokens": 32,
        "store": false,
        "stream": false
    })
}

/// 从分类模型的回复文本中解析意图标签并匹配路由表项。
///
/// 容忍 Markdown 反引号、代码块围栏、引号与末尾标点；回复为 `"default"` 或未识别标签时返回 `None`。
pub fn parse_intent_label<'a>(
    reply_text: &str,
    routes: &'a [IntentRouteEntry],
) -> Option<&'a IntentRouteEntry> {
    let trimmed = reply_text.trim();
    if trimmed.is_empty() || routes.is_empty() {
        return None;
    }

    // 1. 整体清洗后先做精确匹配（不区分大小写）。
    let whole = clean_intent_token(trimmed);
    if whole.eq_ignore_ascii_case("default") {
        return None;
    }
    if let Some(entry) = find_intent_entry(routes, whole) {
        return Some(entry);
    }

    // 2. 跳过代码块围栏行，取首条有效内容行的首个 token（兼容 "intent: xxx" 与附带解释的多行回复）。
    let first_line = trimmed
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with("```"))?;
    let mut tokens = first_line.split_whitespace();
    let first_raw = tokens.next()?;
    let first = clean_intent_token(first_raw);
    if first.eq_ignore_ascii_case("default") {
        return None;
    }
    if let Some(entry) = find_intent_entry(routes, first) {
        return Some(entry);
    }

    // 3. 兼容 "intent: simple_qa" / "label: deep_coding" 这类带前缀冒号的回复。
    if first_raw.ends_with(':')
        && let Some(second_raw) = tokens.next()
    {
        let second = clean_intent_token(second_raw);
        if second.eq_ignore_ascii_case("default") {
            return None;
        }
        if let Some(entry) = find_intent_entry(routes, second) {
            return Some(entry);
        }
    }

    None
}

/// 调用配置好的轻量分类器模型判断用户意图，返回命中的动态路由决策。
///
/// 任何前置条件不满足、路由不可用、网络/上游错误、超时或返回 `default` 时均静默返回 `None`。
pub async fn classify_intent(
    settings: &BackendSettings,
    gateway: &GatewaySettings,
    routing: &DynamicRoutingSettings,
    agent: &str,
    source_model: &str,
    signals: &RequestSignals,
) -> Option<DynamicRouteMatch> {
    if !routing.enabled
        || !routing.intent.enabled
        || routing.intent.classifier_model.trim().is_empty()
        || routing.intent.routes.is_empty()
        || signals.last_user_text.trim().is_empty()
        || signals.is_background
    {
        return None;
    }
    if !routing.intent.agents.is_empty() && !matches_agent(&routing.intent.agents, agent) {
        return None;
    }

    let tool_id = ToolId::parse(agent);
    let plan = route::preview_plan(
        gateway,
        &tool_id,
        routing.intent.classifier_model.trim(),
        None,
    )
    .ok()?;
    let candidate = plan.candidates.into_iter().next()?;
    let timeout = Duration::from_millis(routing.intent.effective_timeout_ms());
    let classifier_settings = settings.clone();
    let classifier_gateway = gateway.clone();
    let classifier_routing = routing.clone();
    let classifier_signals = signals.clone();

    // 分类器会复用完整的协议代理链。把它放进独立任务，避免在主请求的动态路由
    // future 中继续嵌套整条代理链，debug 构建下会把 Tokio 工作线程栈压穿。
    let classifier = pipeline::spawn_with_current_attempt(async move {
        let mut prepared = accounts::prepare_relay(&candidate.relay).await.ok()?;
        opencode::prepare(&mut prepared, &candidate.upstream_model, None).ok()?;
        prepared.protocol = prepared.protocol_for_model(&candidate.upstream_model);
        let prepared_candidate = GatewayCandidate {
            relay: prepared,
            // 意图分类器请求固定使用极小的 max_output_tokens（32），不套供应商的对话输出上限。
            max_output_tokens: None,
            ..candidate
        };
        // 先替换后截取，避免把恰好跨过截断点的敏感词前半段发给分类模型。
        let masked = super::redaction::RedactionSession::from_settings(&classifier_gateway.redaction)
            .map(|mut session| session.redact_str(&classifier_signals.last_user_text));
        let mut body = build_intent_classifier_body(
            &classifier_routing.intent,
            masked.as_deref().unwrap_or(&classifier_signals.last_user_text),
        );
        body["model"] = Value::String(prepared_candidate.upstream_model.clone());
        let request = GatewayRequest {
            responses_body: body,
            anthropic: None,
            user_agent: None,
            session_headers: ProxySessionHeaders::default(),
            live_request_id: None,
            auto_retry: false,
            is_stream: false,
            upstream_path: "/responses",
            client: None,
            queue_timeout: Duration::ZERO,
        };
        // 分类也是真实生成请求。名额用尽时跳过，已占的并发名额持有到读完正文。
        let slot = key_pool::try_acquire_for(
            &prepared_candidate.key,
            &prepared_candidate.upstream_model,
            prepared_candidate.limits,
            plan.dispatch_policy,
            Instant::now(),
        ).ok()?;
        pipeline::with_dispatch(
            &prepared_candidate,
            plan.dispatch_policy,
            Some(slot),
            async {
                let (mut response, failure_class) =
                    pipeline::attempt_once(&classifier_settings, &prepared_candidate, &request).await.ok()?;
                if failure_class.is_some() || !response.is_success() {
                    return None;
                }
                read_classifier_reply(&mut response).await
            },
        )
        .await
    });
    let reply_text = match tokio::time::timeout(timeout, classifier).await {
        Ok(Ok(reply)) => reply?,
        Ok(Err(_)) => return None,
        Err(_) => return None,
    };

    let entry = parse_intent_label(&reply_text, &routing.intent.routes)?;
    let target = entry.target_model.trim();
    if target.is_empty() || same_model(target, source_model) {
        return None;
    }
    let intent_name = entry.intent.trim();
    Some(DynamicRouteMatch {
        target_model: target.to_string(),
        reason: format!("dynamic_intent:{intent_name}"),
        rule_id: None,
        rule_name: intent_name.to_string(),
        via_intent: true,
    })
}

/// 规则和意图都只在确有可派发或可等待的凭据时接管。直接复用正式计划，避免预览后再轮换一次。
pub(super) async fn resolve_target(
    settings: &BackendSettings,
    gateway: &GatewaySettings,
    agent: &ToolId,
    source_model: &str,
    path: &str,
    conversation: Option<&str>,
    request: &Value,
) -> Option<(route::RoutePlan, String)> {
    let routing = &gateway.dynamic_routing;
    let signals = RequestSignals::extract(request, path, source_model);
    let matched = match evaluate_rules(routing, agent.as_str(), source_model, &signals) {
        Some(rule) => rule,
        None => classify_intent(settings, gateway, routing, agent.as_str(), source_model, &signals).await?,
    };
    let mut plan = route::resolve_plan_for_request(
        gateway, agent, &matched.target_model, conversation, request,
    ).ok()?;
    if plan.candidates.is_empty() && plan.waiting.is_empty() {
        return None;
    }
    plan.sticky_ttl = None;
    Some((plan, matched.reason))
}

/* —————————————— 内部辅助函数 —————————————— */

fn non_none_effort(value: Option<&Value>) -> bool {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .is_some_and(|effort| !effort.is_empty() && !effort.eq_ignore_ascii_case("none"))
}

/// 跨四种入站协议检测是否开启思考 / 推理。
fn detect_thinking_enabled(request: &Value) -> bool {
    // Responses / Chat OpenRouter 风格：`reasoning.effort` 非 none
    if non_none_effort(request.pointer("/reasoning/effort")) {
        return true;
    }
    // Responses：`include` 里带 `reasoning.encrypted_content`
    if request
        .get("include")
        .and_then(Value::as_array)
        .is_some_and(|items| {
            items.iter().any(|item| {
                item.as_str()
                    .is_some_and(|value| value.eq_ignore_ascii_case("reasoning.encrypted_content"))
            })
        })
    {
        return true;
    }
    // Anthropic：`thinking.type` 为 enabled / adaptive，或 `output_config.effort` 非 none
    if anthropic_inbound::thinking_enabled(request)
        || non_none_effort(request.pointer("/output_config/effort"))
    {
        return true;
    }
    // 兼容大小写不同的 `thinking.type`（如 Chat 扩展方言）
    if request
        .pointer("/thinking/type")
        .and_then(Value::as_str)
        .map(str::trim)
        .is_some_and(|kind| {
            kind.eq_ignore_ascii_case("enabled") || kind.eq_ignore_ascii_case("adaptive")
        })
    {
        return true;
    }
    // Chat：`reasoning_effort` 非 none，或 `enable_thinking == true`
    if non_none_effort(request.get("reasoning_effort")) {
        return true;
    }
    if request
        .get("enable_thinking")
        .and_then(Value::as_bool)
        == Some(true)
    {
        return true;
    }
    // Gemini：`generationConfig.thinkingConfig` / `generation_config.thinking_config`
    if let Some(gen_cfg) = request
        .get("generationConfig")
        .or_else(|| request.get("generation_config"))
        && let Some(thinking_cfg) = gen_cfg
            .get("thinkingConfig")
            .or_else(|| gen_cfg.get("thinking_config"))
    {
        if non_none_effort(
            thinking_cfg
                .get("thinkingLevel")
                .or_else(|| thinking_cfg.get("thinking_level")),
        ) {
            return true;
        }
        if thinking_cfg
            .get("thinkingBudget")
            .or_else(|| thinking_cfg.get("thinking_budget"))
            .and_then(Value::as_i64)
            .is_some_and(|budget| budget != 0)
        {
            return true;
        }
    }
    false
}

/// 跨四种入站协议统计有效工具数量；显式 `tool_choice == "none"` 时归零。
fn detect_tool_count(request: &Value) -> u32 {
    // OpenAI / Responses / Chat / Anthropic：`tool_choice` 为 "none" 或 {"type": "none"}
    if let Some(choice) = request.get("tool_choice") {
        let is_none = match choice {
            Value::String(mode) => mode.trim().eq_ignore_ascii_case("none"),
            Value::Object(map) => map
                .get("type")
                .and_then(Value::as_str)
                .is_some_and(|kind| kind.trim().eq_ignore_ascii_case("none")),
            _ => false,
        };
        if is_none {
            return 0;
        }
    }
    // Gemini：`toolConfig.functionCallingConfig.mode == "NONE"`
    if let Some(tool_cfg) = request
        .get("toolConfig")
        .or_else(|| request.get("tool_config"))
        && let Some(calling_cfg) = tool_cfg
            .get("functionCallingConfig")
            .or_else(|| tool_cfg.get("function_calling_config"))
        && calling_cfg
            .get("mode")
            .and_then(Value::as_str)
            .is_some_and(|mode| mode.trim().eq_ignore_ascii_case("none"))
    {
        return 0;
    }

    if let Some(tools) = request.get("tools").and_then(Value::as_array) {
        let mut total: usize = 0;
        for tool in tools {
            if let Some(decls) = tool
                .get("functionDeclarations")
                .or_else(|| tool.get("function_declarations"))
                .and_then(Value::as_array)
            {
                total += decls.len();
            } else {
                total += 1;
            }
        }
        return u32::try_from(total).unwrap_or(u32::MAX);
    }

    if let Some(functions) = request.get("functions").and_then(Value::as_array) {
        return u32::try_from(functions.len()).unwrap_or(u32::MAX);
    }

    0
}

/// 提取最新一条包含文本的用户消息内容（跨 Responses / Anthropic / Chat / Gemini）。
pub(super) fn extract_last_user_text(request: &Value) -> String {
    // 1. Responses：`input`（字符串或消息数组）
    if let Some(input) = request.get("input") {
        match input {
            Value::String(text) => return text.clone(),
            Value::Array(items) => {
                for item in items.iter().rev() {
                    let is_user_msg = item.get("role").and_then(Value::as_str) == Some("user")
                        && item
                            .get("type")
                            .and_then(Value::as_str)
                            .is_none_or(|kind| kind == "message");
                    if !is_user_msg {
                        continue;
                    }
                    let text = extract_content_text(item.get("content"));
                    if !text.trim().is_empty() {
                        return text;
                    }
                }
            }
            _ => {}
        }
    }

    // 2. Anthropic / Chat Completions：`messages`（跳过纯 tool_result 块）
    if let Some(messages) = request.get("messages").and_then(Value::as_array) {
        for message in messages.iter().rev() {
            if message.get("role").and_then(Value::as_str) != Some("user") {
                continue;
            }
            let text = extract_content_text(message.get("content"));
            if !text.trim().is_empty() {
                return text;
            }
        }
    }

    // 3. Gemini：`contents`（跳过纯 functionResponse 和 thought 块）
    if let Some(contents) = request.get("contents").and_then(Value::as_array) {
        for content in contents.iter().rev() {
            if content.get("role").and_then(Value::as_str) == Some("model") {
                continue;
            }
            let Some(parts) = content.get("parts").and_then(Value::as_array) else {
                continue;
            };
            let text = parts
                .iter()
                .filter(|part| {
                    part.get("functionResponse").is_none()
                        && part.get("function_response").is_none()
                        && part.get("thought").and_then(Value::as_bool) != Some(true)
                })
                .filter_map(|part| part.get("text").and_then(Value::as_str))
                .filter(|chunk| !chunk.is_empty())
                .collect::<Vec<_>>()
                .join("\n");
            if !text.trim().is_empty() {
                return text;
            }
        }
    }

    String::new()
}

/// 从 Responses / Anthropic / Chat 消息的 `content` 字段提取纯文本（忽略 `tool_result` 与非文本块）。
fn extract_content_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter_map(|block| match block {
                Value::String(text) => Some(text.as_str()),
                Value::Object(map) => {
                    let kind = map.get("type").and_then(Value::as_str);
                    if kind == Some("tool_result") {
                        return None;
                    }
                    if kind.is_none_or(|kind| matches!(kind, "text" | "input_text")) {
                        map.get("text").and_then(Value::as_str)
                    } else {
                        None
                    }
                }
                _ => None,
            })
            .filter(|chunk| !chunk.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// 统计请求体中有效用户消息轮数（用于收窄标题/摘要后台任务的启发式判定）。
fn count_user_turns(request: &Value) -> usize {
    if let Some(input) = request.get("input") {
        return match input {
            Value::String(text) if !text.trim().is_empty() => 1,
            Value::Array(items) => items
                .iter()
                .filter(|item| {
                    item.get("role").and_then(Value::as_str) == Some("user")
                        && item
                            .get("type")
                            .and_then(Value::as_str)
                            .is_none_or(|kind| kind == "message")
                        && !extract_content_text(item.get("content")).trim().is_empty()
                })
                .count(),
            _ => 0,
        };
    }
    if let Some(messages) = request.get("messages").and_then(Value::as_array) {
        return messages
            .iter()
            .filter(|message| {
                message.get("role").and_then(Value::as_str) == Some("user")
                    && !extract_content_text(message.get("content")).trim().is_empty()
            })
            .count();
    }
    if let Some(contents) = request.get("contents").and_then(Value::as_array) {
        return contents
            .iter()
            .filter(|content| {
                content.get("role").and_then(Value::as_str) != Some("model")
                    && content
                        .get("parts")
                        .and_then(Value::as_array)
                        .is_some_and(|parts| {
                            parts.iter().any(|part| {
                                part.get("functionResponse").is_none()
                                    && part.get("function_response").is_none()
                                    && part
                                        .get("text")
                                        .and_then(Value::as_str)
                                        .is_some_and(|text| !text.trim().is_empty())
                            })
                        })
            })
            .count();
    }
    0
}

/// 提取系统提示词纯文本（跨 Responses / Anthropic / Chat / Gemini）。
fn extract_system_text(request: &Value) -> String {
    if let Some(instructions) = request.get("instructions").and_then(Value::as_str) {
        return instructions.to_string();
    }
    if let Some(system) = request.get("system") {
        let text = extract_content_text(Some(system));
        if !text.trim().is_empty() {
            return text;
        }
    }
    if let Some(messages) = request.get("messages").and_then(Value::as_array) {
        let joined = messages
            .iter()
            .filter(|message| {
                matches!(
                    message.get("role").and_then(Value::as_str),
                    Some("system" | "developer")
                )
            })
            .map(|message| extract_content_text(message.get("content")))
            .filter(|text| !text.trim().is_empty())
            .collect::<Vec<_>>()
            .join("\n");
        if !joined.is_empty() {
            return joined;
        }
    }
    if let Some(system) = request
        .get("systemInstruction")
        .or_else(|| request.get("system_instruction"))
    {
        if let Some(text) = system.as_str() {
            return text.to_string();
        }
        if let Some(parts) = system.get("parts").and_then(Value::as_array) {
            return parts
                .iter()
                .filter_map(|part| part.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n");
        }
    }
    String::new()
}

/// 提取请求的输出 token 上限（跨 Responses / Anthropic / Chat / Gemini）。
fn extract_max_output_tokens(request: &Value) -> Option<u64> {
    for key in ["max_tokens", "max_output_tokens", "max_completion_tokens"] {
        if let Some(value) = request.get(key).and_then(Value::as_u64) {
            return Some(value);
        }
    }
    request
        .get("generationConfig")
        .or_else(|| request.get("generation_config"))
        .and_then(|cfg| {
            cfg.get("maxOutputTokens")
                .or_else(|| cfg.get("max_output_tokens"))
        })
        .and_then(Value::as_u64)
}

/// 检测是否为后台任务（起名、压缩、codex-auto-review、极小输出探活、单轮标题/摘要等）。
fn detect_background_task(
    request: &Value,
    path: &str,
    model: &str,
    tool_count: u32,
    last_user_text: &str,
) -> bool {
    if route::is_codex_title_request(request) {
        return true;
    }
    if compaction_model::compaction_kind(request, path).is_some()
        || crate::protocol_proxy::is_responses_compact_proxy_path(path)
    {
        return true;
    }
    let trimmed_model = model.trim();
    let bare_model = trimmed_model.rsplit('/').next().unwrap_or(trimmed_model);
    if trimmed_model.eq_ignore_ascii_case("codex-auto-review")
        || bare_model.eq_ignore_ascii_case("codex-auto-review")
    {
        return true;
    }
    if tool_count == 0
        && extract_max_output_tokens(request)
            .is_some_and(|limit| limit <= BACKGROUND_TINY_MAX_TOKENS)
    {
        return true;
    }
    if tool_count == 0 && count_user_turns(request) == 1 {
        let system_lower = extract_system_text(request).to_ascii_lowercase();
        if !system_lower.is_empty()
            && BACKGROUND_SYSTEM_MARKERS
                .iter()
                .any(|marker| system_lower.contains(marker))
        {
            return true;
        }
        let user_lower = last_user_text.trim_start().to_ascii_lowercase();
        if !user_lower.is_empty()
            && BACKGROUND_USER_PREFIXES
                .iter()
                .any(|prefix| user_lower.starts_with(prefix))
        {
            return true;
        }
    }
    false
}

fn same_model(left: &str, right: &str) -> bool {
    let left = left.trim();
    let right = right.trim();
    if left.eq_ignore_ascii_case(right) {
        return true;
    }
    let (left_slug, _) = crate::model_suffix::parse_model_suffix(left);
    let (right_slug, _) = crate::model_suffix::parse_model_suffix(right);
    !left_slug.is_empty() && left_slug.trim().eq_ignore_ascii_case(right_slug.trim())
}

fn matches_agent(agents: &[String], agent: &str) -> bool {
    let agent = agent.trim();
    agents.iter().any(|entry| {
        let entry = entry.trim();
        entry == "*" || (!entry.is_empty() && entry.eq_ignore_ascii_case(agent))
    })
}

fn matches_source_models(patterns: &[String], source_model: &str) -> bool {
    let source = source_model.trim();
    let (source_slug, _) = crate::model_suffix::parse_model_suffix(source);
    let source_slug = source_slug.trim();
    patterns.iter().any(|raw| {
        let pattern = raw.trim();
        if pattern.is_empty() {
            return false;
        }
        route::glob_matches(pattern, source)
            || (!source_slug.is_empty() && route::glob_matches(pattern, source_slug))
    })
}

fn condition_matches(condition: &DynamicRouteCondition, signals: &RequestSignals) -> bool {
    match condition {
        DynamicRouteCondition::ContextTokensOver { min_tokens } => {
            signals.estimated_tokens >= *min_tokens
        }
        DynamicRouteCondition::ThinkingEnabled => signals.thinking_enabled,
        DynamicRouteCondition::HasTools { min_tools } => {
            let threshold = min_tools.unwrap_or(1).max(1);
            signals.tool_count >= threshold
        }
        DynamicRouteCondition::HasImages => signals.has_images,
        DynamicRouteCondition::BackgroundTask => signals.is_background,
        DynamicRouteCondition::KeywordMatch {
            keywords,
            case_sensitive,
        } => {
            if keywords.is_empty() || signals.last_user_text.is_empty() {
                return false;
            }
            if *case_sensitive {
                keywords
                    .iter()
                    .filter(|kw| !kw.is_empty())
                    .any(|kw| signals.last_user_text.contains(kw.as_str()))
            } else {
                let haystack = signals.last_user_text.to_lowercase();
                keywords
                    .iter()
                    .filter(|kw| !kw.is_empty())
                    .any(|kw| haystack.contains(&kw.to_lowercase()))
            }
        }
    }
}

/// 按 UTF-8 字符边界安全截断文本，避免在多字节字符中间切片。
fn truncate_chars(text: &str, max_chars: usize) -> &str {
    match text.char_indices().nth(max_chars) {
        Some((byte_idx, _)) => &text[..byte_idx],
        None => text,
    }
}

fn clean_intent_token(raw: &str) -> &str {
    raw.trim().trim_matches(|ch: char| {
        ch.is_whitespace()
            || matches!(
                ch,
                '`' | '"' | '\'' | '*' | '.' | ',' | ':' | ';' | '!' | '?' | '(' | ')' | '[' | ']'
            )
    })
}

fn find_intent_entry<'a>(
    routes: &'a [IntentRouteEntry],
    label: &str,
) -> Option<&'a IntentRouteEntry> {
    if label.is_empty() {
        return None;
    }
    routes.iter().find(|entry| {
        let candidate = entry.intent.trim();
        !candidate.is_empty() && candidate.eq_ignore_ascii_case(label)
    })
}

/// 从分类器上游响应里提取回复文本，兼容非流式 JSON（Responses / Chat / Anthropic / Gemini）与 SSE 流。
async fn read_classifier_reply(response: &mut UpstreamProxyResponse) -> Option<String> {
    let raw = response.read_body().await.ok()?;
    if raw.is_empty() {
        return None;
    }
    if let Ok((value, _)) =
        crate::launcher::non_stream_body_to_responses(response.wire_api, &raw, None)
    {
        let text = responses_output_text(&value);
        if !text.trim().is_empty() {
            return Some(text);
        }
    }
    let sse_text = extract_sse_reply_text(&raw);
    if !sse_text.trim().is_empty() {
        return Some(sse_text);
    }
    None
}

fn responses_output_text(response: &Value) -> String {
    let from_items: String = response
        .get("output")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|item| item.get("type").and_then(Value::as_str) == Some("message"))
        .filter_map(|item| item.get("content").and_then(Value::as_array))
        .flatten()
        .filter_map(|part| part.get("text").and_then(Value::as_str))
        .collect();
    if !from_items.is_empty() {
        return from_items;
    }
    response
        .get("output_text")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn extract_sse_reply_text(raw: &[u8]) -> String {
    let text = String::from_utf8_lossy(raw);
    let mut reply = String::new();
    for line in text.lines() {
        let Some(data) = line.trim_end().strip_prefix("data:") else {
            continue;
        };
        let data = data.trim();
        if data.is_empty() || data == "[DONE]" {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(data) else {
            continue;
        };
        let kind = value
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        match kind {
            "response.output_text.delta" => {
                if let Some(delta) = value.get("delta").and_then(Value::as_str) {
                    reply.push_str(delta);
                }
            }
            "response.output_text.done" if reply.is_empty() => {
                if let Some(done) = value.get("text").and_then(Value::as_str) {
                    reply.push_str(done);
                }
            }
            "response.completed" | "response.done" if reply.is_empty() => {
                if let Some(inner) = value.get("response") {
                    reply.push_str(&responses_output_text(inner));
                }
            }
            "content_block_delta" => {
                if let Some(delta) = value.pointer("/delta/text").and_then(Value::as_str) {
                    reply.push_str(delta);
                }
            }
            _ => {}
        }
        if let Some(choices) = value.get("choices").and_then(Value::as_array) {
            for choice in choices {
                if let Some(content) = choice
                    .get("delta")
                    .or_else(|| choice.get("message"))
                    .and_then(|msg| msg.get("content"))
                    .and_then(Value::as_str)
                {
                    reply.push_str(content);
                }
            }
        }
        if let Some(candidates) = value.get("candidates").and_then(Value::as_array) {
            for candidate in candidates {
                if let Some(parts) = candidate.pointer("/content/parts").and_then(Value::as_array) {
                    for part in parts {
                        if part.get("thought").and_then(Value::as_bool) == Some(true) {
                            continue;
                        }
                        if let Some(chunk) = part.get("text").and_then(Value::as_str) {
                            reply.push_str(chunk);
                        }
                    }
                }
            }
        }
    }
    reply
}
