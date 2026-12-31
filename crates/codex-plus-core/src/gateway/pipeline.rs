//! 网关的候选循环：按路由计划逐个尝试上游，失败按分类换候选、冷却 Key。
//!
//! 每个候选的单次请求交给现有代理（`open_responses_proxy_request_for_relay`），
//! 协议转换、官方登录、exec 兼容都复用那边；Claude Code 遇到 Anthropic 协议的上游时
//! 直接原样转发 Anthropic 请求，不做任何转换。

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Context;
use serde_json::Value;

use crate::gateway::activity::{InFlight, RouteRecorder};
use crate::gateway::anthropic_inbound;
use crate::gateway::key_pool::{self, FailureClass, KeyLimitState, KeySlot};
use crate::gateway::quota::{DispatchGate, SubscriptionBlocked};
use crate::gateway::route::{GatewayCandidate, RoutePlan};
use crate::gateway::store::{GatewayStore, SubscriptionLimitAction};
use crate::protocol_proxy::{ForcedRelay, ProxySessionHeaders, UpstreamProxyResponse};
use crate::request_log::RequestTrace;
use crate::settings::{BackendSettings, RelayProtocol};

/// 读取失败响应体做分类时的上限。
const FAILURE_BODY_LIMIT: usize = 256 * 1024;
/// 400 invalid_json 判定允许检查的错误正文上限（与 protocol_proxy #3804 保持一致）。
const ZSTD_400_PROBE_LIMIT: usize = 64 * 1024;

/// Anthropic 上游原样转发的结果。
pub struct NativeAnthropicResponse {
    pub status_code: u16,
    pub content_type: String,
    pub is_stream: bool,
    pub retry_after: Option<String>,
    /// 为 Some 时响应体已读完（失败响应）；否则从 `response` 读。
    pub buffered_body: Option<Vec<u8>>,
    pub response: Option<reqwest::Response>,
}

pub enum GatewayUpstream {
    /// 经现有代理链路（任意上游 → 可归一化成 Responses）。
    Pipeline(UpstreamProxyResponse),
    /// Anthropic 上游原样转发。
    Native(NativeAnthropicResponse),
    /// 全部候选都在冷却或熔断，最近一个多久后恢复。
    Cooling(Duration),
}

pub struct GatewayOutcome {
    pub upstream: GatewayUpstream,
    pub trace: RequestTrace,
    /// 成功时标记「正在由该上游回答」，持有到响应转发完为止。
    pub busy: Option<InFlight>,
    /// 成功时占着的限速名额（没设上限时是空名额）：持有到响应转发完为止，drop 时释放并发名额。
    pub slot: Option<KeySlot>,
}

impl GatewayUpstream {
    fn status_code(&self) -> Option<u16> {
        match self {
            GatewayUpstream::Pipeline(response) => Some(response.status_code),
            GatewayUpstream::Native(response) => Some(response.status_code),
            GatewayUpstream::Cooling(_) => None,
        }
    }

    pub(crate) fn is_success(&self) -> bool {
        self.status_code()
            .is_some_and(|status| (200..300).contains(&status))
    }

    fn is_stream(&self) -> bool {
        match self {
            GatewayUpstream::Pipeline(response) => response.is_stream,
            GatewayUpstream::Native(response) => response.is_stream,
            GatewayUpstream::Cooling(_) => false,
        }
    }
}

/// 客户端带来的 Anthropic 原始请求，只在 Claude Code 入口存在。
pub struct AnthropicPassthrough<'a> {
    pub body: &'a Value,
    pub beta: Option<&'a str>,
}

pub struct GatewayRequest<'a> {
    /// 中间格式（Responses）请求体。
    pub responses_body: Value,
    pub anthropic: Option<AnthropicPassthrough<'a>>,
    pub user_agent: Option<&'a str>,
    pub session_headers: ProxySessionHeaders<'a>,
    pub live_request_id: Option<&'a str>,
    pub auto_retry: bool,
    pub is_stream: bool,
    /// 发给上游的 Responses 路径：`/responses`，或旧版 Codex 远程压缩的 `/responses/compact`。
    pub upstream_path: &'a str,
    /// 客户端连接：因本地限速排队时用来发现客户端已断开，不再干等。
    pub client: Option<&'a tokio::net::TcpStream>,
    /// 所有候选都因本地限速满了时最多排队多久，一般是 [`key_pool::LIMIT_QUEUE_TIMEOUT`]。
    pub queue_timeout: Duration,
}

// 候选准备、协议转换和内部重试共用一次主模型预占。只在网关实际转发的 future 内生效。
tokio::task_local! {
    static CURRENT_ATTEMPT: Arc<std::sync::Mutex<AttemptSlot>>;
}

/// 排队时只保留本次选择之前的成员标识。出队和实际发送前都用最新配置核对它们，
/// 避免固定在 API 的会话绕过排队期间收紧的订阅策略。
struct QueuedDispatch {
    store: GatewayStore,
    agent: crate::tools::ToolId,
    provider_id: String,
    preceding: Vec<(String, String)>,
}

impl QueuedDispatch {
    fn new(plan: &RoutePlan, candidate: &GatewayCandidate) -> Option<Self> {
        let store = key_pool::registered_store(&candidate.key.relay_id)?;
        let preceding = plan.dispatch_order.iter()
            .take_while(|(id, model)| id != &candidate.relay.id || model != &candidate.upstream_model)
            .cloned()
            .collect();
        Some(Self {
            store,
            agent: plan.agent.clone(),
            provider_id: candidate.relay.id.clone(),
            preceding,
        })
    }

    fn settings(&self, purpose: key_pool::RequestPurpose) -> anyhow::Result<crate::gateway::store::GatewaySettings> {
        let gateway = self.store.load().map_err(|_| SubscriptionBlocked {
            action: SubscriptionLimitAction::Stop,
            status: 503,
            message: "读取本地服务排队策略失败，已停止发送".into(),
        })?;
        let binding = gateway.active_binding(&self.agent).ok_or(DispatchBlocked)?;
        let available = |id: &str| gateway.provider(id)
            .filter(|p| p.enabled && !binding.pool_exclude.contains(&p.relay.id));
        let target = available(&self.provider_id).ok_or(DispatchBlocked)?;
        let mut gate = DispatchGate::default();
        let now = Instant::now();
        for (id, model) in &self.preceding {
            let Some(provider) = available(id) else { continue };
            if crate::official_login::member_uses_official_login_transport(&provider.relay)
                && let Err(blocked) = gate.check_member_for(&gateway, &provider.relay, model, purpose, now)
                && blocked.action == SubscriptionLimitAction::Stop
            {
                return Err(blocked.into());
            }
        }
        if !gate.permits_transport(&target.relay) {
            gate.check_for(&gateway, &target.relay, purpose)?;
        }
        Ok(gateway)
    }
}

/// 内层协议转换器的计数从每个候选的 1 开始，只有通过发送前复核的尝试才发布到日志。
struct DispatchLog {
    id: String,
    account_identity: Option<String>,
    stream: bool,
    previous_attempts: u32,
    previous_retries: u32,
    published: u32,
    published_retries: u32,
    trace: RequestTrace,
}

impl DispatchLog {
    fn publish(&mut self) {
        if self.published == self.trace.attempts {
            return;
        }
        self.published = self.trace.attempts;
        self.published_retries = self.trace.auto_retries;
        self.trace.attempt_started_at_ms = Some(crate::launcher::current_time_ms());
        crate::request_log::publish_gateway_attempt(
            &self.id, &self.trace, self.stream, self.account_identity.as_deref(),
        );
    }
}

fn stage_dispatch(id: &str, update: impl FnOnce(&mut DispatchLog)) -> bool {
    CURRENT_ATTEMPT.try_with(|slot| {
        let mut slot = slot.lock().expect("current gateway attempt lock");
        let Some(log) = slot.log.as_mut().filter(|log| log.id == id) else {
            return false;
        };
        update(log);
        true
    }).unwrap_or(false)
}

pub(crate) fn stage_running_retry(id: &str, attempts: u32, retries: u32, reasons: &[String]) -> bool {
    stage_dispatch(id, |log| {
        let attempts = log.previous_attempts.saturating_add(attempts);
        // 退避开始时，协议层会先通知可能的下次重试。取消或策略变化可能使它根本没有发出。
        if attempts <= log.published {
            return;
        }
        log.trace.attempts = attempts;
        log.trace.auto_retries = log.previous_retries.saturating_add(retries);
        log.trace.retry_reasons.truncate(log.previous_retries as usize);
        log.trace.retry_reasons.extend_from_slice(reasons);
    })
}

pub(crate) fn stage_running_route(id: &str, trace: &RequestTrace, stream: bool) -> bool {
    stage_dispatch(id, |log| {
        log.trace.relay_id.clone_from(&trace.relay_id);
        log.trace.relay_name.clone_from(&trace.relay_name);
        log.trace.upstream_model.clone_from(&trace.upstream_model);
        log.trace.wire_api.clone_from(&trace.wire_api);
        log.stream = stream;
    })
}

struct AttemptSlot {
    key: key_pool::KeyRef,
    log: Option<Box<DispatchLog>>,
    queued: Option<QueuedDispatch>,
    model: String,
    subscription: Option<Box<crate::settings::RelayProfile>>,
    policy: key_pool::DispatchPolicy,
    limits: key_pool::KeyLimits,
    slot: Option<KeySlot>,
    submitted: bool,
}

impl AttemptSlot {
    fn new(
        candidate: &GatewayCandidate,
        policy: key_pool::DispatchPolicy,
        slot: Option<KeySlot>,
    ) -> Self {
        // 正式请求总是带着预占进入，识图让出名额后仍按原限制重新申请。
        // 仅预览和计数请求不占用生成请求的名额。
        let limits = if slot.is_some() {
            policy.limits(&candidate.key, candidate.limits)
        } else {
            Default::default()
        };
        Self {
            key: candidate.key.clone(),
            log: None,
            queued: None,
            model: candidate.upstream_model.clone(),
            subscription: crate::official_login::member_uses_official_login_transport(&candidate.relay)
                .then(|| Box::new(candidate.relay.clone())),
            policy,
            limits,
            slot,
            submitted: false,
        }
    }

    fn cancel(&mut self) {
        if let Some(slot) = self.slot.take() {
            slot.cancel();
        }
    }

    fn check(&self) -> anyhow::Result<()> {
        // 准备登录凭据或兼容重试期间可能发生了策略变化。读配置也会同步最新的凭据代次。
        let queued = self.queued.as_ref().map(|scope| scope.settings(self.key.purpose)).transpose()?;
        if let Some(relay) = &self.subscription {
            let gateway = match queued {
                Some(gateway) => gateway,
                None => key_pool::registered_store(&self.key.relay_id).unwrap_or_default()
                    .load().map_err(|_| SubscriptionBlocked {
                        action: SubscriptionLimitAction::Stop,
                        status: 503,
                        message: "读取本地服务额度策略失败，已停止发送".to_string(),
                    })?,
            };
            super::quota::dispatch_decision_for(&gateway, relay, self.key.purpose)?;
        }
        if let Some(reason) = self.policy.blocked(&self.key, &self.model, Instant::now()) {
            if reason == "credential_quota" {
                return Err(LocalRateLimited::credential_quota().into());
            }
            return Err(DispatchBlocked.into());
        }
        Ok(())
    }

    fn before_send(&mut self) -> anyhow::Result<()> {
        self.check()?;
        if self.slot.is_none() && !self.limits.is_unlimited() {
            // 同一把 Key 刚刚用于识图。主模型要独立计费，不能占用识图的 RPM 或突破并发上限。
            let slot = key_pool::try_acquire_for(
                &self.key,
                &self.model,
                self.limits,
                self.policy,
                Instant::now(),
            )
            .map_err(|error| match error {
                key_pool::AcquireError::Blocked => anyhow::Error::new(DispatchBlocked),
                key_pool::AcquireError::Full => anyhow::Error::new(LocalRateLimited {
                    message: "Codex++ 本地限速：识图后共享 Key 已达到请求上限，请稍后重试".into(),
                }),
            })?;
            self.slot = Some(slot);
        }
        // WS 握手只是准备，提交 response.create 后才真正计费。
        self.submitted = !crate::responses_websocket::active();
        if let Some(log) = self.log.as_mut() {
            log.publish();
        }
        Ok(())
    }
}

impl Drop for AttemptSlot {
    fn drop(&mut self) {
        if !self.submitted {
            self.cancel();
        }
    }
}

#[derive(Debug)]
pub(crate) struct DispatchBlocked;

impl std::fmt::Display for DispatchBlocked {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("上游 Key 已被停用、替换或进入冷却，已停止发送")
    }
}

impl std::error::Error for DispatchBlocked {}

/// 在实际发送 HTTP 或进行 WS 握手之前检查，覆盖协议兼容重发和网络层重试。
pub(crate) fn before_upstream_send() -> anyhow::Result<()> {
    CURRENT_ATTEMPT
        .try_with(|slot| slot.lock().expect("current gateway attempt lock").before_send())
        .unwrap_or(Ok(()))
}

struct AttemptTask<T>(Option<tokio::task::JoinHandle<T>>);

impl<T> Drop for AttemptTask<T> {
    fn drop(&mut self) {
        if let Some(handle) = &self.0 {
            handle.abort();
        }
    }
}

/// 在保留当前候选上下文的独立任务中运行协议代理，避免深层网关调用链压穿 debug 栈。
pub(crate) async fn spawn_with_current_attempt<F, T>(future: F) -> Result<T, tokio::task::JoinError>
where
    F: std::future::Future<Output = T> + Send + 'static,
    T: Send + 'static,
{
    let attempt = CURRENT_ATTEMPT.try_with(Arc::clone).ok();
    let websocket_context = crate::responses_websocket::REQUEST
        .try_with(Clone::clone)
        .ok();
    let replaced_segments = crate::extension_gateway::current_replaced_segments();
    let handle = tokio::spawn(async move {
        let run = async move {
            match attempt {
                Some(attempt) => CURRENT_ATTEMPT.scope(attempt, future).await,
                None => future.await,
            }
        };
        let run = async move {
            match replaced_segments {
                Some(segments) => crate::extension_gateway::with_replaced_segments_owned(segments, run).await,
                None => run.await,
            }
        };
        match websocket_context {
            Some(context) => crate::responses_websocket::REQUEST.scope(context, run).await,
            None => run.await,
        }
    });
    let mut task = AttemptTask(Some(handle));
    task.0.as_mut().expect("attempt task missing").await
}

pub(super) fn check_upstream_dispatch() -> anyhow::Result<()> {
    CURRENT_ATTEMPT
        .try_with(|slot| slot.lock().expect("current gateway attempt lock").check())
        .unwrap_or(Ok(()))
}

pub(crate) fn upstream_blocked() -> bool {
    check_upstream_dispatch().is_err()
}

/// 生图的首次请求和参数兼容重试共用一次预占，未提交时随作用域退出退回名额。
pub(super) async fn with_dispatch<T>(
    candidate: &GatewayCandidate,
    policy: key_pool::DispatchPolicy,
    slot: Option<KeySlot>,
    request: impl std::future::Future<Output = T>,
) -> T {
    let attempt = AttemptSlot::new(candidate, policy, slot);
    CURRENT_ATTEMPT
        .scope(Arc::new(std::sync::Mutex::new(attempt)), request)
        .await
}

/// 自动发出的预览请求也可能在准备、重连期间遇到换 Key、停用或冷却。
pub(super) async fn with_preview_dispatch<T>(
    candidate: &GatewayCandidate,
    policy: key_pool::DispatchPolicy,
    request: impl std::future::Future<Output = T>,
) -> T {
    with_dispatch(candidate, policy, None, request).await
}

/// 主模型和视觉模型复用一把受限 Key 时，先让出还没有发出的主请求名额。
pub(crate) fn yield_slot_for_vision(key: &key_pool::KeyRef) {
    let _ = CURRENT_ATTEMPT.try_with(|slot| {
        let mut attempt = slot.lock().expect("current gateway attempt lock");
        if !attempt.submitted
            && !attempt.limits.is_unlimited()
            && attempt.key.relay_id == key.relay_id
            && attempt.key.fingerprint == key.fingerprint
        {
            attempt.cancel();
        }
    });
}

/// 依次尝试路由计划里的候选，并把路由过程记到路由动态里。
pub fn open<'a>(
    settings: &'a BackendSettings,
    plan: &'a RoutePlan,
    request: GatewayRequest<'a>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<GatewayOutcome>> + Send + 'a>> {
    open_with_cache_session(settings, plan, request, None)
}

/// 缓存路由标识只给普通 Responses 上游，不能作为客户端身份传给其他候选。
pub(super) fn open_with_cache_session<'a>(
    settings: &'a BackendSettings,
    plan: &'a RoutePlan,
    request: GatewayRequest<'a>,
    cache_session: Option<&'a str>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<GatewayOutcome>> + Send + 'a>> {
    Box::pin(open_with_cache_session_inner(
        settings,
        plan,
        request,
        cache_session,
    ))
}

async fn open_with_cache_session_inner(
    settings: &BackendSettings,
    plan: &RoutePlan,
    request: GatewayRequest<'_>,
    cache_session: Option<&str>,
) -> anyhow::Result<GatewayOutcome> {
    open_with_gate(settings, plan, request, cache_session, &mut DispatchGate::default()).await
}

/// 专用压缩模型的调用者也要看到本次遇到的订阅限制，包括带原始上游响应返回的失败。
pub(super) fn open_with_gate<'a>(
    settings: &'a BackendSettings,
    plan: &'a RoutePlan,
    request: GatewayRequest<'a>,
    cache_session: Option<&'a str>,
    dispatch_gate: &'a mut DispatchGate,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<GatewayOutcome>> + Send + 'a>> {
    Box::pin(open_with_gate_inner(
        settings,
        plan,
        request,
        cache_session,
        dispatch_gate,
    ))
}

async fn open_with_gate_inner(
    settings: &BackendSettings,
    plan: &RoutePlan,
    request: GatewayRequest<'_>,
    cache_session: Option<&str>,
    dispatch_gate: &mut DispatchGate,
) -> anyhow::Result<GatewayOutcome> {
    if let Some(id) = request.live_request_id {
        crate::request_log::update_running_context(id, &request.responses_body);
    }
    let live_request_id = request.live_request_id;
    let mut recorder = RouteRecorder::new(plan, live_request_id);
    let mut result = match cancellable(
        request.live_request_id,
        request.client,
        Box::pin(open_candidates(settings, plan, request, &mut recorder, cache_session, dispatch_gate)),
    ).await {
        Ok(result) => result,
        Err(cancelled) => Err(cancelled.into()),
    };
    if let Ok(outcome) = &mut result
        && let GatewayUpstream::Pipeline(response) = &mut outcome.upstream
        && let Some(ready) = response.websocket.as_mut()
    {
        ready.recorder = Some(recorder);
        ready.busy = outcome.busy.take();
        return result;
    }
    if let Some(id) = live_request_id {
        let Some(immediate) = crate::request_log::defer_running_route(id, recorder) else {
            return result;
        };
        recorder = immediate;
    }
    let answered = result
        .as_ref()
        .is_ok_and(|outcome| outcome.upstream.is_success());
    recorder.finish(answered);
    result
}

async fn open_candidates(
    settings: &BackendSettings,
    plan: &RoutePlan,
    mut request: GatewayRequest<'_>,
    recorder: &mut RouteRecorder,
    cache_session: Option<&str>,
    dispatch_gate: &mut DispatchGate,
) -> anyhow::Result<GatewayOutcome> {
    let mut trace = RequestTrace {
        model: plan.source_model.clone(),
        ..RequestTrace::default()
    };
    let conversation_seed = conversation_seed(&request);
    let mut pending = fit_first(&plan.candidates, estimate_tokens(&request));
    // 拓展网关中间件的 route 段：按拓展给的顺序重排 / 筛选候选（供应商 + Key）；gateway.replaces 关掉
    // builtin:gateway-failover 时只试第一个，失败直接回错误，不再换下一个。
    if pending.len() > 1 {
        let ids: Vec<String> = pending.iter().enumerate().map(|(index, candidate)| format!("{}#{index}", candidate.relay.id)).collect();
        let described: Vec<Value> = pending
            .iter()
            .zip(&ids)
            .map(|(candidate, id)| serde_json::json!({
                "id": id,
                "provider": candidate.relay.id,
                "name": candidate.relay.name,
                "model": candidate.upstream_model,
            }))
            .collect();
        let context = serde_json::json!({ "model": plan.source_model, "agent": format!("{:?}", plan.agent) });
        if let Some(order) = crate::extension_gateway::route_order(&described, context).await {
            pending = order
                .iter()
                .filter_map(|id| ids.iter().position(|item| item == id).map(|index| pending[index]))
                .collect();
        }
    }
    if crate::extension_gateway::builtin_replaced("builtin:gateway-failover") {
        pending.truncate(1);
    }
    recorder.candidates(&pending);
    if plan.candidates.is_empty() {
        if plan.cooling.is_none() {
            anyhow::bail!("本地服务没有可用的上游：请检查绑定的供应商或模型组是否配置了地址和 Key");
        }
        // 所有 Key 都在冷却（#2802）：最早的那个很快恢复时等它一等再试，不马上回本地 429——
        // Codex 自己的重试几秒内就用完了，冷却稍长一点就会整轮失败，而直连时这几秒后上游多半已恢复。
        match wait_for_cooling_key(plan, &request).await? {
            CoolingWait::Ready(ready) => {
                pending = vec![ready];
                recorder.candidates(&pending);
            }
            CoolingWait::Waiting(first, wait) => {
                recorder.cooling(wait.as_millis() as u64);
                // 请求没发出去（attempts 仍为 0），但请求日志要能看出本来要发给哪家、哪个模型（#3229）：
                // 记最早恢复的那个冷却中的候选，也就是本地 429 里「约 N 秒后恢复」说的那个。
                if let Some(first) = first {
                    trace.relay_id = first.relay.id.clone();
                    trace.relay_name = first.relay.name.clone();
                    trace.upstream_model = first.upstream_model.clone();
                }
                return Ok(GatewayOutcome {
                    upstream: GatewayUpstream::Cooling(wait),
                    trace,
                    busy: None,
                    slot: None,
                });
            }
        }
    }
    let mut last_error: Option<anyhow::Error> = None;
    // 后续候选可能在等待响应时被停用或删除。保留最后一份实际答复，连同原始响应头和对应的轨迹。
    let mut last_response = None;
    // 主动限速：第一次因为候选都满了而排队的时刻，和累计排了多久。
    let mut queue_started: Option<Instant> = None;
    let mut queued = Duration::ZERO;
    let mut pending_was_deferred = false;
    loop {
        // 先登记「有名额释放」的通知再检查名额，检查和等待之间的释放不会漏掉。
        let released = key_pool::limit_released();
        tokio::pin!(released);
        released.as_mut().enable();
        // 这一轮因限速满了跳过的候选（按原顺序）：不算失败、不冷却，都试完了再排队等它们。
        let mut deferred: Vec<&GatewayCandidate> = Vec::new();
        for (index, &candidate) in pending.iter().enumerate() {
            let queued_scope = if queue_started.is_some() || plan.candidates.is_empty() {
                QueuedDispatch::new(plan, candidate)
            } else {
                None
            };
            let gateway = if let Some(scope) = &queued_scope {
                match scope.settings(candidate.key.purpose) {
                    Ok(gateway) => gateway,
                    Err(error) => {
                        if let Some(blocked) = error.downcast_ref::<SubscriptionBlocked>()
                            && !dispatch_gate.allow_fallback(blocked.action)
                        {
                            return Err(error);
                        }
                        last_error = Some(error);
                        continue;
                    }
                }
            } else if crate::official_login::member_uses_official_login_transport(&candidate.relay) {
                key_pool::registered_store(&candidate.key.relay_id).unwrap_or_default()
                    .load()
                    .map_err(|_| SubscriptionBlocked {
                        action: SubscriptionLimitAction::Stop,
                        status: 503,
                        message: "读取本地服务额度策略失败，已停止发送".into(),
                    })?
            } else {
                crate::gateway::store::GatewaySettings::default()
            };
            if let Err(blocked) = dispatch_gate.check_for(&gateway, &candidate.relay, candidate.key.purpose) {
                match &blocked.action {
                    &crate::gateway::store::SubscriptionLimitAction::ApiFallback
                    | &crate::gateway::store::SubscriptionLimitAction::NextPermitted => {
                        last_error = Some(blocked.into());
                        continue;
                    }
                    &crate::gateway::store::SubscriptionLimitAction::Stop => {
                        return Err(blocked.into());
                    }
                }
            }
            let slot = match key_pool::try_acquire_for(
                &candidate.key,
                &candidate.upstream_model,
                candidate.limits,
                plan.dispatch_policy,
                Instant::now(),
            ) {
                Ok(slot) => slot,
                Err(key_pool::AcquireError::Blocked) => {
                    if plan.dispatch_policy.blocked(&candidate.key, &candidate.upstream_model, Instant::now())
                        == Some("credential_quota")
                    {
                        last_error = Some(LocalRateLimited::credential_quota().into());
                    }
                    continue;
                }
                Err(key_pool::AcquireError::Full) => {
                    deferred.push(candidate);
                    continue;
                }
            };
            let mut slot = AttemptSlot::new(candidate, plan.dispatch_policy, Some(slot));
            slot.queued = queued_scope;
            let has_more = pending[index + 1..]
                .iter()
                .chain(&deferred)
                .any(|next| dispatch_gate.permits_transport(&next.relay) && plan.dispatch_policy.blocked(
                    &next.key, &next.upstream_model, Instant::now(),
                ).is_none());
            // 账号类供应商（如 Copilot）在请求前换好短期 token。
            let prepared = match crate::gateway::accounts::prepare_relay(&candidate.relay).await {
                Ok(relay) => GatewayCandidate {
                    relay,
                    ..candidate.clone()
                },
                Err(error) => {
                    // 请求没发出去：名额（连同 RPM 的这一次）退回。
                    slot.cancel();
                    recorder.step(candidate, "transport", Some("auth_invalid"), None);
                    crate::gateway::speed::record_failure(
                        &candidate.relay.id,
                        &candidate.upstream_model,
                    );
                    log_attempt_failure(candidate, None, Some(&error), has_more);
                    last_error = Some(error);
                    continue;
                }
            };
            // OpenCode Go / Zen：按模型换成它所在的协议和地址，带上会话头。
            let mut prepared = prepared;
            if let Err(reason) = crate::gateway::opencode::prepare(
                &mut prepared.relay,
                &prepared.upstream_model,
                conversation_seed.as_deref(),
            ) {
                slot.cancel();
                let error = anyhow::anyhow!(reason);
                recorder.step(candidate, "transport", Some("unsupported_model"), None);
                log_attempt_failure(candidate, None, Some(&error), has_more);
                last_error = Some(error);
                continue;
            }
            // 此时已完成故障转移、Key 选择和按模型切换协议。只改本次转发的副本。
            prepared.relay.local_compaction_prompt_at_end &= plan.agent == crate::tools::ToolId::Codex
                && prepared.relay.relay_mode == crate::settings::RelayMode::PureApi
                && prepared.relay.protocol == RelayProtocol::Responses
                && !prepared.relay.uses_no_auth()
                && !prepared.relay.api_key.trim().is_empty()
                && crate::gateway::accounts::relay_account_kind(&prepared.relay).is_none()
                && !crate::official_login::member_uses_official_login_transport(&prepared.relay)
                && !crate::extension_gateway::builtin_replaced("builtin:auth-headers");
            let candidate = &prepared;
            let busy = recorder.begin(candidate);
            let started = Instant::now();
            // 记下这次上游请求真正发出的时刻：请求日志据此把「转发前耗时」与上游真实首字分开统计（#3267）。
            trace.attempt_started_at_ms = Some(crate::launcher::current_time_ms());
            // 原生直通直接处理 messages 内的图片，保留 stop_sequences 等 Anthropic 专有字段。
            // 拓展接管鉴权时仍需走协议代理的 upstream 段。
            let is_native = request.anthropic.is_some()
                && candidate.relay.protocol == RelayProtocol::AnthropicMessages
                && !crate::extension_gateway::builtin_replaced("builtin:auth-headers");
            // 最后一个候选（!has_more）：走 Responses 管道时直接接管 responses_body，走原生 Anthropic 时释放它，
            // 不再为单候选额外克隆整棵几十 MiB 的 JSON 树（#3362）。
            let owned_responses_body = if !has_more {
                let taken = request.responses_body.take();
                (!is_native).then_some(taken)
            } else {
                None
            };
            let native = is_native.then(|| request.anthropic.as_ref().expect("checked above"));
            trace.relay_id = candidate.relay.id.clone();
            trace.relay_name = candidate.relay.name.clone();
            trace.upstream_model = candidate.upstream_model.clone();
            if is_native {
                trace.wire_api = "AnthropicMessages".to_string();
            }
            let previous_attempts = trace.attempts;
            let previous_retries = trace.auto_retries;
            trace.attempts += 1;
            if let Some(id) = request.live_request_id {
                slot.log = Some(Box::new(DispatchLog {
                    id: id.to_owned(),
                    account_identity: super::credentials::account_fingerprint(&candidate.relay),
                    stream: request.is_stream,
                    previous_attempts,
                    previous_retries,
                    published: previous_attempts,
                    published_retries: previous_retries,
                    trace: trace.clone(),
                }));
            }
            let (attempt, mut slot) = {
                let attempt = Arc::new(std::sync::Mutex::new(slot));
                let mut running = Box::pin(CURRENT_ATTEMPT.scope(attempt, async {
                    match native {
                        Some(passthrough) => {
                            attempt_native(settings, candidate, passthrough, &request).await
                        }
                        None => {
                            Box::pin(attempt_pipeline(
                                settings,
                                candidate,
                                &request,
                                owned_responses_body,
                                has_more,
                                cache_session,
                            ))
                            .await
                        }
                    }
                }));
                let attempt_result = running.as_mut().await;
                let attempt_context = running
                    .as_mut()
                    .take_value()
                    .expect("gateway attempt");
                let slot = match Arc::try_unwrap(attempt_context) {
                    Ok(attempt) => attempt.into_inner().expect("gateway attempt lock"),
                    Err(_) => panic!("gateway attempt still in use"),
                };
                (attempt_result, slot)
            };
            if let Some(log) = slot.log.as_ref() {
                trace.attempts = log.published;
                trace.auto_retries = log.published_retries;
                trace.attempt_started_at_ms = log.trace.attempt_started_at_ms;
                trace.wire_api.clone_from(&log.trace.wire_api);
                trace.retry_reasons.clone_from(&log.trace.retry_reasons);
                trace.retry_reasons.truncate(log.published_retries as usize);
            }
            let failure = match attempt {
                Ok(Attempt::Success(mut upstream)) => {
                    // 限速临时顶替不改原会话粘性；WS 将同一规则保留到响应终态。
                    let same_relay_skipped = deferred
                        .iter()
                        .any(|skipped| skipped.relay.id == candidate.relay.id);
                    let conversation = if same_relay_skipped {
                        None
                    } else {
                        plan.conversation.as_deref()
                    };
                    if let GatewayUpstream::Pipeline(response) = &mut upstream
                        && let Some(ready) = response.websocket.as_mut()
                    {
                        // WS 握手只是准备成功；收到生成终态后才记 Key 成功与路由粘性。
                        ready.gateway = Some(crate::responses_websocket::GatewayResponse {
                            plan: plan.clone(),
                            candidate: candidate.clone(),
                            key_conversation: conversation.map(str::to_string),
                            remember_route: deferred.is_empty(),
                        });
                        if candidate.key.purpose == key_pool::RequestPurpose::General {
                            observe_quota_headers(&candidate.relay, &ready.headers);
                        }
                        return Ok(GatewayOutcome {
                            upstream,
                            trace,
                            busy: Some(busy),
                            slot: slot.slot.take(),
                        });
                    }
                    recorder.step(candidate, "answered", None, upstream.status_code());
                    // 排在它前面的候选因为限速满了被跳过：这次只是临时顶替，不改会话固定
                    // （同一家的 Key 粘性、模型组记住的成员都保持原样）。
                    // 200 只说明连上了，带收尾回调的流在终态确定后才结算健康。
                    let current = if upstream.is_stream()
                        && let Some(id) = request.live_request_id.filter(|id| !id.trim().is_empty())
                    {
                        watch_stream(id, plan, candidate, conversation, deferred.is_empty(), started);
                        true
                    } else {
                        let current = key_pool::record_success_since(
                            &candidate.key, &candidate.upstream_model, conversation, started,
                        );
                        if current {
                            crate::gateway::speed::record(
                                &candidate.relay.id, &candidate.upstream_model, started.elapsed(),
                            );
                        }
                        current
                    };
                    if current && deferred.is_empty() {
                        crate::gateway::route::remember_answer(plan, candidate);
                    }
                    if candidate.key.purpose == key_pool::RequestPurpose::General {
                        observe_quota(&candidate.relay, &upstream);
                    }
                    if let GatewayUpstream::Pipeline(response) = &upstream
                        && let Some(inner) = &response.request_trace
                    {
                        if inner.upstream_model_bound && super::copilot_auto::is_alias(&trace.upstream_model)
                            && crate::gateway::accounts::relay_account_kind(&candidate.relay).as_deref() == Some("copilot")
                        {
                            trace.upstream_model.clone_from(&inner.upstream_model);
                        }
                        trace.wire_api = inner.wire_api.clone();
                        trace.first_output_at_ms = inner.first_output_at_ms;
                        trace.attempts = trace.attempts.max(previous_attempts.saturating_add(inner.attempts));
                        trace.auto_retries = trace.auto_retries.max(previous_retries.saturating_add(inner.auto_retries));
                        trace.retry_reasons.truncate(previous_retries as usize);
                        trace.retry_reasons.extend_from_slice(&inner.retry_reasons);
                        trace.attempt_details = inner.attempt_details.clone();
                    }
                    if queue_started.is_some() {
                        // 请求日志的重试 / 备注栏标出「限速排队 Xs」。
                        let reason = queue_reason(queued);
                        trace.retry_reasons.push(reason.clone());
                        if let GatewayUpstream::Pipeline(response) = &mut upstream
                            && let Some(inner) = response.request_trace.as_mut()
                        {
                            inner.retry_reasons.push(reason);
                        }
                    }
                    return Ok(GatewayOutcome {
                        upstream,
                        trace,
                        busy: Some(busy),
                        slot: slot.slot.take(),
                    });
                }
                Ok(Attempt::Failed { upstream, class }) => {
                    recorder.step(
                        candidate,
                        "failed",
                        Some(class.label()),
                        upstream.status_code(),
                    );
                    let mut failover = record_candidate_failure(
                        candidate,
                        &class,
                        plan.disable_on_auth_error,
                    );
                    if matches!(class, FailureClass::QuotaExhausted { .. }) {
                        failover &= dispatch_gate.after_exhaustion(&gateway, &candidate.relay);
                    }
                    // 失败也算「试过了」：速度优先的组不再把它当没测过的排第一。
                    crate::gateway::speed::record_failure(
                        &candidate.relay.id,
                        &candidate.upstream_model,
                    );
                    log_attempt_failure(candidate, Some(&class), None, has_more && failover);
                    if !failover || !has_more {
                        return Ok(GatewayOutcome {
                            upstream,
                            trace,
                            busy: None,
                            slot: None,
                        });
                    }
                    last_response = Some(Box::new(GatewayOutcome {
                        upstream,
                        trace: trace.clone(),
                        busy: None,
                        slot: None,
                    }));
                    None
                }
                Err(AttemptError::Fatal(error)) => return Err(error),
                Err(AttemptError::Transport(error)) if error.is::<DispatchBlocked>()
                    || error.is::<SubscriptionBlocked>() || error.is::<LocalRateLimited>() => {
                    // 准备或重试期间凭据发生变化，不能记作供应商故障。
                    if !slot.submitted && slot.log.is_none() {
                        trace.attempts = trace.attempts.saturating_sub(1);
                    }
                    if let Some(blocked) = error.downcast_ref::<SubscriptionBlocked>()
                        && !dispatch_gate.allow_fallback(blocked.action)
                    {
                        return Err(error);
                    }
                    if !has_more {
                        return last_response.map(|outcome| *outcome).ok_or(error);
                    }
                    Some(error)
                }
                Err(AttemptError::Transport(error)) => {
                    recorder.step(candidate, "transport", Some("server_error"), None);
                    record_key_failure(
                        &candidate.key,
                        &candidate.upstream_model,
                        &FailureClass::ServerError,
                        plan.disable_on_auth_error,
                    );
                    crate::gateway::speed::record_failure(
                        &candidate.relay.id,
                        &candidate.upstream_model,
                    );
                    log_attempt_failure(candidate, None, Some(&error), has_more);
                    // 最后一个可用候选已经接管了请求体，不能因其它 Key 此刻重新启用而转发空体。
                    if !has_more {
                        return Err(error);
                    }
                    Some(error)
                }
            };
            // 失败的响应体已经读完：并发名额马上还回去。
            drop(slot);
            drop(busy);
            if let Some(error) = failure {
                last_error = Some(error);
            }
        }
        let had_deferred = !deferred.is_empty();
        deferred.retain(|candidate| {
            if !dispatch_gate.permits_transport(&candidate.relay) {
                return false;
            }
            let blocked = plan.dispatch_policy.blocked(
                &candidate.key, &candidate.upstream_model, Instant::now(),
            );
            if blocked == Some("credential_quota") {
                last_error = Some(LocalRateLimited::credential_quota().into());
            }
            blocked.is_none()
        });
        if deferred.is_empty() {
            if !pending_was_deferred && !had_deferred && last_error.is_none() && !pending.is_empty() {
                let cooling: Vec<&GatewayCandidate> = pending
                    .iter()
                    .copied()
                    .filter(|candidate| {
                        plan.dispatch_policy.blocked(
                            &candidate.key,
                            &candidate.upstream_model,
                            Instant::now(),
                        ) == Some("cooling")
                    })
                    .collect();
                // 路由计划生成后，候选仍可能在进入发送循环前被另一笔请求冷却。
                // 这时和「计划阶段就已冷却」使用相同的等待策略，不能把空的
                // last_error 误报成没有可用上游的 502。
                if cooling.len() == pending.len() {
                    match wait_for_pending_cooling_key(&cooling, plan.dispatch_policy, &request).await? {
                        PendingCoolingWait::Ready(index) => {
                            pending = vec![pending[index]];
                            recorder.candidates(&pending);
                            continue;
                        }
                        PendingCoolingWait::Waiting(index, wait) => {
                            recorder.cooling(wait.as_millis() as u64);
                            let first = pending[index];
                            trace.relay_id = first.relay.id.clone();
                            trace.relay_name = first.relay.name.clone();
                            trace.upstream_model = first.upstream_model.clone();
                            return Ok(GatewayOutcome {
                                upstream: GatewayUpstream::Cooling(wait),
                                trace,
                                busy: None,
                                slot: None,
                            });
                        }
                    }
                }
            }
            break;
        }
        // 剩下的候选都因为限速满了：排队等最早空出来的名额，有上限。
        let now = Instant::now();
        let deadline = *queue_started.get_or_insert(now) + request.queue_timeout;
        if now >= deadline {
            return Err(LocalRateLimited::new(&deferred, request.queue_timeout, plan.dispatch_policy).into());
        }
        let retry_in = deferred
            .iter()
            .filter_map(|candidate| {
                let limits = plan.dispatch_policy.limits(&candidate.key, candidate.limits);
                match key_pool::limit_state(&candidate.key, limits, now) {
                    KeyLimitState::Free => Some(Duration::ZERO),
                    KeyLimitState::Full { retry_in } => retry_in,
                }
            })
            .min();
        let remaining = deadline - now;
        let sleep = retry_in.map_or(remaining, |retry_in| retry_in.min(remaining));
        if let Some(id) = request.live_request_id {
            crate::request_log::update_running_phase(id, "waiting");
        }
        tokio::select! {
            _ = &mut released => {}
            _ = tokio::time::sleep(sleep) => {}
            _ = client_gone(request.client) => {
                anyhow::bail!("客户端已断开，放弃等待 Codex++ 本地限速的名额");
            }
            _ = crate::request_log::wait_cancelled(request.live_request_id) => {
                anyhow::bail!("请求已在请求日志中手动取消");
            }
        }
        queued += now.elapsed();
        pending = deferred;
        pending_was_deferred = true;
    }
    if let Some(outcome) = last_response {
        return Ok(*outcome);
    }
    Err(last_error.unwrap_or_else(|| anyhow::anyhow!("本地服务没有可用的上游，请检查供应商和 Key 的启用状态")))
}

/// 把候选失败记入 Key 池；若是官方订阅账号的额度耗尽，同时即时更新订阅额度缓存。
pub(crate) fn record_candidate_failure(
    candidate: &GatewayCandidate,
    class: &FailureClass,
    disable_on_auth_error: bool,
) -> bool {
    if matches!(class, FailureClass::AuthInvalid) {
        return key_pool::record_failure_for_login(
            &candidate.key,
            &candidate.upstream_model,
            class,
            disable_on_auth_error,
            Instant::now(),
            Some(&candidate.relay.auth_contents),
        );
    }
    let failover = record_key_failure(
        &candidate.key,
        &candidate.upstream_model,
        class,
        disable_on_auth_error,
    );
    if let FailureClass::QuotaExhausted { reset_after } = class
        && candidate.key.purpose == key_pool::RequestPurpose::General
        && !crate::extension_gateway::builtin_replaced("builtin:key-cooldown")
    {
        crate::gateway::quota::record_official_limit_reached(&candidate.relay, *reset_after);
    }
    failover
}

/// 把一次失败记进 Key 池，返回要不要换下一个候选。`upstream_model` 是这次发给上游的模型：
/// 429 只冷却这个模型（#3229）。
///
/// 拓展用 `gateway.replaces` 关掉 `builtin:key-cooldown` 时 429 / 额度耗尽不再让 Key 冷却，
/// 关掉 `builtin:key-breaker` 时 5xx / 连接失败不再计入供应商熔断；换不换下一个候选照旧按分类定，
/// 要不要避开这个 Key / 供应商由拓展在 route 段自己决定。
pub(crate) fn record_key_failure(
    key: &key_pool::KeyRef,
    upstream_model: &str,
    class: &FailureClass,
    disable_on_auth_error: bool,
) -> bool {
    let replaced = match class {
        FailureClass::RateLimited { .. } | FailureClass::QuotaExhausted { .. } => {
            crate::extension_gateway::builtin_replaced("builtin:key-cooldown")
        }
        FailureClass::ServerError => crate::extension_gateway::builtin_replaced("builtin:key-breaker"),
        _ => false,
    };
    if replaced {
        return class.should_failover();
    }
    key_pool::record_failure_with_policy(
        key,
        upstream_model,
        class,
        disable_on_auth_error,
        Instant::now(),
    )
}

/// 正在转发、尚未结算的流。WS 路径在收到生成终态时自己记账。
struct StreamWatch {
    relay_id: String,
    key: key_pool::KeyRef,
    upstream_model: String,
    disable_on_auth_error: bool,
    key_conversation: Option<String>,
    group: Option<(String, String)>,
    agent: crate::tools::ToolId,
    persistent_sticky: bool,
    started: Instant,
    header_latency: Duration,
}

/// 同时在转发的流不会很多；没有收尾（静默日志、进程内测试）的条目过一小时清掉。
const STREAM_WATCH_TTL: Duration = Duration::from_secs(60 * 60);

fn stream_watches() -> &'static std::sync::Mutex<std::collections::HashMap<String, StreamWatch>> {
    static WATCHES: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<String, StreamWatch>>,
    > = std::sync::OnceLock::new();
    WATCHES.get_or_init(Default::default)
}

pub(super) fn watch_stream(
    live_request_id: &str,
    plan: &RoutePlan,
    candidate: &GatewayCandidate,
    key_conversation: Option<&str>,
    remembered_route: bool,
    started: Instant,
) {
    let id = live_request_id.trim();
    if id.is_empty() {
        return;
    }
    let group = remembered_route
        .then(|| plan.group_id.clone().zip(plan.conversation.clone()))
        .flatten();
    let now = Instant::now();
    let mut watches = stream_watches()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    watches.retain(|_, watch| now.duration_since(watch.started) < STREAM_WATCH_TTL);
    watches.insert(
        id.to_string(),
        StreamWatch {
            relay_id: candidate.relay.id.clone(),
            key: candidate.key.clone(),
            upstream_model: candidate.upstream_model.clone(),
            disable_on_auth_error: plan.disable_on_auth_error,
            key_conversation: key_conversation.map(str::to_string),
            group,
            started,
            header_latency: now.saturating_duration_since(started),
            agent: plan.agent.clone(),
            persistent_sticky: plan.persistent_sticky,
        },
    );
}

/// 请求日志里的流结果是不是「上游半途断流」：没有完成事件、读流出错、空闲超时。
///
/// 上游自己在流里给出的终态（错误事件、incomplete）和本地取消不算：那不是这条线路坏了。
pub(crate) fn stream_cut_off(outcome: &str) -> bool {
    let outcome = outcome.trim();
    if outcome.is_empty()
        || matches!(
            outcome,
            "ok" | "failed" | "incomplete" | "exec stream failed" | "上游返回了流式错误事件"
        )
        || outcome.contains("取消")
        || outcome.contains("客户端")
    {
        return false;
    }
    let lower = outcome.to_ascii_lowercase();
    outcome == "上游缺少完成事件"
        || outcome.contains("完成事件前结束")
        || outcome.contains("message_stop 之前结束")
        || outcome.starts_with("上游响应流空闲超时")
        || lower.contains("error decoding response body")
        || lower.contains("error reading a body")
        || lower.contains("body error")
        || lower.contains("connection reset")
        || lower.contains("connection closed")
        || lower.contains("unexpected eof")
        || lower.contains("forcibly closed")
        || lower.contains("close_notify")
        || lower.contains("broken pipe")
        || lower.contains("connection error")
}

/// 只在收尾时结算一次。正常结束清除旧故障，断流计入熔断；客户端取消不改变健康。
pub(crate) fn settle_stream(live_request_id: &str, success: bool, stream_outcome: Option<&str>) {
    let Some(watch) = stream_watches()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .remove(live_request_id.trim())
    else {
        return;
    };
    if success {
        if key_pool::record_success_since(
            &watch.key, &watch.upstream_model, watch.key_conversation.as_deref(), watch.started,
        ) {
            crate::gateway::speed::record(&watch.relay_id, &watch.upstream_model, watch.header_latency);
        }
        return;
    }
    if !stream_outcome.is_some_and(stream_cut_off) {
        return;
    }
    record_key_failure(
        &watch.key,
        &watch.upstream_model,
        &FailureClass::ServerError,
        watch.disable_on_auth_error,
    );
    crate::gateway::speed::record_failure(&watch.relay_id, &watch.upstream_model);
    if watch.key.purpose == key_pool::RequestPurpose::General && let Some(conversation) = watch.key_conversation.as_deref() {
        key_pool::unpin_conversation(&watch.key, conversation);
    }
    if let Some((group, conversation)) = &watch.group {
        if watch.persistent_sticky {
            crate::gateway::route::sticky_store::forget(
                &watch.agent,
                group,
                conversation,
                &watch.relay_id,
                &watch.upstream_model,
            );
        } else {
            crate::gateway::route::forget_answer(
                &watch.agent,
                group,
                conversation,
                &watch.relay_id,
                &watch.upstream_model,
            );
        }
    }
    let _ = crate::diagnostic_log::append_diagnostic_log(
        "gateway.stream_cut_off",
        serde_json::json!({
            "relayId": watch.relay_id,
            "upstreamModel": watch.upstream_model,
            "outcome": stream_outcome,
        }),
    );
}

/// 所有 Key 都在冷却时，最早恢复的那个最多等这么久（#2802）。
///
/// 覆盖无提示 429 的前三次退避（5 / 10 / 20 秒）和上游给的短 Retry-After；
/// 更久的冷却（额度耗尽、上游明确要求等一分钟以上）照旧马上回 429，不让请求一直挂着。
pub const COOLING_WAIT_LIMIT: Duration = Duration::from_secs(20);

enum CoolingWait<'a> {
    Ready(&'a GatewayCandidate),
    Waiting(Option<&'a GatewayCandidate>, Duration),
}

enum PendingCoolingWait {
    Ready(usize),
    Waiting(usize, Duration),
}

/// 等最早的 Key 恢复。冷却可能延长、提前解除，或者因删除与停用失去所有候选。
async fn wait_for_cooling_key<'a>(
    plan: &'a RoutePlan,
    request: &GatewayRequest<'_>,
) -> anyhow::Result<CoolingWait<'a>> {
    if plan.waiting.is_empty() {
        return Ok(CoolingWait::Waiting(None, plan.cooling.unwrap_or_default()));
    }
    let started = Instant::now();
    let deadline = started + COOLING_WAIT_LIMIT;
    loop {
        // 先登记再检查，避免在检查和进入等待之间错过停用/换 Key 的通知。
        let changed = key_pool::limit_released();
        tokio::pin!(changed);
        changed.as_mut().enable();
        let now = Instant::now();
        let mut quota_blocked = false;
        let next = plan.waiting.iter().filter_map(|item| {
            let candidate = &item.candidate;
            let remaining = match plan.dispatch_policy.blocked(
                &candidate.key, &candidate.upstream_model, now,
            ) {
                None => Duration::ZERO,
                Some("cooling") => key_pool::cooling_remaining(
                    &candidate.key, &candidate.upstream_model, now,
                ).unwrap_or_default(),
                Some("credential_quota") => {
                    quota_blocked = true;
                    return None;
                }
                Some(_) => return None,
            };
            Some((candidate, remaining))
        }).min_by_key(|(_, remaining)| *remaining);
        let Some((candidate, remaining)) = next else {
            if quota_blocked {
                return Err(LocalRateLimited::credential_quota().into());
            }
            anyhow::bail!("本地服务没有可用的上游，请检查供应商和 Key 的启用状态");
        };
        if remaining.is_zero() {
            let _ = crate::diagnostic_log::append_diagnostic_log(
                "gateway.cooling_wait",
                serde_json::json!({
                    "relayId": candidate.relay.id,
                    "keyId": candidate.key.key_id,
                    "waitedMs": started.elapsed().as_millis() as u64,
                }),
            );
            return Ok(CoolingWait::Ready(candidate));
        }
        if now + remaining > deadline {
            return Ok(CoolingWait::Waiting(Some(candidate), remaining));
        }
        if let Some(id) = request.live_request_id {
            crate::request_log::update_running_phase(id, "waiting");
        }
        tokio::select! {
            _ = &mut changed => {}
            _ = tokio::time::sleep(remaining) => {}
            _ = client_gone(request.client) => {
                anyhow::bail!("客户端已断开，放弃等待冷却中的上游 Key");
            }
            _ = crate::request_log::wait_cancelled(request.live_request_id) => {
                anyhow::bail!("请求已在请求日志中手动取消");
            }
        }
    }
}

/// 候选已经进入发送循环后才被另一笔请求冷却时，等待这些候选中最早恢复的一个。
/// 这里使用发送循环当前持有的候选，避免依赖路由计划生成时的旧状态。
async fn wait_for_pending_cooling_key<'a>(
    candidates: &'a [&'a GatewayCandidate],
    policy: key_pool::DispatchPolicy,
    request: &GatewayRequest<'_>,
) -> anyhow::Result<PendingCoolingWait> {
    let started = Instant::now();
    let deadline = started + COOLING_WAIT_LIMIT;
    loop {
        let changed = key_pool::limit_released();
        tokio::pin!(changed);
        changed.as_mut().enable();
        let now = Instant::now();
        let mut next = None;
        for (index, candidate) in candidates.iter().enumerate() {
            match policy.blocked(&candidate.key, &candidate.upstream_model, now) {
                None => return Ok(PendingCoolingWait::Ready(index)),
                Some("cooling") => {
                    let remaining = key_pool::cooling_remaining(
                        &candidate.key,
                        &candidate.upstream_model,
                        now,
                    )
                    .unwrap_or_default();
                    if next.as_ref().is_none_or(|(_, _, current)| remaining < *current) {
                        next = Some((index, *candidate, remaining));
                    }
                }
                Some(_) => {}
            }
        }
        let Some((index, candidate, remaining)) = next else {
            anyhow::bail!("本地服务没有可用的上游，请检查供应商和 Key 的启用状态");
        };
        if remaining.is_zero() {
            let _ = crate::diagnostic_log::append_diagnostic_log(
                "gateway.cooling_wait",
                serde_json::json!({
                    "relayId": candidate.relay.id,
                    "keyId": candidate.key.key_id,
                    "waitedMs": started.elapsed().as_millis() as u64,
                }),
            );
            return Ok(PendingCoolingWait::Ready(index));
        }
        if now + remaining > deadline {
            return Ok(PendingCoolingWait::Waiting(index, remaining));
        }
        if let Some(id) = request.live_request_id {
            crate::request_log::update_running_phase(id, "waiting");
        }
        tokio::select! {
            _ = &mut changed => {}
            _ = tokio::time::sleep(remaining) => {}
            _ = client_gone(request.client) => {
                anyhow::bail!("客户端已断开，放弃等待冷却中的上游 Key");
            }
            _ = crate::request_log::wait_cancelled(request.live_request_id) => {
                anyhow::bail!("请求已在请求日志中手动取消");
            }
        }
    }
}

/// 请求日志里「限速排队」的记录：`local_rate_limit_wait_ms:<毫秒>`，界面显示成「限速排队 Xs」。
pub const QUEUE_REASON_PREFIX: &str = "local_rate_limit_wait_ms:";

fn queue_reason(queued: Duration) -> String {
    format!("{QUEUE_REASON_PREFIX}{}", queued.as_millis())
}

#[derive(Debug, Clone, Copy, thiserror::Error)]
pub(crate) enum Cancelled {
    #[error("请求已在请求日志中手动取消")]
    Manual,
    #[error("客户端已断开或取消，已主动中断上游请求")]
    Disconnected,
}

/// 优先消费已经发生的取消，避免在正文或错误恰好就绪时继续改派。丢弃 future 会释放其持有的连接与名额。
pub(crate) async fn cancellable<T>(
    live_request_id: Option<&str>,
    client: Option<&tokio::net::TcpStream>,
    operation: impl std::future::Future<Output = T>,
) -> Result<T, Cancelled> {
    tokio::select! {
        biased;
        _ = crate::request_log::wait_cancelled(live_request_id) => Err(Cancelled::Manual),
        _ = client_gone(client) => Err(Cancelled::Disconnected),
        result = operation => Ok(result),
    }
}

/// 等到客户端断开才返回；没给连接、或客户端还连着（读到了多余数据）时一直挂着。
pub(crate) async fn client_gone(client: Option<&tokio::net::TcpStream>) {
    let Some(stream) = client else {
        return std::future::pending().await;
    };
    let mut probe = [0_u8; 1];
    match stream.peek(&mut probe).await {
        Ok(0) | Err(_) => {}
        Ok(_) => std::future::pending().await,
    }
}

/// 所有候选都因 Codex++ 本地限速满了、排队超时：不是上游的错误，回给客户端时用 429。
#[derive(Debug)]
pub struct LocalRateLimited {
    pub message: String,
}

impl LocalRateLimited {
    fn credential_quota() -> Self {
        Self { message: "所选账号已达到设置的额度上限，已停止发送".into() }
    }

    fn new(candidates: &[&GatewayCandidate], waited: Duration, policy: key_pool::DispatchPolicy) -> Self {
        let mut providers: Vec<String> = Vec::new();
        for candidate in candidates {
            let limits = policy.limits(&candidate.key, candidate.limits);
            let mut parts = Vec::new();
            if let Some(rpm) = limits.rpm {
                parts.push(format!("每分钟 {rpm} 次"));
            }
            if let Some(concurrency) = limits.concurrency {
                parts.push(format!("同时 {concurrency} 个"));
            }
            let name = crate::gateway::accounts::mask_account_name(&candidate.relay.name);
            let entry = if parts.is_empty() {
                format!("「{name}」")
            } else {
                format!("「{name}」（每个 Key {}）", parts.join("、"))
            };
            if !providers.contains(&entry) {
                providers.push(entry);
            }
        }
        Self {
            message: format!(
                "Codex++ 本地限速：{} 的 Key 都已达到你设置的请求上限，排队等待 {} 秒仍没有空出名额。\
                 这是 Codex++ 本地服务自己的限速，不是上游返回的错误；可以在网关「共享供应商」里调高这家的限速上限，或给它添加更多 Key。",
                providers.join("、"),
                waited.as_secs()
            ),
        }
    }
}

impl std::fmt::Display for LocalRateLimited {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for LocalRateLimited {}

/// 请求比窗口还长的候选排到最后（不去掉）：它们多半只会拒绝，别家都不行时再试一次。
/// 没写窗口的候选当作装得下。
fn fit_first(candidates: &[GatewayCandidate], tokens: u64) -> Vec<&GatewayCandidate> {
    let (fits, short): (Vec<_>, Vec<_>) = candidates
        .iter()
        .partition(|candidate| candidate.window.is_none_or(|window| window >= tokens));
    fits.into_iter().chain(short).collect()
}

/// 请求大概有多少 token：按文字的字节数粗估（约 4 字节一个）。图片这类 `data:` 内容、
/// 加密的推理内容和签名按字节算会大出好几倍，不计入。
fn estimate_tokens(request: &GatewayRequest<'_>) -> u64 {
    let body = request
        .anthropic
        .as_ref()
        .map_or(&request.responses_body, |passthrough| passthrough.body);
    estimate_body_tokens(body)
}

/// 同 [`estimate_tokens`]，直接按一个请求体估。
pub(crate) fn estimate_body_tokens(body: &Value) -> u64 {
    text_bytes(body) / 4
}

fn text_bytes(value: &Value) -> u64 {
    match value {
        Value::String(text) if text.starts_with("data:") => 0,
        Value::String(text) => text.len() as u64,
        Value::Array(items) => items.iter().map(text_bytes).sum(),
        Value::Object(fields) => fields
            .iter()
            .filter(|(key, _)| !matches!(key.as_str(), "data" | "encrypted_content" | "signature"))
            .map(|(_, value)| text_bytes(value))
            .sum(),
        _ => 0,
    }
}

enum Attempt {
    Success(GatewayUpstream),
    Failed {
        upstream: GatewayUpstream,
        class: FailureClass,
    },
}

enum AttemptError {
    /// 请求本身不被支持（不可切换候选，直接报给客户端）。
    Fatal(anyhow::Error),
    /// 连接、超时等：换下一个候选。
    Transport(anyhow::Error),
}

fn is_local_memory_pressure_response(status_code: u16, body: &[u8]) -> bool {
    if status_code != 503 {
        return false;
    }
    let Ok(value) = serde_json::from_slice::<Value>(body) else {
        return false;
    };
    let error = value.get("error").unwrap_or(&value);
    error.get("code").and_then(Value::as_str)
        == Some(crate::protocol_proxy::LOCAL_MEMORY_PRESSURE_CODE)
}

/// `has_more`：这个候选失败后还有没有别的候选可换。有的话「请求避震」不在本地对 HTTP 错误退避，
/// 交回这里立即换下一个。
async fn attempt_pipeline(
    settings: &BackendSettings,
    candidate: &GatewayCandidate,
    request: &GatewayRequest<'_>,
    owned_body: Option<Value>,
    has_more: bool,
    cache_session: Option<&str>,
) -> Result<Attempt, AttemptError> {
    let mut response = send_pipeline(
        settings,
        candidate,
        request,
        owned_body,
        has_more,
        cache_session,
    )
    .await?;
    if response.is_success() {
        return Ok(Attempt::Success(GatewayUpstream::Pipeline(response)));
    }
    let class = buffer_failure(&mut response).await;
    if let Some(body) = response.buffered_body.as_deref()
        && crate::gateway::opencode::is_zen_free_client_restriction(response.status_code, body)
    {
        response.buffered_body = Some(
            crate::gateway::opencode::format_zen_free_restriction_body(
                &candidate.upstream_model,
                body,
            ),
        );
    }
    // 正文已缓存，保留上游响应头以便把 Retry-After 透传给客户端。
    // 本机内存压力拒绝（序列化失败或本机提交余量不足）：立刻短路，不记候选/测速失败，也不故障转移。
    if response
        .buffered_body
        .as_deref()
        .is_some_and(|body| is_local_memory_pressure_response(response.status_code, body))
    {
        return Err(AttemptError::Fatal(
            crate::protocol_proxy::LocalMemoryPressure { written_bytes: 0 }.into(),
        ));
    }
    Ok(Attempt::Failed {
        upstream: GatewayUpstream::Pipeline(response),
        class,
    })
}

async fn send_pipeline(
    settings: &BackendSettings,
    candidate: &GatewayCandidate,
    request: &GatewayRequest<'_>,
    owned_body: Option<Value>,
    has_more: bool,
    cache_session: Option<&str>,
) -> Result<UpstreamProxyResponse, AttemptError> {
    let auto = super::copilot_auto::resolve(
        candidate,
        owned_body.as_ref().unwrap_or(&request.responses_body),
    )
    .await
    .map_err(AttemptError::Transport)?;
    let candidate = auto.as_ref().unwrap_or(candidate);
    // ChatGPT 订阅后端只服务 Codex 自己的客户端：请求体、请求头都整理成 Codex CLI 发的样子。
    let chatgpt = crate::official_login::member_uses_official_login_transport(&candidate.relay);
    // 拓展用 gateway.replaces 关掉 builtin:official-shaping：请求体、UA 与版本头不再整理成 Codex CLI 的样子，
    // 由拓展在 upstream 段自己整理（上下文里 official 为 true）；会话头与官方凭据仍由 Codex++ 处理。
    let shaping = !crate::extension_gateway::builtin_replaced("builtin:official-shaping");
    let mut relay = candidate.relay.clone();
    // 共享供应商显式配置了最大输出 tokens（按模型或默认值）：
    // - Anthropic 上游：同步到 `relay.anthropic_max_tokens`，与直连模式 `anthropic_bridge::request_options` 保持完全一致；
    // - 其它非 ChatGPT 官方后端协议：在下方请求体写入 `max_output_tokens`（再由协议桥转为 `max_tokens` / `maxOutputTokens`）。
    let configured_max_output = candidate.max_output_tokens.filter(|limit| *limit > 0);
    if let Some(limit) = configured_max_output {
        relay.anthropic_max_tokens = limit;
    }
    let chatgpt_prompt = if chatgpt && shaping {
        let home = crate::codex_home::default_codex_home_dir();
        let prompt = crate::gateway::chatgpt_backend::codex_prompt_from_cache(
            &home,
            &candidate.upstream_model,
        );
        let version = crate::gateway::chatgpt_backend::codex_version(&home).await;
        relay.user_agent = crate::gateway::chatgpt_backend::codex_user_agent(&version);
        for (key, value) in [
            ("version", version.as_str()),
            ("OpenAI-Beta", "responses=experimental"),
        ] {
            if !relay
                .custom_headers
                .iter()
                .any(|header| header.key.eq_ignore_ascii_case(key))
            {
                relay
                    .custom_headers
                    .push(crate::settings::RelayHeaderKeyValue {
                        key: key.to_string(),
                        value: value.to_string(),
                    });
            }
        }
        Some(prompt)
    } else {
        None
    };
    // ChatGPT API（用 ChatGPT 登录）：直接发 api.openai.com，保留 Agent 自己的指令。
    let account_kind = (!chatgpt)
        .then(|| crate::gateway::accounts::relay_account_kind(&candidate.relay))
        .flatten();
    let chatgpt_api = account_kind.as_deref() == Some("chatgpt-api");
    let use_cache_session = cache_session.is_some()
        && !chatgpt
        && account_kind.is_none()
        && relay.relay_mode == crate::settings::RelayMode::PureApi
        && relay.protocol == RelayProtocol::Responses;

    // 窄作用域：单候选时直接接管 owned_body，多候选才克隆；序列化成 String 后立刻释放 Value，
    // 绝不把整棵 JSON 树留在下面的 .await 状态机里（#3362）。
    let (body_json, cache_key) = {
        let mut body = owned_body.unwrap_or_else(|| request.responses_body.clone());
        if auto.is_some() {
            body["model"] = Value::String(candidate.upstream_model.clone());
        }
        if let Some(limit) = configured_max_output
            && !chatgpt
            && relay.protocol != RelayProtocol::AnthropicMessages
        {
            let value = if relay.protocol == RelayProtocol::Responses {
                super::responses_max_output_tokens(limit)
            } else {
                limit
            };
            body["max_output_tokens"] = serde_json::json!(value);
        }
        if candidate.relay.protocol == RelayProtocol::Responses {
            anthropic_inbound::strip_unreplayable_reasoning(&mut body);
        }
        // Claude Desktop / Claude Code 只会发 low…max：套到这家这个模型实有的档位。
        if request.anthropic.is_some()
            && let Some(effort) = body.pointer("/reasoning/effort").and_then(Value::as_str)
        {
            let levels = crate::gateway::route::model_reasoning_levels(
                &candidate.relay,
                &candidate.upstream_model,
            );
            body["reasoning"]["effort"] =
                Value::String(anthropic_inbound::fit_reasoning_effort(effort, &levels));
        }
        let mut cache_key = String::new();
        if chatgpt && !shaping {
            body["model"] = Value::String(candidate.upstream_model.clone());
            cache_key = body
                .get("prompt_cache_key")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
        } else if let Some(prompt) = chatgpt_prompt {
            body["model"] = Value::String(candidate.upstream_model.clone());
            // WS 增量续接要保留续接 ID 与跨响应的工具配对（#3151）。
            // 稳定的客户端会话头优先用于缓存键，避免历史首条消息变化造成整段前缀失效（#3989）。
            let session_id = request
                .session_headers
                .thread_id
                .filter(|id| !id.trim().is_empty())
                .or_else(|| {
                    request
                        .session_headers
                        .session_id
                        .filter(|id| !id.trim().is_empty())
                });
            crate::gateway::chatgpt_backend::adapt_request_for_transport_with_session_id(
                &mut body,
                prompt.as_deref(),
                crate::responses_websocket::active(),
                session_id,
            );
            cache_key = body
                .get("prompt_cache_key")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
        }
        if chatgpt_api {
            body["model"] = Value::String(candidate.upstream_model.clone());
            if shaping {
                crate::gateway::chatgpt_backend::adapt_api_request_for_transport(
                    &mut body,
                    crate::responses_websocket::active(),
                )
                .map_err(AttemptError::Fatal)?;
            }
            cache_key = body
                .get("prompt_cache_key")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
        }
        if !((chatgpt || chatgpt_api) && !cache_key.is_empty())
            && use_cache_session
            && let Some(session) = cache_session
            && body["prompt_cache_key"]
                .as_str()
                .is_none_or(|key| key.trim().is_empty())
        {
            body["prompt_cache_key"] = Value::String(session.to_string());
        }
        let body_json =
            serde_json::to_string(&body).map_err(|error| AttemptError::Fatal(error.into()))?;
        (body_json, cache_key)
    };
    // 混合协议的模型组里，只有实际选中的普通 Responses 候选需要补缓存键。
    let session_headers = if (chatgpt || chatgpt_api) && !cache_key.is_empty() {
        ProxySessionHeaders {
            session_id: Some(cache_key.as_str()),
            thread_id: Some(cache_key.as_str()),
            opencode_session: None,
            // ChatGPT 后端的身份头由官方登录通道自己定，不沿用客户端带来的。
            client_identity: &[],
        }
    } else if use_cache_session
        && let Some(session) = cache_session
    {
        ProxySessionHeaders {
            session_id: Some(session),
            thread_id: Some(session),
            ..request.session_headers
        }
    } else {
        request.session_headers
    };
    let forced = ForcedRelay {
        relay,
        upstream_model: Some(candidate.upstream_model.clone()),
        auto_retry: request.auto_retry,
        // 「请求避震」只对这个候选（这个 Key、这个模型）退避，并让位于 #3229 的冷却。
        gateway_retry: Some(crate::protocol_proxy::GatewayRetryScope {
            key: candidate.key.clone(),
            has_more_candidates: has_more,
        }),
    };
    let user_agent = request.user_agent.map(str::to_owned);
    let request_path = request.upstream_path.to_owned();
    let live_request_id = request.live_request_id.map(str::to_owned);
    let session_id = session_headers.session_id.map(str::to_owned);
    let thread_id = session_headers.thread_id.map(str::to_owned);
    let opencode_session = session_headers.opencode_session.map(str::to_owned);
    let client_identity = session_headers.client_identity.to_vec();
    let proxy_settings = settings.clone();
    let response = match spawn_with_current_attempt(async move {
        let session_headers = ProxySessionHeaders {
            session_id: session_id.as_deref(),
            thread_id: thread_id.as_deref(),
            opencode_session: opencode_session.as_deref(),
            client_identity: &client_identity,
        };
        crate::protocol_proxy::open_responses_proxy_request_for_relay(
            &body_json,
            proxy_settings,
            forced,
            user_agent.as_deref(),
            &request_path,
            session_headers,
            live_request_id.as_deref(),
        )
        .await
    }).await {
        Ok(Ok(response)) => response,
        Ok(Err(error)) if is_request_rejection(&error) => return Err(AttemptError::Fatal(error)),
        Ok(Err(error)) => return Err(AttemptError::Transport(error)),
        Err(error) => return Err(AttemptError::Transport(anyhow::anyhow!(
            "协议代理任务失败：{error}"
        ))),
    };
    Ok(response)
}

pub(super) async fn buffer_failure(response: &mut UpstreamProxyResponse) -> FailureClass {
    let headers = response
        .response
        .as_ref()
        .map(|inner| inner.headers().clone())
        .unwrap_or_default();
    let body = match response.response.as_mut() {
        Some(inner) => crate::protocol_proxy::read_limited_upstream_body(inner, FAILURE_BODY_LIMIT)
            .await
            .unwrap_or_default(),
        None => response.read_body().await.unwrap_or_default(),
    };
    let class = key_pool::classify_failure(response.status_code, &headers, &body);
    response.stream_prefix.clear();
    response.buffered_body = Some(body);
    class
}

/// 只发一次、只发给这个候选（共享供应商的「测试」用，见 [`crate::gateway::probe`]）。
///
/// 和候选循环里的一次尝试走同一条路（ChatGPT 后端的请求整理、协议转换、代理、认证都一样），
/// 但调用方要自己先做 `prepare_relay` / OpenCode 的 prepare；这里不占限速名额、不记 Key 冷却 /
/// 熔断 / 测速、不改会话固定、不写路由动态，也不记额度。
///
/// 成功时原样交回上游响应；上游报错时响应体已读进 `buffered_body`，并给出网关会怎么分类。
/// `Err` 是请求没能发出或没收到响应（连接失败、超时、请求本身不被支持）。
pub(crate) async fn attempt_once(
    settings: &BackendSettings,
    candidate: &GatewayCandidate,
    request: &GatewayRequest<'_>,
) -> anyhow::Result<(UpstreamProxyResponse, Option<FailureClass>)> {
    if crate::official_login::member_uses_official_login_transport(&candidate.relay) {
        let gateway = crate::gateway::store::GatewayStore::default()
            .load()
            .context("读取本地服务额度策略失败")?;
        crate::gateway::quota::dispatch_decision_for(&gateway, &candidate.relay, candidate.key.purpose)?;
    }
    let mut response = send_pipeline(settings, candidate, request, None, false, None)
        .await
        .map_err(|e| match e {
            AttemptError::Fatal(error) | AttemptError::Transport(error) => error,
        })?;
    // 单次测试即使收到 400 也需要读取模型响应头，错误正文仍从缓冲区读取。
    let class = if response.is_success() { None } else { Some(buffer_failure(&mut response).await) };
    Ok((response, class))
}

/// ChatGPT 后端的响应头带着这个账号的额度，顺手记下（模型组「额度优先」、共享供应商显示用）。
fn observe_quota(relay: &crate::settings::RelayProfile, upstream: &GatewayUpstream) {
    let headers = match upstream {
        GatewayUpstream::Pipeline(response) => {
            response.response.as_ref().map(reqwest::Response::headers)
        }
        GatewayUpstream::Native(response) => {
            response.response.as_ref().map(reqwest::Response::headers)
        }
        GatewayUpstream::Cooling(_) => None,
    };
    if let Some(headers) = headers {
        observe_quota_headers(relay, headers);
    }
}

fn observe_quota_headers(
    relay: &crate::settings::RelayProfile,
    headers: &reqwest::header::HeaderMap,
) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0);
    if let Some(quota) =
        crate::gateway::quota::from_codex_headers(headers, now)
    {
        crate::gateway::quota::record_for_relay(relay, quota);
    }
}

/// 标识同一个对话的种子：客户端带的会话头，或请求里的缓存键，或按对话开头算的键。
fn conversation_seed(request: &GatewayRequest<'_>) -> Option<String> {
    let body = &request.responses_body;
    if let Some(seed) = crate::protocol_proxy::client_conversation_id(body, request.session_headers) {
        return Some(seed);
    }
    let input = body
        .get("input")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    crate::gateway::chatgpt_backend::conversation_key(
        body.get("instructions")
            .and_then(Value::as_str)
            .unwrap_or_default(),
        input,
    )
}

/// 这些错误是请求内容本身不被支持（附件、加密内容、原生搜索、缺视觉配置）或本机内存压力，换上游也一样。
fn is_request_rejection(error: &anyhow::Error) -> bool {
    error.is::<crate::protocol_proxy::buffered_chat::Aborted>()
        || error.is::<crate::responses_websocket::Unsupported>()
        || error.is::<crate::responses_websocket::RequiresHttp>()
        || error.is::<crate::responses_websocket::ContinuationLost>()
        || error.is::<crate::protocol_proxy::LocalMemoryPressure>()
        || error.is::<crate::protocol_proxy::UnsupportedEncryptedAgentContent>()
        || error.is::<crate::protocol_proxy::UnsupportedNativeWebSearch>()
        || error.is::<crate::protocol_proxy::UnsupportedToolChoice>()
        || error.is::<crate::protocol_proxy::UnsupportedInputFile>()
        || error.is::<crate::vision::VlmPreprocessError>()
        || error.is::<LocalRateLimited>()
}

/// 上游把 zstd 二进制正文当 JSON 解析失败时的 400 错误特征（对齐 protocol_proxy #3804）。
fn is_zstd_invalid_json_400(body: &[u8]) -> bool {
    if body.len() > ZSTD_400_PROBE_LIMIT {
        return false;
    }
    let Ok(value) = serde_json::from_slice::<Value>(body) else {
        return false;
    };
    let error = value.get("error").unwrap_or(&value);
    let fields = [
        error.get("code").and_then(Value::as_str).unwrap_or(""),
        error.get("type").and_then(Value::as_str).unwrap_or(""),
        error.get("message").and_then(Value::as_str).unwrap_or(""),
    ];
    fields.iter().any(|text| {
        let lower = text.to_ascii_lowercase();
        lower.contains("invalid_json") || lower.contains("valid json")
    })
}

async fn attempt_native(
    settings: &BackendSettings,
    candidate: &GatewayCandidate,
    passthrough: &AnthropicPassthrough<'_>,
    request: &GatewayRequest<'_>,
) -> Result<Attempt, AttemptError> {
    let relay = &candidate.relay;
    let endpoint = crate::anthropic_bridge::anthropic_messages_url(relay.base_url.trim());
    let user_agent = if relay.user_agent.trim().is_empty() {
        request.user_agent.unwrap_or_default().to_string()
    } else {
        relay.user_agent.trim().to_string()
    };
    let client = crate::http_client::protocol_proxy_client_for_relay(&user_agent, &relay)
        .map_err(AttemptError::Fatal)?;
    let build_native_request = |body: &Value, use_zstd: bool| {
        let mut builder = client.post(&endpoint);
        builder = crate::relay_headers::apply_for_protocol(builder, relay);
        let custom_beta = relay
            .custom_headers
            .iter()
            .any(|header| header.key.trim().eq_ignore_ascii_case("anthropic-beta"));
        if !custom_beta
            && let Some(beta) = passthrough
                .beta
                .map(str::trim)
                .filter(|value| !value.is_empty())
        {
            builder = builder.header("anthropic-beta", beta);
        }
        if request.is_stream {
            builder = builder
                .header(reqwest::header::ACCEPT, "text/event-stream")
                .header(reqwest::header::CACHE_CONTROL, "no-cache");
        }
        crate::protocol_proxy::attach_upstream_json_body(
            builder,
            body,
            use_zstd,
            &relay.name,
            &endpoint,
        )
    };
    // 窄作用域：未压缩时发请求前立刻释放克隆出的 JSON；压缩发送时仅保留到判断 415/400 回退结束（#3362）。
    let (builder, compressed, mut body_for_fallback) = {
        let mut body = passthrough.body.clone();
        body["model"] = Value::String(candidate.upstream_model.clone());
        if let Some(limit) = candidate.max_output_tokens.filter(|limit| *limit > 0) {
            body["max_tokens"] = serde_json::json!(limit);
            // Anthropic 要求 classic thinking 的 budget_tokens < max_tokens（且至少 1024），
            // 否则直接 400；按新上限夹取或在放不下时移除 thinking。
            if body.pointer("/thinking/type").and_then(Value::as_str) == Some("enabled")
                && let Some(budget) = body.pointer("/thinking/budget_tokens").and_then(Value::as_u64)
                && budget >= limit
            {
                if limit > 1024 {
                    body["thinking"]["budget_tokens"] = serde_json::json!(limit - 1);
                } else if let Some(object) = body.as_object_mut() {
                    object.remove("thinking");
                }
            }
        }
        anthropic_inbound::sanitize_for_native_anthropic(&mut body);
        let mode = crate::vision::image_handling_mode(&candidate.upstream_model, &relay.model_vlm);
        if mode != crate::vision::ImageHandling::SendAsIs {
            Box::pin(crate::vision::preprocess_images(
                &mut body,
                relay,
                Some(settings),
                &candidate.upstream_model,
                request.session_headers.thread_id,
                mode,
            ))
            .await
            .map_err(|error| AttemptError::Fatal(error.into()))?;
        }
        let (builder, compressed) =
            build_native_request(&body, relay.compresses_zstd_request_body());
        if crate::gateway::capture::is_enabled()
            && let Some(id) = request.live_request_id
            && let Ok(bytes) = serde_json::to_vec(&body)
        {
            crate::gateway::capture::record_outbound(
                id,
                &endpoint,
                "anthropic",
                &relay.id,
                &relay.name,
                &candidate.upstream_model,
                &bytes,
            );
        }
        (builder, compressed, compressed.then_some(body))
    };
    let mut response = match crate::protocol_proxy::send_upstream_request_for_responses(
        builder,
        request.is_stream,
    )
    .await
    .with_context(|| format!("供应商「{}」请求上游失败，endpoint: {endpoint}", relay.name))
    {
        Ok(response) => response,
        Err(error) if error.is::<LocalRateLimited>() => return Err(AttemptError::Fatal(error)),
        Err(error) => return Err(AttemptError::Transport(error)),
    };
    // 上游明确返回 415 或把 zstd 二进制正文当 JSON 解析报 400 invalid_json 时，
    // 回退一次未压缩 JSON 重发（对齐 protocol_proxy #3804）。
    let mut pre_read_error_body: Option<Vec<u8>> = None;
    let mut fallback_reason: Option<(u16, &'static str)> = None;
    if compressed {
        let status = response.status();
        if status == reqwest::StatusCode::UNSUPPORTED_MEDIA_TYPE {
            fallback_reason = Some((415, "415"));
        } else if status == reqwest::StatusCode::BAD_REQUEST {
            let body = crate::protocol_proxy::read_limited_upstream_body(
                &mut response,
                FAILURE_BODY_LIMIT,
            )
            .await
            .unwrap_or_default();
            if is_zstd_invalid_json_400(&body) {
                fallback_reason = Some((400, "400-invalid_json"));
            }
            pre_read_error_body = Some(body);
        }
    }
    if let Some((status, reason)) = fallback_reason
        && let Some(fallback_body) = body_for_fallback.take()
        && !upstream_blocked()
    {
        let _ = crate::diagnostic_log::append_diagnostic_log(
            "protocol_proxy.zstd_fallback",
            serde_json::json!({
                "relayId": relay.id,
                "relayName": crate::gateway::accounts::mask_account_name(&relay.name),
                "triggerStatus": status,
                "reason": reason,
                "status": status,
            }),
        );
        let (fallback_builder, _) = build_native_request(&fallback_body, false);
        drop(fallback_body);
        if let Some(id) = request.live_request_id {
            stage_running_retry(id, 2, 1, &["zstd_fallback".to_string()]);
        }
        match crate::protocol_proxy::send_upstream_request_for_responses(
            fallback_builder,
            request.is_stream,
        )
        .await
        .with_context(|| format!("供应商「{}」请求上游失败，endpoint: {endpoint}", relay.name))
        {
            Ok(retried) => {
                response = retried;
                pre_read_error_body = None;
            }
            Err(error) if error.is::<DispatchBlocked>() => {}
            Err(error) if error.is::<LocalRateLimited>() => return Err(AttemptError::Fatal(error)),
            Err(error) => return Err(AttemptError::Transport(error)),
        };
    }
    drop(body_for_fallback);
    let status_code = response.status().as_u16();
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("application/json")
        .to_string();
    let retry_after = response
        .headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    if (200..300).contains(&status_code) {
        return Ok(Attempt::Success(GatewayUpstream::Native(
            NativeAnthropicResponse {
                status_code,
                is_stream: content_type.contains("text/event-stream"),
                content_type,
                retry_after,
                buffered_body: None,
                response: Some(response),
            },
        )));
    }
    let headers = response.headers().clone();
    let body = match pre_read_error_body {
        Some(body) => body,
        None => crate::protocol_proxy::read_limited_upstream_body(&mut response, FAILURE_BODY_LIMIT)
            .await
            .unwrap_or_default(),
    };
    let class = key_pool::classify_failure(status_code, &headers, &body);
    Ok(Attempt::Failed {
        upstream: GatewayUpstream::Native(NativeAnthropicResponse {
            status_code,
            content_type,
            is_stream: false,
            retry_after,
            buffered_body: Some(body),
            response: None,
        }),
        class,
    })
}

fn log_attempt_failure(
    candidate: &GatewayCandidate,
    class: Option<&FailureClass>,
    error: Option<&anyhow::Error>,
    will_failover: bool,
) {
    let _ = crate::diagnostic_log::append_diagnostic_log(
        "gateway.upstream_failed",
        serde_json::json!({
            "relayId": candidate.relay.id,
            // 账号类供应商的名字里带邮箱，日志里只留打码后的。
            "relayName": crate::gateway::accounts::mask_account_name(&candidate.relay.name),
            "keyId": candidate.key.key_id,
            "upstreamModel": candidate.upstream_model,
            "class": class.map(FailureClass::label),
            "error": error.map(crate::protocol_proxy::error_chain),
            "willFailover": will_failover,
        }),
    );
}

#[cfg(test)]
mod window_tests {
    use super::*;
    use crate::gateway::key_pool::KeyRef;
    use serde_json::json;

    fn candidate(id: &str, window: Option<u64>) -> GatewayCandidate {
        GatewayCandidate {
            relay: crate::settings::RelayProfile {
                id: id.to_string(),
                ..Default::default()
            },
            key: KeyRef {
                relay_id: id.to_string(),
                key_id: String::new(),
                purpose: Default::default(),
                fingerprint: 0,
            },
            upstream_model: "m".to_string(),
            window,
            max_output_tokens: None,
            limits: Default::default(),
        }
    }

    #[tokio::test]
    async fn final_send_and_retry_recheck_usage_but_only_refund_unsent_requests() {
        use crate::gateway::quota::{self, ProviderQuota, QuotaWindow};
        use crate::gateway::store::{CredentialSettings, GatewayProvider};

        for submitted in [false, true] {
            let mut candidate = candidate(&format!("final-dispatch-{submitted}"), None);
            candidate.relay.relay_mode = crate::settings::RelayMode::PureApi;
            candidate.relay.auth_contents = json!({
                "codex_plus_account": "copilot", "login": "fixture"
            }).to_string();
            let mut provider = GatewayProvider::new(candidate.relay.clone(), "login:copilot");
            provider.key_rpm = Some(1);
            provider.credentials.settings.insert(key_pool::PRIMARY_KEY_ID.into(), CredentialSettings {
                used_percent_limit: Some(80),
                ..Default::default()
            });
            key_pool::register_provider(&provider);
            candidate.key = key_pool::expand_keys(&provider.relay).remove(0).key;
            candidate.limits = provider.key_limits();
            let slot = key_pool::try_acquire(&candidate.key, candidate.limits, Instant::now()).unwrap();
            with_dispatch(&candidate, Default::default(), Some(slot), async {
                if submitted {
                    before_upstream_send().unwrap();
                }
                quota::record_for_relay(&candidate.relay, ProviderQuota {
                    windows: vec![QuotaWindow { used_percent: 95.0, ..Default::default() }],
                    ..Default::default()
                });
                assert!(before_upstream_send().unwrap_err().is::<LocalRateLimited>());
            }).await;
            let state = key_pool::limit_state(&candidate.key, candidate.limits, Instant::now());
            assert_eq!(state == KeyLimitState::Free, !submitted);
            quota::forget(&candidate.relay.id);
            key_pool::remove_provider(&candidate.relay.id);
        }
    }

    #[tokio::test]
    async fn preview_rechecks_the_key_before_retries_without_consuming_rpm() {
        let mut candidate = candidate("preview-dispatch", None);
        candidate.limits.rpm = Some(1);
        let key = &candidate.key;
        with_preview_dispatch(&candidate, Default::default(), async {
            before_upstream_send().unwrap();
            key_pool::set_key_manually_disabled(&key.relay_id, &key.key_id, true);
            assert!(before_upstream_send().unwrap_err().is::<DispatchBlocked>());
        })
        .await;
        key_pool::reset(&key.relay_id);
        assert_eq!(
            key_pool::limit_state(key, candidate.limits, Instant::now()),
            KeyLimitState::Free
        );
    }

    #[test]
    fn too_short_windows_go_last_but_stay() {
        let candidates = vec![
            candidate("small", Some(1_000)),
            candidate("unknown", None),
            candidate("big", Some(1_000_000)),
        ];
        let order: Vec<&str> = fit_first(&candidates, 5_000)
            .iter()
            .map(|candidate| candidate.relay.id.as_str())
            .collect();
        assert_eq!(order, ["unknown", "big", "small"]);
        let order: Vec<&str> = fit_first(&candidates, 10)
            .iter()
            .map(|candidate| candidate.relay.id.as_str())
            .collect();
        assert_eq!(order, ["small", "unknown", "big"], "装得下就不动顺序");
    }

    #[test]
    fn estimate_skips_images_and_encrypted_blobs() {
        let body = json!({
            "input": [
                { "type": "message", "content": [
                    { "type": "input_text", "text": "a".repeat(4_000) },
                    { "type": "input_image", "image_url": format!("data:image/png;base64,{}", "A".repeat(400_000)) }
                ]},
                { "type": "reasoning", "encrypted_content": "B".repeat(400_000) }
            ]
        });
        let tokens = text_bytes(&body) / 4;
        assert!((1_000..1_100).contains(&tokens), "{tokens}");
    }
}

#[cfg(test)]
mod limit_tests {
    use super::*;
    use crate::gateway::key_pool::{KeyLimits, KeyRef};

    /// 排队时客户端断开：等待马上结束，不再占着连接干等。
    #[tokio::test]
    async fn queue_notices_when_the_client_disconnects() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let client = tokio::net::TcpStream::connect(address).await.unwrap();
        let (server, _) = listener.accept().await.unwrap();
        let waiting = tokio::spawn(async move { client_gone(Some(&server)).await });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!waiting.is_finished(), "客户端还连着时一直等");
        drop(client);
        tokio::time::timeout(Duration::from_secs(5), waiting)
            .await
            .expect("断开后马上发现")
            .unwrap();
    }

    #[test]
    fn timeout_message_names_the_provider_and_its_limits() {
        let candidate = GatewayCandidate {
            relay: crate::settings::RelayProfile {
                id: "slow".to_string(),
                name: "慢供应商".to_string(),
                ..Default::default()
            },
            key: KeyRef {
                relay_id: "slow".to_string(),
                key_id: "a".to_string(),
                purpose: Default::default(),
                fingerprint: 0,
            },
            upstream_model: "m".to_string(),
            window: None,
            max_output_tokens: None,
            limits: KeyLimits {
                rpm: Some(5),
                concurrency: Some(1),
            },
        };
        let second = GatewayCandidate {
            key: KeyRef {
                key_id: "b".to_string(),
                ..candidate.key.clone()
            },
            ..candidate.clone()
        };
        let error = LocalRateLimited::new(&[&candidate, &second], key_pool::LIMIT_QUEUE_TIMEOUT, Default::default());
        assert_eq!(
            error.message.matches("「慢供应商」").count(),
            1,
            "同一家的多个 Key 只列一次：{}",
            error.message
        );
        assert!(error.message.contains("每个 Key 每分钟 5 次、同时 1 个"));
        assert!(error.message.contains("120 秒"));
        assert_eq!(
            queue_reason(Duration::from_millis(1_500)),
            "local_rate_limit_wait_ms:1500"
        );
    }
}

#[cfg(test)]
mod stream_watch_tests {
    use super::*;
    use crate::gateway::key_pool::KeyRef;

    #[test]
    fn only_upstream_cut_offs_count_as_stream_failures() {
        for cut in [
            "上游缺少完成事件",
            "原生 Responses 上游在完成事件前结束了响应流",
            "上游在 message_stop 之前结束了响应流",
            "上游响应流空闲超时（300 秒没有任何数据），放弃这次转发",
            "error decoding response body",
            "An existing connection was forcibly closed by the remote host (os error 10054)",
            "peer closed connection without sending TLS close_notify",
            "broken pipe",
            "hyper::Error(Body, connection error)",
        ] {
            assert!(stream_cut_off(cut), "{cut}");
        }
        for not_cut in [
            "ok",
            "failed",
            "incomplete",
            "上游返回了流式错误事件",
            "请求已在请求日志中手动取消",
            "客户端已断开",
            "客户端提前断开",
        ] {
            assert!(!stream_cut_off(not_cut), "{not_cut}");
        }
    }

    fn watch(id: &str, relay: &str) -> KeyRef {
        let key = KeyRef {
            relay_id: relay.to_string(),
            key_id: "k1".to_string(),
            purpose: Default::default(),
            fingerprint: 0,
        };
        stream_watches().lock().unwrap().insert(
            id.to_string(),
            StreamWatch {
                relay_id: key.relay_id.clone(),
                key: key.clone(),
                upstream_model: "m".to_string(),
                disable_on_auth_error: false,
                key_conversation: Some("conv".to_string()),
                group: None,
                started: Instant::now(),
                header_latency: Duration::ZERO,
                agent: crate::tools::ToolId::Codex,
                persistent_sticky: false,
            },
        );
        key
    }

    fn breaker_errors(relay: &str) -> u32 {
        key_pool::snapshot(Instant::now())
            .providers
            .into_iter()
            .find(|provider| provider.relay_id == relay)
            .map_or(0, |provider| provider.consecutive_errors)
    }

    #[test]
    fn a_stream_cut_after_200_is_booked_as_a_key_failure() {
        let relay = "stream-watch-cut";
        let key = watch("req-cut", relay);
        key_pool::record_success(&key, "m", Some("conv"));
        settle_stream("req-cut", false, Some("上游缺少完成事件"));
        assert_eq!(breaker_errors(relay), 1);
        // 同一个请求只核对一次。
        settle_stream("req-cut", false, Some("上游缺少完成事件"));
        assert_eq!(breaker_errors(relay), 1);
    }

    #[tokio::test]
    async fn successful_sse_headers_cannot_reset_a_sequence_of_native_cutoffs() {
        use crate::gateway::route;
        use crate::gateway::store::{AgentBinding, GatewayGroup, GatewayProvider, GatewaySettings, GroupMember};
        use crate::settings::{RelayMode, RelayProfile, RelayProtocol};
        use crate::tools::ToolId;
        use serde_json::json;
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};

        let primary = MockServer::start().await;
        let backup = MockServer::start().await;
        let mut gateway = GatewaySettings::default();
        let mut group = GatewayGroup { id: "stream-succession".into(), ..Default::default() };
        for (id, server) in [("stream-primary", &primary), ("stream-backup", &backup)] {
            Mock::given(path("/v1/messages"))
                .respond_with(ResponseTemplate::new(200)
                    .set_body_raw("event: message_start\ndata: {}\n\n", "text/event-stream"))
                .mount(server).await;
            gateway.providers.push(GatewayProvider::new(RelayProfile {
                id: id.into(),
                name: id.into(),
                base_url: server.uri(),
                api_key: "fixture".into(),
                protocol: RelayProtocol::AnthropicMessages,
                relay_mode: RelayMode::PureApi,
                model_list: "m".into(),
                ..Default::default()
            }, "manual"));
            group.members.push(GroupMember { model: format!("{id}/m"), weight: 1 });
        }
        let model = format!("group/{}", group.id);
        gateway.groups.push(group);
        gateway.bindings.insert("claude".into(), AgentBinding {
            enabled: true, model: model.clone(), ..Default::default()
        });
        let body = json!({"model":model, "stream":true, "messages":[{"role":"user","content":"test"}]});
        // 两轮断流后正常收尾一次，再连断三轮，下一轮该到备用供应商。
        for (index, success) in [false, false, true, false, false, false, true].into_iter().enumerate() {
            let id = format!("stream-settle-{index}");
            let plan = route::resolve_plan(&gateway, &ToolId::Claude, &model, None).unwrap();
            let before = breaker_errors("stream-primary");
            let outcome = open(&BackendSettings::default(), &plan, GatewayRequest {
                responses_body: json!({"model":model, "input":[]}),
                anthropic: Some(AnthropicPassthrough { body: &body, beta: None }),
                user_agent: None,
                session_headers: Default::default(),
                live_request_id: Some(&id),
                auto_retry: false,
                is_stream: true,
                upstream_path: "/responses",
                client: None,
                queue_timeout: Duration::ZERO,
            }).await.unwrap();
            assert!(outcome.upstream.is_stream());
            assert_eq!(outcome.trace.relay_id, if index == 6 { "stream-backup" } else { "stream-primary" });
            assert_eq!(breaker_errors("stream-primary"), before);
            settle_stream(&id, success, Some(if success { "ok" } else { "上游在 message_stop 之前结束了响应流" }));
            if index == 2 {
                assert_eq!(breaker_errors("stream-primary"), 0);
            }
        }
        assert_eq!(primary.received_requests().await.unwrap().len(), 6);
        assert_eq!(backup.received_requests().await.unwrap().len(), 1);
    }

    #[test]
    fn finished_or_upstream_declared_failures_leave_the_key_alone() {
        let relay = "stream-watch-ok";
        let key = watch("req-ok", relay);
        key_pool::record_success(&key, "m", None);
        settle_stream("req-ok", true, Some("ok"));
        watch("req-declared", relay);
        settle_stream("req-declared", false, Some("上游返回了流式错误事件"));
        assert_eq!(breaker_errors(relay), 0);
        assert!(stream_watches().lock().unwrap().get("req-declared").is_none());
    }

    #[test]
    fn native_zstd_400_detector_matches_invalid_json_signals_only() {
        assert!(is_zstd_invalid_json_400(
            br#"{"error":{"code":"invalid_json","message":"[code=invalid_json] The request body must be valid JSON.","type":"invalid_json"}}"#
        ));
        assert!(is_zstd_invalid_json_400(
            br#"{"type":"error","error":{"type":"invalid_request_error","message":"The request body is not valid JSON"}}"#
        ));
        assert!(is_zstd_invalid_json_400(br#"{"code":"invalid_json"}"#));
        assert!(!is_zstd_invalid_json_400(
            br#"{"error":{"type":"invalid_request_error","message":"max_tokens is required"}}"#
        ));
        assert!(!is_zstd_invalid_json_400(b"not json"));
        assert!(!is_zstd_invalid_json_400(&vec![b' '; ZSTD_400_PROBE_LIMIT + 1]));
    }

    #[test]
    fn local_memory_pressure_detector_matches_503_code_only() {
        assert!(is_local_memory_pressure_response(
            503,
            br#"{"error":{"type":"server_error","code":"local_memory_pressure","message":"oom"}}"#
        ));
        assert!(is_local_memory_pressure_response(
            503,
            br#"{"type":"error","error":{"type":"api_error","code":"local_memory_pressure","message":"oom"}}"#
        ));
        assert!(!is_local_memory_pressure_response(
            500,
            br#"{"error":{"code":"local_memory_pressure"}}"#
        ));
        assert!(!is_local_memory_pressure_response(
            503,
            br#"{"error":{"code":"server_overloaded"}}"#
        ));
        assert!(!is_local_memory_pressure_response(503, b"service unavailable"));
    }

    #[tokio::test]
    async fn local_memory_pressure_short_circuits_without_failover_or_failure_recording() {
        use crate::gateway::route;
        use crate::gateway::store::{
            AgentBinding, GatewayGroup, GatewayProvider, GatewaySettings, GroupMember,
        };
        use crate::settings::{RelayMode, RelayProfile, RelayProtocol};
        use crate::tools::ToolId;
        use serde_json::json;
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};

        let primary = MockServer::start().await;
        Mock::given(path("/v1/responses"))
            .respond_with(ResponseTemplate::new(503).set_body_json(json!({
                "error": {
                    "type": "server_error",
                    "code": crate::protocol_proxy::LOCAL_MEMORY_PRESSURE_CODE,
                    "message": "本机内存不足，本次请求尚未转发"
                }
            })))
            .mount(&primary)
            .await;

        let backup = MockServer::start().await;
        Mock::given(path("/v1/responses"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "resp_backup",
                "object": "response",
                "model": "m",
                "status": "completed",
                "output": []
            })))
            .mount(&backup)
            .await;

        let primary_id = "mem-pressure-primary-3362";
        let backup_id = "mem-pressure-backup-3362";
        let mut gateway = GatewaySettings::default();
        gateway.providers.push(GatewayProvider::new(
            RelayProfile {
                id: primary_id.into(),
                name: "primary".into(),
                relay_mode: RelayMode::PureApi,
                protocol: RelayProtocol::Responses,
                base_url: format!("{}/v1", primary.uri()),
                api_key: "sk-primary".into(),
                model_list: "m".into(),
                ..Default::default()
            },
            "manual",
        ));
        gateway.providers.push(GatewayProvider::new(
            RelayProfile {
                id: backup_id.into(),
                name: "backup".into(),
                relay_mode: RelayMode::PureApi,
                protocol: RelayProtocol::Responses,
                base_url: format!("{}/v1", backup.uri()),
                api_key: "sk-backup".into(),
                model_list: "m".into(),
                ..Default::default()
            },
            "manual",
        ));
        gateway.groups.push(GatewayGroup {
            id: "mem-short-circuit".into(),
            name: "mem-short-circuit".into(),
            members: vec![
                GroupMember { model: format!("{primary_id}/m"), weight: 1 },
                GroupMember { model: format!("{backup_id}/m"), weight: 1 },
            ],
            ..Default::default()
        });
        gateway.bindings.insert(
            "codex".into(),
            AgentBinding {
                enabled: true,
                model: "group/mem-short-circuit".into(),
                ..Default::default()
            },
        );

        let plan =
            route::resolve_plan(&gateway, &ToolId::Codex, "group/mem-short-circuit", None).unwrap();
        let error = match open(
            &BackendSettings::default(),
            &plan,
            GatewayRequest {
                responses_body: json!({"model": "group/mem-short-circuit", "input": []}),
                anthropic: None,
                user_agent: None,
                session_headers: Default::default(),
                live_request_id: None,
                auto_retry: false,
                is_stream: false,
                upstream_path: "/responses",
                client: None,
                queue_timeout: Duration::ZERO,
            },
        )
        .await
        {
            Ok(_) => panic!("应返回 LocalMemoryPressure 短路错误"),
            Err(error) => error,
        };
        assert!(
            error
                .downcast_ref::<crate::protocol_proxy::LocalMemoryPressure>()
                .is_some(),
            "应返回 LocalMemoryPressure，实际为：{error:#}"
        );
        assert_eq!(primary.received_requests().await.unwrap().len(), 1);
        assert!(
            backup.received_requests().await.unwrap().is_empty(),
            "本地内存压力短路时不应故障转移到下一个候选"
        );
        assert_eq!(
            breaker_errors(primary_id),
            0,
            "本地内存压力不应记入候选熔断/失败"
        );
    }

    #[tokio::test]
    async fn gateway_chat_completions_pre_output_http_200_cutoff_fails_over_to_backup() {
        use crate::gateway::route;
        use crate::gateway::store::{
            AgentBinding, GatewayGroup, GatewayProvider, GatewaySettings, GroupMember,
        };
        use crate::settings::{RelayMode, RelayProfile};
        use crate::tools::ToolId;
        use serde_json::json;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let primary_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let primary_addr = primary_listener.local_addr().unwrap();
        let primary_task = tokio::spawn(async move {
            let (mut socket, _) = primary_listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = socket.read(&mut buf).await;
            socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n\
: keepalive\n\n",
                )
                .await
                .unwrap();
            drop(socket);
        });

        let backup_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let backup_addr = backup_listener.local_addr().unwrap();
        let backup_task = tokio::spawn(async move {
            let (mut socket, _) = backup_listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = socket.read(&mut buf).await;
            socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n\
data: {\"id\":\"chatcmpl-gw-ok\",\"choices\":[{\"delta\":{\"content\":\"gw backup ok\"},\"finish_reason\":\"stop\"}]}\n\n\
data: [DONE]\n\n",
                )
                .await
                .unwrap();
            socket.shutdown().await.unwrap();
        });

        let primary_id = "gw-chat-drop-primary";
        let backup_id = "gw-chat-drop-backup";
        crate::gateway::key_pool::reset(primary_id);
        crate::gateway::key_pool::reset(backup_id);

        let mut gateway = GatewaySettings::default();
        gateway.providers.push(GatewayProvider::new(
            RelayProfile {
                id: primary_id.into(),
                name: "chat-primary".into(),
                relay_mode: RelayMode::PureApi,
                protocol: RelayProtocol::ChatCompletions,
                base_url: format!("http://{primary_addr}/v1"),
                api_key: "sk-primary".into(),
                model_list: "deepseek-v4.1-flash".into(),
                ..Default::default()
            },
            "manual",
        ));
        gateway.providers.push(GatewayProvider::new(
            RelayProfile {
                id: backup_id.into(),
                name: "chat-backup".into(),
                relay_mode: RelayMode::PureApi,
                protocol: RelayProtocol::ChatCompletions,
                base_url: format!("http://{backup_addr}/v1"),
                api_key: "sk-backup".into(),
                model_list: "deepseek-v4.1-flash".into(),
                ..Default::default()
            },
            "manual",
        ));
        gateway.groups.push(GatewayGroup {
            id: "chat-drop-group".into(),
            name: "chat-drop-group".into(),
            members: vec![
                GroupMember {
                    model: format!("{primary_id}/deepseek-v4.1-flash"),
                    weight: 1,
                },
                GroupMember {
                    model: format!("{backup_id}/deepseek-v4.1-flash"),
                    weight: 1,
                },
            ],
            ..Default::default()
        });
        gateway.bindings.insert(
            "codex".into(),
            AgentBinding {
                enabled: true,
                model: "group/chat-drop-group".into(),
                ..Default::default()
            },
        );

        let plan =
            route::resolve_plan(&gateway, &ToolId::Codex, "group/chat-drop-group", None).unwrap();
        let outcome = open(
            &BackendSettings::default(),
            &plan,
            GatewayRequest {
                responses_body: json!({
                    "model": "group/chat-drop-group",
                    "stream": true,
                    "input": [{ "type": "message", "role": "user", "content": [{ "type": "input_text", "text": "hi" }] }]
                }),
                anthropic: None,
                user_agent: None,
                session_headers: Default::default(),
                live_request_id: None,
                auto_retry: false,
                is_stream: true,
                upstream_path: "/responses",
                client: None,
                queue_timeout: Duration::ZERO,
            },
        )
        .await
        .expect("主候选 Chat 流首字前断流应由网关切到备用候选");

        primary_task.await.unwrap();
        backup_task.await.unwrap();

        assert_eq!(outcome.trace.relay_id, backup_id);
        match outcome.upstream {
            GatewayUpstream::Pipeline(mut resp) => {
                let mut combined = std::mem::take(&mut resp.stream_prefix);
                combined.extend_from_slice(&resp.read_body().await.unwrap());
                let body = String::from_utf8_lossy(&combined);
                assert!(body.contains("gw backup ok"), "{body}");
            }
            GatewayUpstream::Native(_) | GatewayUpstream::Cooling(_) => {
                panic!("expected Pipeline upstream")
            }
        }
        crate::gateway::key_pool::reset(primary_id);
        crate::gateway::key_pool::reset(backup_id);
    }
}
