//! 网关 OpenTelemetry OTLP/HTTP JSON 导出器集成测试。
//!
//! 覆盖：
//! - Endpoint URL 解析与协议校验（`/v1/traces`、`/v1/metrics`）；
//! - 敏感请求头 UI 脱敏与合并往返；
//! - OTLP Traces / Metrics JSON 报文结构、确定性 ID、同线程共享 traceId 与 GenAI 属性；
//! - `export_entry` / `test_connection` 与 `wiremock::MockServer` 端到端交互；
//! - 后台非阻塞导出队列（`configure` / `enqueue_request_log` / `status`）。

use std::time::{Duration, Instant};

use codex_plus_core::gateway::otlp::{
    DEFAULT_SERVICE_NAME, DEFAULT_TIMEOUT_MS, HEADER_SECRET_MASK, MAX_TIMEOUT_MS, MIN_TIMEOUT_MS,
    OtlpHeader, OtlpSettings, build_metrics_payload, build_traces_payload, configure,
    enqueue_request_log, export_entry, metrics_url, reset_status_for_tests, status,
    test_connection, traces_url,
};
use codex_plus_core::request_log::{RequestLogEntry, RequestUsage};
use serde_json::Value;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn sample_entry(id: &str, thread_id: Option<&str>) -> RequestLogEntry {
    RequestLogEntry {
        purpose: None,
        locally_rejected: false,
        id: id.to_string(),
        timestamp_ms: 1_735_000_001_250,
        started_at_ms: 1_735_000_000_000,
        duration_ms: 1_250,
        method: "POST".to_string(),
        path: "/gw/claude/v1/messages".to_string(),
        status_code: 200,
        success: true,
        stream: true,
        model: "claude-sonnet-4-5".to_string(),
        thread_id: thread_id.map(str::to_string),
        upstream_model: "claude-sonnet-4-5-20250929".to_string(),
        relay_id: "relay-anthropic".to_string(),
        relay_name: "Anthropic Primary".to_string(),
        account_identity: None,
        wire_api: "anthropic_messages".to_string(),
        attempts: 2,
        auto_retries: 1,
        retry_reasons: vec!["429".to_string()],
        attempt_details: Vec::new(),
        state: Some("success".to_string()),
        first_token_ms: Some(320),
        upstream_started_at_ms: Some(1_735_000_000_100),
        estimated_output_tokens: None,
        phase: None,
        error: None,
        stream_outcome: None,
        request_body_bytes: None,
        inline_image_count: None,
        inline_image_bytes: None,
        payload_shrunk: None,
        usage: Some(RequestUsage {
            input_tokens: 1200,
            output_tokens: 350,
            cached_tokens: 800,
            cached_tokens_known: true,
            cache_write_tokens: 0,
            cache_write_tokens_known: false,
            reasoning_tokens: 90,
            service_tier: Some("default".to_string()),
        }),
        context_summary: None,
        route: None,
        cache_hit_ratio: Some(800.0 / 1200.0),
        final_response_evidence: None,
        final_response_id: Some("resp_123".to_string()),
        agent: Some("claude".to_string()),
    }
}

fn find_attr<'a>(attrs: &'a [Value], key: &str) -> Option<&'a Value> {
    attrs
        .iter()
        .find(|item| item.get("key").and_then(Value::as_str) == Some(key))
        .and_then(|item| item.get("value"))
}

fn received_header(request: &wiremock::Request, name: &str) -> Option<String> {
    request
        .headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string)
}

fn is_valid_non_zero_hex(value: &str, expected_len: usize) -> bool {
    value.len() == expected_len
        && value.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        && value.bytes().any(|byte| byte != b'0')
}

struct ResetOtlpGuard;

impl Drop for ResetOtlpGuard {
    fn drop(&mut self) {
        reset_status_for_tests();
    }
}

#[test]
fn url_resolution_handles_base_signal_paths_and_rejects_invalid_schemes() {
    assert_eq!(
        traces_url("http://127.0.0.1:4318").unwrap(),
        "http://127.0.0.1:4318/v1/traces"
    );
    assert_eq!(
        metrics_url("http://127.0.0.1:4318/").unwrap(),
        "http://127.0.0.1:4318/v1/metrics"
    );
    assert_eq!(
        traces_url("http://host:4318/v1/traces").unwrap(),
        "http://host:4318/v1/traces"
    );
    assert_eq!(
        metrics_url("http://host:4318/v1/traces").unwrap(),
        "http://host:4318/v1/metrics"
    );
    assert_eq!(
        traces_url("https://otlp.example.com/collector/v1/metrics/").unwrap(),
        "https://otlp.example.com/collector/v1/traces"
    );
    assert_eq!(
        metrics_url("https://otlp.example.com/collector?env=prod").unwrap(),
        "https://otlp.example.com/collector/v1/metrics?env=prod"
    );

    assert!(traces_url("").is_err());
    assert!(traces_url("   ").is_err());
    assert!(traces_url("grpc://127.0.0.1:4317").is_err());
    assert!(metrics_url("ftp://collector.example.com").is_err());
    assert!(traces_url("not-a-valid-url").is_err());
}

#[test]
fn settings_defaults_masking_and_merge_roundtrip() {
    let default_settings = OtlpSettings::default();
    assert!(default_settings.is_default());
    assert!(!default_settings.enabled);
    assert_eq!(default_settings.service_name, DEFAULT_SERVICE_NAME);
    assert!(default_settings.export_traces);
    assert!(default_settings.export_metrics);
    assert_eq!(default_settings.timeout_ms, DEFAULT_TIMEOUT_MS);

    // 缺失字段反序列化应补齐默认值。
    let parsed: OtlpSettings = serde_json::from_str("{}").unwrap();
    assert_eq!(parsed, default_settings);

    let existing = OtlpSettings {
        enabled: true,
        endpoint: "https://otlp.example.com".to_string(),
        service_name: "my-gateway".to_string(),
        export_traces: true,
        export_metrics: true,
        headers: vec![
            OtlpHeader {
                key: "Authorization".to_string(),
                value: "Bearer super-secret-token".to_string(),
            },
            OtlpHeader {
                key: "X-API-Key".to_string(),
                value: "dd-key-123456".to_string(),
            },
            OtlpHeader {
                key: "X-Client-Secret".to_string(),
                value: "sec-999".to_string(),
            },
            OtlpHeader {
                key: "X-Tenant".to_string(),
                value: "team-alpha".to_string(),
            },
            OtlpHeader {
                key: "X-Empty-Token".to_string(),
                value: String::new(),
            },
        ],
        timeout_ms: 8000,
    };
    assert!(!existing.is_default());

    let masked = existing.masked_for_ui();
    assert_eq!(masked.headers[0].value, HEADER_SECRET_MASK);
    assert_eq!(masked.headers[1].value, HEADER_SECRET_MASK);
    assert_eq!(masked.headers[2].value, HEADER_SECRET_MASK);
    assert_eq!(masked.headers[3].value, "team-alpha");
    assert_eq!(masked.headers[4].value, "");
    let serialized = serde_json::to_string(&masked).unwrap();
    assert!(!serialized.contains("super-secret-token"));
    assert!(!serialized.contains("dd-key-123456"));
    assert!(!serialized.contains("sec-999"));

    // 前端回传：Authorization 保持占位符（不同大小写）沿用原值，X-API-Key 改新值，
    // X-Tenant 更新，额外带入一个历史上不存在的占位符头应被丢弃，超时应夹紧。
    let incoming = OtlpSettings {
        enabled: true,
        endpoint: "  https://otlp.example.com  ".to_string(),
        service_name: "  ".to_string(),
        export_traces: true,
        export_metrics: false,
        headers: vec![
            OtlpHeader {
                key: "authorization".to_string(),
                value: HEADER_SECRET_MASK.to_string(),
            },
            OtlpHeader {
                key: "X-API-Key".to_string(),
                value: "dd-key-rotated".to_string(),
            },
            OtlpHeader {
                key: "X-Tenant".to_string(),
                value: "team-beta".to_string(),
            },
            OtlpHeader {
                key: "X-Phantom-Secret".to_string(),
                value: HEADER_SECRET_MASK.to_string(),
            },
            OtlpHeader {
                key: "   ".to_string(),
                value: "ignored".to_string(),
            },
        ],
        timeout_ms: 999_999,
    };

    let merged = OtlpSettings::merge_from_ui(&existing, incoming);
    assert_eq!(merged.endpoint, "https://otlp.example.com");
    assert_eq!(merged.service_name, DEFAULT_SERVICE_NAME);
    assert!(!merged.export_metrics);
    assert_eq!(merged.timeout_ms, MAX_TIMEOUT_MS);
    assert_eq!(
        merged.headers,
        vec![
            OtlpHeader {
                key: "authorization".to_string(),
                value: "Bearer super-secret-token".to_string(),
            },
            OtlpHeader {
                key: "X-API-Key".to_string(),
                value: "dd-key-rotated".to_string(),
            },
            OtlpHeader {
                key: "X-Tenant".to_string(),
                value: "team-beta".to_string(),
            },
        ]
    );

    // 低于下限的超时夹紧到 MIN_TIMEOUT_MS。
    let low_timeout = OtlpSettings::merge_from_ui(
        &existing,
        OtlpSettings {
            timeout_ms: 100,
            ..OtlpSettings::default()
        },
    );
    assert_eq!(low_timeout.timeout_ms, MIN_TIMEOUT_MS);
}

#[test]
fn masked_headers_are_bound_to_the_saved_endpoint() {
    let existing = OtlpSettings {
        endpoint: "https://collector.invalid/team-a".into(),
        headers: vec![OtlpHeader { key: "Authorization".into(), value: "fixture-a".into() }],
        ..Default::default()
    };
    let mut patch = existing.masked_for_ui();
    assert_eq!(OtlpSettings::checked_merge_from_ui(&existing, patch.clone()).unwrap(), existing);
    patch.endpoint = "https://collector.invalid/team-b".into();
    assert!(OtlpSettings::checked_merge_from_ui(&existing, patch.clone()).is_err());
    assert!(OtlpSettings::merge_from_ui(&existing, patch.clone()).headers.is_empty());
    patch.headers[0].value = "fixture-b".into();
    assert_eq!(OtlpSettings::checked_merge_from_ui(&existing, patch.clone()).unwrap(), patch);
    patch.headers.clear();
    assert!(OtlpSettings::checked_merge_from_ui(&existing, patch).unwrap().headers.is_empty());
}

#[test]
fn traces_payload_schema_thread_correlation_and_error_status() {
    let settings = OtlpSettings {
        service_name: "codex-gw-prod".to_string(),
        ..OtlpSettings::default()
    };
    let turn1 = sample_entry("req-turn-1", Some("thread-abc"));
    let turn2 = sample_entry("req-turn-2", Some("thread-abc"));
    let standalone = sample_entry("req-standalone", None);

    let payload1 = build_traces_payload(&settings, &turn1, Some(0.0125));
    let payload1_again = build_traces_payload(&settings, &turn1, Some(0.0125));
    let payload2 = build_traces_payload(&settings, &turn2, None);
    let payload_standalone = build_traces_payload(&settings, &standalone, None);

    let resource_attrs = payload1["resourceSpans"][0]["resource"]["attributes"]
        .as_array()
        .expect("resource.attributes");
    assert_eq!(
        find_attr(resource_attrs, "service.name").and_then(|v| v["stringValue"].as_str()),
        Some("codex-gw-prod")
    );
    assert!(
        find_attr(resource_attrs, "service.version")
            .and_then(|v| v["stringValue"].as_str())
            .is_some_and(|v| !v.is_empty())
    );
    assert_eq!(
        payload1["resourceSpans"][0]["scopeSpans"][0]["scope"]["name"].as_str(),
        Some("codex-plus-core")
    );

    let span1 = &payload1["resourceSpans"][0]["scopeSpans"][0]["spans"][0];
    let span1_again = &payload1_again["resourceSpans"][0]["scopeSpans"][0]["spans"][0];
    let span2 = &payload2["resourceSpans"][0]["scopeSpans"][0]["spans"][0];
    let span_standalone = &payload_standalone["resourceSpans"][0]["scopeSpans"][0]["spans"][0];

    let trace1 = span1["traceId"].as_str().expect("traceId");
    let span_id1 = span1["spanId"].as_str().expect("spanId");
    let trace2 = span2["traceId"].as_str().expect("traceId");
    let span_id2 = span2["spanId"].as_str().expect("spanId");
    let trace_standalone = span_standalone["traceId"].as_str().expect("traceId");

    assert!(is_valid_non_zero_hex(trace1, 32), "invalid traceId: {trace1}");
    assert!(is_valid_non_zero_hex(span_id1, 16), "invalid spanId: {span_id1}");
    // 确定性派生
    assert_eq!(trace1, span1_again["traceId"].as_str().unwrap());
    assert_eq!(span_id1, span1_again["spanId"].as_str().unwrap());
    // 同一 thread_id 跨轮次共享相同 traceId，但各自拥有独立 spanId
    assert_eq!(trace1, trace2);
    assert_ne!(span_id1, span_id2);
    // 无 thread_id 时独立派生 traceId
    assert!(is_valid_non_zero_hex(trace_standalone, 32));
    assert_ne!(trace1, trace_standalone);

    assert_eq!(span1["name"].as_str(), Some("gen_ai.request"));
    assert_eq!(span1["kind"].as_u64(), Some(3));
    assert_eq!(
        span1["startTimeUnixNano"].as_str(),
        Some("1735000000000000000")
    );
    assert_eq!(
        span1["endTimeUnixNano"].as_str(),
        Some("1735000001250000000")
    );
    assert_eq!(span1["status"]["code"].as_u64(), Some(1));

    let attrs = span1["attributes"].as_array().expect("span.attributes");
    assert_eq!(
        find_attr(attrs, "gen_ai.request.model").and_then(|v| v["stringValue"].as_str()),
        Some("claude-sonnet-4-5")
    );
    assert_eq!(
        find_attr(attrs, "gen_ai.response.model").and_then(|v| v["stringValue"].as_str()),
        Some("claude-sonnet-4-5-20250929")
    );
    assert_eq!(
        find_attr(attrs, "codex_plus.agent").and_then(|v| v["stringValue"].as_str()),
        Some("claude")
    );
    assert_eq!(
        find_attr(attrs, "codex_plus.relay").and_then(|v| v["stringValue"].as_str()),
        Some("Anthropic Primary")
    );
    assert_eq!(
        find_attr(attrs, "codex_plus.wire_api").and_then(|v| v["stringValue"].as_str()),
        Some("anthropic_messages")
    );
    assert_eq!(
        find_attr(attrs, "http.request.method").and_then(|v| v["stringValue"].as_str()),
        Some("POST")
    );
    assert_eq!(
        find_attr(attrs, "url.path").and_then(|v| v["stringValue"].as_str()),
        Some("/gw/claude/v1/messages")
    );
    assert_eq!(
        find_attr(attrs, "http.response.status_code").and_then(|v| v["intValue"].as_str()),
        Some("200")
    );
    assert_eq!(
        find_attr(attrs, "gen_ai.usage.input_tokens").and_then(|v| v["intValue"].as_str()),
        Some("1200")
    );
    assert_eq!(
        find_attr(attrs, "gen_ai.usage.output_tokens").and_then(|v| v["intValue"].as_str()),
        Some("350")
    );
    assert_eq!(
        find_attr(attrs, "gen_ai.usage.cached_tokens").and_then(|v| v["intValue"].as_str()),
        Some("800")
    );
    assert_eq!(
        find_attr(attrs, "gen_ai.usage.reasoning_tokens").and_then(|v| v["intValue"].as_str()),
        Some("90")
    );
    assert_eq!(
        find_attr(attrs, "codex_plus.first_token_ms").and_then(|v| v["intValue"].as_str()),
        Some("320")
    );
    assert_eq!(
        find_attr(attrs, "codex_plus.attempts").and_then(|v| v["intValue"].as_str()),
        Some("2")
    );
    assert_eq!(
        find_attr(attrs, "codex_plus.stream").and_then(|v| v["boolValue"].as_bool()),
        Some(true)
    );
    assert_eq!(
        find_attr(attrs, "codex_plus.cost_usd").and_then(|v| v["doubleValue"].as_f64()),
        Some(0.0125)
    );

    // 失败请求的 status.code = 2 且携带错误消息。
    let mut failed = sample_entry("req-fail", None);
    failed.success = false;
    failed.status_code = 502;
    failed.error = Some("upstream bad gateway".to_string());
    let failed_payload = build_traces_payload(&settings, &failed, None);
    let failed_span = &failed_payload["resourceSpans"][0]["scopeSpans"][0]["spans"][0];
    assert_eq!(failed_span["status"]["code"].as_u64(), Some(2));
    assert_eq!(
        failed_span["status"]["message"].as_str(),
        Some("upstream bad gateway")
    );
}

#[test]
fn metrics_payload_contains_request_duration_tokens_and_cost() {
    let settings = OtlpSettings::default();
    let entry = sample_entry("req-metrics-1", None);
    let payload = build_metrics_payload(&settings, &entry, Some(0.042));

    let metrics = payload["resourceMetrics"][0]["scopeMetrics"][0]["metrics"]
        .as_array()
        .expect("metrics array");
    let metric_by_name = |name: &str| {
        metrics
            .iter()
            .find(|item| item.get("name").and_then(Value::as_str) == Some(name))
            .unwrap_or_else(|| panic!("missing metric {name}"))
    };

    let req_count = metric_by_name("gen_ai.client.request.count");
    assert_eq!(req_count["sum"]["dataPoints"][0]["asInt"].as_str(), Some("1"));

    let duration = metric_by_name("gen_ai.client.operation.duration");
    assert_eq!(duration["unit"].as_str(), Some("ms"));
    assert_eq!(
        duration["gauge"]["dataPoints"][0]["asDouble"].as_f64(),
        Some(1250.0)
    );

    let tokens = metric_by_name("gen_ai.client.token.usage");
    let token_points = tokens["sum"]["dataPoints"].as_array().expect("token dataPoints");
    let token_val = |token_type: &str| {
        token_points
            .iter()
            .find(|dp| {
                dp["attributes"].as_array().is_some_and(|attrs| {
                    find_attr(attrs, "gen_ai.token.type")
                        .and_then(|v| v["stringValue"].as_str())
                        == Some(token_type)
                })
            })
            .and_then(|dp| dp["asInt"].as_str())
    };
    assert_eq!(token_val("input"), Some("1200"));
    assert_eq!(token_val("output"), Some("350"));
    assert_eq!(token_val("cached"), Some("800"));
    assert_eq!(token_val("reasoning"), Some("90"));

    let cost = metric_by_name("codex_plus.request.cost_usd");
    assert_eq!(
        cost["sum"]["dataPoints"][0]["asDouble"].as_f64(),
        Some(0.042)
    );
}

#[tokio::test]
async fn export_entry_and_test_connection_send_otlp_requests_with_headers() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/traces"))
        .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/metrics"))
        .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
        .mount(&server)
        .await;

    let settings = OtlpSettings {
        enabled: true,
        endpoint: server.uri(),
        service_name: "codex-e2e".to_string(),
        export_traces: true,
        export_metrics: true,
        headers: vec![
            OtlpHeader {
                key: "Authorization".to_string(),
                value: "Bearer otlp-secret-xyz".to_string(),
            },
            OtlpHeader {
                key: "X-Org-Id".to_string(),
                value: "org-42".to_string(),
            },
        ],
        timeout_ms: 3000,
    };

    let entry = sample_entry("req-e2e-1", Some("thread-e2e"));
    export_entry(&settings, &entry, Some(0.005)).await.unwrap();

    let test_res = test_connection(&settings).await.unwrap();
    assert!(test_res.ok);
    assert!(test_res.traces_sent);
    assert!(test_res.metrics_sent);
    assert!(!test_res.message.is_empty());

    let requests = server.received_requests().await.unwrap();
    let trace_reqs: Vec<_> = requests
        .iter()
        .filter(|req| req.url.path() == "/v1/traces")
        .collect();
    let metric_reqs: Vec<_> = requests
        .iter()
        .filter(|req| req.url.path() == "/v1/metrics")
        .collect();
    assert_eq!(trace_reqs.len(), 2);
    assert_eq!(metric_reqs.len(), 2);

    for req in &requests {
        assert_eq!(
            received_header(req, "content-type").as_deref(),
            Some("application/json")
        );
        assert_eq!(
            received_header(req, "authorization").as_deref(),
            Some("Bearer otlp-secret-xyz")
        );
        assert_eq!(received_header(req, "x-org-id").as_deref(), Some("org-42"));
    }

    let first_trace: Value = serde_json::from_slice(&trace_reqs[0].body).unwrap();
    assert_eq!(
        first_trace["resourceSpans"][0]["scopeSpans"][0]["spans"][0]["name"].as_str(),
        Some("gen_ai.request")
    );
    let test_trace: Value = serde_json::from_slice(&trace_reqs[1].body).unwrap();
    let test_attrs = test_trace["resourceSpans"][0]["scopeSpans"][0]["spans"][0]["attributes"]
        .as_array()
        .unwrap();
    assert_eq!(
        find_attr(test_attrs, "gen_ai.request.model").and_then(|v| v["stringValue"].as_str()),
        Some("otlp_test")
    );

    let first_metric: Value = serde_json::from_slice(&metric_reqs[0].body).unwrap();
    assert!(first_metric["resourceMetrics"].is_array());
}

#[tokio::test]
async fn export_entry_propagates_collector_http_errors_and_respects_signal_toggles() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/traces"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/metrics"))
        .respond_with(ResponseTemplate::new(503).set_body_string("collector overloaded"))
        .mount(&server)
        .await;

    let entry = sample_entry("req-err-1", None);

    // 仅开启 Traces 时，不发 Metrics，应成功。
    let traces_only = OtlpSettings {
        enabled: true,
        endpoint: server.uri(),
        export_traces: true,
        export_metrics: false,
        ..OtlpSettings::default()
    };
    export_entry(&traces_only, &entry, None).await.unwrap();

    // 开启 Metrics 时，收到 503 应返回错误并带出状态码。
    let with_metrics = OtlpSettings {
        export_metrics: true,
        ..traces_only.clone()
    };
    let err = export_entry(&with_metrics, &entry, None)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("503"), "unexpected error: {err}");

    // 两个信号都关时，test_connection 应拒绝。
    let none_enabled = OtlpSettings {
        export_traces: false,
        export_metrics: false,
        ..traces_only
    };
    assert!(test_connection(&none_enabled).await.is_err());
}

#[test]
fn queued_records_are_dropped_when_destination_or_credentials_change() {
    let _lock = crate::common::global_state_lock();
    let _reset = ResetOtlpGuard;
    reset_status_for_tests();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let (original, next) = runtime.block_on(async {
        let original = MockServer::start().await;
        let next = MockServer::start().await;
        let next_url = next.uri();
        Mock::given(method("POST"))
            .respond_with(move |_: &wiremock::Request| {
                // 后台线程仍在等待第一条的响应，以下任务都确定尚未出队。
                enqueue_request_log(&sample_entry("old-endpoint", None), None);
                let mut settings = OtlpSettings {
                    enabled: true,
                    endpoint: next_url.clone(),
                    export_metrics: false,
                    ..Default::default()
                };
                configure(&settings);
                enqueue_request_log(&sample_entry("old-account", None), None);
                settings.headers.push(OtlpHeader { key: "X-API-Key".into(), value: "fixture".into() });
                configure(&settings);
                enqueue_request_log(&sample_entry("new-account", None), None);
                settings.timeout_ms += 1000;
                configure(&settings);
                configure(&settings);
                ResponseTemplate::new(200)
            })
            .mount(&original)
            .await;
        Mock::given(method("POST")).respond_with(ResponseTemplate::new(200)).mount(&next).await;
        (original, next)
    });
    configure(&OtlpSettings {
        enabled: true,
        endpoint: original.uri(),
        export_metrics: false,
        ..Default::default()
    });
    enqueue_request_log(&sample_entry("first", None), None);
    let deadline = Instant::now() + Duration::from_secs(5);
    while status().exported_count < 2 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(status().exported_count, 2);
    assert_eq!(status().dropped_count, 2);
    let received = runtime.block_on(next.received_requests()).unwrap();
    assert_eq!(received.len(), 1);
    assert_eq!(received_header(&received[0], "x-api-key").as_deref(), Some("fixture"));
    let payload: Value = serde_json::from_slice(&received[0].body).unwrap();
    let span = &payload["resourceSpans"][0]["scopeSpans"][0]["spans"][0];
    assert_eq!(span["spanId"], codex_plus_core::gateway::otlp::derive_span_id(&sample_entry("new-account", None)));
}

#[tokio::test]
async fn collector_redirect_does_not_forward_headers_or_request_records() {
    let original = MockServer::start().await;
    let next = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(307).insert_header("location", next.uri()))
        .mount(&original)
        .await;
    let settings = OtlpSettings {
        endpoint: original.uri(),
        export_metrics: false,
        headers: vec![OtlpHeader { key: "X-API-Key".into(), value: "fixture".into() }],
        ..Default::default()
    };
    assert!(test_connection(&settings).await.is_err());
    assert!(next.received_requests().await.unwrap().is_empty());
}

#[test]
fn background_queue_exports_non_blocking_from_sync_context() {
    let _lock = crate::common::global_state_lock();
    let _reset = ResetOtlpGuard;
    reset_status_for_tests();

    // 未开启时入队是纯原子快路径，不触发导出。
    let entry = sample_entry("req-bg-1", Some("thread-bg"));
    enqueue_request_log(&entry, Some(0.01));
    let before = status();
    assert!(!before.enabled);
    assert_eq!(before.exported_count, 0);
    assert_eq!(before.failed_count, 0);

    // 启用后台导出并在独立同步上下文中投递，验证后台线程完成异步发送并更新状态。
    // 使用 multi-thread runtime 让 MockServer 在后台持续接受连接，同时主线程保持同步（无 tokio 上下文）。
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let server = runtime.block_on(async {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/traces"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/metrics"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        server
    });

    configure(&OtlpSettings {
        enabled: true,
        endpoint: server.uri(),
        export_traces: true,
        export_metrics: true,
        ..OtlpSettings::default()
    });
    assert!(status().enabled);

    // 直接在同步函数（非 tokio 上下文）里调用，验证不会 panic 或阻塞。
    enqueue_request_log(&entry, Some(0.02));

    let deadline = Instant::now() + Duration::from_secs(5);
    while status().exported_count < 1 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }

    let after = status();
    assert_eq!(after.exported_count, 1, "status: {after:?}");
    assert_eq!(after.failed_count, 0, "status: {after:?}");
    assert!(after.last_export_at_ms.is_some());
    assert!(after.last_error.is_none());

    let requests = runtime.block_on(async { server.received_requests().await.unwrap() });
    assert_eq!(requests.len(), 2);
}
