use codex_plus_core::protocol_proxy::{
    CompactionSseConverter, chat_completion_to_response_with_request,
    chat_sse_to_responses_sse_with_request, open_responses_proxy_request_with_settings,
    open_responses_proxy_request_with_settings_for_path, responses_to_chat_completions,
    wrap_non_stream_response_as_compaction,
};
use codex_plus_core::settings::{BackendSettings, RelayMode, RelayProfile, RelayProtocol};
use serde_json::{Value, json};
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

fn settings(protocol: RelayProtocol, url: &str) -> BackendSettings {
    BackendSettings {
        relay_profiles_enabled: true,
        active_relay_id: "fixture".into(),
        relay_profiles: vec![RelayProfile {
            id: "fixture".into(),
            base_url: format!("{url}/v1"),
            api_key: "fixture-only".into(),
            protocol,
            relay_mode: RelayMode::PureApi,
            ..RelayProfile::default()
        }],
        ..BackendSettings::default()
    }
}

#[tokio::test]
async fn managed_gateway_forwards_published_routes_before_legacy_aggregation() {
    use codex_plus_core::gateway::apply::CODEX_GATEWAY_RELAY_ID;
    let _state = crate::common::IsolatedTestState::new();
    let gateway = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"output":[]})))
        .mount(&gateway)
        .await;
    let mut managed = settings(RelayProtocol::Responses, &gateway.uri());
    managed.active_relay_id = CODEX_GATEWAY_RELAY_ID.into();
    managed.relay_profiles[0].id = CODEX_GATEWAY_RELAY_ID.into();
    // #3832 的「系统默认」和包含间隔号的订阅别名，经过前置代理时仍带供应商身份。
    let default = "cpx-route-80b32b98f2c93bf0/gpt-6.3-astra";
    let subscription = "cpx-route-e08ac4e0a119bbfc/gpt-6.3-astra";
    let api = "api/gpt-6.3-astra";
    managed.relay_profiles[0].model_list = format!("{default}[1M]\n{subscription}\n{api}");
    let models = [default, subscription, api, default];
    for model in models {
        let response = open_responses_proxy_request_with_settings(
            &json!({"model":model,"input":"hello","prompt_cache_key":"same-thread"}).to_string(),
            managed.clone(),
        )
        .await
        .unwrap();
        assert_eq!(response.status_code, 200, "{model}");
    }
    let mut direct = settings(RelayProtocol::Responses, &gateway.uri());
    direct.relay_profiles[0].model_list = default.into();
    for (config, model) in [
        (managed.clone(), "cpx-removed/gpt"),
        (managed, "cpx-route-80b32b98f2c93bf0/removed"),
        (direct, default),
    ] {
        let response = open_responses_proxy_request_with_settings(
            &json!({"model":model,"input":"hello"}).to_string(),
            config,
        )
        .await
        .unwrap();
        assert_eq!(response.status_code, 400, "{model}");
        let body: Value = serde_json::from_slice(response.buffered_body.as_ref().unwrap()).unwrap();
        assert_eq!(body["error"]["code"], "aggregate_model_unavailable");
    }
    let requests = gateway.received_requests().await.unwrap();
    assert_eq!(requests.len(), models.len());
    for (request, model) in requests.iter().zip(models) {
        assert_eq!(request.body_json::<Value>().unwrap()["model"], model);
    }
}

fn events(bytes: &[u8]) -> Vec<Value> {
    std::str::from_utf8(bytes)
        .unwrap()
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter(|data| *data != "[DONE]")
        .map(|data| serde_json::from_str(data).unwrap())
        .collect()
}

fn assert_failed(bytes: &[u8]) {
    let values = events(bytes);
    assert!(
        values.iter().any(|v| v["type"] == "response.failed"),
        "{values:?}"
    );
    assert!(
        !values
            .iter()
            .any(|v| v["type"] == "response.completed" || v["type"] == "response.output_item.done")
    );
}

#[tokio::test]
async fn unsupported_files_never_send_a_partial_chat_or_anthropic_request() {
    for protocol in [
        RelayProtocol::ChatCompletions,
        RelayProtocol::AnthropicMessages,
    ] {
        for file in [
            json!({"type":"input_file","file_data":"private-fixture"}),
            json!({"type":"input_file","file_id":"file-fixture","filename":"private.txt"}),
        ] {
            let upstream = MockServer::start().await;
            let error = open_responses_proxy_request_with_settings(
                &json!({"model":"fixture","input":[
                    {"role":"user","content":[{"type":"input_text","text":"read"},file]}
                ]})
                .to_string(),
                settings(protocol, &upstream.uri()),
            )
            .await
            .err()
            .unwrap();
            assert!(error.to_string().contains("input_file"));
            assert!(!error.to_string().contains("private-fixture"));
            assert!(upstream.received_requests().await.unwrap().is_empty());
        }
    }
    let request = json!({"input":[{"type":"function_call","name":"inspect","call_id":"c",
        "arguments":"{\"type\":\"input_file\"}"},{"type":"function_call_output","call_id":"c","output":"input_file"}]});
    assert!(
        responses_to_chat_completions(request).is_ok(),
        "工具的任意字符串不是附件协议位置"
    );
}

#[tokio::test]
async fn vlm_failure_or_missing_configuration_never_contacts_primary() {
    for configured in [false, true] {
        let primary = MockServer::start().await;
        let vlm = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(403))
            .mount(&vlm)
            .await;
        let mut configured_settings = settings(RelayProtocol::ChatCompletions, &primary.uri());
        let relay = &mut configured_settings.relay_profiles[0];
        relay.model_vlm = json!({"fixture":"vlm"}).to_string();
        if configured {
            relay.vlm_base_url = vlm.uri();
            relay.vlm_api_key = "fixture".into();
            relay.vlm_model = "vision".into();
        }
        let error = open_responses_proxy_request_with_settings(&json!({"model":"fixture","input":[
            {"role":"user","content":[{"type":"input_image","image_url":format!("https://fixture.invalid/{}.png",uuid::Uuid::new_v4())}]}
        ]}).to_string(), configured_settings).await.err().unwrap();
        assert!(
            error
                .downcast_ref::<codex_plus_core::vision::VlmPreprocessError>()
                .is_some()
        );
        assert!(primary.received_requests().await.unwrap().is_empty());
        assert_eq!(
            vlm.received_requests().await.unwrap().is_empty(),
            !configured
        );
    }
}

#[tokio::test]
async fn vlm_success_sends_description_without_images() {
    let primary = MockServer::start().await;
    let vlm = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"choices":[{"message":{"content":"fixture picture"}}]})),
        )
        .mount(&vlm)
        .await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            json!({"choices":[{"message":{"content":"ok"},"finish_reason":"stop"}]}),
        ))
        .mount(&primary)
        .await;
    let mut configured = settings(RelayProtocol::ChatCompletions, &primary.uri());
    let relay = &mut configured.relay_profiles[0];
    relay.model_vlm = json!({"fixture":"vlm"}).to_string();
    relay.vlm_base_url = vlm.uri();
    relay.vlm_api_key = "fixture".into();
    relay.vlm_model = "vision".into();
    open_responses_proxy_request_with_settings(&json!({"model":"fixture","input":[{"role":"user","content":[
        {"type":"input_image","image_url":format!("https://fixture.invalid/{}.png",uuid::Uuid::new_v4())}]}]}).to_string(),configured).await.unwrap();
    let sent = primary.received_requests().await.unwrap();
    assert_eq!(sent.len(), 1);
    let body: Value = serde_json::from_slice(&sent[0].body).unwrap();
    assert!(body.to_string().contains("fixture picture"));
    assert!(!body.to_string().contains("image_url"));
}

#[tokio::test]
async fn responses_preprocesses_bare_images_and_uses_input_text_placeholders() {
    for mode in ["send-as-is", "strip", "vlm"] {
        let primary = MockServer::start().await;
        let vision = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"output": []})))
            .mount(&primary)
            .await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{"message": {"content": "bare image caption"}}]
            })))
            .mount(&vision)
            .await;
        let mut configured = settings(RelayProtocol::Responses, &primary.uri());
        let relay = &mut configured.relay_profiles[0];
        relay.model_vlm = json!({"fixture": mode, "unrelated": "unknown"}).to_string();
        relay.vlm_base_url = vision.uri();
        relay.vlm_api_key = "fixture".into();
        relay.vlm_model = "vision".into();
        let url = format!("https://image.test/{}.png", uuid::Uuid::new_v4());
        let mut input = json!([
            {"role": "user", "content": [{"type": "input_text", "text": "before"}]},
            {"type": "input_image", "image_url": url}
        ]);
        if mode == "strip" {
            input.as_array_mut().unwrap().extend([
                json!({"role":"user", "content": [{"type":"input_image", "image_url": url}]}),
                json!({"type":"image_url", "image_url":{"url":url}}),
                json!({"type":"image", "source":{"type":"url", "url":url}}),
            ]);
        }
        let body = json!({"model": "fixture", "input": input});
        open_responses_proxy_request_with_settings(&body.to_string(), configured)
            .await
            .unwrap();
        let requests = primary.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        let sent: Value = serde_json::from_slice(&requests[0].body).unwrap();
        let calls = vision.received_requests().await.unwrap();
        assert_eq!(calls.len(), usize::from(mode == "vlm"));
        assert_eq!(sent["input"][0]["content"], input[0]["content"]);
        if mode == "send-as-is" {
            assert_eq!(sent["input"][1], input[1]);
            continue;
        }
        assert!(!sent.to_string().contains(&url));
        let items = sent["input"].as_array().unwrap();
        assert_eq!(items.len(), input.as_array().unwrap().len());
        for item in &items[1..] {
            assert_eq!(item["role"], "user");
            assert_eq!(item["content"][0]["type"], "input_text");
            let expected = if mode == "strip" {
                "[图片已省略]"
            } else {
                "bare image caption"
            };
            assert!(
                item["content"][0]["text"]
                    .as_str()
                    .unwrap()
                    .contains(expected)
            );
        }
    }
}

#[tokio::test]
async fn vlm_reuses_anthropic_provider_with_base64_and_preserves_bare_input_image() {
    use wiremock::matchers::{header, path};

    let primary = MockServer::start().await;
    let vlm = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .and(header("x-api-key", "sk-vlm-reused"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "content": [{"type": "text", "text": "reused anthropic vlm caption"}]
        })))
        .mount(&vlm)
        .await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            json!({"choices":[{"message":{"content":"ok"},"finish_reason":"stop"}]}),
        ))
        .mount(&primary)
        .await;

    let mut configured = settings(RelayProtocol::ChatCompletions, &primary.uri());
    let mut vlm_provider = codex_plus_core::settings::RelayProfile::default();
    vlm_provider.id = "vlm-anthropic-reuse".into();
    vlm_provider.name = "VLM Anthropic".into();
    vlm_provider.base_url = vlm.uri();
    vlm_provider.api_key = "sk-vlm-reused".into();
    vlm_provider.protocol = RelayProtocol::AnthropicMessages;
    vlm_provider.model = "deepseek-v4.1-flash".into();
    configured.relay_profiles.push(vlm_provider);

    let relay = &mut configured.relay_profiles[0];
    relay.model_vlm = json!({"fixture": "vlm"}).to_string();
    relay.vlm_provider_id = "vlm-anthropic-reuse".into();
    relay.vlm_image_encoding = "base64".into();

    open_responses_proxy_request_with_settings(
        &json!({
            "model": "fixture",
            "input": [
                {"type": "input_image", "image_url": "data:image/png;base64,cmV1c2Vk"}
            ]
        })
        .to_string(),
        configured,
    )
    .await
    .unwrap();

    let vlm_requests = vlm.received_requests().await.unwrap();
    assert_eq!(vlm_requests.len(), 1);
    let vlm_body: Value = serde_json::from_slice(&vlm_requests[0].body).unwrap();
    assert_eq!(vlm_body["model"], "deepseek-v4.1-flash");
    assert_eq!(vlm_body["messages"][0]["content"][0]["type"], "image");
    assert_eq!(vlm_body["messages"][0]["content"][0]["source"]["type"], "base64");
    assert_eq!(vlm_body["messages"][0]["content"][0]["source"]["data"], "cmV1c2Vk");

    let primary_requests = primary.received_requests().await.unwrap();
    assert_eq!(primary_requests.len(), 1);
    let primary_body: Value = serde_json::from_slice(&primary_requests[0].body).unwrap();
    assert!(primary_body.to_string().contains("reused anthropic vlm caption"));
    assert!(!primary_body.to_string().contains("cmV1c2Vk"));
}

#[tokio::test]
async fn legacy_compact_json_requires_one_valid_checkpoint_without_retry() {
    for (body, expected) in [
        (
            json!({"object":"response.compaction","output":[{"type":"compaction","encrypted_content":"opaque"}]}),
            200,
        ),
        (
            json!({"output":[{"type":"message","content":[{"type":"output_text","text":"not checkpoint"}]}]}),
            502,
        ),
        (json!({"output":[]}), 502),
        (
            json!({"output":[{"type":"compaction","encrypted_content":" "}]}),
            502,
        ),
        (
            json!({"output":[{"type":"compaction","encrypted_content":"a"},{"type":"compaction","encrypted_content":"b"}]}),
            502,
        ),
        (
            json!({"status":"in_progress","output":[{"type":"compaction","encrypted_content":"opaque"}]}),
            502,
        ),
        (
            json!({"status":"failed","error":{"message":"fixture failure"}}),
            200,
        ),
    ] {
        let upstream = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(&upstream)
            .await;
        let mut result = open_responses_proxy_request_with_settings_for_path(
            &json!({"model":"fixture","stream":false,"input":"compact"}).to_string(),
            settings(RelayProtocol::Responses, &upstream.uri()),
            "/v1/responses/compact",
        )
        .await
        .unwrap();
        assert_eq!(result.status_code, expected);
        let payload = result.read_body().await.unwrap();
        if expected == 502 {
            assert!(String::from_utf8_lossy(&payload).contains("compaction_invalid_response"));
        }
        let sent = upstream.received_requests().await.unwrap();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].url.path(), "/v1/responses/compact");
    }
}

#[tokio::test]
async fn legacy_compact_sse_requires_complete_checkpoint_stream() {
    let item = "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"compaction\",\"encrypted_content\":\"opaque\"}}\n\n";
    let done = "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"fixture\",\"status\":\"completed\"}}\n\n";
    for (body, expected) in [
        (format!("{item}{done}"), 200),
        (done.to_string(), 502),
        (format!("{done}{item}"), 502),
        (format!("{item}{item}{done}"), 502),
        (item.to_string(), 502),
        (format!("{item}{done}data: {{"), 502),
        (format!("{item}{done}data: invalid\n\n"), 502),
        (
            format!(
                "{item}{done}data: {{\"type\":\"response.failed\",\"response\":{{\"status\":\"failed\"}}}}\n\n"
            ),
            200,
        ),
    ] {
        let failed = body.contains("response.failed");
        let upstream = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("Content-Type", "text/event-stream")
                    .set_body_string(body),
            )
            .mount(&upstream)
            .await;
        let mut result = open_responses_proxy_request_with_settings_for_path(
            &json!({"model":"fixture","stream":true,"input":"compact"}).to_string(),
            settings(RelayProtocol::Responses, &upstream.uri()),
            "/responses/compact",
        )
        .await
        .unwrap();
        assert_eq!(result.status_code, expected);
        if failed {
            assert_failed(&result.read_body().await.unwrap());
        }
        assert_eq!(upstream.received_requests().await.unwrap().len(), 1);
    }
}

#[tokio::test]
async fn native_v2_incomplete_checkpoint_is_not_delivered_before_failure() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST")).respond_with(ResponseTemplate::new(200).insert_header("Content-Type","text/event-stream")
        .set_body_string("data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"compaction\",\"encrypted_content\":\"not-completed\"}}\n\n"))
        .mount(&upstream).await;
    let mut result = open_responses_proxy_request_with_settings(
        &json!({"model":"fixture","stream":true,"input":[{"type":"compaction_trigger"}]})
            .to_string(),
        settings(RelayProtocol::Responses, &upstream.uri()),
    )
    .await
    .unwrap();
    assert_failed(&result.read_body().await.unwrap());
    assert_eq!(upstream.received_requests().await.unwrap().len(), 1);
}

#[test]
fn synthetic_compaction_requires_wire_completion_and_complete_events() {
    for chat in [false, true] {
        let delta = if chat {
            "data: {\"choices\":[{\"delta\":{\"content\":\"摘要\"}}]}\n\n"
        } else {
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"摘要\"}\n\n"
        };
        for suffix in [
            "",
            "data: [DONE]\n\n",
            "data: {",
            "data: {\"error\":{\"message\":\"failed\"}}\n\n",
        ] {
            let mut converter = CompactionSseConverter::new("fixture");
            if chat {
                converter = converter.with_chat_upstream();
            }
            converter.push_upstream_bytes(format!("{delta}{suffix}").as_bytes());
            assert_failed(&converter.finish());
        }
        let terminal = if chat {
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n"
        } else {
            "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n\n"
        };
        let mut converter = CompactionSseConverter::new("fixture");
        if chat {
            converter = converter.with_chat_upstream();
        }
        for chunk in format!("{delta}{terminal}").as_bytes().chunks(1) {
            converter.push_upstream_bytes(chunk);
        }
        let result = converter.finish_with_outcome();
        assert!(result.succeeded);
        assert_eq!(
            events(&result.payload)
                .iter()
                .filter(|v| v["type"] == "response.output_item.done")
                .count(),
            1
        );
        let mut converter = CompactionSseConverter::new("fixture");
        if chat {
            converter = converter.with_chat_upstream();
        }
        converter.push_upstream_bytes(
            format!("{delta}{terminal}data: {{\"error\":{{\"message\":\"late failure\"}}}}\n\n")
                .as_bytes(),
        );
        assert_failed(&converter.finish());
    }
    for body in [
        json!({"output":[{"type":"message","content":[{"type":"output_text","text":"partial"}]}]}),
        json!({"choices":[{"message":{"content":"partial"},"finish_reason":"length"}]}),
        json!({"choices":[{"message":{"content":"partial"}}]}),
    ] {
        assert_failed(
            &wrap_non_stream_response_as_compaction(body.to_string().as_bytes(), "fixture")
                .unwrap(),
        );
    }
    for body in [
        json!({"status":"completed","output":[{"type":"message","content":[{"type":"output_text","text":"summary"}]}]}),
        json!({"choices":[{"message":{"content":"summary"},"finish_reason":"stop"}]}),
    ] {
        assert!(
            events(
                &wrap_non_stream_response_as_compaction(body.to_string().as_bytes(), "fixture")
                    .unwrap()
            )
            .iter()
            .any(|v| v["type"] == "response.completed")
        );
    }
}

#[test]
fn namespace_projection_merges_children_and_uses_current_definition() {
    let child = |name: &str, description: &str| json!({"type":"function","name":name,"description":description,"parameters":{"type":"object"}});
    let request = json!({"model":"fixture","tools":[{"type":"namespace","name":"repo","tools":[child("search","current")]}],"input":[
        {"type":"tool_search_output","call_id":"old","tools":[{"type":"namespace","name":"repo","tools":[child("search","old")]}]},
        {"type":"tool_search_output","call_id":"new","tools":[{"type":"namespace","name":"repo","tools":[child("search","recent"),child("new_tool","new")]}]}]});
    let sent = responses_to_chat_completions(request.clone()).unwrap();
    let tools = sent["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 2);
    assert!(
        tools
            .iter()
            .any(|v| v["function"]["name"] == "repo__new_tool"
                || v["function"]["name"] == "mcp__repo__new_tool")
    );
    assert!(tools.iter().any(|v| {
        v["function"]["description"]
            .as_str()
            .unwrap_or("")
            .contains("current")
    }));
    let name = tools
        .iter()
        .find(|v| {
            v["function"]["name"]
                .as_str()
                .unwrap()
                .ends_with("new_tool")
        })
        .unwrap()["function"]["name"]
        .as_str()
        .unwrap();
    let response=chat_completion_to_response_with_request(json!({"choices":[{"message":{"tool_calls":[{"id":"call_new","type":"function","function":{"name":name,"arguments":"{}"}}]},"finish_reason":"tool_calls"}]}),&request).unwrap();
    assert_eq!(response["output"][0]["namespace"], "repo");
    assert_eq!(response["output"][0]["name"], "new_tool");
    let mut distinct = request.clone();
    distinct["tools"].as_array_mut().unwrap().push(
        json!({"type":"namespace","name":"another","tools":[child("search","other namespace")]}),
    );
    let projected = responses_to_chat_completions(distinct).unwrap();
    assert_eq!(projected["tools"].as_array().unwrap().len(), 3);
}

#[test]
fn same_named_client_search_survives_json_and_sse_round_trip() {
    let request = json!({"tools":[{"type":"web_search"},{"type":"function","name":"web_search","parameters":{"type":"object"}}],"input":"search"});
    let projected = responses_to_chat_completions(request.clone()).unwrap();
    assert_eq!(projected["tools"].as_array().unwrap().len(), 1);
    let response = json!({"choices":[{"message":{"tool_calls":[{"id":"search_call","type":"function","function":{"name":"web_search","arguments":"{}"}}]},"finish_reason":"tool_calls"}]});
    let restored = chat_completion_to_response_with_request(response, &request).unwrap();
    assert_eq!(restored["output"][0]["type"], "function_call");
    assert_eq!(restored["output"][0]["call_id"], "search_call");
    let sse = "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"search_call\",\"function\":{\"name\":\"web_search\",\"arguments\":\"{}\"}}]}}]}\n\ndata: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\ndata: [DONE]\n\n";
    let restored = chat_sse_to_responses_sse_with_request(sse, &request);
    let values = events(restored.as_bytes());
    assert!(
        values
            .iter()
            .any(|v| v["type"] == "response.output_item.done"
                && v["item"]["type"] == "function_call")
    );
    assert!(!restored.contains("web_search_call"));
}

/// #2759：原生压缩要整段读完才回响应头；经本地代理再转给网关时，网关那一跳还会按住推理
/// 阶段等首段可见输出。压缩请求、发给 Codex++ 本地服务的请求等响应头放宽到 600 秒，
/// 发给普通供应商的流式请求仍按 120 秒。
#[tokio::test]
async fn compaction_requests_wait_longer_for_upstream_headers() {
    let _state = crate::common::IsolatedTestState::new();
    let log_path = codex_plus_core::diagnostic_log::diagnostic_log_path();
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("Content-Type", "text/event-stream")
                .set_body_string(concat!(
                    "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"compaction\",\"encrypted_content\":\"checkpoint\"}}\n\n",
                    "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n\n",
                )),
        )
        .mount(&upstream)
        .await;
    // 网关托管的供应商（Codex 登录 ChatGPT 时本地代理把请求转给它）。
    let mut via_gateway = settings(RelayProtocol::Responses, &upstream.uri());
    via_gateway.relay_profiles[0].id =
        codex_plus_core::gateway::apply::CODEX_GATEWAY_RELAY_ID.into();
    via_gateway.active_relay_id = codex_plus_core::gateway::apply::CODEX_GATEWAY_RELAY_ID.into();
    for (input, settings) in [
        (
            json!([{"type":"compaction_trigger"}]),
            settings(RelayProtocol::Responses, &upstream.uri()),
        ),
        (
            json!("hello"),
            settings(RelayProtocol::Responses, &upstream.uri()),
        ),
        (json!("hello"), via_gateway),
    ] {
        let mut result = open_responses_proxy_request_with_settings(
            &json!({"model":"fixture","stream":true,"input":input}).to_string(),
            settings,
        )
        .await
        .unwrap();
        result.read_body().await.unwrap();
    }
    codex_plus_core::diagnostic_log::flush_diagnostic_log().unwrap();

    let contents = std::fs::read_to_string(&log_path).unwrap();
    let timeouts: Vec<u64> = contents
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|record| {
            record["event"] == "protocol_proxy.upstream_request"
                && record["detail"]["endpoint"]
                    .as_str()
                    .is_some_and(|endpoint| endpoint.starts_with(&upstream.uri()))
        })
        .filter_map(|record| record["detail"]["headerTimeoutSeconds"].as_u64())
        .collect();
    assert_eq!(timeouts, vec![600, 120, 600], "{contents}");
}

#[tokio::test]
async fn responses_image_references_are_rejected_locally_before_conversion_or_upload() {
    use codex_plus_core::vision::VlmPreprocessError;

    let primary = MockServer::start().await;
    let vision = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"output": []})))
        .mount(&primary)
        .await;
    let source = format!("{}/private-reference", vision.uri());
    let inputs = [
        json!({"type": "computer_call_output", "call_id": "call_1",
            "output": {"type": "computer_screenshot", "image_url": source}}),
        json!({"type": "computer_call_output", "call_id": "call_2",
            "output": {"type": "computer_screenshot", "file_id": source}}),
        json!({"role": "user", "content": [{"type": "input_image", "file_id": source}]}),
    ];
    for protocol in [
        RelayProtocol::Responses,
        RelayProtocol::ChatCompletions,
        RelayProtocol::AnthropicMessages,
        RelayProtocol::Gemini,
    ] {
        for item in &inputs {
            for mode in ["strip", "vlm"] {
                let screenshot = item["type"] == "computer_call_output";
                if !screenshot && mode == "strip" {
                    continue;
                }
                let mut configured = settings(protocol, &primary.uri());
                let relay = &mut configured.relay_profiles[0];
                relay.model_vlm = json!({"fixture": mode}).to_string();
                relay.vlm_base_url = vision.uri();
                relay.vlm_model = "vision".into();
                relay.vlm_api_key = "fixture".into();
                relay.vlm_image_encoding = "base64".into();
                let error = open_responses_proxy_request_with_settings(
                    &json!({"model": "fixture", "input": [item]}).to_string(),
                    configured,
                )
                .await
                .err()
                .expect("无法安全转为文本的图片应在本地拒绝");
                assert!(matches!(
                    error.downcast_ref::<VlmPreprocessError>(),
                    Some(VlmPreprocessError::ImageFormatRejected(_))
                ));
                let field = if screenshot {
                    "computer_screenshot"
                } else {
                    "file_id"
                };
                assert!(error.to_string().contains(field));
                assert!(!error.to_string().contains(&source));
            }
        }
    }
    assert!(primary.received_requests().await.unwrap().is_empty());
    assert!(vision.received_requests().await.unwrap().is_empty());

    open_responses_proxy_request_with_settings(
        &json!({"model": "fixture", "input": inputs}).to_string(),
        settings(RelayProtocol::Responses, &primary.uri()),
    )
    .await
    .unwrap();
    let sent = primary.received_requests().await.unwrap();
    assert_eq!(sent.len(), 1);
    assert_eq!(
        sent[0].body_json::<Value>().unwrap()["input"],
        json!(inputs)
    );
}

#[tokio::test]
async fn responses_tool_image_replacements_are_input_text_on_the_wire() {
    for mode in ["strip", "vlm"] {
        let primary = MockServer::start().await;
        let vision = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"output": []})))
            .mount(&primary)
            .await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{"message": {"content": "tool caption"}}]
            })))
            .mount(&vision)
            .await;
        let mut configured = settings(RelayProtocol::Responses, &primary.uri());
        let relay = &mut configured.relay_profiles[0];
        relay.model_vlm = json!({"fixture": mode}).to_string();
        relay.vlm_base_url = vision.uri();
        relay.vlm_model = "vision".into();
        relay.vlm_api_key = "fixture".into();
        let output = |kind: &str, id: &str| {
            json!({"type": kind, "call_id": id, "output": [
                {"type": "input_text", "text": "before"},
                {"type": "input_image", "image_url": format!("https://tool.test/{}.png", uuid::Uuid::new_v4())}
            ]})
        };
        let input = json!([
            {"type": "function_call", "call_id": "a", "name": "look", "arguments": "{}"},
            output("function_call_output", "a"),
            {"type": "custom_tool_call", "call_id": "b", "name": "inspect", "input": "probe"},
            output("custom_tool_call_output", "b")
        ]);
        open_responses_proxy_request_with_settings(
            &json!({"model": "fixture", "input": input}).to_string(),
            configured,
        )
        .await
        .unwrap();
        let sent = primary.received_requests().await.unwrap();
        assert_eq!(sent.len(), 1);
        let body = sent[0].body_json::<Value>().unwrap();
        let expected = if mode == "strip" {
            "[图片已省略]"
        } else {
            "\n[图片描述] tool caption"
        };
        for index in [1, 3] {
            let mut item = input[index].clone();
            item["output"][1] = json!({"type": "input_text", "text": expected});
            assert_eq!(body["input"][index], item);
        }
        let calls = vision.received_requests().await.unwrap();
        assert_eq!(calls.len(), if mode == "strip" { 0 } else { 2 });
    }
}
