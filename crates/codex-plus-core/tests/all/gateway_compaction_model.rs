//! #3142：Codex 的上下文压缩请求改发到绑定里单独指定的压缩模型。
//!
//! 用两个假上游（主模型一家、压缩模型一家）核对请求真正发给了谁、发的哪个模型；
//! 每个用例用自己的供应商 id 与模型名，Key 池、会话固定这些进程内状态互不干扰。

use codex_plus_core::gateway::compaction_model;
use codex_plus_core::gateway::pipeline::{GatewayOutcome, GatewayRequest, GatewayUpstream};
use codex_plus_core::gateway::route;
use codex_plus_core::gateway::store::{AgentBinding, GatewayProvider, GatewaySettings};
use codex_plus_core::protocol_proxy::{
    COMPACTION_SUMMARY_INSTRUCTION, ProxySessionHeaders, wrap_non_stream_response_as_compaction,
};
use codex_plus_core::settings::{BackendSettings, RelayMode, RelayProfile, RelayProtocol};
use codex_plus_core::tools::ToolId;
use serde_json::{Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn provider(id: &str, base_url: &str, model: &str, protocol: RelayProtocol) -> GatewayProvider {
    GatewayProvider {
        linked_codex_relay: None,
        owner: String::new(),
        enabled: true,
        source: String::new(),
        price: None,
        model_prices: Default::default(),
        model_windows: Default::default(),
        context_window: None,
        max_output_tokens: None,
        model_max_output_tokens: Default::default(),
        proxy: String::new(), proxy_profile_id: String::new(),
        key_rpm: None,
        key_concurrency: None,
        upstream_new: Vec::new(),
        upstream_gone: Vec::new(),
        models_checked_at_ms: 0,
        newapi_access: None,
        subscription_policy: None,
        upstream_meta: Default::default(),
        upstream_reasoning: None,
        auto_compact: Default::default(),
        relay: RelayProfile {
            id: id.to_string(),
            name: id.to_string(),
            relay_mode: RelayMode::PureApi,
            protocol,
            base_url: base_url.to_string(),
            api_key: format!("sk-{id}"),
            model_list: model.to_string(),
            ..RelayProfile::default()
        },
        extra: Default::default(),
        credentials: Default::default(),
    }
}

fn gateway(
    main: GatewayProvider,
    cheap: GatewayProvider,
    main_model: &str,
    compaction: &str,
) -> GatewaySettings {
    let mut gateway = GatewaySettings {
        providers: vec![main, cheap],
        auto_models: false,
        ..GatewaySettings::default()
    };
    gateway.bindings.insert(
        "codex".to_string(),
        AgentBinding {
            enabled: true,
            model: main_model.to_string(),
            compaction_model: compaction.to_string(),
            ..AgentBinding::default()
        },
    );
    gateway
}

/// 一家假上游：Responses 与 Chat 两个端点都按 `status` 答复。
async fn upstream(status: u16) -> MockServer {
    let server = MockServer::start().await;
    let responses = if status == 200 {
        ResponseTemplate::new(200).set_body_json(json!({
            "id": "resp_1", "object": "response", "status": "completed", "model": "m",
            "output": [{ "type": "message", "role": "assistant", "content": [{ "type": "output_text", "text": "summary" }] }]
        }))
    } else {
        ResponseTemplate::new(status).set_body_json(json!({
            "error": { "type": "invalid_request_error", "code": "model_not_found", "message": "no such model" }
        }))
    };
    let chat = if status == 200 {
        ResponseTemplate::new(200).set_body_json(json!({
            "id": "c", "object": "chat.completion", "model": "m",
            "choices": [{ "index": 0, "message": { "role": "assistant", "content": "summary" }, "finish_reason": "stop" }]
        }))
    } else {
        responses.clone()
    };
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(responses)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(chat)
        .mount(&server)
        .await;
    server
}

fn base(server: &MockServer) -> String {
    format!("{}/v1", server.uri())
}

/// Codex 的内联压缩请求：末尾是压缩提示词，不带工具。
fn inline_compaction(model: &str) -> Value {
    json!({
        "model": model,
        "tools": [],
        "reasoning": { "effort": "xhigh" },
        "input": [
            { "type": "message", "role": "user", "content": [{ "type": "input_text", "text": "修一下登录" }] },
            { "type": "message", "role": "assistant", "content": [{ "type": "output_text", "text": "改好了" }] },
            { "type": "message", "role": "user", "content": [{ "type": "input_text", "text": COMPACTION_SUMMARY_INSTRUCTION }] }
        ]
    })
}

fn remote_v2_compaction(model: &str) -> Value {
    json!({
        "model": model,
        "input": [
            { "type": "message", "role": "user", "content": [{ "type": "input_text", "text": "修一下登录" }] },
            { "type": "compaction_trigger" }
        ]
    })
}

fn ordinary(model: &str) -> Value {
    json!({
        "model": model,
        "input": [{ "type": "message", "role": "user", "content": [{ "type": "input_text", "text": "修一下登录" }] }]
    })
}

/// 按网关入口的做法经压缩模型那一层发一次，返回要记进请求日志的说明。
async fn send(gateway: &GatewaySettings, body: Value) -> Vec<String> {
    send_outcome(gateway, body).await.1
}

async fn send_outcome(gateway: &GatewaySettings, body: Value) -> (GatewayOutcome, Vec<String>) {
    let (outcome, notes) = try_send_outcome(gateway, body).await.unwrap();
    assert!(outcome.trace.attempts >= 1);
    (outcome, notes)
}

async fn try_send_outcome(
    gateway: &GatewaySettings,
    body: Value,
) -> anyhow::Result<(GatewayOutcome, Vec<String>)> {
    let model = body["model"].as_str().unwrap().to_string();
    let plan = route::resolve_plan(gateway, &ToolId::Codex, &model, None)?;
    compaction_model::open(
        &BackendSettings::default(),
        gateway,
        &ToolId::Codex,
        &plan,
        GatewayRequest {
            responses_body: body,
            anthropic: None,
            user_agent: None,
            session_headers: ProxySessionHeaders::default(),
            live_request_id: None,
            auto_retry: false,
            is_stream: false,
            upstream_path: "/responses",
            client: None,
            queue_timeout: std::time::Duration::from_secs(5),
        },
        None,
    )
    .await
}

async fn received(server: &MockServer) -> Vec<Value> {
    server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|request| serde_json::from_slice(&request.body).unwrap())
        .collect()
}

fn with_session(mut body: Value, session: &str) -> Value {
    body["conversation_id"] = json!(session);
    body
}

fn with_tools(model: &str, session: &str) -> Value {
    let mut body = with_session(ordinary(model), session);
    body["tools"] = json!([{
        "type":"function", "name":"read_example", "parameters":{"type":"object","properties":{}}
    }]);
    body["instructions"] = json!("only this session");
    body
}

#[tokio::test]
async fn gateway_local_compaction_restores_only_the_same_actual_provider_key_model_and_session() {
    let server = upstream(200).await;
    let mut main = provider("reuse-main", &base(&server), "reuse-big\nreuse-small", RelayProtocol::Responses);
    let mut other = provider("reuse-other", &base(&server), "reuse-big", RelayProtocol::Responses);
    main.relay.local_compaction_prompt_at_end = true;
    other.relay.local_compaction_prompt_at_end = true;
    other.relay.api_key = main.relay.api_key.clone();
    let model = "reuse-main/reuse-big";
    let mut gateway = gateway(main, other, model, "");
    let compact = |name: &str, thread: &str| with_session(inline_compaction(name), thread);
    send(&gateway, with_tools(model, "thread-A")).await;
    send(&gateway, compact(model, "thread-A")).await;
    send(&gateway, compact(model, "thread-B")).await;
    send(&gateway, compact("reuse-other/reuse-big", "thread-A")).await;
    send(&gateway, compact("reuse-main/reuse-small", "thread-A")).await;
    let old_key = std::mem::replace(&mut gateway.providers[0].relay.api_key, "rotated".into());
    send(&gateway, compact(model, "thread-A")).await;
    gateway.providers[0].relay.api_key = old_key;
    send(&gateway, compact(model, "thread-A")).await;
    gateway.providers[0].relay.local_compaction_prompt_at_end = false;
    send(&gateway, compact(model, "thread-A")).await;
    let calls = received(&server).await;
    assert_eq!(calls.len(), 8);
    for index in [1, 6] {
        assert_eq!(calls[index]["tools"][0]["name"], "read_example");
        assert_eq!(calls[index]["tool_choice"], "none");
        assert!(
            !calls[index]
                .as_object()
                .unwrap()
                .contains_key("parallel_tool_calls")
        );
        assert_eq!(calls[index]["instructions"], "only this session");
        assert_eq!(calls[index]["model"], "reuse-big");
    }
    for index in [2, 3, 4, 5, 7] {
        assert!(calls[index]["tools"].as_array().is_none_or(Vec::is_empty), "call {index}");
        assert_ne!(calls[index]["instructions"], "only this session", "call {index}");
    }
}

#[tokio::test]
async fn dedicated_compaction_cannot_reuse_an_unrelated_main_model_context() {
    let server = upstream(200).await;
    let mut cheap = provider("dedicated", &base(&server), "reuse-flash", RelayProtocol::Responses);
    cheap.relay.local_compaction_prompt_at_end = true;
    let gateway = gateway(
        provider("standard", &base(&server), "reuse-full", RelayProtocol::Responses),
        cheap, "reuse-full", "reuse-flash",
    );
    send(&gateway, with_tools("reuse-flash", "same-thread")).await;
    let notes = send(&gateway, with_session(inline_compaction("reuse-full"), "same-thread")).await;
    assert_eq!(notes, ["compaction_model:reuse-flash"]);
    let calls = received(&server).await;
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[1]["model"], "reuse-flash");
    assert_ne!(calls[1]["instructions"], "only this session");
    assert!(calls[1]["tools"].as_array().is_none_or(Vec::is_empty));
}

#[tokio::test]
async fn inline_compaction_goes_to_compaction_model_with_its_own_effort() {
    let (main, cheap) = (upstream(200).await, upstream(200).await);
    let mut gateway = gateway(
        provider(
            "id3142-a-main",
            &base(&main),
            "id3142-a-big",
            RelayProtocol::Responses,
        ),
        provider(
            "id3142-a-cheap",
            &base(&cheap),
            "id3142-a-flash",
            RelayProtocol::Responses,
        ),
        "id3142-a-big",
        "id3142-a-flash",
    );
    gateway
        .bindings
        .get_mut("codex")
        .unwrap()
        .compaction_reasoning_effort = "low".into();
    let notes = send(&gateway, inline_compaction("id3142-a-big")).await;
    assert_eq!(notes, vec!["compaction_model:id3142-a-flash".to_string()]);
    assert!(
        received(&main).await.is_empty(),
        "主模型那家不该收到压缩请求"
    );
    let sent = received(&cheap).await;
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["model"], "id3142-a-flash");
    assert_eq!(sent[0]["reasoning"]["effort"], "low");
}

#[tokio::test]
async fn ordinary_requests_keep_the_main_model() {
    let (main, cheap) = (upstream(200).await, upstream(200).await);
    let gateway = gateway(
        provider(
            "id3142-b-main",
            &base(&main),
            "id3142-b-big",
            RelayProtocol::Responses,
        ),
        provider(
            "id3142-b-cheap",
            &base(&cheap),
            "id3142-b-flash",
            RelayProtocol::Responses,
        ),
        "id3142-b-big",
        "id3142-b-flash",
    );
    let notes = send(&gateway, ordinary("id3142-b-big")).await;
    assert!(notes.is_empty());
    assert!(received(&cheap).await.is_empty());
    let sent = received(&main).await;
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["model"], "id3142-b-big");
}

#[tokio::test]
async fn unconfigured_binding_keeps_compaction_on_the_main_model() {
    let (main, cheap) = (upstream(200).await, upstream(200).await);
    let gateway = gateway(
        provider(
            "id3142-c-main",
            &base(&main),
            "id3142-c-big",
            RelayProtocol::Responses,
        ),
        provider(
            "id3142-c-cheap",
            &base(&cheap),
            "id3142-c-flash",
            RelayProtocol::Responses,
        ),
        "id3142-c-big",
        "",
    );
    let notes = send(&gateway, inline_compaction("id3142-c-big")).await;
    assert!(notes.is_empty());
    assert!(received(&cheap).await.is_empty());
    let sent = received(&main).await;
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["model"], "id3142-c-big");
    assert_eq!(
        sent[0]["reasoning"]["effort"], "xhigh",
        "没配置时请求原样不动"
    );
}

#[tokio::test]
async fn subscription_policy_controls_both_preflight_and_upstream_compaction_fallback() {
    use crate::common::OfficialLoopback;
    use codex_plus_core::gateway::quota::SubscriptionBlocked;
    use codex_plus_core::gateway::store::{GatewayStore, SubscriptionLimitAction as Action};

    let official = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(429).set_body_json(
            json!({"error":{"code":"usage_limit_reached"}}),
        ))
        .mount(&official)
        .await;
    let fixture = OfficialLoopback::new(&official.uri());
    for preblocked in [true, false] {
        for action in [Action::Stop, Action::NextPermitted, Action::ApiFallback] {
            let id = format!("compact-{preblocked}-{action:?}").to_lowercase();
            let api_id = format!("{id}-api");
            let model = format!("{api_id}/main");
            let api = upstream(200).await;
            let mut main = provider(&api_id, &base(&api), "main", RelayProtocol::Responses);
            main.relay.model = "main".into();
            main.relay.upstream_base_url = base(&api);
            codex_plus_core::relay_config::normalize_relay_profile_for_storage(&mut main.relay)
                .unwrap();
            let mut sub = fixture.provider(&id, "gpt-6.1-sol", action);
            sub.subscription_policy.as_mut().unwrap().default_used_percent_limit = preblocked.then_some(0);
            let settings = gateway(main, sub, &model, &format!("{id}/gpt-6.1-sol"));
            let temp = tempfile::tempdir().unwrap();
            let store = GatewayStore::at(temp.path().join("gateway.json"));
            store.save(&settings).unwrap();
            let settings = store.load().unwrap();
            let main = &settings.providers[0].relay;
            assert_eq!(main.upstream_base_url, base(&api));
            assert!(!main.api_key.is_empty());
            let before = official.received_requests().await.unwrap().len();
            let result = try_send_outcome(&settings, inline_compaction(&model)).await;
            let allowed = action == Action::ApiFallback;
            if preblocked && !allowed {
                let error = result.err().expect("应在压缩路由阶段被订阅策略拦截");
                assert_eq!(error.downcast_ref::<SubscriptionBlocked>().unwrap().action, action);
            } else {
                let (outcome, _) = result.unwrap();
                let GatewayUpstream::Pipeline(response) = outcome.upstream else {
                    panic!("期望实际请求的响应");
                };
                assert_eq!(response.status_code, if allowed { 200 } else { 429 }, "{id}");
                assert_eq!(&outcome.trace.relay_id, if allowed { &api_id } else { &id });
            }
            assert_eq!(api.received_requests().await.unwrap().len(), usize::from(allowed), "{id}");
            assert_eq!(official.received_requests().await.unwrap().len() - before, usize::from(!preblocked), "{id}");
        }
    }
}

#[tokio::test]
async fn rejected_compaction_model_falls_back_to_main_model_once() {
    let (main, cheap) = (upstream(200).await, upstream(400).await);
    let gateway = gateway(
        provider(
            "id3142-d-main",
            &base(&main),
            "id3142-d-big",
            RelayProtocol::Responses,
        ),
        provider(
            "id3142-d-cheap",
            &base(&cheap),
            "id3142-d-flash",
            RelayProtocol::Responses,
        ),
        "id3142-d-big",
        "id3142-d-flash",
    );
    let notes = send(&gateway, inline_compaction("id3142-d-big")).await;
    assert_eq!(
        notes,
        vec!["compaction_fallback:failed:id3142-d-flash".to_string()]
    );
    assert_eq!(received(&cheap).await.len(), 1, "压缩模型只试一次");
    let sent = received(&main).await;
    assert_eq!(sent.len(), 1, "回退到原模型重发一次");
    assert_eq!(sent[0]["model"], "id3142-d-big");
}

#[tokio::test]
async fn compaction_model_with_too_small_window_is_skipped() {
    let (main, cheap) = (upstream(200).await, upstream(200).await);
    let mut small = provider(
        "id3142-e-cheap",
        &base(&cheap),
        "id3142-e-flash",
        RelayProtocol::Responses,
    );
    small.model_windows.insert("id3142-e-flash".into(), 1_000);
    let gateway = gateway(
        provider(
            "id3142-e-main",
            &base(&main),
            "id3142-e-big",
            RelayProtocol::Responses,
        ),
        small,
        "id3142-e-big",
        "id3142-e-flash",
    );
    let mut body = inline_compaction("id3142-e-big");
    body["input"][1]["content"][0]["text"] = json!("很长的历史 ".repeat(2_000));
    let notes = send(&gateway, body).await;
    assert_eq!(
        notes,
        vec!["compaction_fallback:window:id3142-e-flash".to_string()]
    );
    assert!(received(&cheap).await.is_empty());
    assert_eq!(received(&main).await.len(), 1);
}

#[tokio::test]
async fn unknown_compaction_model_falls_back() {
    let (main, cheap) = (upstream(200).await, upstream(200).await);
    let gateway = gateway(
        provider(
            "id3142-f-main",
            &base(&main),
            "id3142-f-big",
            RelayProtocol::Responses,
        ),
        provider(
            "id3142-f-cheap",
            &base(&cheap),
            "id3142-f-flash",
            RelayProtocol::Responses,
        ),
        "id3142-f-big",
        "id3142-f-gone",
    );
    let notes = send(&gateway, inline_compaction("id3142-f-big")).await;
    assert_eq!(
        notes,
        vec!["compaction_fallback:unavailable:id3142-f-gone".to_string()]
    );
    assert!(received(&cheap).await.is_empty());
    assert_eq!(received(&main).await[0]["model"], "id3142-f-big");
}

/// 压缩模型在另一家 Responses 上游（#3965）：不让它签发主模型读不了的加密压缩项，改要明文摘要；
/// 主模型下一轮读到的是展开后的摘要文字。
#[tokio::test]
async fn remote_compaction_on_another_responses_provider_uses_a_text_summary() {
    let (main, cheap) = (upstream(200).await, upstream(200).await);
    let gateway = gateway(
        provider(
            "id3142-g-main",
            &base(&main),
            "id3142-g-big",
            RelayProtocol::Responses,
        ),
        provider(
            "id3142-g-cheap",
            &base(&cheap),
            "id3142-g-flash",
            RelayProtocol::Responses,
        ),
        "id3142-g-big",
        "id3142-g-flash",
    );
    let mut body = remote_v2_compaction("id3142-g-big");
    body["input"].as_array_mut().unwrap().insert(
        1,
        json!({ "type": "reasoning", "summary": [], "encrypted_content": "gAAAAABmain" }),
    );
    let (outcome, notes) = send_outcome(&gateway, body).await;
    assert_eq!(notes, vec!["compaction_model:id3142-g-flash".to_string()]);
    assert!(received(&main).await.is_empty());
    let sent = received(&cheap).await;
    assert_eq!(sent.len(), 1, "不先试探原生压缩");
    assert_eq!(sent[0]["model"], "id3142-g-flash");
    let text = sent[0]["input"].to_string();
    assert!(!text.contains("compaction_trigger") && !text.contains("gAAAAABmain"), "{text}");
    assert!(text.contains("CONTEXT CHECKPOINT COMPACTION"), "{text}");

    let GatewayUpstream::Pipeline(mut response) = outcome.upstream else {
        panic!("应走协议代理链路");
    };
    assert!(response.compaction, "答复要重组成一个 compaction 项");
    let raw = response.take_response().unwrap().bytes().await.unwrap();
    let wrapped = wrap_non_stream_response_as_compaction(&raw, "id3142-g-big").unwrap();
    let item = String::from_utf8(wrapped)
        .unwrap()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line.strip_prefix("data: ")?).ok())
        .find(|event| event["type"] == "response.completed")
        .unwrap()["response"]["output"][0]
        .clone();
    assert_eq!(item["type"], "compaction");

    let mut next = ordinary("id3142-g-big");
    next["input"].as_array_mut().unwrap().insert(0, item);
    assert!(send(&gateway, next).await.is_empty());
    let sent = received(&main).await;
    let text = sent[0]["input"].to_string();
    assert!(text.contains("summary") && !text.contains("encrypted_content"), "{text}");
}

/// 压缩模型和主模型同一家：照常走原生压缩，先把 compaction_trigger 原样交给上游。
#[tokio::test]
async fn remote_compaction_on_the_same_provider_stays_native() {
    let (main, other) = (upstream(200).await, upstream(200).await);
    let gateway = gateway(
        provider(
            "id3965-j-main",
            &base(&main),
            "id3965-j-big\nid3965-j-flash",
            RelayProtocol::Responses,
        ),
        provider(
            "id3965-j-other",
            &base(&other),
            "id3965-j-flash",
            RelayProtocol::Responses,
        ),
        "id3965-j-big",
        "id3965-j-flash",
    );
    let notes = send(&gateway, remote_v2_compaction("id3965-j-big")).await;
    assert_eq!(notes, vec!["compaction_model:id3965-j-flash".to_string()]);
    assert!(received(&other).await.is_empty(), "同名模型也不落到别家");
    let first = &received(&main).await[0];
    assert_eq!(first["model"], "id3965-j-flash");
    assert!(first["input"].to_string().contains("compaction_trigger"));
}

/// v2 远程压缩落到 Chat 上游时由 Codex++ 合成明文摘要，和模型无关，可以改发。
#[tokio::test]
async fn remote_compaction_can_move_to_a_chat_provider() {
    let (main, cheap) = (upstream(200).await, upstream(200).await);
    let gateway = gateway(
        provider(
            "id3142-h-main",
            &base(&main),
            "id3142-h-big",
            RelayProtocol::Responses,
        ),
        provider(
            "id3142-h-cheap",
            &base(&cheap),
            "id3142-h-flash",
            RelayProtocol::ChatCompletions,
        ),
        "id3142-h-big",
        "id3142-h-flash",
    );
    let notes = send(&gateway, remote_v2_compaction("id3142-h-big")).await;
    assert_eq!(notes, vec!["compaction_model:id3142-h-flash".to_string()]);
    assert!(received(&main).await.is_empty());
    let sent = received(&cheap).await;
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["model"], "id3142-h-flash");
}

/// 历史里已有主模型那家签发的原生压缩项：别家读不了，不改发。
#[tokio::test]
async fn upstream_compaction_state_stays_with_its_provider() {
    let (main, cheap) = (upstream(200).await, upstream(200).await);
    let gateway = gateway(
        provider(
            "id3142-i-main",
            &base(&main),
            "id3142-i-big",
            RelayProtocol::Responses,
        ),
        provider(
            "id3142-i-cheap",
            &base(&cheap),
            "id3142-i-flash",
            RelayProtocol::ChatCompletions,
        ),
        "id3142-i-big",
        "id3142-i-flash",
    );
    let mut body = inline_compaction("id3142-i-big");
    body["input"].as_array_mut().unwrap().insert(
        0,
        json!({ "type": "compaction", "encrypted_content": "gAAAAABnative" }),
    );
    let notes = send(&gateway, body).await;
    assert_eq!(
        notes,
        vec!["compaction_fallback:checkpoint:id3142-i-flash".to_string()]
    );
    assert!(received(&cheap).await.is_empty());
    assert_eq!(received(&main).await.len(), 1);
}

/// 远程 v2 压缩存在指定的 Responses 压缩模型时，跨主模型供应商仍应尝试它，
/// 并由压缩模型路径把无法读取的历史 checkpoint 降级成明文摘要（#4034）。
#[tokio::test]
async fn remote_v2_checkpoint_can_use_a_cross_provider_responses_compaction_model() {
    let (main, cheap) = (upstream(200).await, upstream(200).await);
    let gateway = gateway(
        provider(
            "id4034-main",
            &base(&main),
            "id4034-big",
            RelayProtocol::Responses,
        ),
        provider(
            "id4034-compaction",
            &base(&cheap),
            "id4034-flash",
            RelayProtocol::Responses,
        ),
        "id4034-big",
        "id4034-flash",
    );
    let mut body = remote_v2_compaction("id4034-big");
    body["input"].as_array_mut().unwrap().insert(
        0,
        json!({ "type": "compaction", "encrypted_content": "gAAAAABforeign" }),
    );
    let notes = send(&gateway, body).await;
    assert_eq!(notes, vec!["compaction_model:id4034-flash".to_string()]);
    assert!(received(&main).await.is_empty());
    assert_eq!(received(&cheap).await.len(), 1);
}

#[test]
fn old_bindings_read_and_write_without_compaction_fields() {
    let binding: AgentBinding = serde_json::from_value(json!({
        "enabled": true, "model": "gpt-5.5", "titleModel": "kimi/kimi-k3", "token": "t"
    }))
    .unwrap();
    assert_eq!(binding.compaction_model, "");
    assert_eq!(binding.compaction_reasoning_effort, "");
    let written = serde_json::to_value(&binding).unwrap();
    assert!(
        written.get("compactionModel").is_none(),
        "没配置时不写这个字段"
    );
    assert!(written.get("compactionReasoningEffort").is_none());

    let configured = AgentBinding {
        compaction_model: "deepseek/deepseek-v4-flash".into(),
        compaction_reasoning_effort: "low".into(),
        ..AgentBinding::default()
    };
    let written = serde_json::to_value(&configured).unwrap();
    assert_eq!(written["compactionModel"], "deepseek/deepseek-v4-flash");
    assert_eq!(written["compactionReasoningEffort"], "low");
    let read: AgentBinding = serde_json::from_value(written).unwrap();
    assert_eq!(read, configured);
}
