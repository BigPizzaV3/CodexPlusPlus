//! 聚合模式共享池供应商「最大输出 tokens」：
//!
//! - 供应商级 `max_output_tokens` 与按模型 `model_max_output_tokens` 的保存、清除与旧版 `gateway.json` 兼容；
//! - `ProviderInput` 传入 `None` 保留原值、`Some(0)` 清除、`Some(n)` 显式设置；
//! - 写进 Codex 模型目录（单家直接写入；模型组 / 自动组取成员最小值；未设置时保持原样）；
//! - 写进通用 Agent 模型目录（OpenCode / Pi / DSH / Copilot CLI 等，未设置时按窗口推算）；
//! - 请求转发层生效：
//!   - Responses 入站 → Anthropic 上游（按模型覆盖与供应商默认，未设置保持 8192 兜底）；
//!   - Anthropic 入站 → Anthropic 上游原生透传（覆盖 `max_tokens` 并在需要时夹取经典 `thinking.budget_tokens`，未设置原样透传）；
//!   - Responses 入站 → Chat Completions / Responses 上游（设置时写入 `max_tokens` / `max_output_tokens`，未设置不额外注入）。

use std::collections::BTreeMap;

use codex_plus_core::gateway::agents::{AgentEnv, FileSet, catalog_cli, catalog_core, catalog_tools, connect};
use codex_plus_core::gateway::apply::{
    ApplyContext, ProviderInput, codex_gateway_model_catalog, create_provider, enable_binding,
    refresh_enabled, set_provider_max_output_tokens, set_provider_windows, update_provider,
};
use codex_plus_core::gateway::store::{AgentBinding, GatewayGroup, GatewayStore, GroupMember, GroupMode};
use codex_plus_core::settings::{BackendSettings, RelayProtocol};
use codex_plus_core::tools::ToolId;
use codex_plus_core::tools::claude::ClaudeContext;
use serde_json::{Value, json};

struct Fixture {
    _temp: tempfile::TempDir,
    ctx: ApplyContext,
    id: String,
    path: std::path::PathBuf,
}

fn fixture(port: u16, protocol: RelayProtocol) -> Fixture {
    let temp = tempfile::tempdir().unwrap();
    let state = temp.path().join("state");
    let ctx = ApplyContext {
        gateway: GatewayStore::at(state.join("gateway.json")),
        claude: ClaudeContext {
            store_path: state.join("claude-providers.json"),
            claude_home: temp.path().join("claude"),
            backup_root: state.join("backups"),
        },
        grok_home: temp.path().join("grok"),
        codex_home: temp.path().join("codex"),
        settings: codex_plus_core::settings::SettingsStore::new(state.join("settings.json")),
        backup_root: state.join("backups"),
        port,
        agent_env: AgentEnv::at(temp.path().join("home")),
    };
    std::fs::create_dir_all(&ctx.codex_home).unwrap();
    ctx.settings
        .save(&BackendSettings {
            relay_profiles_enabled: true,
            ..BackendSettings::default()
        })
        .unwrap();
    create_provider(&ctx.gateway, &sample_input("Relay", "https://api.relay.test/v1", protocol), "", None)
        .unwrap();
    let id = ctx.gateway.load().unwrap().providers[0].relay.id.clone();
    Fixture {
        _temp: temp,
        ctx,
        id,
        path: state.join("gateway.json"),
    }
}

fn sample_input(name: &str, base_url: &str, protocol: RelayProtocol) -> ProviderInput {
    ProviderInput {
        name: name.into(),
        base_url: base_url.into(),
        protocol,
        keys: vec!["sk-test".into()],
        model: "custom-model-a".into(),
        model_list: "custom-model-a\ncustom-model-b".into(),
        ..ProviderInput::default()
    }
}

fn binding() -> AgentBinding {
    AgentBinding {
        model: "custom-model-a".into(),
        token: "gateway-token".into(),
        context_window: Some(200_000),
        ..AgentBinding::default()
    }
}

fn codex_catalog(ctx: &ApplyContext) -> Value {
    let config = std::fs::read_to_string(ctx.codex_home.join("config.toml")).unwrap();
    let parsed: toml::Value = toml::from_str(&config).unwrap();
    let pointer = parsed
        .get("model_catalog_json")
        .and_then(toml::Value::as_str)
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| panic!("网关供应商要写模型目录：{config}"));
    let path = if pointer.is_absolute() {
        pointer
    } else {
        ctx.codex_home.join(pointer)
    };
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn entry<'a>(catalog: &'a Value, slug: &str) -> &'a Value {
    catalog["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["slug"] == slug)
        .unwrap_or_else(|| panic!("目录里没有 {slug}：{catalog}"))
}

#[test]
fn create_update_and_clear_provider_max_output_tokens() {
    let Fixture { ctx, id, path, _temp } = fixture(57501, RelayProtocol::AnthropicMessages);

    // 初始未设置时 gateway.json 不多写字段，max_output_tokens_for 返回 None。
    let raw = std::fs::read_to_string(&path).unwrap();
    assert!(!raw.contains("\"maxOutputTokens\":"), "{raw}");
    assert!(!raw.contains("\"modelMaxOutputTokens\":"), "{raw}");
    let gateway = ctx.gateway.load().unwrap();
    assert_eq!(gateway.provider(&id).unwrap().max_output_tokens_for("custom-model-a"), None);

    // 通过 update_provider 设置供应商级最大输出 tokens，同时同步到 relay.anthropic_max_tokens。
    let mut input = sample_input("Relay", "https://api.relay.test/v1", RelayProtocol::AnthropicMessages);
    input.max_output_tokens = Some(16_384);
    let saved = update_provider(&ctx.gateway, &id, &input).unwrap();
    let provider = saved.provider(&id).unwrap();
    assert_eq!(provider.max_output_tokens, Some(16_384));
    assert_eq!(provider.relay.anthropic_max_tokens, 16_384);
    assert_eq!(provider.max_output_tokens_for("custom-model-a"), Some(16_384));

    // 再次编辑时不传 max_output_tokens（None）：保留原值。
    input.max_output_tokens = None;
    let saved = update_provider(&ctx.gateway, &id, &input).unwrap();
    let provider = saved.provider(&id).unwrap();
    assert_eq!(provider.max_output_tokens, Some(16_384));
    assert_eq!(provider.relay.anthropic_max_tokens, 16_384);

    // 显式传 Some(0)：清除，恢复默认行为。
    input.max_output_tokens = Some(0);
    let saved = update_provider(&ctx.gateway, &id, &input).unwrap();
    let provider = saved.provider(&id).unwrap();
    assert_eq!(provider.max_output_tokens, None);
    assert_eq!(provider.relay.anthropic_max_tokens, 0);
    assert_eq!(provider.max_output_tokens_for("custom-model-a"), None);
}

#[test]
fn per_model_and_fallback_max_output_tokens_flow_into_codex_and_agent_catalogs() {
    let _state = crate::common::IsolatedTestState::new();
    let Fixture { ctx, id, _temp, .. } = fixture(57502, RelayProtocol::ChatCompletions);

    set_provider_windows(
        &ctx.gateway,
        &id,
        [("custom-model-a".into(), 200_000), ("custom-model-b".into(), 200_000)].into(),
        None,
    )
    .unwrap();
    set_provider_max_output_tokens(
        &ctx.gateway,
        &id,
        [("Custom-Model-A[1M]".into(), 64_000)].into(),
        Some(12_000),
    )
    .unwrap();

    enable_binding(&ctx, &ToolId::Codex, binding()).unwrap();
    let catalog = codex_catalog(&ctx);
    // 按模型优先（忽略大小写与 [1M] 后缀），其余模型回落到供应商默认值。
    assert_eq!(entry(&catalog, "custom-model-a")["max_output_tokens"], 64_000);
    assert_eq!(entry(&catalog, "custom-model-b")["max_output_tokens"], 12_000);

    // 通用 Agent 接线（OpenCode / Pi / DSH / Copilot CLI）也拿到配置的最大输出 tokens。
    let gateway = ctx.gateway.load().unwrap();
    let wiring = connect::wiring(&gateway, &binding(), "opencode", ctx.port);
    let model_a = wiring.models.iter().find(|m| m.id == "custom-model-a").unwrap();
    let model_b = wiring.models.iter().find(|m| m.id == "custom-model-b").unwrap();
    assert_eq!(model_a.max_output_tokens, Some(64_000));
    assert_eq!(model_b.max_output_tokens, Some(12_000));

    let opencode_models = catalog_core::opencode_models(&wiring);
    assert_eq!(opencode_models["custom-model-a"]["limit"]["output"], 64_000);
    assert_eq!(opencode_models["custom-model-b"]["limit"]["output"], 12_000);

    let mut pi_files = FileSet::new();
    (catalog_cli::PI.write)(&ctx.agent_env, &wiring, &mut pi_files).unwrap();
    let pi_change = pi_files
        .changes()
        .unwrap()
        .into_iter()
        .find(|change| change.path.ends_with("models.json"))
        .unwrap();
    let pi_json: Value = serde_json::from_str(pi_change.after.as_deref().unwrap()).unwrap();
    let pi_models = pi_json["providers"]["codexplus"]["models"].as_array().unwrap();
    assert_eq!(
        pi_models.iter().find(|m| m["id"] == "custom-model-a").unwrap()["maxTokens"],
        64_000
    );
    assert_eq!(
        pi_models.iter().find(|m| m["id"] == "custom-model-b").unwrap()["maxTokens"],
        12_000
    );

    let mut dsh_files = FileSet::new();
    (catalog_tools::DSH.write)(&ctx.agent_env, &wiring, &mut dsh_files).unwrap();
    let dsh_change = dsh_files
        .changes()
        .unwrap()
        .into_iter()
        .find(|change| !change.path.ends_with(".env"))
        .unwrap();
    let dsh_text = dsh_change.after.as_deref().unwrap();
    assert!(dsh_text.contains("maxTokens: 64000"), "{dsh_text}");
    assert!(dsh_text.contains("maxTokens: 12000"), "{dsh_text}");

    // 清空后回到默认行为（OpenCode 回退到 output_limit(200_000) = 32_000）。
    set_provider_max_output_tokens(&ctx.gateway, &id, BTreeMap::new(), None).unwrap();
    refresh_enabled(&ctx).unwrap();
    let gateway = ctx.gateway.load().unwrap();
    let wiring = connect::wiring(&gateway, &binding(), "opencode", ctx.port);
    let opencode_models = catalog_core::opencode_models(&wiring);
    assert_eq!(opencode_models["custom-model-a"]["limit"]["output"], 32_000);
}

#[test]
fn group_and_auto_group_take_smallest_member_max_output_tokens() {
    let _state = crate::common::IsolatedTestState::new();
    let Fixture { ctx, id, _temp, .. } = fixture(57503, RelayProtocol::ChatCompletions);
    create_provider(
        &ctx.gateway,
        &sample_input("Mirror", "https://api.mirror.test/v1", RelayProtocol::ChatCompletions),
        "",
        None,
    )
    .unwrap();
    let mirror = ctx.gateway.load().unwrap().providers[1].relay.id.clone();

    set_provider_max_output_tokens(&ctx.gateway, &id, [("custom-model-a".into(), 64_000)].into(), None)
        .unwrap();
    set_provider_max_output_tokens(
        &ctx.gateway,
        &mirror,
        [("custom-model-a".into(), 16_000)].into(),
        None,
    )
    .unwrap();

    ctx.gateway
        .update(|gateway| {
            gateway.groups.push(GatewayGroup {
                id: "mix".into(),
                name: "Mix".into(),
                mode: GroupMode::InOrder,
                members: vec![
                    GroupMember {
                        model: format!("{id}/custom-model-a"),
                        weight: 1,
                    },
                    GroupMember {
                        model: format!("{mirror}/custom-model-a"),
                        weight: 1,
                    },
                ],
                ..GatewayGroup::default()
            });
            Ok(())
        })
        .unwrap();

    let gateway = ctx.gateway.load().unwrap();
    let catalog = codex_gateway_model_catalog(&gateway, &binding());
    let metadata: Value = serde_json::from_str(&catalog.model_metadata).unwrap();
    assert_eq!(metadata[format!("{id}/custom-model-a")]["max_output_tokens"], 64_000);
    assert_eq!(metadata[format!("{mirror}/custom-model-a")]["max_output_tokens"], 16_000);
    // 自动组和模型组均取成员最小值，保证每家都装得下。
    assert_eq!(metadata["custom-model-a"]["max_output_tokens"], 16_000);
    assert_eq!(metadata["group/mix"]["max_output_tokens"], 16_000);
}

/* —————————————— 请求转发层 —————————————— */

use codex_plus_core::gateway::pipeline::{self, AnthropicPassthrough, GatewayRequest};
use codex_plus_core::gateway::route;
use codex_plus_core::gateway::store::{GatewayProvider, GatewaySettings};
use codex_plus_core::protocol_proxy::ProxySessionHeaders;
use codex_plus_core::settings::{RelayMode, RelayProfile};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn pool_provider(id: &str, base_url: &str, model: &str, protocol: RelayProtocol) -> GatewayProvider {
    GatewayProvider::new(
        RelayProfile {
            id: id.to_string(),
            name: id.to_string(),
            relay_mode: RelayMode::PureApi,
            protocol,
            base_url: base_url.to_string(),
            api_key: format!("sk-{id}"),
            model_list: model.to_string(),
            ..RelayProfile::default()
        },
        "",
    )
}

fn pool_gateway(agent: &str, model: &str, provider: GatewayProvider) -> GatewaySettings {
    let mut gateway = GatewaySettings {
        providers: vec![provider],
        auto_models: false,
        ..GatewaySettings::default()
    };
    gateway.bindings.insert(
        agent.to_string(),
        AgentBinding {
            enabled: true,
            model: model.to_string(),
            ..AgentBinding::default()
        },
    );
    gateway
}

async fn mock_upstream() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "msg_1", "type": "message", "role": "assistant", "model": "m",
            "content": [{ "type": "text", "text": "ok" }],
            "stop_reason": "end_turn", "usage": { "input_tokens": 1, "output_tokens": 1 }
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "c", "object": "chat.completion", "model": "m",
            "choices": [{ "index": 0, "message": { "role": "assistant", "content": "ok" }, "finish_reason": "stop" }]
        })))
        .mount(&server)
        .await;
    server
}

fn gateway_request(responses_body: Value, native: Option<&Value>) -> GatewayRequest<'_> {
    GatewayRequest {
        responses_body,
        anthropic: native.map(|body| AnthropicPassthrough { body, beta: None }),
        user_agent: None,
        session_headers: ProxySessionHeaders::default(),
        live_request_id: None,
        auto_retry: false,
        is_stream: false,
        upstream_path: "/responses",
        client: None,
        queue_timeout: std::time::Duration::from_secs(5),
    }
}

async fn send_once(
    agent: ToolId,
    gateway: &GatewaySettings,
    model: &str,
    responses_body: Value,
    native: Option<&Value>,
    server: &MockServer,
) -> Value {
    let plan = route::resolve_plan(gateway, &agent, model, None).unwrap();
    let outcome = pipeline::open(
        &BackendSettings::default(),
        &plan,
        gateway_request(responses_body, native),
    )
    .await
    .unwrap();
    assert_eq!(outcome.trace.attempts, 1);
    if native.is_some() {
        assert!(matches!(
            outcome.upstream,
            pipeline::GatewayUpstream::Native(_)
        ));
    }
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1, "只该发出一次上游请求");
    serde_json::from_slice(&requests[0].body).unwrap()
}

fn responses_body(model: &str, max_output_tokens: Option<u64>) -> Value {
    let mut body = json!({
        "model": model,
        "input": [{ "type": "message", "role": "user", "content": [{ "type": "input_text", "text": "hi" }] }]
    });
    if let Some(limit) = max_output_tokens {
        body["max_output_tokens"] = json!(limit);
    }
    body
}

/// Responses 入站 → Anthropic 上游：按模型配置优先于供应商默认与请求自带值；未设置保持 8192 兜底。
#[tokio::test]
async fn anthropic_upstream_uses_configured_max_output_tokens() {
    let model = "claude-pmo-sonnet";
    let server = mock_upstream().await;
    let mut provider = pool_provider("pmo-anth", &server.uri(), model, RelayProtocol::AnthropicMessages);
    provider.max_output_tokens = Some(16_000);
    provider.model_max_output_tokens.insert(model.to_string(), 32_768);
    let gateway = pool_gateway("codex", model, provider);
    let sent = send_once(ToolId::Codex, &gateway, model, responses_body(model, Some(256)), None, &server).await;
    assert_eq!(sent["max_tokens"], 32_768, "{sent}");

    // 未设置时与直连默认一致：请求自带的上限照旧生效。
    let server = mock_upstream().await;
    let provider = pool_provider("pmo-anth-default", &server.uri(), model, RelayProtocol::AnthropicMessages);
    let gateway = pool_gateway("codex", model, provider);
    let sent = send_once(ToolId::Codex, &gateway, model, responses_body(model, Some(256)), None, &server).await;
    assert_eq!(sent["max_tokens"], 256, "{sent}");
}

/// Anthropic 入站原生透传：覆盖 max_tokens，经典 thinking 预算超过上限时夹到上限以内；未设置原样透传。
#[tokio::test]
async fn native_anthropic_passthrough_clamps_max_tokens_and_thinking_budget() {
    let model = "claude-pmo-native";
    let native = json!({
        "model": model,
        "max_tokens": 32_000,
        "thinking": { "type": "enabled", "budget_tokens": 16_000 },
        "messages": [{ "role": "user", "content": "hi" }]
    });
    let server = mock_upstream().await;
    let mut provider = pool_provider("pmo-native", &server.uri(), model, RelayProtocol::AnthropicMessages);
    provider.max_output_tokens = Some(8_192);
    let gateway = pool_gateway("claude", model, provider);
    let sent = send_once(ToolId::Claude, &gateway, model, responses_body(model, None), Some(&native), &server).await;
    assert_eq!(sent["max_tokens"], 8_192, "{sent}");
    assert_eq!(sent["thinking"]["budget_tokens"], 8_191, "{sent}");

    let server = mock_upstream().await;
    let provider = pool_provider("pmo-native-default", &server.uri(), model, RelayProtocol::AnthropicMessages);
    let gateway = pool_gateway("claude", model, provider);
    let sent = send_once(ToolId::Claude, &gateway, model, responses_body(model, None), Some(&native), &server).await;
    assert_eq!(sent["max_tokens"], 32_000, "{sent}");
    assert_eq!(sent["thinking"]["budget_tokens"], 16_000, "{sent}");
}

#[tokio::test]
async fn native_anthropic_image_modes_preserve_stop_sequences_and_token_limit() {
    use codex_plus_core::gateway::anthropic_inbound::anthropic_to_responses;

    let model = "claude-native-image";
    for mode in ["send-as-is", "strip", "vlm"] {
        for with_image in [false, true] {
            let server = mock_upstream().await;
            let vision = mock_upstream().await;
            let mut provider = pool_provider(
                "native-images-3973",
                &server.uri(),
                model,
                RelayProtocol::AnthropicMessages,
            );
            provider.max_output_tokens = Some(512);
            provider.relay.model_vlm = json!({(model): mode}).to_string();
            if with_image {
                provider.relay.vlm_base_url = format!("{}/v1", vision.uri());
                provider.relay.vlm_model = "vision".into();
                provider.relay.vlm_api_key = "fixture".into();
            }
            let gateway = pool_gateway("claude", model, provider);
            let image_url = format!("https://image.test/{}.png", uuid::Uuid::new_v4());
            let mut native = json!({
                "model": model, "max_tokens": 1024, "stop_sequences": ["END"],
                "messages": [{"role": "user", "content": "hello"}]
            });
            if with_image {
                native["messages"][0]["content"] = json!([
                    {"type": "text", "text": "hello"},
                    {"type": "image", "source": {"type": "url", "url": image_url}}
                ]);
            }
            let sent = send_once(
                ToolId::Claude,
                &gateway,
                model,
                anthropic_to_responses(&native).unwrap(),
                Some(&native),
                &server,
            )
            .await;
            assert_eq!(sent["max_tokens"], 512);
            assert_eq!(sent["stop_sequences"], native["stop_sequences"]);
            let calls = vision.received_requests().await.unwrap();
            assert_eq!(calls.len(), usize::from(with_image && mode == "vlm"));
            if !with_image || mode == "send-as-is" {
                assert_eq!(sent["messages"], native["messages"]);
            } else {
                let part = &sent["messages"][0]["content"][1];
                assert_eq!(part["type"], "text");
                let expected = if mode == "strip" {
                    "[图片已省略]"
                } else {
                    "[图片描述] ok"
                };
                assert!(part["text"].as_str().unwrap().contains(expected));
                assert!(!sent.to_string().contains(&image_url));
            }
        }
    }
}

#[tokio::test]
async fn native_vlm_failure_does_not_send_the_image_or_spend_primary_rpm() {
    use codex_plus_core::gateway::{anthropic_inbound::anthropic_to_responses, key_pool};

    let server = mock_upstream().await;
    let model = "claude-native-missing-vlm";
    let mut provider = pool_provider(
        model,
        &server.uri(),
        model,
        RelayProtocol::AnthropicMessages,
    );
    provider.key_rpm = Some(1);
    provider.relay.model_vlm = json!({(model): "vlm"}).to_string();
    let gateway = pool_gateway("claude", model, provider);
    let plan = route::resolve_plan(&gateway, &ToolId::Claude, model, None).unwrap();
    let native = json!({
        "model": model, "max_tokens": 100,
        "messages": [{"role": "user", "content": [
            {"type": "image", "source": {"type": "url", "url": "https://image.test/missing-vlm.png"}}
        ]}]
    });
    let request = gateway_request(anthropic_to_responses(&native).unwrap(), Some(&native));
    let result = pipeline::open(&BackendSettings::default(), &plan, request).await;
    let error = result.err().expect("缺少 VLM 配置时应返回本地错误");
    assert!(error.is::<codex_plus_core::vision::VlmPreprocessError>());
    assert!(server.received_requests().await.unwrap().is_empty());
    let candidate = &plan.candidates[0];
    assert_eq!(
        key_pool::limit_state(&candidate.key, candidate.limits, std::time::Instant::now()),
        key_pool::KeyLimitState::Free
    );
}

/// Responses 入站 → Chat Completions 上游：设了最大输出时写入 max_tokens，未设时不额外注入。
#[tokio::test]
async fn chat_upstream_gets_max_tokens_only_when_configured() {
    let model = "pmo-chat-model";
    let server = mock_upstream().await;
    let mut provider = pool_provider("pmo-chat", &format!("{}/v1", server.uri()), model, RelayProtocol::ChatCompletions);
    provider.max_output_tokens = Some(16_384);
    let gateway = pool_gateway("codex", model, provider);
    let sent = send_once(ToolId::Codex, &gateway, model, responses_body(model, None), None, &server).await;
    assert_eq!(sent["max_tokens"], 16_384, "{sent}");

    let server = mock_upstream().await;
    let provider = pool_provider("pmo-chat-default", &format!("{}/v1", server.uri()), model, RelayProtocol::ChatCompletions);
    let gateway = pool_gateway("codex", model, provider);
    let sent = send_once(ToolId::Codex, &gateway, model, responses_body(model, None), None, &server).await;
    assert!(sent.get("max_tokens").is_none(), "{sent}");
}
