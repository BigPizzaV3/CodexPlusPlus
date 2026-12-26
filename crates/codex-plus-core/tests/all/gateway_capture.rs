//! 网关请求体采集（内存环形缓冲区）与一键重放集成测试。

use std::collections::BTreeMap;
use std::sync::MutexGuard;

use codex_plus_core::gateway::capture::{
    self, CapturedBody, MAX_CAPTURES, MAX_STAGE_BYTES, REPLAY_MAX_RESPONSE_BYTES, ReplayRequest,
    ReplayTarget, RequestBodyCapture,
};
use codex_plus_core::gateway::store::{GatewayProvider, GatewaySettings};
use codex_plus_core::settings::{BackendSettings, RelayProfile, RelayProtocol};
use serde_json::json;
use wiremock::matchers::{body_json, header, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// 串行化访问进程级 `CAPTURE_ENABLED` 与环形缓冲区，并在退出时恢复关闭与清空。
struct CaptureStateGuard {
    _lock: MutexGuard<'static, ()>,
}

impl CaptureStateGuard {
    fn new(enabled: bool) -> Self {
        let lock = crate::common::global_state_lock();
        capture::clear();
        capture::set_enabled(enabled);
        Self { _lock: lock }
    }
}

impl Drop for CaptureStateGuard {
    fn drop(&mut self) {
        capture::set_enabled(false);
        capture::clear();
    }
}

fn sample_capture(path: &str, body: &str) -> RequestBodyCapture {
    RequestBodyCapture {
        id: "cap-test-1".to_string(),
        timestamp_ms: 1_700_000_000_000,
        agent: "claude".to_string(),
        method: "POST".to_string(),
        path: path.to_string(),
        wire_api: "AnthropicMessages".to_string(),
        relay_id: "relay-a".to_string(),
        relay_name: "Relay A".to_string(),
        model: "claude-sonnet-4-5".to_string(),
        upstream_model: "claude-sonnet-4-5".to_string(),
        stream: false,
        status_code: Some(200),
        upstream_status: Some(200),
        outbound_url: Some("https://api.example.com/v1/messages".to_string()),
        inbound_headers: BTreeMap::new(),
        inbound_request: Some(CapturedBody {
            content: body.to_string(),
            bytes: body.len(),
            truncated: false,
        }),
        outbound_request: None,
        upstream_response: None,
        downstream_response: None,
    }
}

#[test]
fn disabled_fast_path_records_nothing() {
    let _guard = CaptureStateGuard::new(false);
    assert!(!capture::is_enabled());

    capture::begin_capture(
        "req-disabled",
        "codex",
        "POST",
        "/gw/codex/v1/responses",
        "gpt-5",
        true,
        &[("content-type".into(), "application/json".into())],
        br#"{"model":"gpt-5","input":"hi"}"#,
    );
    capture::record_outbound(
        "req-disabled",
        "https://api.openai.com/v1/responses",
        "Responses",
        "openai",
        "OpenAI",
        "gpt-5",
        br#"{"model":"gpt-5","input":"hi"}"#,
    );
    capture::set_upstream_response("req-disabled", 200, b"ok");
    capture::append_upstream_response("req-disabled", Some(200), b"chunk");
    capture::set_downstream_response("req-disabled", 200, b"ok");
    capture::append_downstream_response("req-disabled", Some(200), b"chunk");

    assert!(!capture::has_capture("req-disabled"));
    assert!(capture::get_capture("req-disabled").is_none());
    assert!(capture::captured_ids().is_empty());
}

#[test]
fn clearing_logs_keeps_captures_until_file_removal_succeeds() {
    use codex_plus_core::request_log::{clear_request_logs, set_request_log_path_for_tests};
    struct ResetPath;
    impl Drop for ResetPath {
        fn drop(&mut self) {
            set_request_log_path_for_tests(None);
        }
    }
    let _guard = CaptureStateGuard::new(true);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("log.jsonl");
    std::fs::create_dir(&path).unwrap();
    let _reset = ResetPath;
    set_request_log_path_for_tests(Some(path.clone()));
    capture::begin_capture("keep", "codex", "POST", "/v1/responses", "model", false, &[], b"{}");
    assert!(clear_request_logs().is_err());
    assert!(capture::has_capture("keep"));
    std::fs::remove_dir(&path).unwrap();
    std::fs::write(&path, b"{}\n").unwrap();
    clear_request_logs().unwrap();
    assert!(!path.exists());
    assert!(!capture::has_capture("keep"));
}

#[test]
fn ring_buffer_evicts_oldest_beyond_max_captures() {
    let _guard = CaptureStateGuard::new(true);
    let extra = 15;
    let total = MAX_CAPTURES + extra;

    for i in 0..total {
        let id = format!("req-{i}");
        capture::begin_capture(
            &id,
            "codex",
            "POST",
            "/gw/codex/v1/responses",
            "gpt-5",
            false,
            &[],
            br#"{"input":"ping"}"#,
        );
    }

    let ids = capture::captured_ids();
    assert_eq!(ids.len(), MAX_CAPTURES);
    for i in 0..extra {
        assert!(!capture::has_capture(&format!("req-{i}")));
    }
    for i in extra..total {
        assert!(capture::has_capture(&format!("req-{i}")));
    }

    capture::clear();
    assert!(capture::captured_ids().is_empty());
}

#[test]
fn sanitizes_secret_headers_and_query_params() {
    let _guard = CaptureStateGuard::new(true);

    let headers = vec![
        ("Authorization".to_string(), "Bearer sk-secret-123".to_string()),
        ("X-Api-Key".to_string(), "sk-ant-secret".to_string()),
        ("X-Goog-Api-Key".to_string(), "AIzaSySecretKey".to_string()),
        ("Cookie".to_string(), "session=supersecret".to_string()),
        ("Set-Cookie".to_string(), "sid=abc".to_string()),
        (
            "Proxy-Authorization".to_string(),
            "Basic dXNlcjpwYXNz".to_string(),
        ),
        ("X-Auth-Token".to_string(), "tok-999".to_string()),
        ("X-Custom-Secret".to_string(), "s3cr3t".to_string()),
        ("X-Random-Unknown".to_string(), "dropped".to_string()),
        ("Content-Type".to_string(), "application/json".to_string()),
        ("Anthropic-Version".to_string(), "2023-06-01".to_string()),
        (
            "Anthropic-Beta".to_string(),
            "interleaved-thinking-2025-05-14".to_string(),
        ),
        ("User-Agent".to_string(), "claude-code/1.0".to_string()),
        (
            "X-Codex-Turn-Metadata".to_string(),
            "turn-42".to_string(),
        ),
    ];

    capture::begin_capture(
        "req-sec",
        "gemini",
        "POST",
        "/gw/gemini/v1beta/models/gemini-2.5-pro:streamGenerateContent?key=cpx-gw-secret&alt=sse",
        "gemini-2.5-pro",
        true,
        &headers,
        br#"{"contents":[]}"#,
    );
    capture::record_outbound(
        "req-sec",
        "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-pro:streamGenerateContent?key=AIzaRealUpstreamKey&alt=sse",
        "Gemini",
        "google",
        "Google",
        "gemini-2.5-pro",
        br#"{"contents":[]}"#,
    );

    let captured = capture::get_capture("req-sec").expect("captured entry");
    assert_eq!(
        captured.path,
        "/gw/gemini/v1beta/models/gemini-2.5-pro:streamGenerateContent?alt=sse"
    );
    assert_eq!(
        captured.outbound_url.as_deref(),
        Some(
            "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-pro:streamGenerateContent?alt=sse"
        )
    );
    assert!(!captured.path.contains("cpx-gw-secret"));
    assert!(
        !captured
            .outbound_url
            .as_deref()
            .unwrap_or_default()
            .contains("AIzaRealUpstreamKey")
    );

    for forbidden in [
        "authorization",
        "x-api-key",
        "x-goog-api-key",
        "cookie",
        "set-cookie",
        "proxy-authorization",
        "x-auth-token",
        "x-custom-secret",
        "x-random-unknown",
    ] {
        assert!(
            !captured.inbound_headers.contains_key(forbidden),
            "敏感或非白名单头不应留存：{forbidden}"
        );
    }
    assert_eq!(
        captured.inbound_headers.get("content-type").map(String::as_str),
        Some("application/json")
    );
    assert_eq!(
        captured
            .inbound_headers
            .get("anthropic-version")
            .map(String::as_str),
        Some("2023-06-01")
    );
    assert_eq!(
        captured
            .inbound_headers
            .get("anthropic-beta")
            .map(String::as_str),
        Some("interleaved-thinking-2025-05-14")
    );
    assert_eq!(
        captured
            .inbound_headers
            .get("x-codex-turn-metadata")
            .map(String::as_str),
        Some("turn-42")
    );
}

#[test]
fn truncates_stages_at_limit_with_multibyte_utf8_safety() {
    let _guard = CaptureStateGuard::new(true);

    // 加 1 字节 ASCII 前缀，使 MAX_STAGE_BYTES 恰好落在 3 字节汉字「中」的中间位置。
    let mut big_utf8 = String::from("a");
    big_utf8.push_str(&"中".repeat(MAX_STAGE_BYTES / 3 + 50));
    let total_bytes = big_utf8.len();
    assert!(total_bytes > MAX_STAGE_BYTES);

    capture::begin_capture(
        "req-utf8",
        "claude",
        "POST",
        "/gw/claude/v1/messages",
        "claude-sonnet-4-5",
        true,
        &[],
        big_utf8.as_bytes(),
    );

    // 分片追加流式上游与下游响应，跨越 MAX_STAGE_BYTES 边界。
    let chunk = "汉".repeat(16 * 1024); // 48 KiB 每次
    for _ in 0..6 {
        capture::append_upstream_response("req-utf8", Some(200), chunk.as_bytes());
        capture::append_downstream_response("req-utf8", Some(200), chunk.as_bytes());
    }

    let captured = capture::get_capture("req-utf8").expect("captured entry");

    let inbound = captured.inbound_request.expect("inbound body");
    assert!(inbound.truncated);
    assert_eq!(inbound.bytes, total_bytes);
    assert!(inbound.content.len() <= MAX_STAGE_BYTES);
    assert!(
        !inbound.content.contains('\u{FFFD}'),
        "截断不应产生无效 UTF-8 替换字符"
    );
    assert!(inbound.content.ends_with('中'));

    let expected_stream_bytes = chunk.len() * 6;
    for stage in [
        captured.upstream_response.expect("upstream stream"),
        captured.downstream_response.expect("downstream stream"),
    ] {
        assert!(stage.truncated);
        assert_eq!(stage.bytes, expected_stream_bytes);
        assert!(stage.content.len() <= MAX_STAGE_BYTES);
        assert!(!stage.content.contains('\u{FFFD}'));
        assert!(stage.content.ends_with('汉'));
    }
    assert_eq!(captured.upstream_status, Some(200));
    assert_eq!(captured.status_code, Some(200));
}

#[test]
fn replay_target_and_request_serde_uses_camel_case() {
    let gw = ReplayRequest {
        id: "req-1".to_string(),
        target: ReplayTarget::Gateway,
        override_body: None,
    };
    let gw_json = serde_json::to_value(&gw).unwrap();
    assert_eq!(gw_json, json!({ "id": "req-1", "target": { "mode": "gateway" } }));

    let direct = ReplayRequest {
        id: "req-2".to_string(),
        target: ReplayTarget::Direct {
            relay_id: "openai".to_string(),
            upstream_model: "gpt-5".to_string(),
        },
        override_body: Some(r#"{"input":"hello"}"#.to_string()),
    };
    let direct_json = serde_json::to_value(&direct).unwrap();
    assert_eq!(
        direct_json,
        json!({
            "id": "req-2",
            "target": {
                "mode": "direct",
                "relayId": "openai",
                "upstreamModel": "gpt-5"
            },
            "overrideBody": "{\"input\":\"hello\"}"
        })
    );
    let roundtrip: ReplayRequest = serde_json::from_value(direct_json).unwrap();
    assert_eq!(roundtrip, direct);
}

#[tokio::test]
async fn replay_via_gateway_url_injects_auth_and_preserves_headers() {
    let server = MockServer::start().await;

    // 1. Anthropic /messages -> x-api-key + 保留 anthropic-version / anthropic-beta + override_body
    let override_payload = json!({
        "model": "claude-sonnet-4-5",
        "max_tokens": 64,
        "messages": [{ "role": "user", "content": "edited prompt" }]
    });
    Mock::given(method("POST"))
        .and(path("/gw/claude/v1/messages"))
        .and(header("content-type", "application/json"))
        .and(header("x-api-key", "cpx-gw-claude-tok"))
        .and(header("x-codex-plus-replay", "1"))
        .and(header("anthropic-version", "2023-06-01"))
        .and(header("anthropic-beta", "interleaved-thinking-2025-05-14"))
        .and(body_json(&override_payload))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({ "id": "msg_replayed", "ok": true })),
        )
        .expect(1)
        .mount(&server)
        .await;

    let mut anthropic_cap = sample_capture(
        "/gw/claude/v1/messages",
        r#"{"model":"claude-sonnet-4-5","messages":[{"role":"user","content":"original"}]}"#,
    );
    anthropic_cap
        .inbound_headers
        .insert("anthropic-version".into(), "2023-06-01".into());
    anthropic_cap.inbound_headers.insert(
        "anthropic-beta".into(),
        "interleaved-thinking-2025-05-14".into(),
    );

    let override_text = override_payload.to_string();
    let result = capture::replay_via_gateway_url(
        &server.uri(),
        &anthropic_cap,
        "cpx-gw-claude-tok",
        Some(&override_text),
    )
    .await
    .expect("anthropic replay succeeds");
    assert_eq!(result.status_code, 200);
    assert!(!result.truncated);
    assert!(result.response_body.contains("msg_replayed"));
    assert_eq!(result.replayed_path, "/gw/claude/v1/messages");

    // 2. Gemini path -> x-goog-api-key，保留 ?alt=sse 且剥离旧 ?key=
    Mock::given(method("POST"))
        .and(path(
            "/gw/gemini/v1beta/models/gemini-2.5-pro:generateContent",
        ))
        .and(query_param("alt", "sse"))
        .and(header("x-goog-api-key", "cpx-gw-gemini-tok"))
        .and(header("x-codex-plus-replay", "1"))
        .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"candidates":[]}"#))
        .expect(1)
        .mount(&server)
        .await;

    let mut gemini_cap = sample_capture(
        "/gw/gemini/v1beta/models/gemini-2.5-pro:generateContent?key=stale-secret&alt=sse",
        r#"{"contents":[{"role":"user","parts":[{"text":"hi"}]}]}"#,
    );
    gemini_cap.agent = "gemini".to_string();
    let result =
        capture::replay_via_gateway_url(&server.uri(), &gemini_cap, "cpx-gw-gemini-tok", None)
            .await
            .expect("gemini replay succeeds");
    assert_eq!(result.status_code, 200);
    assert_eq!(
        result.replayed_path,
        "/gw/gemini/v1beta/models/gemini-2.5-pro:generateContent?alt=sse"
    );

    // 3. Responses path -> Authorization: Bearer <token>
    Mock::given(method("POST"))
        .and(path("/gw/codex/v1/responses"))
        .and(header("authorization", "Bearer cpx-gw-codex-tok"))
        .and(header("x-codex-plus-replay", "1"))
        .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"id":"resp_1"}"#))
        .expect(1)
        .mount(&server)
        .await;

    let mut codex_cap = sample_capture(
        "/gw/codex/v1/responses",
        r#"{"model":"gpt-5","input":"hello"}"#,
    );
    codex_cap.agent = "codex".to_string();
    let result =
        capture::replay_via_gateway_url(&server.uri(), &codex_cap, "cpx-gw-codex-tok", None)
            .await
            .expect("codex replay succeeds");
    assert_eq!(result.status_code, 200);
    assert!(result.response_body.contains("resp_1"));
}

#[tokio::test]
async fn replay_via_gateway_url_truncates_oversized_response() {
    let server = MockServer::start().await;
    let oversized = "x".repeat(REPLAY_MAX_RESPONSE_BYTES + 8192);
    Mock::given(method("POST"))
        .and(path("/gw/codex/v1/responses"))
        .respond_with(ResponseTemplate::new(200).set_body_string(oversized))
        .expect(1)
        .mount(&server)
        .await;

    let cap = sample_capture(
        "/gw/codex/v1/responses",
        r#"{"model":"gpt-5","input":"big"}"#,
    );
    let result = capture::replay_via_gateway_url(&server.uri(), &cap, "cpx-gw-tok", None)
        .await
        .expect("replay returns bounded body");
    assert_eq!(result.status_code, 200);
    assert!(result.truncated);
    assert_eq!(result.response_body.len(), REPLAY_MAX_RESPONSE_BYTES);
}

#[tokio::test]
async fn replay_via_gateway_url_rejects_non_replayable_paths_and_invalid_json() {
    let edits_cap = sample_capture("/gw/codex/v1/images/edits", r#"{"prompt":"cat"}"#);
    let err = capture::replay_via_gateway_url("http://127.0.0.1:1", &edits_cap, "tok", None)
        .await
        .expect_err("images/edits must be rejected");
    assert!(err.to_string().contains("images/edits"));

    let normal_cap = sample_capture("/gw/codex/v1/responses", r#"{"input":"hi"}"#);
    let err = capture::replay_via_gateway_url(
        "http://127.0.0.1:1",
        &normal_cap,
        "tok",
        Some("{not valid json"),
    )
    .await
    .expect_err("invalid override json must be rejected");
    assert!(err.to_string().contains("JSON"));

    let mut truncated_cap = sample_capture("/gw/codex/v1/responses", r#"{"input":"partial"#);
    truncated_cap.inbound_request.as_mut().unwrap().truncated = true;
    let err = capture::replay_via_gateway_url("http://127.0.0.1:1", &truncated_cap, "tok", None)
        .await
        .expect_err("truncated original body without override must be rejected");
    assert!(err.to_string().contains("截断"));
}

#[tokio::test]
async fn replay_direct_to_provider_converts_chat_inbound_and_calls_upstream() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .and(header("authorization", "Bearer sk-direct-replay-key"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "resp_direct_1",
            "status": "completed",
            "output": [{
                "type": "message",
                "role": "assistant",
                "content": [{ "type": "output_text", "text": "hello from direct" }]
            }]
        })))
        .expect(1)
        .mount(&server)
        .await;

    let mut relay = RelayProfile {
        id: "direct-mock".to_string(),
        name: "Direct Mock".to_string(),
        base_url: format!("{}/v1", server.uri()),
        api_key: "sk-direct-replay-key".to_string(),
        model: "gpt-5-mini".to_string(),
        protocol: RelayProtocol::Responses,
        gateway_proxy: Some("direct".to_string()),
        ..RelayProfile::default()
    };
    relay.model_list = "gpt-5-mini".to_string();

    let mut provider = GatewayProvider::new(relay, "manual");
    provider.proxy = "direct".to_string();

    let mut gateway = GatewaySettings::default();
    gateway.providers.push(provider);

    let mut chat_cap = sample_capture(
        "/gw/cursor/v1/chat/completions",
        r#"{"model":"old-model","stream":false,"messages":[{"role":"user","content":"ping direct"}]}"#,
    );
    chat_cap.agent = "cursor".to_string();

    let result = capture::replay_direct_to_provider(
        &BackendSettings::default(),
        &gateway,
        &chat_cap,
        "direct-mock",
        "gpt-5-mini",
        None,
    )
    .await
    .expect("direct replay succeeds");

    assert_eq!(result.status_code, 200);
    assert!(!result.truncated);
    assert!(result.response_body.contains("hello from direct"));
    assert_eq!(result.replayed_path, "/responses");
    assert!(result.target_label.contains("Direct Mock"));
    assert!(result.target_label.contains("gpt-5-mini"));
}

#[tokio::test]
async fn protocol_proxy_records_outbound_capture_for_responses_and_chat_upstreams() {
    let _guard = CaptureStateGuard::new(true);

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "chatcmpl-cap",
            "object": "chat.completion",
            "model": "deepseek-v4.1-flash",
            "choices": [{
                "index": 0,
                "message": { "role": "assistant", "content": "captured ok" },
                "finish_reason": "stop"
            }]
        })))
        .expect(1)
        .mount(&server)
        .await;

    let req_id = "cap-protocol-proxy-chat";
    let inbound_body = serde_json::to_string(&json!({
        "model": "deepseek-v4.1-flash",
        "stream": false,
        "instructions": "sys prompt",
        "input": [{
            "type": "message",
            "role": "user",
            "content": [{ "type": "input_text", "text": "hello capture" }]
        }]
    }))
    .unwrap();
    capture::begin_capture(
        req_id,
        "codex",
        "POST",
        "/gw/codex/v1/responses",
        "deepseek-v4.1-flash",
        false,
        &[("content-type".into(), "application/json".into())],
        inbound_body.as_bytes(),
    );

    let relay = RelayProfile {
        id: "cap-relay-chat".to_string(),
        name: "Capture Chat Relay".to_string(),
        base_url: format!("{}/v1", server.uri()),
        api_key: "sk-secret-must-not-leak".to_string(),
        model: "deepseek-v4.1-flash".to_string(),
        protocol: RelayProtocol::ChatCompletions,
        ..RelayProfile::default()
    };

    let response = codex_plus_core::protocol_proxy::open_responses_proxy_request_for_relay(
        &inbound_body,
        BackendSettings::default(),
        codex_plus_core::protocol_proxy::ForcedRelay {
            relay,
            upstream_model: Some("deepseek-v4.1-flash".to_string()),
            auto_retry: false,
            gateway_retry: None,
        },
        None,
        "/responses",
        codex_plus_core::protocol_proxy::ProxySessionHeaders::default(),
        Some(req_id),
    )
    .await
    .expect("protocol_proxy request succeeds");
    assert_eq!(response.status_code, 200);

    let captured = capture::get_capture(req_id).expect("capture entry exists");
    assert_eq!(captured.wire_api, "chatCompletions");
    assert_eq!(captured.relay_id, "cap-relay-chat");
    assert_eq!(captured.relay_name, "Capture Chat Relay");
    assert_eq!(captured.upstream_model, "deepseek-v4.1-flash");
    assert_eq!(
        captured.outbound_url.as_deref(),
        Some(format!("{}/v1/chat/completions", server.uri()).as_str())
    );
    let outbound = captured
        .outbound_request
        .expect("protocol_proxy 必须记录出站请求体");
    assert!(!outbound.content.contains("sk-secret-must-not-leak"));
    let parsed: serde_json::Value = serde_json::from_str(&outbound.content).unwrap();
    assert_eq!(parsed["model"], "deepseek-v4.1-flash");
    assert_eq!(parsed["messages"][0]["role"], "system");
    assert_eq!(parsed["messages"][0]["content"], "sys prompt");
    assert_eq!(parsed["messages"][1]["role"], "user");
    assert_eq!(parsed["messages"][1]["content"], "hello capture");
}
