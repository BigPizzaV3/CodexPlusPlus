use super::super::{
    key_pool::KeyRef,
    pipeline::{GatewayRequest, attempt_once},
};
use super::*;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{body_partial_json, header, method, path},
};

fn meta() -> Value {
    json!({"auto":{"tiers":[
        {"id":"balance", "type":"auto", "status":{"enabled":true}},
        {"id":"hydrafusion", "type":"fusion", "status":{"enabled":true}}
    ]}})
}

fn selection() -> Value {
    json!({"selected_model":{"id":"gpt-6-test","supported_endpoints":["/chat/completions"]},
        "session_token":"mock-selection", "expires_at":crate::launcher::current_time_ms()/1000 + 60})
}

#[test]
fn only_advertised_tiers_and_authentic_hosts_are_eligible() {
    assert!(eligible_base("https://api.individual.githubcopilot.com"));
    for url in [
        "https://githubcopilot.com.invalid",
        "https://notgithubcopilot.com",
        "https://api.githubcopilot.com/p",
        "http://api.githubcopilot.com",
    ] {
        assert!(!eligible_base(url));
    }
    assert_eq!(offered(&meta()), Some(FUSION));
    let mut value = meta();
    value["auto"]["tiers"][1]["status"]["enabled"] = json!(false);
    assert_eq!(offered(&value), Some(AUTO));
    value["auto"]["tiers"][1]["status"]["enabled"] = json!(true);
    value["auto"]["tiers"][1]["status"]["tier_picker_enabled"] = json!(false);
    assert_eq!(offered(&value), Some(AUTO));
    value["auto"]["tiers"][0]["status"]["enabled"] = json!(false);
    assert_eq!(offered(&value), None);
    assert_eq!(offered(&json!({})), None);
}

#[test]
fn invalid_authorization_never_falls_back_to_an_individual_model() {
    let mut value = selection();
    assert_eq!(
        selected(&value, false).unwrap().1,
        RelayProtocol::ChatCompletions
    );
    value["selected_model"]["supported_endpoints"] = json!(["/v1/responses"]);
    assert_eq!(selected(&value, false).unwrap().1, RelayProtocol::Responses);
    value["selected_model"]["capabilities"] = json!({"supports":{"vision":false}});
    assert!(selected(&value, true).is_err());
    for (field, bad) in [
        ("session_token", json!("")),
        ("session_token", json!("x\r\ninvalid")),
        ("expires_at", json!(1)),
        ("selected_model", json!({"id":"abc"})),
    ] {
        let mut value = selection();
        value[field] = bad;
        assert!(selected(&value, false).is_err());
    }
}

#[tokio::test]
async fn student_fusion_selection_and_chat_use_the_same_account_without_persisting_token() {
    let server = MockServer::start().await;
    for (endpoint, response) in [
        (
            "/models",
            json!({"data":[{"id":"restricted","model_picker_enabled":false}]}),
        ),
        ("/meta", meta()),
    ] {
        Mock::given(method("GET"))
            .and(path(endpoint))
            .and(header("authorization", "Bearer mock-account"))
            .respond_with(ResponseTemplate::new(200).set_body_json(response))
            .expect(1)
            .mount(&server)
            .await;
    }
    Mock::given(method("POST"))
        .and(path("/auto"))
        .and(header("authorization", "Bearer mock-account"))
        .and(body_partial_json(
            json!({"prompt":"hi", "tier":"balance", "fusion":true}),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(selection()))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST")).and(path("/chat/completions"))
        .and(header("authorization","Bearer mock-account")).and(header(SESSION_HEADER,"mock-selection"))
        .and(body_partial_json(json!({"model":"gpt-6-test"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id":"a", "choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]})))
        .expect(1).mount(&server).await;
    let token = accounts::CopilotToken {
        token: "mock-account".into(),
        expires_at_ms: u64::MAX,
        api_base: server.uri(),
        sku: "student".into(),
    };
    let models = accounts::fetch_copilot_models(&token, Some("direct"))
        .await
        .unwrap();
    assert_eq!(models, [FUSION]);
    let mut relay = accounts::copilot_relay("test", "local", &token, &models);
    relay.gateway_proxy = Some("direct".into());
    let candidate = GatewayCandidate {
        relay,
        upstream_model: FUSION.into(),
        window: None,
        max_output_tokens: None,
        limits: Default::default(),
        key: KeyRef {
            relay_id: "fixture".into(),
            key_id: String::new(),
            purpose: Default::default(),
            fingerprint: 0,
        },
    };
    let request = GatewayRequest {
        responses_body: json!({"model":FUSION,"input":[{"role":"user", "content":"hi"}]}),
        anthropic: None,
        user_agent: None,
        session_headers: Default::default(),
        live_request_id: None,
        auto_retry: false,
        is_stream: false,
        upstream_path: "/responses",
        client: None,
        queue_timeout: Duration::ZERO,
    };
    let (response, _) = attempt_once(&Default::default(), &candidate, &request)
        .await
        .unwrap();
    assert_eq!(response.status_code, 200);
    assert!(
        !serde_json::to_string(&candidate.relay)
            .unwrap()
            .contains("mock-selection")
    );
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 4);
    assert!(!requests[2].headers.contains_key("copilot-session-token"));
}

fn student(base: String, id: &str) -> super::super::store::GatewayProvider {
    let token = accounts::CopilotToken {
        token: "mock-student".into(),
        expires_at_ms: u64::MAX,
        api_base: base,
        sku: "student".into(),
    };
    let mut relay = accounts::copilot_relay("test", "local", &token, &[FUSION.into()]);
    relay.id = id.into();
    relay.gateway_proxy = Some("direct".into());
    let mut provider = super::super::store::GatewayProvider::new(relay, "login:copilot");
    provider.proxy = "direct".into();
    provider
}

#[tokio::test]
async fn fusion_as_second_provider_follows_real_quota_error_and_only_uses_authorized_model() {
    use super::super::{
        pipeline,
        store::{AgentBinding, GatewayGroup, GatewayProvider, GatewaySettings, GroupMember},
    };
    use crate::settings::{RelayMode, RelayProfile};
    use crate::tools::ToolId;
    let paid = MockServer::start().await;
    let backup = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(ResponseTemplate::new(429).set_body_json(
            json!({"error":{"code":"insufficient_quota", "message":"quota exhausted"}}),
        ))
        .expect(1)
        .mount(&paid)
        .await;
    let mut auto = selection();
    auto["selected_model"] = json!({"id":"gpt-6-test"});
    Mock::given(method("POST"))
        .and(path("/auto"))
        .and(header("authorization", "Bearer mock-student"))
        .and(body_partial_json(json!({"prompt":"ok", "fusion":true})))
        .respond_with(ResponseTemplate::new(200).set_body_json(auto))
        .expect(1)
        .mount(&backup)
        .await;
    Mock::given(method("GET"))
        .and(path("/models"))
        .and(header("authorization", "Bearer mock-student"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data":[
            {"id":"other","supported_endpoints":["/chat/completions"]},
            {"id":"gpt-6-test","model_picker_enabled":false,"supported_endpoints":["/responses"]}
        ]})))
        .expect(1)
        .mount(&backup)
        .await;
    Mock::given(method("POST"))
        .and(path("/responses"))
        .and(header("authorization", "Bearer mock-student"))
        .and(header(SESSION_HEADER, "mock-selection"))
        .and(body_partial_json(json!({"model":"gpt-6-test"})))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"id":"resp_ok", "status":"completed", "output":[]})),
        )
        .expect(1)
        .mount(&backup)
        .await;
    let first = GatewayProvider::new(
        RelayProfile {
            id: "quota-primary".into(),
            name: "primary".into(),
            model: "primary-model".into(),
            protocol: RelayProtocol::Responses,
            relay_mode: RelayMode::PureApi,
            base_url: format!("{}/v1", paid.uri()),
            api_key: "local-primary".into(),
            ..Default::default()
        },
        "manual",
    );
    let mut gateway = GatewaySettings::default();
    gateway.providers = vec![first, student(backup.uri(), "fusion-backup")];
    gateway.bindings.insert(
        "codex".into(),
        AgentBinding {
            enabled: true,
            model: "group/fusion-check".into(),
            ..Default::default()
        },
    );
    gateway.groups.push(GatewayGroup {
        id: "fusion-check".into(),
        name: "fallback".into(),
        members: [
            "quota-primary/primary-model",
            "fusion-backup/copilot-fusion",
        ]
        .map(|model| GroupMember {
            model: model.into(),
            weight: 1,
        })
        .to_vec(),
        ..Default::default()
    });
    let plan = route::resolve_plan(&gateway, &ToolId::Codex, "group/fusion-check", None).unwrap();
    let outcome = pipeline::open(&Default::default(), &plan, GatewayRequest {
        responses_body:json!({"model":"group/fusion-check","input":[{"role":"user","content":"ok"}]}),
        anthropic:None, user_agent:None, session_headers:Default::default(), live_request_id:None,
        auto_retry:false, is_stream:false, upstream_path:"/responses", client:None, queue_timeout:Duration::ZERO,
    }).await.unwrap();
    assert!(outcome.upstream.is_success());
    assert_eq!(outcome.trace.attempts, 2);
    assert_eq!(outcome.trace.relay_id, "fusion-backup");
    assert_eq!(outcome.trace.upstream_model, "gpt-6-test");
    assert!(
        !paid.received_requests().await.unwrap()[0]
            .headers
            .contains_key(SESSION_HEADER)
    );
    assert!(
        !backup.received_requests().await.unwrap()[1]
            .headers
            .contains_key(SESSION_HEADER)
    );
}

#[tokio::test]
async fn missing_session_cannot_trigger_model_lookup_or_manual_fallback() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/auto"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(
                json!({"selected_model":{"id":"restricted"}, "expires_at":u64::MAX}),
            ),
        )
        .expect(1)
        .mount(&server)
        .await;
    let provider = student(server.uri(), "no-session");
    let candidate = GatewayCandidate {
        relay: provider.relay,
        upstream_model: FUSION.into(),
        window: None,
        max_output_tokens: None,
        limits: Default::default(),
        key: KeyRef {
            relay_id: "no-session".into(),
            key_id: String::new(),
            purpose: Default::default(),
            fingerprint: 0,
        },
    };
    let result = resolve(&candidate, &json!({"input":"test"})).await;
    assert!(result.is_err());
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn short_lived_selection_token_is_not_forwarded_on_a_redirect() {
    use crate::settings::{RelayHeaderKeyValue, RelayProfile};
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/responses"))
        .and(header(SESSION_HEADER, "selection-once"))
        .respond_with(ResponseTemplate::new(307).insert_header("location", "/outside"))
        .expect(1)
        .mount(&server)
        .await;
    let relay = RelayProfile {
        base_url: server.uri(),
        gateway_proxy: Some("direct".into()),
        custom_headers: vec![RelayHeaderKeyValue {
            key: SESSION_HEADER.into(),
            value: "selection-once".into(),
        }],
        ..Default::default()
    };
    assert!(crate::relay_headers::is_sensitive(SESSION_HEADER));
    let client = crate::http_client::protocol_proxy_client_for_relay("test", &relay).unwrap();
    let request = client.post(format!("{}/responses", server.uri()));
    let response = crate::relay_headers::apply_headers(request, &relay.custom_headers)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 307);
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}
