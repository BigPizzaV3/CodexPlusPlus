//! 压缩模型（#3142）：Codex 的上下文压缩请求改发到绑定里单独指定的（通常更便宜、更快的）模型，
//! 普通对话、工具调用仍走主模型。绑定里没填时完全不介入。
//!
//! 第一版只在能安全换模型的形态生效，其余照原模型路由：
//! - Codex 的内联压缩（非 OpenAI 供应商时发的普通 `/responses` 摘要请求）：答复是普通文字摘要，
//!   和哪个模型、哪家无关，任意可路由的压缩模型都行。
//! - v2 远程压缩（input 里带 `compaction_trigger`）：主模型同一家照常走原生压缩；Chat / Anthropic
//!   上游由 Codex++ 合成本地摘要（明文、与模型无关），可以跨家；别家的 Responses 上游签发的加密
//!   压缩项主模型读不了，所以也改成合成明文摘要（#3965）。
//! - 旧版 `/responses/compact` 端点：答复整个是上游原生 checkpoint，不改。
//! - 待压缩的历史里已有上游签发的原生压缩项时，只能交给主模型同一家（别家读不了那段密文）。
//! - WS 续接（带 `previous_response_id`）的请求只有增量，必须回原连接，不改。
//!
//! 压缩模型的窗口装不下待压缩内容、路由不到、或上游拒绝 / 出错时，回退到原模型重发一次；
//! 用了哪个模型、为什么回退记在请求日志的「重试原因」里（[`MODEL_REASON_PREFIX`] / [`FALLBACK_REASON_PREFIX`]）。

use serde_json::Value;

use crate::gateway::pipeline::{self, GatewayOutcome, GatewayRequest, GatewayUpstream};
use crate::gateway::quota::{DispatchGate, SubscriptionBlocked};
use crate::gateway::route::{self, GatewayCandidate, RoutePlan};
use crate::gateway::store::{AgentBinding, GatewaySettings, SubscriptionLimitAction};
use crate::settings::{BackendSettings, RelayProtocol};
use crate::tools::ToolId;

/// 请求日志「重试原因」：这次压缩改发到了压缩模型，`compaction_model:<模型>`。
pub const MODEL_REASON_PREFIX: &str = "compaction_model:";
/// 请求日志「重试原因」：配了压缩模型但回退到了原模型，`compaction_fallback:<原因>:<压缩模型>`。
pub const FALLBACK_REASON_PREFIX: &str = "compaction_fallback:";

/// Codex 的压缩请求形态（只列第一版支持改模型的两种）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactionKind {
    /// 内联压缩：普通 `/responses` 摘要请求。
    Inline,
    /// v2 远程压缩：input 里带 `compaction_trigger`。
    RemoteV2,
}

/// 能改发到压缩模型的压缩请求是哪一种；不是压缩请求、或是第一版不支持的形态（旧版
/// `/responses/compact` 端点）时为 None。
pub fn compaction_kind(request: &Value, request_path: &str) -> Option<CompactionKind> {
    // 记忆请求已按阶段固定目标，历史输入里的压缩触发项不能让它再次改派。
    if request
        .get("model")
        .and_then(Value::as_str)
        .is_some_and(crate::aggregate_catalog::is_aggregate_memory_model)
        || crate::protocol_proxy::is_responses_compact_proxy_path(request_path)
    {
        return None;
    }
    if crate::protocol_proxy::request_has_compaction_trigger(request) {
        return Some(CompactionKind::RemoteV2);
    }
    crate::protocol_proxy::is_inline_compaction_request(request).then_some(CompactionKind::Inline)
}

/// 回退到原模型的原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fallback {
    /// 压缩模型在池里路由不到（供应商关了、模型没了）。
    Unavailable,
    /// 历史里已有上游签发的加密压缩项，压缩模型不在签发它的那一家，读不了。
    Checkpoint,
    /// WS 续接请求只带增量，必须回原连接、原模型。
    Continuation,
    /// 压缩模型的上下文窗口装不下待压缩内容。
    Window,
    /// 压缩模型的上游拒绝或出错。
    Failed,
}

impl Fallback {
    pub fn label(self) -> &'static str {
        match self {
            Fallback::Unavailable => "unavailable",
            Fallback::Checkpoint => "checkpoint",
            Fallback::Continuation => "continuation",
            Fallback::Window => "window",
            Fallback::Failed => "failed",
        }
    }
}

/// 改发到压缩模型时用的路由与请求体。
#[derive(Debug)]
pub struct CompactionRoute {
    pub model: String,
    pub plan: RoutePlan,
    pub body: Value,
}

#[derive(Debug)]
pub enum Decision {
    /// 没配压缩模型、不是（支持的）压缩请求，或压缩模型就是当前模型：照原样走。
    NotApplicable,
    /// 改发到压缩模型。
    Use(CompactionRoute),
    /// 已禁止回退到计费 API，保留订阅策略给出的状态和原因。
    Blocked(SubscriptionBlocked),
    /// 配了压缩模型但这次不能用，直接走原模型。
    Fallback { model: String, reason: Fallback },
}

/// 供应商级压缩模型设为此值（或 `off`）时，显式禁用全局压缩模型对这家供应商的改写，
/// 始终跟随当前主模型压缩（#3575）。
pub const PROVIDER_COMPACTION_SELF: &str = "self";

/// 绑定里设的全局压缩模型（去掉窗口后缀）；空串是跟随当前模型。
pub fn configured_model(binding: &AgentBinding) -> Option<String> {
    let (model, _) = crate::model_suffix::parse_model_suffix(binding.compaction_model.trim());
    let model = model.trim();
    (!model.is_empty()).then(|| model.to_string())
}

/// 决定这次请求实际采用的压缩模型：主供应商自己配置了 `compactionModel` 时优先用它，
/// 否则沿用绑定里的全局 `compactionModel`（#3575）。
/// 返回 `None` 表示本次不改派（未配置，或主供应商显式配置为跟随当前主模型）。
fn effective_configured_model(binding: &AgentBinding, main_plan: &RoutePlan) -> Option<String> {
    let primary = main_plan
        .candidates
        .first()
        .or_else(|| main_plan.waiting.first().map(|item| &item.candidate));
    if let Some(candidate) = primary {
        let raw = candidate.relay.compaction_model.trim();
        if !raw.is_empty() {
            if raw.eq_ignore_ascii_case(PROVIDER_COMPACTION_SELF)
                || raw.eq_ignore_ascii_case("off")
            {
                return None;
            }
            let (model, _) = crate::model_suffix::parse_model_suffix(raw);
            let model = model.trim();
            if !model.is_empty() {
                // 不带 `<供应商>/` 前缀且主供应商自己就提供该模型时，优先钉在本供应商，
                // 避免落到池里别家同名模型上触发跨供应商不兼容。
                if !model.contains('/')
                    && route::relay_models(&candidate.relay)
                        .iter()
                        .any(|known| known.eq_ignore_ascii_case(model))
                {
                    return Some(format!("{}/{model}", candidate.relay.id));
                }
                return Some(model.to_string());
            }
        }
    }
    configured_model(binding)
}

/// 这次请求要不要、能不能改发到压缩模型。`main_plan` 是按原模型解析出的路由。
pub fn decide(
    gateway: &GatewaySettings,
    agent: &ToolId,
    request: &Value,
    request_path: &str,
    main_plan: &RoutePlan,
    conversation: Option<&str>,
) -> Decision {
    // 路由组按 Agent 各自一份（#2972）。
    let scoped = gateway.for_agent(agent);
    let gateway: &GatewaySettings = &scoped;
    let Some(binding) = gateway.active_binding(agent) else {
        return Decision::NotApplicable;
    };
    let Some(model) = effective_configured_model(binding, main_plan) else {
        return Decision::NotApplicable;
    };
    let Some(kind) = compaction_kind(request, request_path) else {
        return Decision::NotApplicable;
    };
    let requested = request.get("model").and_then(Value::as_str).unwrap_or("");
    let (requested, _) = crate::model_suffix::parse_model_suffix(requested.trim());
    if requested.eq_ignore_ascii_case(&model) || main_plan.model.eq_ignore_ascii_case(&model) {
        return Decision::NotApplicable;
    }
    let fallback = |reason| Decision::Fallback {
        model: model.clone(),
        reason,
    };
    // WS 续接只带增量，必须回原连接、原模型。
    let continuation = request
        .get("previous_response_id")
        .and_then(Value::as_str)
        .is_some_and(|id| !id.trim().is_empty())
        || crate::responses_websocket::pinned_relay().is_some();
    if continuation {
        return fallback(Fallback::Continuation);
    }
    let declared = binding
        .declared_models()
        .iter()
        .any(|declared| declared.eq_ignore_ascii_case(&model));
    if !declared && !route::model_is_routable(gateway, binding, &model) {
        return fallback(Fallback::Unavailable);
    }
    let mut plan = match route::resolve_plan(gateway, agent, &model, conversation) {
        Ok(plan) => plan,
        Err(error) => {
            if let Some(blocked) = error.downcast_ref::<SubscriptionBlocked>()
                && blocked.action != SubscriptionLimitAction::ApiFallback
            {
                return Decision::Blocked(blocked.clone());
            }
            return fallback(Fallback::Unavailable);
        }
    };
    let fallback = |reason| match &plan.quota_block {
        Some(blocked) => Decision::Blocked(blocked.clone()),
        None => fallback(reason),
    };
    if plan.candidates.is_empty() && plan.waiting.is_empty() {
        return fallback(Fallback::Unavailable);
    }
    // 主模型路由里的供应商：同一家签发的原生压缩项它自己读得懂。
    let main_relays: Vec<&str> = main_plan
        .candidates
        .iter()
        .chain(main_plan.waiting.iter().map(|item| &item.candidate))
        .map(|candidate| candidate.relay.id.as_str())
        .collect();
    let upstream_state = crate::protocol_proxy::input_has_upstream_compaction(request);
    let same_provider =
        |candidate: &GatewayCandidate| main_relays.contains(&candidate.relay.id.as_str());
    if upstream_state {
        // 远程 v2 压缩可以把跨供应商的原生 checkpoint 降级为明文摘要。保留 Responses
        // 压缩模型候选，让用户指定的压缩模型仍有机会实际执行，随后由 text_compaction
        // 去掉当前上游无法读取的密文。Chat / Anthropic 仍不能读取 checkpoint，继续只
        // 允许主模型供应商（#4034）。
        let checkpoint_candidate = |candidate: &GatewayCandidate| {
            same_provider(candidate)
                || (kind == CompactionKind::RemoteV2
                    && effective_protocol(candidate) == Some(RelayProtocol::Responses))
        };
        plan.candidates.retain(checkpoint_candidate);
        plan.waiting.retain(|item| checkpoint_candidate(&item.candidate));
        if plan.candidates.is_empty() && plan.waiting.is_empty() {
            return fallback(Fallback::Checkpoint);
        }
    }
    let mut text_compaction = false;
    if kind == CompactionKind::RemoteV2 {
        // 别家的 Responses 上游会签发主模型读不了的加密压缩项：有别的候选时不用它，
        // 只剩它时改要明文摘要（#3965）。
        let foreign_native = |candidate: &GatewayCandidate| {
            !same_provider(candidate)
                && effective_protocol(candidate)
                    .is_none_or(|protocol| protocol == RelayProtocol::Responses)
        };
        text_compaction = plan.candidates.iter().all(foreign_native)
            && plan.waiting.iter().all(|item| foreign_native(&item.candidate));
        if !text_compaction {
            plan.candidates.retain(|candidate| !foreign_native(candidate));
            plan.waiting.retain(|item| !foreign_native(&item.candidate));
        }
    }
    // 窗口装不下待压缩内容的候选去掉（没写窗口的当作装得下）。
    let tokens = pipeline::estimate_body_tokens(request);
    let fits =
        |candidate: &GatewayCandidate| candidate.window.is_none_or(|window| window >= tokens);
    plan.candidates.retain(|candidate| fits(candidate));
    plan.waiting.retain(|item| fits(&item.candidate));
    if plan.candidates.is_empty() && plan.waiting.is_empty() {
        return fallback(Fallback::Window);
    }
    let mut body = request.clone();
    body["model"] = Value::String(model.clone());
    let effort = binding.compaction_reasoning_effort.trim();
    if !effort.is_empty() {
        if !body.get("reasoning").is_some_and(Value::is_object) {
            body["reasoning"] = serde_json::json!({});
        }
        body["reasoning"]["effort"] = Value::String(effort.to_string());
    }
    if text_compaction {
        // 主模型那家签发的加密推理项，别家解不开也用不上。
        crate::foreign_reasoning::strip_encrypted_reasoning(&mut body);
    }
    // 改发专用压缩模型时，即使它也曾作为主模型答过同一会话，也不能移用该轮工具。
    for candidate in plan.candidates.iter_mut().chain(plan.waiting.iter_mut().map(|w| &mut w.candidate)) {
        candidate.relay.local_compaction_prompt_at_end = false;
        candidate.relay.text_compaction = text_compaction;
    }
    Decision::Use(CompactionRoute { model, plan, body })
}

/// 候选实际用的协议：OpenCode Go / Zen 按模型换协议，其余就是供应商自己的。按模型找不到路由时为 None。
fn effective_protocol(candidate: &GatewayCandidate) -> Option<RelayProtocol> {
    let mut relay = candidate.relay.clone();
    crate::gateway::opencode::prepare(&mut relay, &candidate.upstream_model, None).ok()?;
    Some(relay.protocol)
}

/// 这些错误属于本机内存压力、协议切换/续接失效、订阅硬拦截或客户端主动取消/断开，
/// 回退主模型既无意义又会放大压力或违背策略，必须直接向上透传。
fn should_not_fallback(error: &anyhow::Error) -> bool {
    for cause in error.chain() {
        if cause.is::<crate::protocol_proxy::LocalMemoryPressure>()
            || cause.is::<crate::launcher::proxy_memory::MemoryPressure>()
            || cause.is::<crate::responses_websocket::RequiresHttp>()
            || cause.is::<crate::responses_websocket::ContinuationLost>()
        {
            return true;
        }
        if let Some(blocked) = cause.downcast_ref::<SubscriptionBlocked>()
            && blocked.action != SubscriptionLimitAction::ApiFallback
        {
            return true;
        }
    }
    let text = crate::protocol_proxy::error_chain(error);
    text.contains("客户端已断开") || text.contains("请求已在请求日志中手动取消")
}

/// 按原模型的路由发请求；是压缩请求且配了压缩模型时先改发压缩模型，失败回退原模型重发一次。
///
/// 第二项是要追加到请求日志「重试原因」里的说明（用了压缩模型 / 回退原因），没介入时为空。
pub async fn open(
    settings: &BackendSettings,
    gateway: &GatewaySettings,
    agent: &ToolId,
    main_plan: &RoutePlan,
    request: GatewayRequest<'_>,
    conversation: Option<&str>,
) -> anyhow::Result<(GatewayOutcome, Vec<String>)> {
    let decision = decide(
        gateway,
        agent,
        &request.responses_body,
        request.upstream_path,
        main_plan,
        conversation,
    );
    let (model, reason) = match decision {
        Decision::NotApplicable => {
            return Ok((
                Box::pin(pipeline::open(settings, main_plan, request)).await?,
                Vec::new(),
            ));
        }
        Decision::Blocked(error) => return Err(error.into()),
        Decision::Fallback { model, reason } => (model, reason),
        Decision::Use(route) => {
            let attempt = GatewayRequest {
                responses_body: route.body,
                anthropic: None,
                user_agent: request.user_agent,
                session_headers: request.session_headers,
                live_request_id: request.live_request_id,
                auto_retry: request.auto_retry,
                is_stream: request.is_stream,
                upstream_path: request.upstream_path,
                client: request.client,
                queue_timeout: request.queue_timeout,
            };
            let mut gate = DispatchGate::default();
            let result = Box::pin(pipeline::open_with_gate(
                settings, &route.plan, attempt, None, &mut gate,
            )).await;
            let restricted = route.plan.quota_block.is_some() || !gate.permits_api_fallback();
            let detail = match result {
                Ok(outcome) if outcome.upstream.is_success() || restricted => {
                    log(agent, &route.model, None, None);
                    return Ok((
                        outcome,
                        vec![format!("{MODEL_REASON_PREFIX}{}", route.model)],
                    ));
                }
                Ok(outcome) => match &outcome.upstream {
                    GatewayUpstream::Cooling(wait) => {
                        format!("上游都在冷却，约 {} 秒后恢复", wait.as_secs().max(1))
                    }
                    GatewayUpstream::Pipeline(response) => {
                        format!("上游返回 {}", response.status_code)
                    }
                    GatewayUpstream::Native(response) => {
                        format!("上游返回 {}", response.status_code)
                    }
                },
                Err(error) if restricted || should_not_fallback(&error) => return Err(error),
                Err(error) => crate::protocol_proxy::error_chain(&error),
            };
            log(agent, &route.model, Some(Fallback::Failed), Some(&detail));
            (route.model, Fallback::Failed)
        }
    };
    if reason != Fallback::Failed {
        log(agent, &model, Some(reason), None);
    }
    let outcome = Box::pin(pipeline::open(settings, main_plan, request)).await?;
    Ok((outcome, vec![fallback_reason(reason, &model)]))
}

/// 回退说明：`compaction_fallback:<原因>:<压缩模型>`。
pub fn fallback_reason(reason: Fallback, model: &str) -> String {
    format!("{FALLBACK_REASON_PREFIX}{}:{model}", reason.label())
}

fn log(agent: &ToolId, model: &str, fallback: Option<Fallback>, detail: Option<&str>) {
    let _ = crate::diagnostic_log::append_diagnostic_log(
        "gateway.compaction_model",
        serde_json::json!({
            "agent": agent.as_str(),
            "compactionModel": model,
            "fallback": fallback.map(Fallback::label),
            "detail": detail,
        }),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn detects_supported_compaction_shapes_only() {
        let trigger = json!({"model":"m","input":[{"type":"compaction_trigger"}]});
        assert_eq!(
            compaction_kind(&trigger, "/responses"),
            Some(CompactionKind::RemoteV2)
        );
        assert_eq!(
            compaction_kind(&trigger, "/responses/compact"),
            None,
            "旧版端点不改"
        );
        let inline = json!({"model":"m","tools":[],"input":[{"type":"message","role":"user","content":[
            {"type":"input_text","text":crate::protocol_proxy::COMPACTION_SUMMARY_INSTRUCTION}
        ]}]});
        assert_eq!(
            compaction_kind(&inline, "/responses"),
            Some(CompactionKind::Inline)
        );
        let ordinary =
            json!({"model":"m","input":[{"type":"message","role":"user","content":"修一下登录"}]});
        assert_eq!(compaction_kind(&ordinary, "/responses"), None);
    }

    #[test]
    fn fallback_reason_carries_reason_and_model() {
        assert_eq!(
            fallback_reason(Fallback::Window, "cheap/flash"),
            "compaction_fallback:window:cheap/flash"
        );
    }

    #[test]
    fn provider_compaction_model_overrides_global_and_supports_self_opt_out() {
        use crate::gateway::store::GatewayProvider;
        use crate::settings::RelayProfile;

        let mut primary = RelayProfile::default();
        primary.id = "group-a".into();
        primary.name = "Group A".into();
        primary.protocol = RelayProtocol::Responses;
        primary.base_url = "https://relay.example/v1".into();
        primary.api_key = "sk-a".into();
        primary.model = "gpt-5".into();
        primary.model_list = "gpt-5\ngpt-5-mini".into();
        primary.compaction_model = "gpt-5-mini".into();

        let mut secondary = RelayProfile::default();
        secondary.id = "group-b".into();
        secondary.name = "Group B".into();
        secondary.protocol = RelayProtocol::ChatCompletions;
        secondary.base_url = "https://relay.example/v1".into();
        secondary.api_key = "sk-b".into();
        secondary.model = "gpt-5-mini".into();
        secondary.model_list = "gpt-5-mini\ncheap-chat".into();

        let mut gateway = GatewaySettings::default();
        gateway.providers.push(GatewayProvider::new(primary, ""));
        gateway.providers.push(GatewayProvider::new(secondary, ""));
        let mut binding = AgentBinding::default();
        binding.enabled = true;
        binding.token = "cpx-gw-test".into();
        binding.compaction_model = "group-b/cheap-chat".into();
        gateway.bindings.insert("codex".into(), binding);

        let req = json!({
            "model": "group-a/gpt-5",
            "input": [{"type": "compaction_trigger"}]
        });
        let main_plan = route::resolve_plan(&gateway, &ToolId::Codex, "group-a/gpt-5", None).unwrap();

        // 供应商专属 compaction_model 优先于全局，且不带前缀时自动绑定本供应商（不撞到 group-b 同名模型）。
        match decide(&gateway, &ToolId::Codex, &req, "/responses", &main_plan, None) {
            Decision::Use(route) => {
                assert_eq!(route.model, "group-a/gpt-5-mini");
                assert_eq!(route.plan.candidates.len(), 1);
                assert_eq!(route.plan.candidates[0].relay.id, "group-a");
            }
            other => panic!("expected Use(group-a/gpt-5-mini), got {other:?}"),
        }

        // 供应商设为 "self" 时禁用全局压缩模型改派，直接跟随主模型。
        gateway.providers[0].relay.compaction_model = "self".into();
        let main_plan_self = route::resolve_plan(&gateway, &ToolId::Codex, "group-a/gpt-5", None).unwrap();
        assert!(matches!(
            decide(&gateway, &ToolId::Codex, &req, "/responses", &main_plan_self, None),
            Decision::NotApplicable
        ));

        // 供应商留空时回落全局（group-b 是 ChatCompletions，支持跨供应商明文摘要）。
        gateway.providers[0].relay.compaction_model.clear();
        let main_plan_global = route::resolve_plan(&gateway, &ToolId::Codex, "group-a/gpt-5", None).unwrap();
        match decide(&gateway, &ToolId::Codex, &req, "/responses", &main_plan_global, None) {
            Decision::Use(route) => assert_eq!(route.model, "group-b/cheap-chat"),
            other => panic!("expected Use(group-b/cheap-chat), got {other:?}"),
        }
    }
}
