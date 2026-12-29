use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use codex_plus_core::launcher::{
    CodexLaunch, LaunchHooks, LaunchOptions, ProcessWaitStrategy, launch_and_inject_with_hooks,
};
use codex_plus_core::models::{DeleteResult, DeleteStatus, ExportResult, ExportStatus, SessionRef};
use codex_plus_core::routes::{
    BridgeContext, BridgeDataService, BridgeRuntimeService, BridgeSettingsService,
    CoreRuntimeService, evaluate_extension_cdp, handle_bridge_request,
};
use codex_plus_core::agent_pet;
use codex_plus_core::settings::{BackendSettings, RelayProfile, RelayProtocol};
use codex_plus_core::status::StatusStore;
use codex_plus_core::user_scripts::UserScriptManager;
use serde_json::{Value, json};

#[tokio::test]
async fn proxy_status_bridge_uses_the_injected_helper_port() {
    use codex_plus_core::diagnostic_log::set_diagnostic_log_path_for_tests;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let _state = crate::common::global_state_lock();
    let temp = tempfile::tempdir().unwrap();
    let helper = MockServer::start().await;
    let expected = json!({
        "status": "ok",
        "requests": [{ "threadId": "test-thread", "phase": "generating" }]
    });
    Mock::given(method("POST"))
        .and(path("/proxy-status"))
        .respond_with(ResponseTemplate::new(200).set_body_json(&expected))
        .expect(1)
        .mount(&helper)
        .await;

    let ctx = test_context().with_helper_port(helper.address().port());
    set_diagnostic_log_path_for_tests(Some(temp.path().join("codex-plus.log")));
    let result = handle_bridge_request(ctx, "/proxy-status", json!({})).await;
    set_diagnostic_log_path_for_tests(None);
    assert_eq!(result, expected);
}

#[tokio::test]
async fn extension_bridge_rechecks_public_route_and_manifest_permission() {
    let denied = BridgeContext::new(
        Arc::new(FakeSettings::default().with_extension_route_permission(false)),
        Arc::new(FakeRuntime::default()),
        Arc::new(FakeData::default()),
    );
    let denied_result = handle_bridge_request(
        denied,
        "/settings/public",
        json!({
            "__codexPlusBridgeKind": "extension",
            "__codexPlusExtensionId": "example",
            "__codexPlusExtensionManifest": true,
        }),
    )
    .await;
    assert_eq!(denied_result["status"], "failed");
    assert!(denied_result["message"].as_str().unwrap().contains("permissions.routes"));

    let non_public = BridgeContext::new(
        Arc::new(FakeSettings::default().with_extension_route_permission(true)),
        Arc::new(FakeRuntime::default()),
        Arc::new(FakeData::default()),
    );
    let non_public_result = handle_bridge_request(
        non_public,
        "/settings/get",
        json!({
            "__codexPlusBridgeKind": "extension",
            "__codexPlusExtensionId": "example",
            "__codexPlusExtensionManifest": true,
        }),
    )
    .await;
    assert_eq!(non_public_result["status"], "failed");
    assert!(non_public_result["message"].as_str().unwrap().contains("未开放"));
}

#[tokio::test]
async fn proxy_status_bridge_reuses_http_client_across_polls() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let accepts = Arc::new(AtomicUsize::new(0));
    let accepts_server = accepts.clone();

    let server = tokio::spawn(async move {
        let body = r#"{"status":"ok","requests":[]}"#;
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n{}",
            body.len(),
            body
        );
        for _ in 0..2 {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            accepts_server.fetch_add(1, Ordering::SeqCst);
            let resp = response.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                loop {
                    let Ok(n) = stream.read(&mut buf).await else {
                        break;
                    };
                    if n == 0 {
                        break;
                    }
                    if stream.write_all(resp.as_bytes()).await.is_err() {
                        break;
                    }
                }
            });
        }
    });

    let ctx = test_context().with_helper_port(port);
    let first = handle_bridge_request(ctx.clone(), "/proxy-status", json!({})).await;
    let second = handle_bridge_request(ctx, "/proxy-status", json!({})).await;
    assert_eq!(first["status"], "ok");
    assert_eq!(second["status"], "ok");
    assert_eq!(
        accepts.load(Ordering::SeqCst),
        1,
        "/proxy-status 应复用共享 HTTP 客户端连接池，而非每次请求重建 Client"
    );
    server.abort();
}

#[tokio::test]
async fn thread_resume_metadata_requires_an_explicit_local_host_before_reading_storage() {
    for payload in [json!({"thread_id":"a"}), json!({"thread_id":"a","host_id":"remote"}),
        json!({"thread_id":"a","host_id":"local","hostId":"remote"})] {
        let ctx = test_context();
        let result = handle_bridge_request(ctx, "/thread-resume-model-metadata", payload).await;
        assert_eq!(result["status"], "failed");
        assert!(result["message"].as_str().unwrap().contains("local-only"));
    }
}

#[tokio::test]
async fn bridge_routes_cover_all_current_paths() {
    let ctx = test_context();

    let cases = [
        ("/settings/get", json!({})),
        ("/gateway/connection-generation", json!({})),
        ("/quota/availability", json!({})),
        ("/settings/set", json!({"providerSyncEnabled": true})),
        ("/settings/catalog", json!({})),
        ("/settings/public", json!({})),
        ("/provider-prices/public", json!({})),
        ("/model-catalog/public", json!({})),
        ("/user-scripts/list", json!({})),
        ("/user-scripts/set-enabled", json!({"enabled": false})),
        (
            "/user-scripts/set-script-enabled",
            json!({"key": "user:a.js", "enabled": false}),
        ),
        ("/user-scripts/delete", json!({"key": "user:a.js"})),
        ("/user-scripts/reload", json!({})),
        ("/user-scripts/load", json!({})),
        ("/cdp/targets", json!({})),
        ("/cdp/evaluate", json!({"kind":"avatar-overlay","expression":"1"})),
        ("/thread-goal/set-in-owner", json!({"params":{"objective":"goal"}})),
        ("/devtools/open", json!({})),
        ("/manager/open", json!({})),
        ("/manager/open-transient", json!({})),
        ("/backend/status", json!({})),
        ("/whale/balance", json!({})),
        ("/whale/session", json!({"session_id": "s1"})),
        ("/whale/history", json!({})),
        ("/whale/full", json!({"path":"/dsh-whale/size.json"})),
        ("/agent-pet/catalog", json!({})),
        ("/agent-pet/image", json!({})),
        ("/agent-pet/sound", json!({})),
        ("/agent-pet/import-sound", json!({})),
        ("/user-scripts/set-config", json!({})),
        ("/codex-model-catalog", json!({})),
        ("/codex-config-model", json!({})),
        (
            "/llm-proxy",
            json!({"url": "http://example.com", "method": "POST"}),
        ),
        ("/ads", json!({})),
        ("/script-market/list", json!({})),
        (
            "/script-market/install",
            json!({"id": "codex-relay-balance"}),
        ),
        ("/script-market/package/prepare", json!({"id": "request-toasts"})),
        ("/script-market/package/install", json!({"token": "t1", "enable": true})),
        ("/script-market/package/discard", json!({"token": "t1"})),
        ("/stepwise/settings", json!({})),
        (
            "/stepwise/generate",
            json!({"request": {"lastUserMessage": "请继续", "lastAssistantMessage": "已完成"}}),
        ),
        ("/stepwise/test", json!({})),
        (
            "/delete",
            json!({"session_id": "s1", "title": "First", "host_id": "local"}),
        ),
        ("/undo", json!({"undo_token": "undo-1"})),
        ("/session-index/repair", json!({})),
        ("/session-index/report", json!({})),
        (
            "/export-markdown",
            json!({"session_id": "s1", "title": "First"}),
        ),
        (
            "/thread-usage-history",
            json!({"session_id": "s1", "title": "First"}),
        ),
        (
            "/thread-usage-live",
            json!({"session_id": "s1", "title": "First"}),
        ),
        ("/archived-thread", json!({"title": "Archived"})),
        ("/request-log/recent", json!({"limit": 5})),
    ];

    for (path, payload) in cases {
        let result = handle_bridge_request(ctx.clone(), path, payload).await;
        assert_ne!(
            result["message"], "Unknown bridge path",
            "{path} should be routed"
        );
    }
}

#[tokio::test]
async fn gateway_connection_generation_uses_current_home_and_reports_read_errors() {
    let service = Arc::new(FakeSettings::default());
    let home = service.codex_home_dir();
    let ctx = BridgeContext::new(service.clone(), Arc::new(FakeRuntime::default()), Arc::new(FakeData));

    let initial = handle_bridge_request(ctx.clone(), "/gateway/connection-generation", json!({})).await;
    assert_eq!(initial, json!({"status": "ok", "active": false, "generation": ""}));
    let generation = codex_plus_core::gateway::connection_generation::publish(&home).unwrap();
    {
        let mut settings = service.settings.lock().unwrap();
        settings.relay_profiles_enabled = true;
        settings.active_relay_id = codex_plus_core::gateway::apply::CODEX_GATEWAY_RELAY_ID.into();
    }
    let active = handle_bridge_request(ctx.clone(), "/gateway/connection-generation", json!({})).await;
    assert_eq!(active, json!({"status": "ok", "active": true, "generation": generation}));
    service.settings.lock().unwrap().relay_profiles_enabled = false;
    let disabled = handle_bridge_request(ctx.clone(), "/gateway/connection-generation", json!({})).await;
    assert_eq!(disabled["active"], false);
    service.settings.lock().unwrap().relay_profiles_enabled = true;
    service.settings.lock().unwrap().active_relay_id = "direct".into();
    let direct = handle_bridge_request(ctx.clone(), "/gateway/connection-generation", json!({})).await;
    assert_eq!(direct["active"], false);

    let marker = home.join("codex-plus-gateway-connection-generation");
    std::fs::remove_file(&marker).unwrap();
    std::fs::create_dir(&marker).unwrap();
    let direct = handle_bridge_request(ctx.clone(), "/gateway/connection-generation", json!({})).await;
    assert_eq!(direct, json!({"status": "ok", "active": false, "generation": ""}));
    let settings = handle_bridge_request(ctx.clone(), "/settings/get", json!({})).await;
    assert_eq!(settings["activeRelayId"], "direct");
    let saved = handle_bridge_request(ctx.clone(), "/settings/set", json!({"providerSyncEnabled": true})).await;
    assert_eq!(saved["providerSyncEnabled"], true);
    service.settings.lock().unwrap().active_relay_id =
        codex_plus_core::gateway::apply::CODEX_GATEWAY_RELAY_ID.into();
    assert_eq!(
        handle_bridge_request(ctx.clone(), "/gateway/connection-generation", json!({})).await["status"],
        "failed"
    );
}

#[tokio::test]
async fn reload_route_reports_unconfirmed_result() {
    let _state = crate::common::global_state_lock();
    let temp = tempfile::tempdir().unwrap();
    codex_plus_core::diagnostic_log::set_diagnostic_log_path_for_tests(Some(temp.path().join("codex-plus.log")));
    let runtime = Arc::new(FakeRuntime::default());
    *runtime.reload_unknown.lock().unwrap() = true;
    let ctx = BridgeContext::new(
        Arc::new(FakeSettings::default()), runtime, Arc::new(FakeData),
    );
    let result = handle_bridge_request(ctx, "/user-scripts/reload", json!({})).await;
    codex_plus_core::diagnostic_log::set_diagnostic_log_path_for_tests(None);
    assert_eq!(result["status"], "unknown");
    assert!(result["message"].as_str().unwrap().contains("尚未确认"));
}

#[tokio::test]
async fn provider_prices_public_route_reads_only_projected_gateway_prices() {
    let _state = crate::common::IsolatedTestState::new();
    let settings = Arc::new(FakeSettings::default());
    let path = settings.gateway_store().path;
    let ctx = BridgeContext::new(settings, Arc::new(FakeRuntime::default()), Arc::new(FakeData));
    assert_eq!(
        handle_bridge_request(ctx.clone(), "/provider-prices/public", json!({})).await,
        json!({"providers": []})
    );
    assert!(!path.exists());

    let fixture = json!({
        "version": 4,
        "providers": [
            {
                "enabled": false,
                "relay": {"id":"stable-id","name":"Supplier","apiKey":"SECRET_KEY",
                    "baseUrl":"https://SECRET_HOST","authContents":"SECRET_AUTH"},
                "proxy":"SECRET_PROXY",
                "futurePrivate":"SECRET_EXTRA",
                "price":{"currency":"USD","input":1.0,"cachedInput":0.0,"output":3.0},
                "modelPrices":{"Model[1M]":{"currency":"CNY","input":2.0,"cachedInput":0.1,"output":4.0}}
            },
            {"relay":{"id":"no-price","name":"No price"}}
        ]
    }).to_string();
    std::fs::write(&path, &fixture).unwrap();
    let result = handle_bridge_request(ctx.clone(), "/provider-prices/public", json!({"ignored": true})).await;
    assert_eq!(result, json!({"providers": [
        {"id":"stable-id","name":"Supplier",
            "price":{"currency":"USD","input":1.0,"cachedInput":0.0,"output":3.0},
            "modelPrices":{"Model[1M]":{"currency":"CNY","input":2.0,"cachedInput":0.1,"output":4.0}}},
        {"id":"no-price","name":"No price","price":null,"modelPrices":{}}
    ]}));
    assert!(!result.to_string().contains("SECRET"));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), fixture, "只读接口不能修改网关配置");

    std::fs::write(&path, "{\"secret\":\"SECRET_CORRUPT\"").unwrap();
    let failed = handle_bridge_request(ctx, "/provider-prices/public", json!({})).await;
    assert_eq!(failed["status"], "failed");
    assert_eq!(failed["message"], "无法读取供应商配置价");
    assert!(!failed.to_string().contains("SECRET"));
    assert!(!failed.to_string().contains("gateway.json"));
}

#[tokio::test]
async fn cdp_evaluate_rejects_empty_expression_without_touching_cdp() {
    let error = evaluate_extension_cdp(1, &json!({"kind": "avatar-overlay"}))
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("expression"),
        "{error}"
    );
}

#[tokio::test]
async fn cdp_routes_are_wired_for_extensions() {
    let result = handle_bridge_request(test_context(), "/cdp/targets", json!({})).await;
    assert_eq!(result["status"], "failed");
    assert_ne!(result["message"], "Unknown bridge path");
    assert!(
        result["message"].as_str().unwrap_or("").contains("CDP targets"),
        "{}",
        result
    );
}

#[tokio::test]
async fn thread_goal_route_preserves_payload_and_checks_the_live_enhancement_switch() {
    let settings = Arc::new(FakeSettings::default());
    let runtime = Arc::new(FakeRuntime::default());
    let ctx = BridgeContext::new(settings.clone(), runtime.clone(), Arc::new(FakeData));
    let payload = json!({
        "hostId": "local", "threadId": "test-thread", "requestId": "goal-request",
        "params": { "objective": "native goal", "appendTranscriptItem": false,
            "threadSettings": { "model": "selected-model" } }
    });
    settings.settings.lock().unwrap().enhancements_enabled = false;
    let disabled = handle_bridge_request(ctx.clone(), "/thread-goal/set-in-owner", payload.clone()).await;
    assert_eq!(disabled["status"], "failed");
    assert_eq!(disabled["code"], "goal-enhancements-disabled");
    assert!(runtime.goal_payloads.lock().unwrap().is_empty());
    settings.settings.lock().unwrap().enhancements_enabled = true;
    let enabled = handle_bridge_request(ctx, "/thread-goal/set-in-owner", payload.clone()).await;
    assert_eq!(enabled["status"], "ok");
    assert_eq!(*runtime.goal_payloads.lock().unwrap(), vec![payload]);
}

#[tokio::test]
async fn thread_goal_route_redacts_unexpected_errors_and_failed_values() {
    let runtime = Arc::new(FakeRuntime::default());
    let ctx = BridgeContext::new(
        Arc::new(FakeSettings::default()), runtime.clone(), Arc::new(FakeData),
    );
    for reply in [
        Err("Runtime.evaluate: secret-token at app://-/private.js with secret-stack".to_string()),
        Ok(json!({
            "status": "failed", "code": "private-error",
            "message": "secret-token at app://-/private.js with secret-stack"
        })),
    ] {
        *runtime.goal_reply.lock().unwrap() = Some(reply);
        let response = handle_bridge_request(
            ctx.clone(), "/thread-goal/set-in-owner", json!({"session_id":"secret-session"}),
        ).await;
        assert_eq!(response, json!({
            "status": "failed", "code": "goal-forward-failed",
            "message": "会话所在窗口暂不可用，请稍后重试设置目标"
        }));
        assert!(!response.to_string().contains("secret"));
        assert!(!response.to_string().contains("app://"));
    }
}

#[tokio::test]
async fn thread_usage_routes_refuse_explicit_remote_or_ambiguous_hosts() {
    for (path, field) in [("/thread-usage-history", "history"), ("/thread-usage-live", "events")] {
        for request in [
            json!({"session_id": "s1", "host_id": "ssh:remote"}),
            json!({"session_id": "s1", "hostId": "remote"}),
            json!({"session_id": "s1", "hostId": "local", "host_id": "ssh:remote"}),
            json!({"session_id": "s1", "hostId": null}),
        ] {
            let reply = handle_bridge_request(test_context(), path, request).await;
            assert_eq!(reply["status"], "failed");
            assert_eq!(reply[field], json!([]));
        }
        let request = json!({"session_id": "s1", "hostId": "local"});
        assert_eq!(handle_bridge_request(test_context(), path, request).await["status"], "ok");
    }
}

#[tokio::test]
async fn thread_usage_live_route_returns_recent_token_events() {
    // 内置状态栏走的就是这条路由；它必须与 /thread-usage-history 分开，
    // 因为状态栏按秒级轮询，拿不动全量历史。
    let result = handle_bridge_request(
        test_context(),
        "/thread-usage-live",
        json!({"session_id": "s1", "title": "First"}),
    )
    .await;
    assert_eq!(result["status"], "ok");
    assert_eq!(result["session_id"], "s1");
    assert_eq!(result["events"][0]["cached_input_tokens"], json!(900));
    assert_eq!(result["events"][0]["context_window"], json!(258400));
}

fn settings_with_secret_profile(model_list: &str) -> BackendSettings {
    let mut settings = BackendSettings::default();
    settings.relay_profiles = vec![RelayProfile {
        id: "p1".to_string(),
        name: "Relay".to_string(),
        base_url: "https://secret-relay.example/v1".to_string(),
        upstream_base_url: "https://secret-relay.example/v1".to_string(),
        api_key: "sk-secret-key".to_string(),
        config_contents: "model = \"deepseek-v4-pro\"\nexperimental_bearer_token = \"sk-secret-key\"\n".to_string(),
        auth_contents: "{\"OPENAI_API_KEY\":\"sk-secret-key\"}".to_string(),
        context_window: "1000000".to_string(),
        auto_compact_limit: "900000".to_string(),
        model_list: model_list.to_string(),
        ..RelayProfile::default()
    }];
    settings.active_relay_id = "p1".to_string();
    settings
}

#[tokio::test]
async fn public_settings_route_exposes_active_profile_without_secrets() {
    let ctx = BridgeContext::new(
        Arc::new(FakeSettings::with_settings(settings_with_secret_profile("deepseek-v4-pro[1M]"))),
        Arc::new(FakeRuntime::default()),
        Arc::new(FakeData::default()),
    );

    let result = handle_bridge_request(ctx, "/settings/public", json!({})).await;

    assert_eq!(result["status"], "ok");
    assert_eq!(result["codexPlusVersion"], json!(codex_plus_core::version::VERSION));
    assert_eq!(result["activeProfile"]["id"], "p1");
    assert_eq!(result["activeProfile"]["name"], "Relay");
    assert_eq!(result["activeProfile"]["model"], "deepseek-v4-pro");
    assert_eq!(result["activeProfile"]["contextWindow"], "1000000");
    assert_eq!(result["activeProfile"]["autoCompactLimit"], "900000");
    assert!(result["modelCatalogFingerprint"].as_str().is_some_and(|value| !value.is_empty()));
    // 地址、Key、config / auth 内容一概不给拓展。
    let text = result.to_string();
    assert!(!text.contains("secret"), "{text}");
    assert!(result.get("relayProfiles").is_none());
}

#[tokio::test]
async fn settings_payload_fingerprint_follows_model_catalog_fields() {
    let read = |model_list: &str| {
        let ctx = BridgeContext::new(
            Arc::new(FakeSettings::with_settings(settings_with_secret_profile(model_list))),
            Arc::new(FakeRuntime::default()),
            Arc::new(FakeData::default()),
        );
        async move { handle_bridge_request(ctx, "/settings/get", json!({})).await }
    };
    let first = read("deepseek-v4-pro[1M]").await;
    let same = read("deepseek-v4-pro[1M]").await;
    let changed = read("deepseek-v4-pro[1M]\ndeepseek-v4-flash").await;

    // 页面心跳比较这两项发 relayProfile/switched、modelCatalog/changed。
    assert_eq!(first["activeRelayProfilePublic"]["id"], "p1");
    assert!(first["activeRelayProfilePublic"].get("baseUrl").is_none());
    assert_eq!(first["modelCatalogFingerprint"], same["modelCatalogFingerprint"]);
    assert_ne!(first["modelCatalogFingerprint"], changed["modelCatalogFingerprint"]);
}

#[tokio::test]
async fn internal_catalog_source_identity_tracks_connection_without_public_exposure() {
    use codex_plus_core::settings::{RelayApiKey, RelayMode};

    async fn read(settings: BackendSettings, path: &str) -> Value {
        let ctx = BridgeContext::new(
            Arc::new(FakeSettings::with_settings(settings)),
            Arc::new(FakeRuntime::default()),
            Arc::new(FakeData::default()),
        );
        handle_bridge_request(ctx, path, json!({})).await
    }
    let mut settings = settings_with_secret_profile("model");
    settings.relay_profiles[0].relay_mode = RelayMode::PureApi;
    settings.relay_profiles[0].api_keys = vec![RelayApiKey {
        id: "key".into(), name: "key".into(), api_key: "secret-a".into(),
    }];
    let first = read(settings.clone(), "/settings/get").await;
    let same = read(settings.clone(), "/settings/get").await;
    let identity = first["modelCatalogSourceIdentity"].as_str().unwrap();
    assert!(!identity.is_empty());
    assert!(!identity.contains("secret"));
    assert_eq!(first["modelCatalogSourceIdentity"], same["modelCatalogSourceIdentity"]);
    let mut changed = settings.clone();
    changed.relay_profiles[0].api_keys[0].api_key = "secret-b".into();
    assert_eq!(
        identity,
        read(changed, "/settings/get").await["modelCatalogSourceIdentity"],
        "changing credentials must not clear same-source grouping memory"
    );
    let mut changed = settings.clone();
    changed.relay_profiles[0].protocol = RelayProtocol::ChatCompletions;
    assert_ne!(identity, read(changed, "/settings/get").await["modelCatalogSourceIdentity"]);
    let mut changed = settings.clone();
    changed.relay_profiles[0].config_contents.clear();
    changed.relay_profiles[0].base_url = "https://different.example/v1".into();
    assert_ne!(identity, read(changed, "/settings/get").await["modelCatalogSourceIdentity"]);
    let mut renamed = settings.clone();
    renamed.relay_profiles[0].name = "New name".into();
    assert_eq!(identity, read(renamed, "/settings/get").await["modelCatalogSourceIdentity"]);
    assert!(read(settings, "/settings/public").await.get("modelCatalogSourceIdentity").is_none());
}

#[tokio::test]
async fn public_catalog_fingerprint_tracks_active_aggregate_members() {
    use codex_plus_core::settings::RelayMode;

    async fn read(settings: BackendSettings) -> Value {
        let ctx = BridgeContext::new(
            Arc::new(FakeSettings::with_settings(settings)),
            Arc::new(FakeRuntime::default()),
            Arc::new(FakeData::default()),
        );
        handle_bridge_request(ctx, "/settings/public", json!({})).await
    }

    let mut settings = settings_with_secret_profile("deepseek-v4-pro");
    settings.relay_profiles[0].relay_mode = RelayMode::PureApi;
    settings.relay_profiles.push(RelayProfile {
        id: "agg".into(),
        name: "Aggregate".into(),
        relay_mode: RelayMode::Aggregate,
        ..RelayProfile::default()
    });
    settings.relay_profiles.push(RelayProfile {
        id: "unrelated".into(),
        name: "Unrelated".into(),
        ..RelayProfile::default()
    });
    settings.active_relay_id = "agg".into();
    settings.active_aggregate_relay_id = "agg".into();
    settings.aggregate_relay_profiles = vec![serde_json::from_value(json!({
        "id": "agg",
        "name": "Aggregate",
        "modelAggregationEnabled": true,
        "members": [{"relayId": "p1"}]
    })).unwrap()];

    let initial = read(settings.clone()).await;
    let fingerprint = &initial["modelCatalogFingerprint"];
    assert!(!initial.to_string().contains("secret"));
    for field in ["list", "name", "metadata", "windows", "compact", "default", "tool_search", "availability"] {
        let mut changed = settings.clone();
        let member = &mut changed.relay_profiles[0];
        match field {
            "list" => member.model_list.push_str("\nnew-model"),
            "name" => member.name.push_str(" renamed"),
            "metadata" => member.model_metadata = r#"{"deepseek-v4-pro":{"display_name":"New"}}"#.into(),
            "windows" => member.model_windows = r#"{"deepseek-v4-pro":"200000"}"#.into(),
            "compact" => member.model_auto_compact = r#"{"deepseek-v4-pro":"80"}"#.into(),
            "default" => member.config_contents = "model = \"new-default\"\n".into(),
            "tool_search" => member.disable_tool_search = true,
            "availability" => {
                member.api_key.clear();
                member.auth_contents.clear();
                member.config_contents = "model = \"deepseek-v4-pro\"\n".into();
            }
            _ => unreachable!(),
        }
        assert_ne!(fingerprint, &read(changed).await["modelCatalogFingerprint"], "{field}");
    }

    let mut unrelated = settings.clone();
    unrelated.relay_profiles[2].model_list = "different".into();
    assert_eq!(fingerprint, &read(unrelated).await["modelCatalogFingerprint"]);

    let mut rotated = settings.clone();
    rotated.relay_profiles[0].api_key = "another-secret".into();
    rotated.relay_profiles[0].auth_contents = "another-secret".into();
    rotated.relay_profiles[0].upstream_base_url = "https://another-secret.example/v1".into();
    assert_eq!(fingerprint, &read(rotated).await["modelCatalogFingerprint"]);

    let mut missing = settings.clone();
    missing.relay_profiles.remove(0);
    assert_ne!(fingerprint, &read(missing).await["modelCatalogFingerprint"]);
}

#[tokio::test]
async fn public_model_catalog_route_drops_sources_and_paths() {
    struct CatalogRuntime(FakeRuntime);
    #[async_trait]
    impl BridgeRuntimeService for CatalogRuntime {
        async fn user_script_inventory(&self) -> anyhow::Result<Value> { self.0.user_script_inventory().await }
        async fn set_user_scripts_enabled(&self, enabled: bool) -> anyhow::Result<Value> { self.0.set_user_scripts_enabled(enabled).await }
        async fn set_user_script_enabled(&self, key: String, enabled: bool) -> anyhow::Result<Value> { self.0.set_user_script_enabled(key, enabled).await }
        async fn delete_user_script(&self, key: String) -> anyhow::Result<Value> { self.0.delete_user_script(key).await }
        async fn reload_user_scripts(&self) -> anyhow::Result<Value> { self.0.reload_user_scripts().await }
        async fn open_devtools(&self) -> anyhow::Result<Value> { self.0.open_devtools().await }
        async fn open_manager(&self, payload: Value) -> anyhow::Result<Value> { self.0.open_manager(payload).await }
        async fn backend_status(&self) -> anyhow::Result<Value> { self.0.backend_status().await }
        async fn ads(&self) -> anyhow::Result<Value> { self.0.ads().await }
        async fn codex_model_catalog(&self) -> anyhow::Result<Value> {
            Ok(json!({
                "status": "ok",
                "path": "/Users/someone/.codex/config.toml",
                "model": "deepseek-v4-pro",
                "default_model": "deepseek-v4-pro",
                "model_provider": "p1",
                "provider_name": "Relay",
                "service_tier": "",
                "models": ["deepseek-v4-pro"],
                "modelMetadata": {"deepseek-v4-pro": {"contextWindow": 1_000_000}},
                "sources": [{"base_url": "https://secret-relay.example/v1"}],
                "responses_api": {"status": "unknown"}
            }))
        }
    }
    let ctx = BridgeContext::new(
        Arc::new(FakeSettings::default()),
        Arc::new(CatalogRuntime(FakeRuntime::default())),
        Arc::new(FakeData::default()),
    );

    let result = handle_bridge_request(ctx, "/model-catalog/public", json!({})).await;

    assert_eq!(result["status"], "ok");
    assert_eq!(result["models"], json!(["deepseek-v4-pro"]));
    assert_eq!(result["modelMetadata"]["deepseek-v4-pro"]["contextWindow"], json!(1_000_000));
    assert!(result.get("sources").is_none());
    assert!(result.get("path").is_none());
    assert!(result.get("responses_api").is_none());
    assert!(!result.to_string().contains("secret"));
}

#[tokio::test]
async fn whale_routes_only_work_while_an_extension_declares_them() {
    // 桌宠改成了 Agent 桌宠拓展：没有启用中的拓展声明这些路由时一律不可用（不扫会话日志、不查余额、不读写图库）。
    let ctx = BridgeContext::new(
        Arc::new(FakeSettings::default()),
        Arc::new(FakeRuntime::default()),
        Arc::new(FakeData),
    );
    for route in ["/whale/balance", "/whale/session", "/whale/history", "/whale/media"] {
        let result = handle_bridge_request(ctx.clone(), route, json!({"session_id":"s1"})).await;
        assert_eq!(result["status"], "disabled", "{route}");
    }
    let result = handle_bridge_request(
        ctx,
        "/whale/full",
        json!({"path":"/dsh-whale/size.json","method":"PUT","body":{"scale":1.5}}),
    )
    .await;
    assert_eq!(result["status"], 403);

    // 声明了：与原来的内置大肥鱼一样可用，不看设置里的 agentPet，也不受「Codex 增强」总开关影响。
    let settings = BackendSettings { enhancements_enabled: false, ..BackendSettings::default() };
    let ctx = BridgeContext::new(
        Arc::new(FakeSettings::with_settings(settings).declaring_pet_routes()),
        Arc::new(FakeRuntime::default()),
        Arc::new(FakeData),
    );
    let result = handle_bridge_request(ctx.clone(), "/whale/session", json!({"session_id":"s1"})).await;
    assert_eq!(result["status"], "ok");
    assert_eq!(result["sessionId"], "s1");
    for payload in [
        json!({"session_id":"s1","hostId":"remote"}),
        json!({"session_id":"s1","hostId":"local","host_id":"ssh:remote"}),
    ] {
        let result = handle_bridge_request(ctx.clone(), "/whale/session", payload).await;
        assert_eq!(result["status"], "unavailable");
        assert_eq!(result["complete"], false);
        assert!(result["total"].is_null());
    }
    let result = handle_bridge_request(ctx.clone(), "/whale/balance", json!({})).await;
    assert_eq!(result["status"], "unsupported");
    assert!(result["balances"].as_array().unwrap().is_empty());
    // 余额设置来自拓展配置（请求里的 balance）：关掉余额查询就不再查。
    let result = handle_bridge_request(ctx.clone(), "/whale/balance", json!({"balance": {"protocol": "off"}})).await;
    assert_eq!(result["status"], "disabled");
    let media = handle_bridge_request(ctx, "/whale/media", json!({})).await;
    assert_eq!(media["status"], "ok");
    assert!(media["image"].as_str().unwrap().starts_with("data:image/png;base64,"));
    assert_eq!(media["assets"].as_object().unwrap().len(), 10);
}

#[tokio::test]
async fn whale_local_statistics_toggle_stops_both_current_and_machine_log_routes() {
    let service = Arc::new(FakeSettings::default().declaring_pet_routes());
    let path = service.whale_ledger_path();
    let ctx = BridgeContext::new(
        service,
        Arc::new(FakeRuntime::default()),
        Arc::new(FakeData),
    );
    let history = handle_bridge_request(ctx.clone(), "/whale/history", json!({})).await;
    assert_eq!(history["status"], "ok");
    let result = handle_bridge_request(
        ctx.clone(),
        "/whale/full",
        json!({"path":"/dsh-whale/size.json","method":"PUT","body":{"codexStatsOn":false}}),
    )
    .await;
    assert_eq!(result["status"], 200);
    assert!(path.exists());
    for route in ["/whale/session", "/whale/history"] {
        let result = handle_bridge_request(ctx.clone(), route, json!({"session_id":"s1"})).await;
        assert_eq!(result["status"], "disabled");
    }
    let result = handle_bridge_request(
        ctx,
        "/whale/full",
        json!({"path":"/dsh-whale/api-models.json"}),
    )
    .await;
    assert_eq!(result["body"]["codexStatsOn"], false);
}

fn agent_pet_context() -> (BridgeContext, std::path::PathBuf, std::path::PathBuf) {
    let service = Arc::new(FakeSettings::default().declaring_pet_routes());
    let cache_dir = service.agent_pet_cache_dir();
    let custom_dir = service.agent_pet_custom_dir();
    let ctx = BridgeContext::new(
        service,
        Arc::new(FakeRuntime::default()),
        Arc::new(FakeData),
    );
    (ctx, cache_dir, custom_dir)
}

#[tokio::test]
async fn agent_pet_routes_are_disabled_until_an_extension_declares_them() {
    let ctx = test_context();
    for route in ["/agent-pet/catalog", "/agent-pet/image", "/agent-pet/sound", "/agent-pet/import-sound"] {
        let result = handle_bridge_request(ctx.clone(), route, json!({"image": "fox"})).await;
        assert_eq!(result, json!({"status": "disabled"}), "{route}");
    }
}

#[tokio::test]
async fn agent_pet_image_returns_cached_data_uri_without_network() {
    let (ctx, cache_dir, _) = agent_pet_context();
    // 预先放好缓存：路由命中缓存就不会联网。
    let png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR";
    let url = agent_pet::builtin_image_url("fox", agent_pet::CDN_HOSTS[0]).unwrap();
    std::fs::create_dir_all(&cache_dir).unwrap();
    std::fs::write(
        cache_dir.join(agent_pet::cache_file_name(&url, agent_pet::ImageKind::Png)),
        png,
    )
    .unwrap();
    // 图片按拓展配置（请求参数）选择。
    let result = handle_bridge_request(ctx.clone(), "/agent-pet/image", json!({"image": "fox"})).await;
    assert_eq!(result["status"], "ok", "{result}");
    assert_eq!(result["id"], "fox");
    assert!(result["image"].as_str().unwrap().starts_with("data:image/png;base64,"));
    // 不认识的图库 id 按原来的设置规则回落到默认图片，不会拿去拼下载地址。
    let result = handle_bridge_request(ctx, "/agent-pet/image", json!({"image": "../../etc"})).await;
    assert_eq!(result["id"], agent_pet::DEFAULT_IMAGE_ID);
}

#[tokio::test]
async fn agent_pet_image_reports_invalid_custom_url() {
    let (ctx, _, _) = agent_pet_context();
    let result = handle_bridge_request(
        ctx,
        "/agent-pet/image",
        json!({"image": "custom", "customImageUrl": "http://example.com/pet.png"}),
    )
    .await;
    assert_eq!(result["status"], "failed");
    assert!(result["message"].as_str().unwrap().contains("https://"), "{result}");
}

#[tokio::test]
async fn agent_pet_sound_serves_imported_custom_files_and_reports_missing_ones() {
    let (ctx, _, custom_dir) = agent_pet_context();
    let press = agent_pet::import_custom_sound("press", b"OggS\0\x02", &custom_dir).unwrap();
    let result = handle_bridge_request(
        ctx.clone(),
        "/agent-pet/sound",
        json!({"soundSet": "custom", "customSoundPress": press}),
    )
    .await;
    assert_eq!(result["status"], "ok", "{result}");
    assert_eq!(result["key"], format!("custom:{press}:"));
    assert!(result["press"].as_str().unwrap().starts_with("data:audio/ogg;base64,"));
    assert!(result["release"].is_null());

    let result = handle_bridge_request(ctx, "/agent-pet/sound", json!({"soundSet": "custom"})).await;
    assert_eq!(result["status"], "failed");
    assert!(result["message"].as_str().unwrap().contains("还没有选择"), "{result}");
}

#[tokio::test]
async fn agent_pet_catalog_and_import_sound_serve_the_settings_ui() {
    let (ctx, _, custom_dir) = agent_pet_context();
    let catalog = handle_bridge_request(ctx.clone(), "/agent-pet/catalog", json!({})).await;
    assert_eq!(catalog["status"], "ok", "{catalog}");
    assert_eq!(catalog["images"].as_array().unwrap().len(), agent_pet::catalog().len());
    assert!(catalog["whaleImage"].as_str().unwrap().starts_with("data:image/png;base64,"));
    use base64::Engine;
    let wav = base64::engine::general_purpose::STANDARD.encode(b"RIFF\x24\0\0\0WAVEfmt ");
    let result = handle_bridge_request(ctx.clone(), "/agent-pet/import-sound", json!({"slot": "press", "data": wav})).await;
    assert_eq!(result["status"], "ok", "{result}");
    let file = result["file"].as_str().unwrap();
    assert!(file.starts_with("press-") && file.ends_with(".wav"), "{file}");
    assert!(custom_dir.join(file).is_file());
    let text = base64::engine::general_purpose::STANDARD.encode(b"<html></html>");
    for payload in [json!({"slot": "press", "data": text}), json!({"slot": "press", "data": "!!"}), json!({"slot": "other", "data": wav})] {
        let result = handle_bridge_request(ctx.clone(), "/agent-pet/import-sound", payload.clone()).await;
        assert_eq!(result["status"], "failed", "{payload}");
    }
}

#[tokio::test]
async fn llm_proxy_rejects_local_addresses() {
    let ctx = test_context();

    let result = handle_bridge_request(
        ctx,
        "/llm-proxy",
        json!({
            "url": "https://127.0.0.1/v1/chat/completions",
            "method": "POST",
            "headers": {"Authorization": "Bearer sk-test"},
            "body": "{}"
        }),
    )
    .await;

    assert_eq!(result["status"], json!("failed"));
    assert_eq!(result["message"], json!("Base URL 不得指向本机或私有网络"));
}

#[tokio::test]
async fn llm_proxy_requires_https() {
    let ctx = test_context();

    let result = handle_bridge_request(
        ctx,
        "/llm-proxy",
        json!({
            "url": "http://api.example.com/v1/chat/completions",
            "method": "POST",
            "body": "{}"
        }),
    )
    .await;

    assert_eq!(result["status"], json!("failed"));
    assert_eq!(result["message"], json!("Base URL 必须使用 HTTPS"));
}

#[tokio::test]
async fn llm_proxy_rejects_non_post_methods() {
    let ctx = test_context();

    let result = handle_bridge_request(
        ctx,
        "/llm-proxy",
        json!({
            "url": "https://api.example.com/v1/chat/completions",
            "method": "GET",
            "body": "{}"
        }),
    )
    .await;

    assert_eq!(result["status"], json!("failed"));
    assert_eq!(result["message"], json!("LLM Bridge 仅支持 POST 请求"));
}

fn enhancement_settings_catalog_file() -> Value {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("assets")
        .join("enhancement-settings.json");
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

#[tokio::test]
async fn settings_catalog_route_returns_the_single_catalog_file() {
    // 注入页的设置行只从这条路由取文案；返回的必须就是管理器 import 的那份 JSON。
    let result = handle_bridge_request(test_context(), "/settings/catalog", json!({})).await;
    assert_eq!(result, enhancement_settings_catalog_file());
    assert!(result["items"].as_array().is_some_and(|items| !items.is_empty()));
    let data_keys: Vec<&str> = result["dataSettings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|setting| setting["key"].as_str().unwrap())
        .collect();
    assert_eq!(data_keys, ["sessionSourceRules", "sessionRetentionPolicies"]);
}

#[test]
fn settings_catalog_items_map_to_real_backend_settings() {
    // 清单里的 key 就是 /settings/set 写入的字段：拼错或字段被删时这里先失败，
    // 不会等到用户在 Codex 里点了开关才发现没存上。
    let catalog = enhancement_settings_catalog_file();
    let defaults = serde_json::to_value(BackendSettings::default()).unwrap();
    let groups: Vec<&str> = catalog["groups"]
        .as_array()
        .unwrap()
        .iter()
        .map(|group| group["id"].as_str().unwrap())
        .collect();
    let mut keys = std::collections::HashSet::new();
    for item in catalog["items"].as_array().unwrap() {
        let key = item["key"].as_str().unwrap();
        assert!(keys.insert(key), "{key} 在清单里重复");
        assert!(
            groups.contains(&item["group"].as_str().unwrap()),
            "{key} 引用了不存在的分组"
        );
        let value = defaults
            .get(key)
            .unwrap_or_else(|| panic!("{key} 不是 BackendSettings 字段"));
        match item["control"].as_str().unwrap() {
            "bool" => assert!(value.is_boolean(), "{key} 应为布尔字段"),
            "select" => {
                let options: Vec<&str> = item["options"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|option| option["value"].as_str().unwrap())
                    .collect();
                assert!(
                    options.contains(&value.as_str().unwrap()),
                    "{key} 的默认值不在选项里"
                );
            }
            other => panic!("{key} 使用了未知控件类型 {other}"),
        }
    }
}

#[test]
fn settings_catalog_data_settings_map_to_real_backend_array_fields() {
    let catalog = enhancement_settings_catalog_file();
    let defaults = serde_json::to_value(BackendSettings::default()).unwrap();
    let groups = catalog["groups"].as_array().unwrap();
    let mut keys: std::collections::HashSet<&str> = catalog["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["key"].as_str().unwrap())
        .collect();
    let data_settings = catalog["dataSettings"].as_array().unwrap();
    assert_eq!(
        data_settings
            .iter()
            .map(|setting| setting["key"].as_str().unwrap())
            .collect::<std::collections::HashSet<_>>(),
        std::collections::HashSet::from(["sessionSourceRules", "sessionRetentionPolicies"])
    );
    for setting in data_settings {
        let key = setting["key"].as_str().unwrap();
        let group = setting["group"].as_str().unwrap();
        assert!(keys.insert(key), "{key} 在清单里重复");
        assert!(
            groups
                .iter()
                .any(|entry| entry["id"].as_str() == Some(group)),
            "{key} 引用了不存在的分组"
        );
        assert_eq!(group, "chat");
        assert_eq!(setting["surface"].as_str(), Some("manager"));
        assert_eq!(setting["editor"].as_str(), Some(key));
        assert!(catalog["builtins"].as_array().unwrap().iter().all(|entry| {
            entry["id"].as_str() != Some(key) && entry["setting"].as_str() != Some(key)
        }));
        for field in ["title", "description", "titleEn", "descriptionEn"] {
            assert!(
                setting[field]
                    .as_str()
                    .is_some_and(|text| !text.trim().is_empty()),
                "{key} 缺少 {field} 文案"
            );
        }
        assert!(
            defaults.get(key).and_then(Value::as_array).is_some_and(Vec::is_empty),
            "{key} 应为 BackendSettings 默认空数组字段"
        );
    }
}

#[tokio::test]
async fn settings_get_includes_runtime_codex_app_version() {
    let ctx = BridgeContext::new(
        Arc::new(FakeSettings::with_codex_app_version("26.601.21317")),
        Arc::new(FakeRuntime::default()),
        Arc::new(FakeData::default()),
    );

    let result = handle_bridge_request(ctx, "/settings/get", json!({})).await;

    assert_eq!(result["codexAppVersion"], json!("26.601.21317"));
    assert_eq!(result["activeRelaySessionProvider"], json!("custom"));
    assert_eq!(result["codexAppPluginMarketplaceUnlock"], json!(true));
    assert_eq!(result.get("codexAppForcePluginInstall"), None);
    assert_eq!(result["codexAppThreadIdBadge"], json!(false));
}

#[tokio::test]
async fn settings_get_exposes_active_openai_session_provider() {
    let settings = BackendSettings {
        relay_profiles: vec![codex_plus_core::settings::RelayProfile {
            config_contents: "model_provider = \"openai\"\n".to_string(),
            ..codex_plus_core::settings::RelayProfile::default()
        }],
        ..BackendSettings::default()
    };
    let ctx = BridgeContext::new(
        Arc::new(FakeSettings::with_settings(settings)),
        Arc::new(FakeRuntime::default()),
        Arc::new(FakeData::default()),
    );

    let result = handle_bridge_request(ctx, "/settings/get", json!({})).await;

    assert_eq!(result["activeRelaySessionProvider"], json!("openai"));
    assert_eq!(result["activeRelayCodexProvider"], json!("openai"));
}

#[tokio::test]
async fn settings_get_preserves_arbitrary_custom_provider_id() {
    let settings = BackendSettings {
        relay_profiles: vec![codex_plus_core::settings::RelayProfile {
            config_contents: "model_provider = \"ccswitch\"\n".to_string(),
            ..codex_plus_core::settings::RelayProfile::default()
        }],
        ..BackendSettings::default()
    };
    let ctx = BridgeContext::new(
        Arc::new(FakeSettings::with_settings(settings)),
        Arc::new(FakeRuntime::default()),
        Arc::new(FakeData::default()),
    );

    let result = handle_bridge_request(ctx, "/settings/get", json!({})).await;

    assert_eq!(result["activeRelaySessionProvider"], json!("custom"));
    assert_eq!(result["activeRelayCodexProvider"], json!("ccswitch"));
}

#[tokio::test]
async fn settings_get_does_not_expose_stepwise_api_key_to_renderer() {
    let settings = BackendSettings {
        codex_app_stepwise_api_key: "sk-secret".to_string(),
        ..BackendSettings::default()
    };
    let ctx = BridgeContext::new(
        Arc::new(FakeSettings::with_settings(settings)),
        Arc::new(FakeRuntime::default()),
        Arc::new(FakeData::default()),
    );

    let result = handle_bridge_request(ctx, "/settings/get", json!({})).await;

    assert!(result.get("codexAppStepwiseApiKey").is_none());
    assert_eq!(
        result["codexAppStepwiseApiKeyEnv"],
        json!("CODEX_STEPWISE_API_KEY")
    );
}

#[tokio::test]
async fn settings_set_notifies_external_settings_change_listener() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static NOTIFIED: AtomicUsize = AtomicUsize::new(0);
    codex_plus_core::settings::set_external_settings_change_listener(|| {
        NOTIFIED.fetch_add(1, Ordering::SeqCst);
    });
    let before = NOTIFIED.load(Ordering::SeqCst);

    let result = handle_bridge_request(
        test_context(),
        "/settings/set",
        json!({"providerSyncEnabled": true}),
    )
    .await;

    assert_eq!(result["providerSyncEnabled"], json!(true));
    // 同进程其它用例也可能写设置，只断言至少通知了一次。
    assert!(NOTIFIED.load(Ordering::SeqCst) > before, "Codex 写入设置后应通知管理器");
}

#[tokio::test]
async fn settings_set_does_not_persist_runtime_codex_app_version() {
    let settings = Arc::new(FakeSettings::with_codex_app_version("26.601.21317"));
    let ctx = BridgeContext::new(
        settings.clone(),
        Arc::new(FakeRuntime::default()),
        Arc::new(FakeData::default()),
    );

    let result = handle_bridge_request(
        ctx,
        "/settings/set",
        json!({
            "codexAppVersion": "1.2.3",
            "codexAppPluginMarketplaceUnlock": false
        }),
    )
    .await;

    assert_eq!(result["codexAppVersion"], json!("26.601.21317"));
    assert_eq!(result["codexAppPluginMarketplaceUnlock"], json!(false));

    let persisted = settings.settings.lock().unwrap().clone();
    let persisted_value = serde_json::to_value(persisted).unwrap();
    assert!(persisted_value.get("codexAppVersion").is_none());
}

#[tokio::test]
async fn bridge_context_core_with_app_dir_exposes_runtime_codex_app_version() {
    let temp = tempfile::tempdir().unwrap();
    let app_dir = temp
        .path()
        .join("OpenAI.Codex_26.601.21317.0_x64__abc")
        .join("app");
    std::fs::create_dir_all(&app_dir).unwrap();
    std::fs::write(app_dir.join("Codex.exe"), "").unwrap();
    let ctx = BridgeContext::core_with_data_and_app_dir(
        Arc::new(FakeRuntime::default()),
        Arc::new(FakeData::default()),
        app_dir,
    );

    let result = handle_bridge_request(ctx, "/settings/get", json!({})).await;

    assert_eq!(result["codexAppVersion"], json!("26.601.21317.0"));
}

#[tokio::test]
async fn stepwise_routes_use_settings_service() {
    let settings = BackendSettings {
        codex_app_stepwise_enabled: false,
        codex_app_stepwise_generation_mode: "manual".to_string(),
        codex_app_stepwise_direct_send: true,
        codex_app_stepwise_model: "settings-service-stepwise".to_string(),
        codex_app_stepwise_max_items: 3,
        ..BackendSettings::default()
    };
    let ctx = BridgeContext::new(
        Arc::new(FakeSettings::with_settings(settings)),
        Arc::new(FakeRuntime::default()),
        Arc::new(FakeData::default()),
    );

    let public_settings = handle_bridge_request(ctx.clone(), "/stepwise/settings", json!({})).await;
    assert_eq!(public_settings["settings"]["enabled"], json!(false));
    assert_eq!(
        public_settings["settings"]["generationMode"],
        json!("manual")
    );
    assert_eq!(
        public_settings["settings"]["answerOutlineEnabled"],
        json!(false)
    );
    assert_eq!(public_settings["settings"]["directSend"], json!(true));
    assert_eq!(
        public_settings["settings"]["model"],
        json!("settings-service-stepwise")
    );
    assert_eq!(public_settings["settings"]["maxItems"], json!(3));
    assert_eq!(
        handle_bridge_request(
            ctx.clone(),
            "/stepwise/generate",
            json!({"request": {"lastUserMessage": "请继续", "lastAssistantMessage": "已完成"}}),
        )
        .await,
        json!({
            "status": "ok",
            "disabled": true,
            "protocol": "chat_completions",
            "items": []
        })
    );
    assert_eq!(
        handle_bridge_request(ctx, "/stepwise/test", json!({})).await,
        json!({
            "status": "ok",
            "disabled": true,
            "protocol": "chat_completions",
            "items": []
        })
    );
}

#[tokio::test]
async fn unknown_bridge_path_preserves_empty_session_id_shape() {
    let result = handle_bridge_request(
        test_context(),
        "/missing",
        json!({"session_id": "should-not-leak"}),
    )
    .await;

    assert_eq!(
        result,
        json!({
            "status": "failed",
            "session_id": "",
            "message": "Unknown bridge path"
        })
    );
}

#[tokio::test]
async fn settings_routes_use_settings_service() {
    let ctx = test_context();

    let updated = handle_bridge_request(
        ctx.clone(),
        "/settings/set",
        json!({"providerSyncEnabled": true, "codexAppSessionDelete": false, "codexAppNativeFastUnlock": true, "codexAppPetRealMouseLook": true, "codexAppActivityOverlayRight": true}),
    )
    .await;
    let loaded = handle_bridge_request(ctx, "/settings/get", json!({})).await;

    assert_eq!(updated["providerSyncEnabled"], true);
    assert_eq!(updated["codexAppSessionDelete"], false);
    assert_eq!(updated["codexAppNativeFastUnlock"], true);
    assert!(updated.get("codexAppServiceTierControls").is_none());
    assert_eq!(updated["codexAppPetRealMouseLook"], true);
    assert_eq!(updated["codexAppActivityOverlayRight"], true);
    assert_eq!(loaded, updated);
}

#[tokio::test]
async fn runtime_routes_keep_user_script_inventory_shape() {
    let ctx = test_context();

    let listed = handle_bridge_request(ctx.clone(), "/user-scripts/list", json!({})).await;
    let global = handle_bridge_request(
        ctx.clone(),
        "/user-scripts/set-enabled",
        json!({"enabled": false}),
    )
    .await;
    let script = handle_bridge_request(
        ctx.clone(),
        "/user-scripts/set-script-enabled",
        json!({"key": "user:a.js", "enabled": false}),
    )
    .await;
    let loaded = handle_bridge_request(ctx.clone(), "/user-scripts/load", json!({})).await;
    let reloaded = handle_bridge_request(ctx, "/user-scripts/reload", json!({})).await;

    assert_eq!(listed["enabled"], true);
    assert_eq!(listed["scripts"][0]["key"], "builtin:demo.js");
    assert_eq!(global["enabled"], false);
    assert_eq!(script["scripts"][1]["enabled"], false);
    assert_eq!(reloaded["reloaded"], true);
    assert_eq!(loaded["reloaded"], false);
    assert_eq!(reloaded["scripts"][0]["key"], "builtin:demo.js");
}

#[tokio::test]
async fn runtime_status_devtools_repair_and_ads_routes_are_dispatched() {
    let runtime = Arc::new(FakeRuntime::default());
    let ctx = BridgeContext::new(
        Arc::new(FakeSettings::default()),
        runtime.clone(),
        Arc::new(FakeData::default()),
    );

    assert_eq!(
        handle_bridge_request(ctx.clone(), "/devtools/open", json!({})).await,
        json!({"status": "ok", "opened": true})
    );
    let manager_payload = json!({"page": "settings", "section": "stepwise"});
    assert_eq!(
        handle_bridge_request(ctx.clone(), "/manager/open", manager_payload.clone()).await,
        json!({"status": "ok", "opened": "manager"})
    );
    assert_eq!(*runtime.manager_payload.lock().unwrap(), manager_payload);

    let transient_payload = json!({"page": "settings"});
    assert_eq!(
        handle_bridge_request(
            ctx.clone(),
            "/manager/open-transient",
            transient_payload.clone(),
        )
        .await,
        json!({"status": "ok", "opened": "manager-transient"})
    );
    assert_eq!(*runtime.manager_payload.lock().unwrap(), transient_payload);
    assert_eq!(
        handle_bridge_request(ctx.clone(), "/backend/status", json!({})).await,
        json!({"status": "ok", "message": "后端已连接", "version": codex_plus_core::version::VERSION, "hideOfficialUsageAlert": false, "settingsRevision": ""})
    );
    assert_eq!(
        handle_bridge_request(ctx.clone(), "/ads", json!({})).await,
        json!({"version": 1, "ads": [{"id": "runtime-ad"}]})
    );
}

#[tokio::test]
async fn backend_status_includes_active_official_usage_alert_setting() {
    let settings = BackendSettings {
        active_relay_id: "official".to_string(),
        relay_profiles: vec![codex_plus_core::settings::RelayProfile {
            id: "official".to_string(),
            relay_mode: codex_plus_core::settings::RelayMode::Official,
            official_mix_api_key: true,
            hide_official_usage_alert: false,
            ..Default::default()
        }],
        ..Default::default()
    };
    let ctx = BridgeContext::new(
        Arc::new(FakeSettings::with_settings(settings)),
        Arc::new(FakeRuntime::default()),
        Arc::new(FakeData::default()),
    );

    let result = handle_bridge_request(ctx, "/backend/status", json!({})).await;

    assert_eq!(result["hideOfficialUsageAlert"], true);
}

#[tokio::test]
async fn backend_status_carries_settings_revision_for_heartbeat() {
    // 前端 5 秒一次的心跳靠这个字段判断设置有没有变：没变就不再拉一份 166 KB 的
    // /settings/get。字段拿不到（空串）时前端退回全量拉取，所以这里只保证「有就传对」。
    let settings = BackendSettings {
        settings_revision: "rev-42".to_string(),
        ..Default::default()
    };
    let ctx = BridgeContext::new(
        Arc::new(FakeSettings::with_settings(settings)),
        Arc::new(FakeRuntime::default()),
        Arc::new(FakeData::default()),
    );

    let result = handle_bridge_request(ctx, "/backend/status", json!({})).await;

    assert_eq!(result["settingsRevision"], "rev-42");
}

#[tokio::test]
async fn data_routes_forward_payloads_to_data_service() {
    let ctx = test_context();

    assert_eq!(
        handle_bridge_request(
            ctx.clone(),
            "/delete",
            json!({"session_id": "s1", "title": "First", "host_id": "local"}),
        )
        .await["undo_token"],
        "undo-s1"
    );
    assert_eq!(
        handle_bridge_request(ctx.clone(), "/undo", json!({"undo_token": "undo-s1"})).await,
        json!({
            "status": "undone",
            "session_id": "s1",
            "message": "undone",
            "undo_token": "undo-s1",
            "backup_path": null
        })
    );
    assert_eq!(
        handle_bridge_request(
            ctx.clone(),
            "/export-markdown",
            json!({"session_id": "s1", "title": "First"}),
        )
        .await["filename"],
        "First.md"
    );
    assert_eq!(
        handle_bridge_request(
            ctx.clone(),
            "/thread-usage-history",
            json!({"session_id": "s1", "title": "First"}),
        )
        .await,
        json!({
            "status": "ok",
            "session_id": "s1",
            "history": [
                {
                    "source": "rollout-history",
                    "conversation_id": "local:s1",
                    "turn_id": "turn-1",
                    "observed_at": "2026-06-02T05:00:00Z",
                    "usage": {
                        "inputTokens": 1200,
                        "outputTokens": 120,
                        "totalTokens": 1320,
                        "cachedTokens": 900,
                        "cacheReadTokens": 0,
                        "cacheCreationTokens": 0,
                        "contextUsed": 1320,
                        "contextLimit": 258400,
                        "hasBreakdown": true
                    }
                }
            ]
        })
    );
    assert_eq!(
        handle_bridge_request(
            ctx.clone(),
            "/archived-thread",
            json!({"title": "Archived"})
        )
        .await,
        json!({"session_id": "archived-1", "title": "Archived"})
    );
}

#[tokio::test]
async fn bridge_context_core_with_data_uses_injected_data_service() {
    let ctx = BridgeContext::core_with_data(
        Arc::new(CoreRuntimeService::new(9229, StatusStore::default())),
        Arc::new(FakeData::default()),
    );

    let result = handle_bridge_request(
        ctx,
        "/delete",
        json!({"session_id": "s1", "title": "First", "host_id": "local"}),
    )
    .await;

    assert_eq!(result["status"], "local_deleted");
    assert_eq!(result["undo_token"], "undo-s1");
    assert_ne!(
        result["message"],
        "Delete service is not wired in core launcher hooks"
    );
}

#[tokio::test]
async fn user_script_manager_scans_and_persists_inventory_shape() {
    let temp = tempfile::tempdir().unwrap();
    let builtin_dir = temp.path().join("builtin");
    let user_dir = temp.path().join("user");
    std::fs::create_dir_all(&builtin_dir).unwrap();
    std::fs::write(builtin_dir.join("demo.js"), "window.demo = true;").unwrap();
    std::fs::create_dir_all(&user_dir).unwrap();
    std::fs::write(user_dir.join("a.js"), "window.a = true;").unwrap();
    std::fs::write(user_dir.join("ignore.txt"), "not js").unwrap();
    let manager = UserScriptManager::new(
        builtin_dir.clone(),
        user_dir.clone(),
        temp.path().join("user_scripts.json"),
    );

    let listed = manager.inventory().unwrap();
    manager.set_global_enabled(false).unwrap();
    let disabled = manager.inventory().unwrap();
    manager.set_script_enabled("user:a.js", false).unwrap();
    let script_disabled = manager.inventory().unwrap();
    manager.delete_user_script("user:a.js").unwrap();
    let deleted = manager.inventory().unwrap();

    assert_eq!(listed["enabled"], true);
    assert_eq!(
        listed["builtin_dir"].as_str().unwrap(),
        builtin_dir.to_string_lossy()
    );
    assert_eq!(
        listed["user_dir"].as_str().unwrap(),
        user_dir.to_string_lossy()
    );
    assert_eq!(listed["scripts"][0]["key"], "builtin:demo.js");
    assert_eq!(listed["scripts"][0]["source"], "builtin");
    assert_eq!(listed["scripts"][0]["enabled"], true);
    assert_eq!(listed["scripts"][0]["status"], "not_loaded");
    assert_eq!(listed["scripts"][0]["error"], "");
    assert_eq!(listed["scripts"][1]["key"], "user:a.js");
    assert_eq!(disabled["enabled"], false);
    assert_eq!(disabled["scripts"][0]["status"], "disabled");
    assert_eq!(script_disabled["scripts"][1]["enabled"], false);
    assert_eq!(deleted["scripts"].as_array().unwrap().len(), 1);
    assert!(!user_dir.join("a.js").exists());
    assert_eq!(
        serde_json::from_str::<Value>(
            &std::fs::read_to_string(temp.path().join("user_scripts.json")).unwrap()
        )
        .unwrap(),
        json!({"enabled": false, "scripts": {}, "claude_scripts": {}})
    );
}

#[tokio::test]
async fn delete_refuses_remote_and_unknown_hosts_instead_of_local_fallback() {
    let ctx = test_context();
    for host in [
        json!(null),
        json!(""),
        json!("remote-ssh:fixture"),
        json!({"id":"local"}),
    ] {
        let result = handle_bridge_request(
            ctx.clone(),
            "/delete",
            json!({
                "session_id": "s1", "title": "Same ID on another host", "host_id": host,
            }),
        )
        .await;
        // FakeData 必定返回 local_deleted/undo-s1，失败说明没有进入本地服务。
        assert_eq!(result["status"], "failed");
        assert!(result.get("undo_token").is_none());
    }
    let conflict = handle_bridge_request(
        ctx.clone(),
        "/delete",
        json!({
            "session_id":"s1", "host_id":"local", "hostId":"remote-ssh:fixture",
        }),
    )
    .await;
    assert_eq!(conflict["status"], "failed");
    assert!(conflict.get("undo_token").is_none());
    let local = handle_bridge_request(
        ctx,
        "/delete",
        json!({
            "session_id":"s1", "title":"Local", "hostId":"local",
        }),
    )
    .await;
    assert_eq!(local["status"], "local_deleted");
    assert_eq!(local["undo_token"], "undo-s1");
}

#[tokio::test]
async fn sidebar_and_manager_share_extension_config_and_runtime_status() {
    let temp = tempfile::tempdir().unwrap();
    let user_dir = temp.path().join("user");
    let package = user_dir.join("sync-demo");
    std::fs::create_dir_all(&package).unwrap();
    std::fs::write(package.join("codexpp.json"), json!({
        "id": "sync-demo", "name": "Sync demo", "version": "1.0.0",
        "renderer": "main.js",
        "config": {
            "count": { "type": "number", "default": 1 },
            "color": { "type": "string", "default": "red" }
        }
    }).to_string()).unwrap();
    std::fs::write(package.join("main.js"), "window.demo = true;").unwrap();
    let manager = UserScriptManager::new(
        temp.path().join("builtin"), user_dir, temp.path().join("user_scripts.json"),
    );
    let key = "user:sync-demo";
    manager.set_script_enabled(key, true).unwrap();
    manager.set_extension_config(key, json!({"color":"green"}).as_object().unwrap()).unwrap();
    let ctx = BridgeContext::new(
        Arc::new(FakeSettings::default()),
        Arc::new(CoreRuntimeService::new(9229, StatusStore::default()).with_user_scripts(manager.clone())),
        Arc::new(FakeData::default()),
    );
    let saved = handle_bridge_request(ctx.clone(), "/user-scripts/set-config",
        json!({"key":key, "values":{"count":2}, "merge":true})).await;
    assert_eq!(saved["config"], json!({"count":2, "color":"green"}));
    assert_eq!(manager.effective_extension_config(key).unwrap(), saved["config"]);
    let listed = handle_bridge_request(ctx, "/user-scripts/list",
        json!({"runtime_status":{"user:sync-demo":{"status":"loaded"}}})).await;
    assert_eq!(listed["scripts"][0]["status"], "loaded");
    assert_eq!(listed["scripts"][0]["package"]["config"], saved["config"]);
}

#[tokio::test]
async fn user_script_inventory_merges_renderer_runtime_status() {
    let temp = tempfile::tempdir().unwrap();
    let builtin_dir = temp.path().join("builtin");
    let user_dir = temp.path().join("user");
    std::fs::create_dir_all(&builtin_dir).unwrap();
    std::fs::create_dir_all(&user_dir).unwrap();
    std::fs::write(user_dir.join("loaded.js"), "window.loaded = true;").unwrap();
    std::fs::write(user_dir.join("failed.js"), "throw new Error('boom');").unwrap();
    let manager =
        UserScriptManager::new(builtin_dir, user_dir, temp.path().join("user_scripts.json"));
    let runtime_status = json!({
        "user:loaded.js": {"status": "loaded", "error": ""},
        "user:failed.js": {"status": "failed", "error": "boom"}
    });

    let inventory = manager
        .inventory_with_runtime_status(Some(&runtime_status))
        .unwrap();
    let scripts = inventory["scripts"].as_array().unwrap();
    let loaded = scripts
        .iter()
        .find(|script| script["key"] == "user:loaded.js")
        .unwrap();
    let failed = scripts
        .iter()
        .find(|script| script["key"] == "user:failed.js")
        .unwrap();

    assert_eq!(loaded["status"], "loaded");
    assert_eq!(loaded["error"], "");
    assert_eq!(failed["status"], "failed");
    assert_eq!(failed["error"], "boom");
}

/// #2919：拓展包是文件夹，卸载时整个移进废纸篓（可找回），不做递归删除；配置里的记录一并去掉。
#[test]
fn deleting_an_extension_package_moves_the_folder_to_trash() {
    let temp = tempfile::tempdir().unwrap();
    let builtin_dir = temp.path().join("builtin");
    let user_dir = temp.path().join("user");
    let trash = temp.path().join("trash");
    std::fs::create_dir_all(&builtin_dir).unwrap();
    std::fs::create_dir_all(user_dir.join("my-pack")).unwrap();
    std::fs::write(user_dir.join("my-pack").join("main.js"), "window.pack = true;").unwrap();
    let manager = UserScriptManager::new(builtin_dir, user_dir.clone(), temp.path().join("user_scripts.json"));
    manager.set_script_enabled("user:my-pack", true).unwrap();

    let config = manager.delete_user_script_with_trash("user:my-pack", &trash).unwrap();

    assert!(!user_dir.join("my-pack").exists(), "拓展包从用户目录里移走");
    assert!(trash.join("my-pack").join("main.js").exists(), "整个文件夹在废纸篓里，可以找回");
    assert!(!config.scripts.contains_key("user:my-pack"), "配置里的启用记录一并去掉");
    // 不能借路径跳出用户目录。
    assert!(manager.delete_user_script_with_trash("user:../builtin", &trash).is_err());
}

#[tokio::test]
async fn user_script_manager_deletes_market_script_metadata_and_rejects_builtin_delete() {
    let temp = tempfile::tempdir().unwrap();
    let builtin_dir = temp.path().join("builtin");
    let user_dir = temp.path().join("user");
    std::fs::create_dir_all(&builtin_dir).unwrap();
    std::fs::write(builtin_dir.join("demo.js"), "window.demo = true;").unwrap();
    std::fs::create_dir_all(&user_dir).unwrap();
    let manager = UserScriptManager::new(
        builtin_dir,
        user_dir.clone(),
        temp.path().join("user_scripts.json"),
    );
    let script = codex_plus_core::script_market::MarketScript {
        id: "demo".to_string(),
        name: "Demo".to_string(),
        description: String::new(),
        version: "1.0.0".to_string(),
        author: String::new(),
        tags: Vec::new(),
        homepage: "https://example.com/demo".to_string(),
        script_url: "https://example.com/demo.js".to_string(),
        requirements: Vec::new(),
        limitations: Vec::new(),
        icon: String::new(),
        updated_at: String::new(),
    };

    codex_plus_core::script_market::install_market_script_content(
        &manager,
        &script,
        b"window.demo = true;",
    )
    .unwrap();
    manager
        .set_script_enabled("user:market-demo.js", false)
        .unwrap();

    let error = manager.delete_user_script("builtin:demo.js").unwrap_err();
    assert!(error.to_string().contains("only user scripts"));
    manager.delete_user_script("user:market-demo.js").unwrap();

    assert!(!user_dir.join("market-demo.js").exists());
    assert!(
        manager.inventory().unwrap()["scripts"]
            .as_array()
            .unwrap()
            .iter()
            .all(|script| script["market_id"] != "demo")
    );
    let saved = serde_json::from_str::<Value>(
        &std::fs::read_to_string(temp.path().join("user_scripts.json")).unwrap(),
    )
    .unwrap();
    assert!(saved.get("market").is_none());
    assert_eq!(saved["scripts"], json!({}));
}

#[tokio::test]
async fn core_runtime_reload_evaluates_enabled_user_bundle_and_status_is_ok() {
    let temp = tempfile::tempdir().unwrap();
    let builtin_dir = temp.path().join("builtin");
    std::fs::create_dir_all(&builtin_dir).unwrap();
    std::fs::write(builtin_dir.join("demo.js"), "window.demo = true;").unwrap();
    let manager = UserScriptManager::new(
        builtin_dir,
        temp.path().join("user"),
        temp.path().join("user_scripts.json"),
    );
    let evaluated = Arc::new(Mutex::new(Vec::<String>::new()));
    let runtime = CoreRuntimeService::new(9229, StatusStore::default())
        .with_user_scripts(manager)
        .with_user_script_evaluator({
            let evaluated = evaluated.clone();
            Arc::new(move |websocket_url, script| {
                evaluated
                    .lock()
                    .unwrap()
                    .push(format!("{websocket_url}:{script}"));
                Ok(json!({"status": "ok"}))
            })
        })
        .with_websocket_url("ws://page");
    let ctx = BridgeContext::new(
        Arc::new(FakeSettings::default()),
        Arc::new(runtime),
        Arc::new(FakeData::default()),
    );

    let status = handle_bridge_request(ctx.clone(), "/backend/status", json!({})).await;
    let loaded = handle_bridge_request(ctx.clone(), "/user-scripts/load", json!({})).await;
    let reloaded = handle_bridge_request(ctx, "/user-scripts/reload", json!({})).await;

    assert_eq!(
        status,
        json!({"status": "ok", "message": "后端已连接", "version": codex_plus_core::version::VERSION, "hideOfficialUsageAlert": false, "settingsRevision": ""})
    );
    assert_eq!(reloaded["scripts"][0]["key"], "builtin:demo.js");
    assert_eq!(loaded["scripts"][0]["key"], "builtin:demo.js");
    let evaluated = evaluated.lock().unwrap();
    assert_eq!(evaluated.len(), 2);
    assert!(evaluated[0].starts_with("ws://page:"));
    assert!(evaluated[0].contains("window.demo = true;"));
    assert!(!evaluated[0].contains(".prepareReload();"));
    assert!(evaluated[1].contains(".prepareReload();"));
}

#[tokio::test]
async fn core_runtime_open_devtools_uses_inspector_url_opener() {
    let opened = Arc::new(Mutex::new(Vec::<String>::new()));
    let runtime = CoreRuntimeService::new(9229, StatusStore::default())
        .with_devtools_opener({
            let opened = opened.clone();
            Arc::new(move |url| {
                opened.lock().unwrap().push(url.to_string());
                Ok(())
            })
        })
        .with_devtools_target_id("page-1");
    let ctx = BridgeContext::core_with_data(Arc::new(runtime), Arc::new(FakeData::default()));

    let result = handle_bridge_request(ctx, "/devtools/open", json!({})).await;

    assert_eq!(result["status"], "ok");
    assert_eq!(result["target_id"], "page-1");
    assert_eq!(
        opened.lock().unwrap().as_slice(),
        ["http://127.0.0.1:9229/devtools/inspector.html?ws=127.0.0.1:9229/devtools/page/page-1"]
    );
}

#[tokio::test]
async fn core_runtime_manager_route_attempts_to_open_manager_binary() {
    let ctx = BridgeContext::core(Arc::new(CoreRuntimeService::new(
        9229,
        StatusStore::default(),
    )));

    let result = handle_bridge_request(ctx, "/manager/open", json!({})).await;

    assert_ne!(result["message"], "管理工具启动未接入当前运行时");
}

#[tokio::test]
async fn bridge_backend_status_writes_diagnostic_log() {
    // 诊断日志路径是进程级状态，与其它测试模块串行。
    let _state = crate::common::global_state_lock();
    let temp = tempfile::tempdir().unwrap();
    let log_path = temp.path().join("codex-plus.log");
    codex_plus_core::diagnostic_log::set_diagnostic_log_path_for_tests(Some(log_path.clone()));
    let ctx = BridgeContext::core(Arc::new(CoreRuntimeService::new(
        9229,
        StatusStore::default(),
    )));

    let result = handle_bridge_request(ctx, "/backend/status", json!({})).await;

    assert_eq!(result["status"], "ok");
    let contents = std::fs::read_to_string(&log_path).unwrap();
    assert!(contents.contains("bridge.request"));
    assert!(contents.contains("bridge.backend_status_ok"));
    assert!(contents.contains("/backend/status"));
    codex_plus_core::diagnostic_log::set_diagnostic_log_path_for_tests(None);
}

#[tokio::test]
async fn request_log_recent_route_returns_latest_finished_entries() {
    // 请求日志路径是进程级状态，与其它测试模块串行。
    let _state = crate::common::global_state_lock();
    let _log = codex_plus_core::request_log::request_log_test_guard();
    let temp = tempfile::tempdir().unwrap();
    let log_path = temp.path().join("request-log.jsonl");
    let line = |id: &str, started: u64, success: bool| {
        json!({
            "id": id, "timestampMs": started + 1200, "startedAtMs": started, "durationMs": 1200,
            "method": "POST", "path": "/v1/responses", "statusCode": if success { 200 } else { 502 },
            "success": success, "stream": true, "model": "gpt-6-luna", "upstreamModel": "gpt-6-luna",
            "relayId": "r1", "relayName": "ChatGPT Pro", "wireApi": "responses", "attempts": 1,
            "autoRetries": 0, "state": if success { "success" } else { "failed" },
            "usage": {"inputTokens": 11000, "outputTokens": 45}
        })
        .to_string()
    };
    std::fs::write(
        &log_path,
        [line("a", 1000, true), line("b", 2000, false), line("c", 3000, true)].join("\n") + "\n",
    )
    .unwrap();
    codex_plus_core::request_log::set_request_log_path_for_tests(Some(log_path));

    let result = handle_bridge_request(test_context(), "/request-log/recent", json!({"limit": 2})).await;
    codex_plus_core::request_log::set_request_log_path_for_tests(None);

    assert_eq!(result["status"], "ok", "{result}");
    let ids: Vec<&str> = result["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["id"].as_str().unwrap())
        .collect();
    // 最新的在前，按 limit 截断。
    assert_eq!(ids, ["c", "b"]);
    assert_eq!(result["entries"][1]["success"], false);
    assert_eq!(result["entries"][0]["usage"]["inputTokens"], 11000);
    assert_eq!(result["entries"][0]["relayName"], "ChatGPT Pro");
}

#[test]
fn user_script_manager_pauses_on_bad_switches_and_preserves_valid_choices_on_repair() {
    let temp = tempfile::tempdir().unwrap();
    let config_path = temp.path().join("user_scripts.json");
    std::fs::write(
        &config_path,
        r#"{"enabled":"not bool","scripts":{"user:a.js":false,"user:b.js":"bad"},"custom":true}"#,
    )
    .unwrap();
    let manager = UserScriptManager::new(
        temp.path().join("builtin"),
        temp.path().join("user"),
        config_path.clone(),
    );

    assert!(!manager.load_config().enabled);
    assert_eq!(manager.load_config().scripts.get("user:a.js"), Some(&false));
    assert!(!manager.load_config().scripts.contains_key("user:b.js"));

    manager.set_script_enabled("user:c.js", false).unwrap();
    let saved = serde_json::from_str::<Value>(&std::fs::read_to_string(config_path).unwrap())
        .expect("config should remain valid JSON");

    assert_eq!(saved["enabled"], false);
    assert_eq!(saved["scripts"]["user:a.js"], false);
    assert_eq!(saved["scripts"]["user:c.js"], false);
}

#[test]
fn script_market_manifest_filters_invalid_entries() {
    let raw = serde_json::json!({
        "version": 1,
        "updated_at": "2026-05-21T00:00:00Z",
        "scripts": [
            {
                "id": "demo",
                "name": "Demo",
                "description": "Useful demo",
                "version": "1.0.0",
                "author": "BigPizzaV3",
                "tags": ["ui", 42],
                "homepage": "https://example.com/demo",
                "script_url": "https://example.com/demo.js",
            },
            { "id": "", "name": "Bad", "version": "1", "script_url": "https://example.com/bad.js" },
            { "id": "missing-url", "name": "Bad", "version": "1" }
        ]
    });

    let manifest = codex_plus_core::script_market::parse_market_manifest(raw).unwrap();

    assert_eq!(manifest.version, 1);
    assert_eq!(manifest.updated_at.as_deref(), Some("2026-05-21T00:00:00Z"));
    assert_eq!(manifest.scripts.len(), 1);
    assert_eq!(manifest.scripts[0].id, "demo");
    assert_eq!(manifest.scripts[0].tags, vec!["ui"]);
}

#[test]
fn user_script_inventory_includes_market_metadata() {
    let temp = tempfile::tempdir().unwrap();
    let user_dir = temp.path().join("user");
    std::fs::create_dir_all(&user_dir).unwrap();
    std::fs::write(user_dir.join("market-demo.js"), "window.demo = true;").unwrap();
    let manager = UserScriptManager::new(
        temp.path().join("builtin"),
        user_dir,
        temp.path().join("user_scripts.json"),
    );

    manager
        .record_market_install(&codex_plus_core::script_market::MarketScript {
            id: "demo".to_string(),
            name: "Demo".to_string(),
            description: "Useful demo".to_string(),
            version: "1.0.0".to_string(),
            author: "BigPizzaV3".to_string(),
            tags: vec!["ui".to_string()],
            homepage: "https://example.com/demo".to_string(),
            script_url: "https://example.com/demo.js".to_string(),
            requirements: Vec::new(),
            limitations: Vec::new(),
            icon: String::new(),
            updated_at: String::new(),
        })
        .unwrap();

    let inventory = manager.inventory().unwrap();

    assert_eq!(inventory["scripts"][0]["key"], "user:market-demo.js");
    assert_eq!(inventory["scripts"][0]["market_id"], "demo");
    assert_eq!(inventory["scripts"][0]["version"], "1.0.0");
    assert_eq!(inventory["scripts"][0]["installed"], true);
    assert_eq!(
        inventory["scripts"][0]["source_url"],
        "https://example.com/demo.js"
    );
    assert_eq!(
        inventory["scripts"][0]["homepage"],
        "https://example.com/demo"
    );
}

#[test]
fn install_market_script_writes_file_and_records_metadata() {
    let temp = tempfile::tempdir().unwrap();
    let manager = UserScriptManager::new(
        temp.path().join("builtin"),
        temp.path().join("user"),
        temp.path().join("user_scripts.json"),
    );
    let script = codex_plus_core::script_market::MarketScript {
        id: "demo".to_string(),
        name: "Demo".to_string(),
        description: String::new(),
        version: "1.0.0".to_string(),
        author: String::new(),
        tags: Vec::new(),
        homepage: "https://example.com/demo".to_string(),
        script_url: "https://example.com/demo.js".to_string(),
        requirements: Vec::new(),
        limitations: Vec::new(),
        icon: String::new(),
        updated_at: String::new(),
    };

    codex_plus_core::script_market::install_market_script_content(
        &manager,
        &script,
        b"window.demo = true;",
    )
    .unwrap();

    assert_eq!(
        std::fs::read_to_string(temp.path().join("user").join("market-demo.js")).unwrap(),
        "window.demo = true;"
    );
    let inventory = manager.inventory().unwrap();
    assert_eq!(inventory["scripts"][0]["market_id"], "demo");
}

#[test]
fn install_market_script_ignores_checksum_mismatch_and_replaces_existing_file() {
    let temp = tempfile::tempdir().unwrap();
    let user_dir = temp.path().join("user");
    std::fs::create_dir_all(&user_dir).unwrap();
    std::fs::write(user_dir.join("market-demo.js"), "old").unwrap();
    let manager = UserScriptManager::new(
        temp.path().join("builtin"),
        user_dir.clone(),
        temp.path().join("user_scripts.json"),
    );
    let script = codex_plus_core::script_market::MarketScript {
        id: "demo".to_string(),
        name: "Demo".to_string(),
        description: String::new(),
        version: "1.0.0".to_string(),
        author: String::new(),
        tags: Vec::new(),
        homepage: String::new(),
        script_url: "https://example.com/demo.js".to_string(),
        requirements: Vec::new(),
        limitations: Vec::new(),
        icon: String::new(),
        updated_at: String::new(),
    };

    codex_plus_core::script_market::install_market_script_content(&manager, &script, b"new")
        .unwrap();
    let backup = std::fs::read_dir(temp.path().join("extension_backups")).unwrap().next().unwrap().unwrap();
    assert_eq!(std::fs::read(backup.path()).unwrap(), b"old");
    assert_eq!(manager.inventory().unwrap()["scripts"][0]["filesModified"], false);

    assert_eq!(
        std::fs::read_to_string(user_dir.join("market-demo.js")).unwrap(),
        "new"
    );
    std::fs::write(user_dir.join("market-demo.js"), "changed").unwrap();
    assert_eq!(manager.inventory().unwrap()["scripts"][0]["filesModified"], true);
}

#[tokio::test]
async fn launch_lifecycle_uses_hook_supplied_bridge_context_for_injection() {
    let _state = crate::common::IsolatedTestState::new();
    let temp = tempfile::tempdir().unwrap();
    let debug_listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let helper_listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let debug_port = debug_listener.local_addr().unwrap().port();
    let helper_port = helper_listener.local_addr().unwrap().port();
    let app_dir = temp.path().join("Codex.app");
    std::fs::create_dir_all(&app_dir).unwrap();
    let events = Arc::new(Mutex::new(Vec::<String>::new()));
    let hooks = ContextHooks {
        directory: Arc::new(tempfile::tempdir().unwrap()),
        events: events.clone(),
    };

    launch_and_inject_with_hooks(
        LaunchOptions {
            app_dir: Some(app_dir),
            debug_port,
            helper_port,
            status_store: StatusStore::new(temp.path().join("latest-status.json")),
            ..Default::default()
        },
        &hooks,
    )
    .await
    .unwrap();

    assert_eq!(
        *events.lock().unwrap(),
        vec![
            format!("bridge-context:{debug_port}"),
            format!("inject-bridge:{debug_port}:{helper_port}"),
            format!("sanitize-local-storage:{debug_port}"),
            format!("watchdog:{debug_port}:{helper_port}"),
            "status:running".to_string(),
        ]
    );
    for listener in [debug_listener, helper_listener] {
        listener.set_nonblocking(true).unwrap();
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }
}

fn test_context() -> BridgeContext {
    BridgeContext::new(
        Arc::new(FakeSettings::default()),
        Arc::new(FakeRuntime::default()),
        Arc::new(FakeData::default()),
    )
}

struct FakeSettings {
    settings: Mutex<BackendSettings>,
    codex_app_version: Mutex<String>,
    agent_pet_cache: tempfile::TempDir,
    /// 当作有启用中的拓展（Agent 桌宠）声明了桌宠 / 大肥鱼的数据路由。
    pet_routes_declared: bool,
    extension_route_permission: Option<bool>,
}

impl Default for FakeSettings {
    fn default() -> Self {
        Self {
            settings: Mutex::new(BackendSettings::default()),
            codex_app_version: Mutex::new(String::new()),
            agent_pet_cache: tempfile::TempDir::new().unwrap(),
            pet_routes_declared: false,
            extension_route_permission: None,
        }
    }
}

impl FakeSettings {
    fn with_settings(settings: BackendSettings) -> Self {
        Self {
            settings: Mutex::new(settings),
            ..Self::default()
        }
    }

    fn with_codex_app_version(version: &str) -> Self {
        Self {
            codex_app_version: Mutex::new(version.to_string()),
            ..Self::default()
        }
    }

    fn declaring_pet_routes(mut self) -> Self {
        self.pet_routes_declared = true;
        self
    }

    fn with_extension_route_permission(mut self, allowed: bool) -> Self {
        self.extension_route_permission = Some(allowed);
        self
    }
}

#[async_trait]
impl BridgeSettingsService for FakeSettings {
    fn codex_home_dir(&self) -> std::path::PathBuf {
        self.agent_pet_cache.path().join("codex")
    }
    fn gateway_store(&self) -> codex_plus_core::gateway::store::GatewayStore {
        codex_plus_core::gateway::store::GatewayStore::at(self.agent_pet_cache.path().join("gateway.json"))
    }
    fn agent_pet_cache_dir(&self) -> std::path::PathBuf {
        self.agent_pet_cache.path().join("agent-pet-cache")
    }
    fn agent_pet_custom_dir(&self) -> std::path::PathBuf {
        self.agent_pet_cache.path().join("agent-pet-custom")
    }
    fn whale_ledger_path(&self) -> std::path::PathBuf {
        self.agent_pet_cache.path().join("whale.sqlite3")
    }
    fn extension_route_declared(&self, _route: &str) -> bool {
        self.pet_routes_declared
    }
    fn extension_route_permission(&self, _extension_id: &str, _route: &str) -> Option<bool> {
        self.extension_route_permission
    }
    async fn get_settings(&self) -> anyhow::Result<BackendSettings> {
        Ok(self.settings.lock().unwrap().clone())
    }

    async fn set_settings(&self, payload: Value) -> anyhow::Result<BackendSettings> {
        let current = self.settings.lock().unwrap().clone();
        let mut raw = serde_json::to_value(current).unwrap();
        let raw = raw.as_object_mut().unwrap();
        if let Some(value) = payload.get("providerSyncEnabled").and_then(Value::as_bool) {
            raw.insert("providerSyncEnabled".to_string(), json!(value));
        }
        if let Some(value) = payload.get("enhancementsEnabled").and_then(Value::as_bool) {
            raw.insert("enhancementsEnabled".to_string(), json!(value));
        }
        for key in [
            "codexAppPluginMarketplaceUnlock",
            "codexAppModelWhitelistUnlock",
            "codexAppSessionDelete",
            "codexAppMarkdownExport",
            "codexAppThreadIdBadge",
            "codexAppConversationView",
            "codexAppThreadScrollRestore",
            "codexAppNativeMenuPlacement",
            "codexAppNativeFastUnlock",
            "codexAppPetRealMouseLook",
            "codexAppActivityOverlayRight",
        ] {
            if let Some(value) = payload.get(key).and_then(Value::as_bool) {
                raw.insert(key.to_string(), json!(value));
            }
        }
        if let Some(value) = payload.get("relayBaseUrl").and_then(Value::as_str) {
            raw.insert("relayBaseUrl".to_string(), json!(value));
        }
        if let Some(value) = payload.get("relayApiKey").and_then(Value::as_str) {
            raw.insert("relayApiKey".to_string(), json!(value));
        }
        let updated: BackendSettings = serde_json::from_value(Value::Object(raw.clone())).unwrap();
        *self.settings.lock().unwrap() = updated.clone();
        Ok(updated)
    }

    async fn codex_app_version(&self) -> anyhow::Result<String> {
        Ok(self.codex_app_version.lock().unwrap().clone())
    }
}

struct FakeRuntime {
    enabled: Mutex<bool>,
    script_enabled: Mutex<bool>,
    manager_payload: Mutex<Value>,
    goal_payloads: Mutex<Vec<Value>>,
    goal_reply: Mutex<Option<Result<Value, String>>>,
    reload_unknown: Mutex<bool>,
}

impl Default for FakeRuntime {
    fn default() -> Self {
        Self {
            enabled: Mutex::new(true),
            script_enabled: Mutex::new(true),
            manager_payload: Mutex::new(json!({})),
            goal_payloads: Mutex::new(Vec::new()),
            goal_reply: Mutex::new(None),
            reload_unknown: Mutex::new(false),
        }
    }
}

#[async_trait]
impl BridgeRuntimeService for FakeRuntime {
    async fn set_thread_goal_in_owner(&self, payload: Value) -> anyhow::Result<Value> {
        self.goal_payloads.lock().unwrap().push(payload);
        if let Some(reply) = self.goal_reply.lock().unwrap().take() {
            return reply.map_err(anyhow::Error::msg);
        }
        Ok(json!({"status": "ok"}))
    }

    async fn user_script_inventory(&self) -> anyhow::Result<Value> {
        Ok(self.inventory(false))
    }

    async fn set_user_scripts_enabled(&self, enabled: bool) -> anyhow::Result<Value> {
        *self.enabled.lock().unwrap() = enabled;
        Ok(self.inventory(false))
    }

    async fn set_user_script_enabled(&self, key: String, enabled: bool) -> anyhow::Result<Value> {
        assert_eq!(key, "user:a.js");
        *self.script_enabled.lock().unwrap() = enabled;
        Ok(self.inventory(false))
    }

    async fn delete_user_script(&self, key: String) -> anyhow::Result<Value> {
        assert_eq!(key, "user:a.js");
        *self.script_enabled.lock().unwrap() = false;
        Ok(self.inventory(false))
    }

    async fn reload_user_scripts(&self) -> anyhow::Result<Value> {
        if *self.reload_unknown.lock().unwrap() {
            return Err(codex_plus_core::user_scripts::ReloadOutcomeUnknown.into());
        }
        Ok(self.inventory(true))
    }

    async fn open_devtools(&self) -> anyhow::Result<Value> {
        Ok(json!({"status": "ok", "opened": true}))
    }

    async fn open_manager(&self, payload: Value) -> anyhow::Result<Value> {
        *self.manager_payload.lock().unwrap() = payload;
        Ok(json!({"status": "ok", "opened": "manager"}))
    }

    async fn open_transient_manager(&self, payload: Value) -> anyhow::Result<Value> {
        *self.manager_payload.lock().unwrap() = payload;
        Ok(json!({"status": "ok", "opened": "manager-transient"}))
    }

    async fn backend_status(&self) -> anyhow::Result<Value> {
        Ok(
            json!({"status": "ok", "message": "后端已连接", "version": codex_plus_core::version::VERSION}),
        )
    }

    async fn codex_model_catalog(&self) -> anyhow::Result<Value> {
        Ok(json!({
            "status": "ok",
            "model": "qwen3-coder",
            "default_model": "qwen3-coder",
            "model_provider": "relay",
            "provider_name": "Relay",
            "models": ["qwen3-coder"],
            "sources": []
        }))
    }

    async fn ads(&self) -> anyhow::Result<Value> {
        Ok(json!({"version": 1, "ads": [{"id": "runtime-ad"}]}))
    }
}

impl FakeRuntime {
    fn inventory(&self, reloaded: bool) -> Value {
        json!({
            "enabled": *self.enabled.lock().unwrap(),
            "reloaded": reloaded,
            "scripts": [
                {"key": "builtin:demo.js", "name": "demo.js", "enabled": true},
                {"key": "user:a.js", "name": "a.js", "enabled": *self.script_enabled.lock().unwrap()}
            ]
        })
    }
}

struct FakeData;

impl Default for FakeData {
    fn default() -> Self {
        Self
    }
}

#[async_trait]
impl BridgeDataService for FakeData {
    async fn whale_history(&self, _payload: Value) -> anyhow::Result<Value> {
        Ok(json!({"status":"ok","complete":true,"models":[],"days":[],"records":[]}))
    }
    async fn whale_session(&self, session: SessionRef) -> anyhow::Result<Value> {
        Ok(json!({"status": "ok", "sessionId": session.session_id}))
    }

    async fn delete(&self, session: SessionRef) -> anyhow::Result<DeleteResult> {
        Ok(DeleteResult {
            status: DeleteStatus::LocalDeleted,
            session_id: session.session_id.clone(),
            message: format!("deleted {}", session.title),
            undo_token: Some(format!("undo-{}", session.session_id)),
            backup_path: None,
        })
    }

    async fn undo(&self, undo_token: String) -> anyhow::Result<DeleteResult> {
        Ok(DeleteResult {
            status: DeleteStatus::Undone,
            session_id: "s1".to_string(),
            message: "undone".to_string(),
            undo_token: Some(undo_token),
            backup_path: None,
        })
    }

    async fn export_markdown(&self, session: SessionRef) -> anyhow::Result<ExportResult> {
        Ok(ExportResult {
            status: ExportStatus::Exported,
            session_id: session.session_id,
            message: "exported".to_string(),
            filename: Some("First.md".to_string()),
            markdown: Some("# First\n".to_string()),
        })
    }

    async fn thread_usage_live(&self, session: SessionRef) -> anyhow::Result<Value> {
        Ok(json!({
            "status": "ok",
            "session_id": session.session_id,
            "events": [
                {
                    "t": "2026-06-02T05:00:00Z",
                    "input_tokens": 1200,
                    "cached_input_tokens": 900,
                    "output_tokens": 120,
                    "reasoning_output_tokens": 40,
                    "total_tokens": 1320,
                    "context_window": 258400,
                    "turn_output_tokens": 120
                }
            ]
        }))
    }

    async fn thread_usage_history(&self, session: SessionRef) -> anyhow::Result<Value> {
        Ok(json!({
            "status": "ok",
            "session_id": session.session_id,
            "history": [
                {
                    "source": "rollout-history",
                    "conversation_id": "local:s1",
                    "turn_id": "turn-1",
                    "observed_at": "2026-06-02T05:00:00Z",
                    "usage": {
                        "inputTokens": 1200,
                        "outputTokens": 120,
                        "totalTokens": 1320,
                        "cachedTokens": 900,
                        "cacheReadTokens": 0,
                        "cacheCreationTokens": 0,
                        "contextUsed": 1320,
                        "contextLimit": 258400,
                        "hasBreakdown": true
                    }
                }
            ]
        }))
    }

    async fn find_archived_thread_by_title(
        &self,
        title: String,
    ) -> anyhow::Result<Option<SessionRef>> {
        Ok(Some(SessionRef {
            session_id: "archived-1".to_string(),
            title,
            host_id: None,
        }))
    }
}

#[derive(Clone)]
struct ContextHooks {
    directory: Arc<tempfile::TempDir>,
    events: Arc<Mutex<Vec<String>>>,
}

impl ContextHooks {
    fn event(&self, event: impl Into<String>) {
        self.events.lock().unwrap().push(event.into());
    }
}

#[async_trait(?Send)]
impl LaunchHooks for ContextHooks {
    fn codex_home_dir(&self) -> std::path::PathBuf {
        self.directory.path().to_path_buf()
    }

    fn state_dir(&self) -> std::path::PathBuf {
        self.directory.path().join("state")
    }

    fn select_protocol_proxy_port(&self) -> u16 {
        panic!("bridge fixture must not start a protocol proxy")
    }

    async fn sanitize_local_storage_model_suffixes(&self, debug_port: u16) {
        self.event(format!("sanitize-local-storage:{debug_port}"));
    }

    fn resolve_app_dir(
        &self,
        app_dir: Option<&std::path::Path>,
        _settings: &BackendSettings,
    ) -> anyhow::Result<std::path::PathBuf> {
        app_dir
            .map(std::path::Path::to_path_buf)
            .ok_or_else(|| anyhow::anyhow!("missing app dir"))
    }

    fn select_debug_port(&self, requested: u16) -> u16 {
        requested
    }

    fn select_helper_port(&self, requested: u16) -> u16 {
        requested
    }

    async fn load_settings(&self) -> anyhow::Result<BackendSettings> {
        Ok(BackendSettings::default())
    }

    async fn run_provider_sync(&self) -> anyhow::Result<()> {
        Ok(())
    }

    async fn run_remote_control_session_recovery(&self) -> anyhow::Result<()> {
        Ok(())
    }

    async fn start_helper(&self, _helper_port: u16) -> anyhow::Result<()> {
        Ok(())
    }

    async fn launch_codex(
        &self,
        _app_dir: &std::path::Path,
        _debug_port: u16,
        _settings: &BackendSettings,
        _extra_args: &[String],
        _instance: &codex_plus_core::launcher::LaunchInstance,
    ) -> anyhow::Result<CodexLaunch> {
        Ok(CodexLaunch::Process {
            command: vec!["codex".to_string()],
            wait_strategy: ProcessWaitStrategy::TrackedChild,
            macos_cleanup_policy: None,
        })
    }

    async fn bridge_context(
        &self,
        debug_port: u16,
        _app_dir: &std::path::Path,
    ) -> anyhow::Result<Option<BridgeContext>> {
        self.event(format!("bridge-context:{debug_port}"));
        Ok(Some(test_context()))
    }

    async fn inject(&self, _debug_port: u16, _helper_port: u16) -> anyhow::Result<()> {
        anyhow::bail!("legacy inject should not run when bridge context is supplied")
    }

    async fn inject_bridge(
        &self,
        debug_port: u16,
        helper_port: u16,
        _ctx: BridgeContext,
    ) -> anyhow::Result<()> {
        self.event(format!("inject-bridge:{debug_port}:{helper_port}"));
        Ok(())
    }

    async fn start_bridge_watchdog(&self, debug_port: u16, helper_port: u16) -> anyhow::Result<()> {
        self.event(format!("watchdog:{debug_port}:{helper_port}"));
        Ok(())
    }

    async fn write_status(&self, status: &str) {
        self.event(format!("status:{status}"));
    }

    async fn wait_for_codex_exit(
        &self,
        _launch: &CodexLaunch,
        _debug_port: u16,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    async fn shutdown_helper(&self, _helper_port: u16) {}

    async fn terminate_codex(&self, _launch: &CodexLaunch) {}
}

#[tokio::test]
async fn retired_remote_routes_are_unavailable() {
    let ctx = test_context();
    for path in [
        "/zed-remote/status",
        "/zed-remote/resolve-host",
        "/zed-remote/fallback-request",
        "/zed-remote/open",
        "/zed-remote/projects",
        "/zed-remote/remember-project",
        "/zed-remote/forget-project",
        "/upstream-worktree/status",
        "/upstream-worktree/defaults",
        "/upstream-worktree/prepare",
        "/upstream-worktree/create",
    ] {
        let result = handle_bridge_request(ctx.clone(), path, json!({})).await;
        assert_eq!(result["status"], "failed", "{path}");
        assert!(
            result["message"]
                .as_str()
                .unwrap()
                .contains("Unknown bridge path"),
            "{path}: {result}"
        );
    }
}

/// 管理器登记的宿主路由（Codex 拓展页的社区 / 我发布的 / dsh 插件）：登记后按路径分发，错误转成 failed；
/// 没登记的路径仍是未知路径。
#[tokio::test]
async fn host_routes_dispatch_registered_handlers_and_map_errors() {
    use codex_plus_core::routes::{HostRouteHandler, register_host_route};
    let ctx = test_context();
    let unregistered = handle_bridge_request(ctx.clone(), "/extension-market/test-host-missing", json!({})).await;
    assert_eq!(unregistered["message"], "Unknown bridge path");

    let echo: HostRouteHandler = Arc::new(|payload| Box::pin(async move { Ok(json!({ "status": "ok", "echo": payload })) }));
    register_host_route("/extension-market/test-host-echo", echo);
    let ok = handle_bridge_request(ctx.clone(), "/extension-market/test-host-echo", json!({ "action": "list" })).await;
    assert_eq!(ok["echo"]["action"], "list");

    let failing: HostRouteHandler = Arc::new(|_| Box::pin(async { anyhow::bail!("gh 未登录") }));
    register_host_route("/extension-market/test-host-failing", failing);
    let failed = handle_bridge_request(ctx, "/extension-market/test-host-failing", json!({})).await;
    assert_eq!(failed["status"], "failed");
    assert!(failed["message"].as_str().unwrap_or_default().contains("gh 未登录"));
}

/// Codex 里「微信连接」页的路由：连接本体在管理器进程里，由管理器登记宿主路由；
/// 没登记（bridge 不在管理器进程里）时照实提示「管理器未运行」，而不是「未知路径」。登记后照常分发。
#[tokio::test]
async fn weixin_connect_route_needs_the_manager_host_route() {
    use codex_plus_core::connect::page::BRIDGE_ROUTE;
    use codex_plus_core::routes::{HostRouteHandler, register_host_route};
    let ctx = test_context();
    let missing = handle_bridge_request(ctx.clone(), BRIDGE_ROUTE, json!({ "action": "state" })).await;
    assert_eq!(missing["status"], "failed");
    assert!(
        missing["message"].as_str().unwrap_or_default().contains("Codex++ 管理器未运行"),
        "{missing}"
    );

    let echo: HostRouteHandler = Arc::new(|payload| Box::pin(async move { Ok(json!({ "status": "ok", "echo": payload })) }));
    register_host_route(BRIDGE_ROUTE, echo);
    let ok = handle_bridge_request(ctx, BRIDGE_ROUTE, json!({ "action": "save", "settings": { "weixinConnectSandbox": "read-only" } })).await;
    assert_eq!(ok["status"], "ok");
    assert_eq!(ok["echo"]["action"], "save");
    assert_eq!(ok["echo"]["settings"]["weixinConnectSandbox"], "read-only");
}
