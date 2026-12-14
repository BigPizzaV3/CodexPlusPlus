//! 供应商详情「从上游同步」分两步（#2785）：先按上游列表算预览（只读），用户勾选后只删所选、只加所选。
//! 被删模型的价格、上下文窗口和思考等级一并清掉；默认模型被删时换成列表第一个；
//! 上游空列表不改；比对忽略大小写和 `[1M]` 窗口后缀。

use codex_plus_core::gateway::apply::{ProviderInput, create_provider};
use codex_plus_core::gateway::model_sync::{
    apply_upstream_sync, check_provider, preview_provider_models, preview_upstream_sync,
    sync_upstream_models,
};
use codex_plus_core::gateway::route::relay_models;
use codex_plus_core::gateway::store::{GatewayStore, ProviderPrice};
use codex_plus_core::gateway::subscriptions::models_or_fallback;
use codex_plus_core::relay_config::relay_profile_model;
use codex_plus_core::settings::RelayProtocol;

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| item.to_string()).collect()
}

fn price(input: f64) -> ProviderPrice {
    ProviderPrice {
        currency: "USD".into(),
        input,
        cached_input: 0.0,
        output: input,
        ..Default::default()
    }
}

/// 建一个供应商：默认模型 `default`，列表 `models`；每个模型都填上价格、窗口和思考等级。
fn setup(name: &str, default: &str, models: &[&str]) -> (tempfile::TempDir, GatewayStore, String) {
    let temp = tempfile::tempdir().unwrap();
    let store = GatewayStore::at(temp.path().join("gateway.json"));
    let input = ProviderInput {
        name: name.into(),
        base_url: "https://api.sync.test/v1".into(),
        protocol: RelayProtocol::ChatCompletions,
        keys: vec!["sk-sync-0123456789abcdefghij-SYNC".into()],
        model: default.into(),
        model_list: models.join("\n"),
        ..ProviderInput::default()
    };
    let (_, id) = create_provider(&store, &input, "custom", None).unwrap();
    store
        .update(|gateway| {
            let provider = gateway
                .providers
                .iter_mut()
                .find(|provider| provider.relay.id == id)
                .unwrap();
            let mut metadata = serde_json::Map::new();
            for (index, model) in models.iter().enumerate() {
                provider
                    .model_prices
                    .insert(model.to_string(), price(index as f64 + 1.0));
                provider.model_windows.insert(model.to_string(), 200_000);
                metadata.insert(
                    model.to_string(),
                    serde_json::json!({ "default_reasoning_level": "high" }),
                );
            }
            provider.relay.model_metadata =
                serde_json::to_string_pretty(&serde_json::Value::Object(metadata)).unwrap();
            provider.upstream_new = strings(&["hint-new"]);
            provider.upstream_gone = strings(&["hint-gone"]);
            Ok(())
        })
        .unwrap();
    (temp, store, id)
}

fn stored(store: &GatewayStore) -> String {
    std::fs::read_to_string(&store.path).unwrap()
}

fn models(store: &GatewayStore, id: &str) -> Vec<String> {
    relay_models(&store.load().unwrap().provider(id).unwrap().relay)
}

#[test]
fn preview_only_computes_and_never_writes() {
    let (_temp, store, id) = setup("Sync Preview 2785", "b", &["a", "b", "old", "long[1M]"]);
    let before = stored(&store);

    let preview = preview_upstream_sync(
        &store,
        &id,
        &strings(&["A", "b", "long", "new-1", " ", "NEW-1[1M]", "new-2"]),
    )
    .unwrap();
    // 默认模型在最前（列表里的 [1M] 后缀读出来不带）；上游的空名去掉，只差大小写 / 后缀的算同一个。
    assert_eq!(preview.current, strings(&["b", "a", "old", "long"]));
    assert_eq!(preview.default_model, "b");
    assert_eq!(preview.added, strings(&["new-1", "new-2"]));
    assert_eq!(preview.removed, strings(&["old"]));
    assert_eq!(preview.upstream.len(), 6);
    // 只读：文件一个字节都不变（包括上游检查的提示）。
    assert_eq!(stored(&store), before);
}

#[test]
fn preview_with_an_empty_upstream_fails_without_writing() {
    let (_temp, store, id) = setup("Sync Empty 2785", "a", &["a", "b"]);
    let before = stored(&store);
    let error = preview_upstream_sync(&store, &id, &strings(&["", "  "])).unwrap_err();
    assert!(format!("{error:#}").contains("列表保持不变"), "{error:#}");
    assert!(sync_upstream_models(&store, &id, &[]).is_err());
    assert_eq!(stored(&store), before);
    assert_eq!(models(&store, &id), strings(&["a", "b"]));
}

#[test]
fn applying_only_removes_and_adds_what_was_picked() {
    let (_temp, store, id) = setup(
        "Sync Apply 2785",
        "b",
        &["a", "b", "old", "older", "long[1M]"],
    );
    let preview = preview_upstream_sync(
        &store,
        &id,
        &strings(&["a", "b", "long", "new-1", "new-2", "new-3"]),
    )
    .unwrap();
    assert_eq!(preview.removed, strings(&["old", "older"]));
    assert_eq!(preview.added, strings(&["new-1", "new-2", "new-3"]));

    // 只勾了移除 old（older 取消勾选留着），只勾了新增 new-2（大小写不同、带后缀也认）。
    let (saved, changes) = apply_upstream_sync(
        &store,
        &id,
        &strings(&["OLD"]),
        &strings(&["new-2[1M]", " ", "b"]),
    )
    .unwrap();
    assert_eq!(changes.removed, strings(&["old"]));
    // 已在列表里的 b 不重复加。
    assert_eq!(changes.added, strings(&["new-2[1M]"]));
    let provider = saved.provider(&id).unwrap();
    assert_eq!(
        relay_models(&provider.relay),
        strings(&["b", "a", "older", "long", "new-2"])
    );
    // 没勾的上游新增没加进来。
    assert!(!provider.relay.model_list.contains("new-1"));
    assert!(!provider.relay.model_list.contains("new-3"));
    assert_eq!(relay_profile_model(&provider.relay), "b");
    // 被删的 old 的价格、窗口、思考等级一并清掉；留着的 older 不动。
    assert!(!provider.model_prices.contains_key("old"));
    assert!(!provider.model_windows.contains_key("old"));
    assert!(!provider.relay.model_metadata.contains("\"old\""));
    assert!(provider.model_prices.contains_key("older"));
    assert!(provider.model_windows.contains_key("older"));
    assert!(provider.relay.model_metadata.contains("\"older\""));
    // 用户看过了，清掉上游检查的提示。
    assert!(provider.upstream_new.is_empty() && provider.upstream_gone.is_empty());
    // 写盘了，重新读一样。
    assert_eq!(
        models(&store, &id),
        strings(&["b", "a", "older", "long", "new-2"])
    );
}

#[test]
fn applying_nothing_keeps_the_list() {
    let (_temp, store, id) = setup("Sync Nothing 2785", "a", &["a", "old"]);
    let (_, changes) = apply_upstream_sync(&store, &id, &[], &[]).unwrap();
    assert!(changes.added.is_empty() && changes.removed.is_empty());
    assert_eq!(models(&store, &id), strings(&["a", "old"]));
}

#[test]
fn removing_the_default_falls_back_to_the_first_remaining_model() {
    let (_temp, store, id) = setup(
        "Sync Default 2785",
        "retired",
        &["retired", "keep", "other"],
    );
    let (saved, _) =
        apply_upstream_sync(&store, &id, &strings(&["retired"]), &strings(&["fresh"])).unwrap();
    let relay = &saved.provider(&id).unwrap().relay;
    assert_eq!(relay_profile_model(relay), "keep");
    // 重新读盘后旧默认模型不能被配置快照改回来、也不能并回列表。
    assert_eq!(models(&store, &id), strings(&["keep", "other", "fresh"]));
}

#[test]
fn removing_every_model_is_refused() {
    let (_temp, store, id) = setup("Sync All Gone 2785", "a", &["a", "b"]);
    let before = stored(&store);
    assert!(apply_upstream_sync(&store, &id, &strings(&["a", "b"]), &[]).is_err());
    assert_eq!(stored(&store), before);
}

#[test]
fn window_suffix_is_ignored_when_removing() {
    // 列表里写成 big[1M] 的模型（读出来是 big）和上游的 BIG 算同一个；移除时按后缀名记的窗口一起清掉。
    let (_temp, store, id) = setup("Sync Suffix 2785", "a", &["a", "big[1M]"]);
    let preview = preview_upstream_sync(&store, &id, &strings(&["a", "BIG"])).unwrap();
    assert!(
        preview.added.is_empty() && preview.removed.is_empty(),
        "{preview:?}"
    );
    let (saved, changes) = apply_upstream_sync(&store, &id, &strings(&["big"]), &[]).unwrap();
    assert_eq!(changes.removed, strings(&["big"]));
    let provider = saved.provider(&id).unwrap();
    assert!(!provider.model_windows.contains_key("big[1M]"));
    assert_eq!(models(&store, &id), strings(&["a"]));
}

#[test]
fn full_sync_still_removes_gone_and_appends_every_new_model() {
    // 不经用户挑选的多删少补（网页导入链接加进池后自动拉模型用）保持 2ecaceac 的语义。
    let (_temp, store, id) = setup("Sync Full 2785", "b", &["a", "b", "old"]);
    let (_, diff) =
        sync_upstream_models(&store, &id, &strings(&["a", "B", "x", "y", "X[1M]"])).unwrap();
    assert_eq!(diff.removed, strings(&["old"]));
    assert_eq!(diff.added, strings(&["x", "y"]));
    assert_eq!(models(&store, &id), strings(&["b", "a", "x", "y"]));
}

// ---- 订阅账号从上游同步（#3221）--------------------------------------------

/// 把供应商改成订阅账号：订阅供应商不存 Base URL（地址请求前才指到本机适配入口）。
fn make_subscription(store: &GatewayStore, id: &str, kind: &str, credentials: serde_json::Value) {
    store
        .update(|gateway| {
            let provider = gateway
                .providers
                .iter_mut()
                .find(|provider| provider.relay.id == id)
                .unwrap();
            provider.relay.base_url = String::new();
            provider.relay.upstream_base_url = String::new();
            provider.relay.auth_contents = serde_json::json!({
                codex_plus_core::gateway::accounts::ACCOUNT_KIND_FIELD: kind,
                "account": "user@example.com",
                "credentials": credentials,
            })
            .to_string();
            Ok(())
        })
        .unwrap();
}

fn diagnostic_log() -> String {
    std::fs::read_to_string(codex_plus_core::diagnostic_log::diagnostic_log_path())
        .unwrap_or_default()
}

#[tokio::test]
async fn subscription_without_model_list_api_reports_it_instead_of_base_url() {
    let _state = crate::common::IsolatedTestState::new();
    let (_temp, store, id) = setup("Sub Factory 3221", "a", &["a", "b"]);
    // Factory 用 API Key 登录：不用刷新、不联网；它没有可查询的模型列表接口。
    make_subscription(&store, &id, "sub:factory", serde_json::json!({ "api_key": "fk-3221" }));
    let before = models(&store, &id);

    let error = preview_provider_models(&store, &id).await.unwrap_err();
    let text = format!("{error:#}");
    assert!(!text.contains("Base URL"), "{text}");
    assert!(text.contains("Factory 没有可查询的模型列表接口"), "{text}");
    assert_eq!(models(&store, &id), before);

    let log = diagnostic_log();
    assert!(log.contains("gateway.subscription_models_failed"), "{log}");
    assert!(log.contains(&id), "{log}");
    assert!(log.contains("sub:factory"), "{log}");
}

#[tokio::test]
async fn antigravity_sync_surfaces_the_credential_error() {
    let _state = crate::common::IsolatedTestState::new();
    let (_temp, store, id) = setup("Sub Antigravity 3221", "a", &["a", "b"]);
    // 凭据里没有 token：按订阅自己的刷新流程报「重新登录」，而不是去拉空的 Base URL。
    make_subscription(&store, &id, "sub:antigravity", serde_json::json!({}));
    let before = models(&store, &id);

    let error = preview_provider_models(&store, &id).await.unwrap_err();
    let text = format!("{error:#}");
    assert!(!text.contains("Base URL"), "{text}");
    assert!(text.contains("重新登录"), "{text}");

    // 后台检查同样走订阅自己的接口：失败只记检查时间，不改列表和提示。
    let error = check_provider(&store, &id).await.unwrap_err();
    assert!(!format!("{error:#}").contains("Base URL"), "{error:#}");
    let gateway = store.load().unwrap();
    let provider = gateway.provider(&id).unwrap();
    assert!(provider.models_checked_at_ms > 0);
    assert_eq!(provider.upstream_new, strings(&["hint-new"]));
    assert_eq!(models(&store, &id), before);
    assert!(diagnostic_log().contains("sub:antigravity"));
}

#[tokio::test]
async fn unknown_subscription_kind_is_named() {
    let _state = crate::common::IsolatedTestState::new();
    let (_temp, store, id) = setup("Sub Unknown 3221", "a", &["a"]);
    make_subscription(&store, &id, "sub:not-a-real-plan", serde_json::json!({}));
    let error = preview_provider_models(&store, &id).await.unwrap_err();
    let text = format!("{error:#}");
    assert!(!text.contains("Base URL"), "{text}");
    assert!(text.contains("不认识的订阅类型 sub:not-a-real-plan"), "{text}");
}

#[test]
fn lenient_subscription_models_fall_back_with_a_diagnostic() {
    let _state = crate::common::IsolatedTestState::new();
    let fallback = || strings(&["default-a", "default-b"]);
    // 拉到了就原样用，不记日志。
    assert_eq!(
        models_or_fallback("antigravity", Ok(strings(&["live"])), fallback),
        strings(&["live"])
    );
    assert!(!diagnostic_log().contains("gateway.subscription_models_fallback"));
    // 拉不到时登录、本机适配入口仍用默认列表，但要留下原因可查。
    assert_eq!(
        models_or_fallback(
            "antigravity",
            Err(anyhow::anyhow!("fetchAvailableModels 返回 503")),
            fallback
        ),
        strings(&["default-a", "default-b"])
    );
    assert_eq!(
        models_or_fallback("antigravity", Ok(Vec::new()), fallback),
        strings(&["default-a", "default-b"])
    );
    let log = diagnostic_log();
    assert!(log.contains("gateway.subscription_models_fallback"), "{log}");
    assert!(log.contains("fetchAvailableModels 返回 503"), "{log}");
    assert!(log.contains("上游没有返回模型"), "{log}");
}

async fn spawn_mock_models_server(status: &str, body: String) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let status = status.to_string();
    tokio::spawn(async move {
        if let Ok((mut stream, _)) = listener.accept().await {
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf).await;
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes()).await;
            let _ = stream.shutdown().await;
        }
    });
    format!("http://{addr}")
}

fn setup_copilot_provider(sku: &str, api_base: &str) -> (tempfile::TempDir, GatewayStore, String) {
    use codex_plus_core::gateway::accounts::{CopilotToken, copilot_relay};
    use codex_plus_core::gateway::apply::add_provider;
    let temp = tempfile::tempdir().unwrap();
    let store = GatewayStore::at(temp.path().join("gateway.json"));
    let future_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
        + 3_600_000;
    let token = CopilotToken {
        token: "tid=mock-copilot-token".to_string(),
        expires_at_ms: future_ms,
        api_base: api_base.to_string(),
        sku: sku.to_string(),
    };
    let relay = copilot_relay("student-user", "gho_mock", &token, &[]);
    let (_, id) = add_provider(&store, relay, "login:copilot", None).unwrap();
    (temp, store, id)
}

#[test]
fn copilot_student_plan_label_is_recognized() {
    use codex_plus_core::gateway::accounts::{
        CopilotToken, account_plan, copilot_plan_label, copilot_relay,
    };
    assert_eq!(
        copilot_plan_label("free_educational_quota", ""),
        "Copilot Student"
    );
    assert_eq!(
        copilot_plan_label("copilot_student_quota", ""),
        "Copilot Student"
    );
    assert_eq!(copilot_plan_label("student", ""), "Copilot Student");

    let token = CopilotToken {
        token: "tid=stu".into(),
        expires_at_ms: 0,
        api_base: "https://api.individual.githubcopilot.com".into(),
        sku: "free_educational_quota".into(),
    };
    let relay = copilot_relay("stu", "gho_x", &token, &[]);
    assert_eq!(account_plan(&relay), "Copilot Student");
}

#[tokio::test]
async fn copilot_student_sync_explains_plan_restriction_when_models_disallow_picker() {
    let body = serde_json::json!({
        "data": [
            { "id": "claude-sonnet-5.5", "model_picker_enabled": false, "capabilities": { "type": "chat" } },
            { "id": "gpt-6.1-sol", "model_picker_enabled": false, "capabilities": { "type": "chat" } }
        ]
    })
    .to_string();
    let base = spawn_mock_models_server("200 OK", body).await;
    let (_temp, store, id) = setup_copilot_provider("free_educational_quota", &base);

    let error = preview_provider_models(&store, &id).await.unwrap_err();
    let text = format!("{error:#}");
    assert!(
        text.contains("Copilot Student") && text.contains("Copilot Fusion"),
        "应明确提示 Copilot Student 套餐限制及 Copilot Fusion：{text}"
    );
}

#[tokio::test]
async fn copilot_sync_explains_picker_disabled_and_http_errors() {
    // 1) 非 Student 套餐但上游所有对话模型都禁用手动选择时，给出明确原因而非笼统「上游没有返回模型」
    let body = serde_json::json!({
        "data": [
            { "id": "gpt-6-luna", "model_picker_enabled": false, "capabilities": { "type": "chat" } }
        ]
    })
    .to_string();
    let base = spawn_mock_models_server("200 OK", body).await;
    let (_temp, store, id) = setup_copilot_provider("free_limited_copilot", &base);
    let error = preview_provider_models(&store, &id).await.unwrap_err();
    let text = format!("{error:#}");
    assert!(
        text.contains("Copilot Free") && text.contains("手动选择"),
        "应说明模型均禁用手动选择：{text}"
    );

    // 2) 上游返回非 2xx HTTP 状态码时直接透出状态码，不再吞成「上游没有返回模型」
    let base_err = spawn_mock_models_server("403 Forbidden", r#"{"message":"forbidden"}"#.into()).await;
    let (_temp2, store2, id2) = setup_copilot_provider("monthly_subscriber_quota", &base_err);
    let error = preview_provider_models(&store2, &id2).await.unwrap_err();
    let text = format!("{error:#}");
    assert!(
        text.contains("HTTP 403"),
        "HTTP 错误应直接透出状态码：{text}"
    );
}

#[test]
fn copilot_protocol_for_model_matches_gpt6_plus_series_and_explicit_overrides() {
    use codex_plus_core::gateway::accounts::{CopilotToken, copilot_relay};
    use codex_plus_core::settings::{RelayProfile, RelayProtocol};

    let token = CopilotToken {
        token: "tid=mock".into(),
        expires_at_ms: 0,
        api_base: "https://api.individual.githubcopilot.com".into(),
        sku: "monthly_subscriber_quota".into(),
    };
    let mut relay = copilot_relay("octo", "gho_x", &token, &["gpt-6.3-astra".into()]);

    // GPT-6 及以上系列（含新版本与窗口后缀）与 grok-4.7 自动路由到 /responses
    for model in [
        "gpt-6-sol",
        "gpt-6.1-sol",
        "gpt-6.1-terra",
        "gpt-6-astra",
        "gpt-6.2-astra",
        "gpt-6.3-astra",
        "gpt-6.4-astra[1M]",
        "GPT-6.3-Astra",
        "gpt-7-sol",
        "gpt-7.1-astra",
        "grok-4.7",
        "grok-4.7-fast",
    ] {
        assert_eq!(
            relay.protocol_for_model(model),
            RelayProtocol::Responses,
            "Copilot 下 {model} 应走 Responses"
        );
    }

    // 既有默认走 /chat/completions 的模型不受影响
    for model in ["gpt-5.5", "gpt-4.1", "claude-sonnet-5.5", "gemini-4-pro", "grok-4.6"] {
        assert_eq!(
            relay.protocol_for_model(model),
            RelayProtocol::ChatCompletions,
            "Copilot 下 {model} 应保持默认 ChatCompletions"
        );
    }

    // 显式 model_protocols 优先于内置规则
    relay
        .model_protocols
        .insert("gpt-6.3-astra".into(), RelayProtocol::ChatCompletions);
    relay
        .model_protocols
        .insert("custom-next-model".into(), RelayProtocol::Responses);
    assert_eq!(
        relay.protocol_for_model("gpt-6.3-astra"),
        RelayProtocol::ChatCompletions
    );
    assert_eq!(
        relay.protocol_for_model("custom-next-model[1M]"),
        RelayProtocol::Responses
    );

    // 非 Copilot 普通供应商不受 Copilot 系列规则影响
    let plain = RelayProfile {
        protocol: RelayProtocol::ChatCompletions,
        ..RelayProfile::default()
    };
    assert_eq!(
        plain.protocol_for_model("gpt-6.3-astra"),
        RelayProtocol::ChatCompletions
    );
}

#[tokio::test]
async fn copilot_sync_records_supported_endpoints_protocols_and_preserves_user_overrides() {
    use codex_plus_core::gateway::model_sync::{
        apply_upstream_sync, check_provider, preview_provider_models,
    };
    use codex_plus_core::settings::RelayProtocol;

    let body = serde_json::json!({
        "data": [
            {
                "id": "gpt-6.3-astra",
                "model_picker_enabled": true,
                "capabilities": { "type": "chat" },
                "supported_endpoints": ["/responses"]
            },
            {
                "id": "future-brand-new-model",
                "model_picker_enabled": true,
                "capabilities": { "type": "chat" },
                "supported_endpoints": ["/v1/responses/"]
            },
            {
                "id": "claude-only-messages",
                "model_picker_enabled": true,
                "capabilities": { "type": "chat" },
                "supported_endpoints": ["/messages"]
            },
            {
                "id": "claude-sonnet-5.5",
                "model_picker_enabled": true,
                "capabilities": { "type": "chat" },
                "supported_endpoints": ["/chat/completions", "/v1/messages"]
            },
            {
                "id": "gpt-6.9-chat-only",
                "model_picker_enabled": true,
                "capabilities": { "type": "chat" },
                "supported_endpoints": ["/chat/completions"]
            },
            {
                "id": "user-overridden-model",
                "model_picker_enabled": true,
                "capabilities": { "type": "chat" },
                "supported_endpoints": ["/responses"]
            }
        ]
    })
    .to_string();

    // 路径 1：check_provider 自动检查时同步上游 supported_endpoints，且不覆盖用户已有配置
    let base = spawn_mock_models_server("200 OK", body.clone()).await;
    let (_temp, store, id) = setup_copilot_provider("monthly_subscriber_quota", &base);
    store
        .update(|gateway| {
            let provider = gateway
                .providers
                .iter_mut()
                .find(|p| p.relay.id == id)
                .unwrap();
            provider.relay.model_protocols.insert(
                "user-overridden-model".into(),
                RelayProtocol::ChatCompletions,
            );
            Ok(())
        })
        .unwrap();

    check_provider(&store, &id).await.unwrap();
    let saved = store.load().unwrap();
    let relay = &saved.provider(&id).unwrap().relay;
    assert_eq!(
        relay.protocol_for_model("future-brand-new-model"),
        RelayProtocol::Responses,
        "上游仅声明 /v1/responses/ 的未知新模型应自动记录为 Responses"
    );
    assert_eq!(
        relay.protocol_for_model("claude-only-messages"),
        RelayProtocol::AnthropicMessages,
        "上游仅声明 /messages 的模型应自动记录为 AnthropicMessages"
    );
    assert_eq!(
        relay.protocol_for_model("claude-sonnet-5.5"),
        RelayProtocol::ChatCompletions
    );
    assert!(
        !relay.model_protocols.contains_key("claude-sonnet-5.5"),
        "支持 /chat/completions 的普通模型不写入冗余 model_protocols"
    );
    assert_eq!(
        relay.protocol_for_model("gpt-6.9-chat-only"),
        RelayProtocol::ChatCompletions,
        "上游明确仅声明 /chat/completions 的 GPT-6 模型应显式记录 ChatCompletions，避免系列兜底误判"
    );
    assert_eq!(
        relay.protocol_for_model("user-overridden-model"),
        RelayProtocol::ChatCompletions,
        "用户已显式配置的 model_protocols 不应被同步覆盖"
    );

    // 路径 2：preview_provider_models + apply_upstream_sync 交互式同步也能持久化 supported_endpoints
    let base2 = spawn_mock_models_server("200 OK", body).await;
    let (_temp2, store2, id2) = setup_copilot_provider("monthly_subscriber_quota", &base2);
    let preview = preview_provider_models(&store2, &id2).await.unwrap();
    assert!(preview.added.iter().any(|m| m == "future-brand-new-model"));
    apply_upstream_sync(
        &store2,
        &id2,
        &[],
        &[
            "future-brand-new-model".into(),
            "gpt-6.9-chat-only".into(),
        ],
    )
    .unwrap();
    let saved2 = store2.load().unwrap();
    let relay2 = &saved2.provider(&id2).unwrap().relay;
    assert_eq!(
        relay2.protocol_for_model("future-brand-new-model"),
        RelayProtocol::Responses,
        "交互式同步应用后应持久化上游 supported_endpoints 协议"
    );
    assert_eq!(
        relay2.protocol_for_model("gpt-6.9-chat-only"),
        RelayProtocol::ChatCompletions
    );
}

#[test]
fn update_provider_preserves_model_protocols() {
    use codex_plus_core::gateway::apply::{ProviderInput, create_provider, update_provider};
    use codex_plus_core::settings::RelayProtocol;

    let temp = tempfile::tempdir().unwrap();
    let store = GatewayStore::at(temp.path().join("gateway.json"));
    let input = ProviderInput {
        name: "My Relay".into(),
        base_url: "https://relay.example/v1".into(),
        keys: vec!["sk-test".into()],
        protocol: RelayProtocol::ChatCompletions,
        model: "gpt-6.3-astra".into(),
        model_list: "gpt-6.3-astra\nclaude-sonnet-5.5".into(),
        ..ProviderInput::default()
    };
    let (_, id) = create_provider(&store, &input, "manual", None).unwrap();
    store
        .update(|gateway| {
            let provider = gateway
                .providers
                .iter_mut()
                .find(|p| p.relay.id == id)
                .unwrap();
            provider
                .relay
                .model_protocols
                .insert("gpt-6.3-astra".into(), RelayProtocol::Responses);
            Ok(())
        })
        .unwrap();

    let mut edited = input;
    edited.name = "My Relay Renamed".into();
    let updated = update_provider(&store, &id, &edited).unwrap();
    assert_eq!(
        updated
            .provider(&id)
            .unwrap()
            .relay
            .model_protocols
            .get("gpt-6.3-astra")
            .copied(),
        Some(RelayProtocol::Responses),
        "update_provider 返回的内存状态也不应清空已有 model_protocols"
    );

    let saved = store.load().unwrap();
    let relay = &saved.provider(&id).unwrap().relay;
    assert_eq!(relay.name, "My Relay Renamed");
    assert_eq!(
        relay.model_protocols.get("gpt-6.3-astra").copied(),
        Some(RelayProtocol::Responses),
        "编辑保存供应商后不应清空已有 model_protocols"
    );
}
