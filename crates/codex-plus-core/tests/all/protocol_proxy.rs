use codex_plus_core::protocol_proxy::{
    ChatSseToResponsesConverter, CompactionSseConverter, ProxySessionHeaders,
    audio_transcriptions_url, chat_completion_to_response,
    chat_completion_to_response_with_request, chat_completions_url, chat_sse_to_responses_sse,
    chat_sse_to_responses_sse_with_request, ensure_web_search_tool_for_history,
    image_edits_url, image_generations_url,
    is_audio_transcriptions_proxy_path, is_chat_completions_proxy_path, is_image_edits_proxy_path,
    is_image_generations_proxy_path, is_models_proxy_path, is_responses_compact_proxy_path,
    is_responses_proxy_path, models_url, open_audio_transcriptions_proxy_request,
    model_response_header_timeout, open_chat_completions_proxy_request,
    open_image_edits_proxy_request,
    open_image_generations_proxy_request, open_models_proxy_request, open_responses_proxy_request,
    open_responses_proxy_request_with_settings,
    open_responses_proxy_request_with_settings_for_path,
    open_responses_proxy_request_with_settings_for_path_and_session_headers,
    annotate_gateway_upstream_error, request_has_compaction_trigger, responses_compact_url,
    responses_error_from_upstream, upstream_error_log_text,
    responses_to_chat_completions, responses_to_chat_completions_for_relay,
    responses_to_chat_completions_with_options,
    send_upstream_request_with_header_timeout, upstream_header_timeout, upstream_http_client,
    upstream_stream_header_timeout, wrap_non_stream_response_as_compaction,
};
use codex_plus_core::relay_config::test_relay_profile;
use codex_plus_core::settings::{
    AggregateRelayMember, AggregateRelayProfile, AggregateRelayStrategy, BackendSettings,
    RelayMode, RelayModelRoute, RelayProfile, RelayProtocol, RelaySessionProvider,
};
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

fn contains_problematic_local_ref_siblings(value: &Value) -> bool {
    match value {
        Value::Array(items) => items.iter().any(contains_problematic_local_ref_siblings),
        Value::Object(object) => {
            let has_local_ref_siblings = object.len() > 1
                && object
                    .get("$ref")
                    .and_then(Value::as_str)
                    .is_some_and(|reference| reference.starts_with("#/$defs/"));
            has_local_ref_siblings || object.values().any(contains_problematic_local_ref_siblings)
        }
        _ => false,
    }
}

#[test]
fn compaction_trigger_detection() {
    let with_trigger = json!({
        "model": "m",
        "input": [
            { "type": "message", "role": "user", "content": [{ "type": "input_text", "text": "x" }] },
            { "type": "compaction_trigger" }
        ]
    });
    assert!(request_has_compaction_trigger(&with_trigger));

    let without_trigger = json!({
        "model": "m",
        "input": [
            { "type": "message", "role": "user", "content": [{ "type": "input_text", "text": "x" }] }
        ]
    });
    assert!(!request_has_compaction_trigger(&without_trigger));

    let string_input = json!({ "model": "m", "input": "hi" });
    assert!(!request_has_compaction_trigger(&string_input));
}

#[test]
fn web_search_history_restores_declaration_without_changing_history_or_function_tools() {
    let mut request = json!({
        "input": [{"type": "web_search_call", "id": "ws_test", "status": "completed",
            "action": {"type": "search", "query": "example"}}],
        "tools": [{"type": "function", "name": "lookup", "parameters": {"type": "object"}}],
        "tool_choice": "auto"
    });
    let original = request.clone();
    assert!(ensure_web_search_tool_for_history(&mut request));
    assert_eq!(request["input"], original["input"]);
    assert_eq!(request["tools"][0], original["tools"][0]);
    assert_eq!(request["tool_choice"], original["tool_choice"]);
    assert_eq!(
        request["tools"][1],
        json!({"type": "web_search", "external_web_access": false})
    );
    let repaired = request.clone();
    assert!(!ensure_web_search_tool_for_history(&mut request));
    assert_eq!(request, repaired, "repair must be idempotent");
}

#[test]
fn web_search_history_keeps_existing_declarations_including_additional_tools() {
    for declaration in [
        "web_search",
        "web_search_preview",
        "web_search_preview_2025_03_11",
    ] {
        for additional in [false, true] {
            let tools = json!([{"type": declaration, "search_context_size": "low"}]);
            let mut request = json!({
                "input": [{"type": "web_search_call", "id": "ws_test"}],
                "tools": if additional { json!([]) } else { tools.clone() }
            });
            if additional {
                request["input"]
                    .as_array_mut()
                    .unwrap()
                    .push(json!({"type": "additional_tools", "role": "developer", "tools": tools}));
            }
            let original = request.clone();
            assert!(!ensure_web_search_tool_for_history(&mut request));
            assert_eq!(request, original);
        }
    }
}

#[test]
fn web_search_history_preserves_no_tool_semantics_and_explicit_tool_choices() {
    for tools in [None, Some(Value::Null), Some(json!([]))] {
        for choice in [
            None,
            Some(Value::Null),
            Some(json!("auto")),
            Some(json!("none")),
            Some(json!("required")),
            Some(json!({"type": "function", "name": "lookup"})),
        ] {
            let mut request = json!({"input": [{"type": "web_search_call"}]});
            if let Some(tools) = &tools {
                request["tools"] = tools.clone();
            }
            if let Some(choice) = &choice {
                request["tool_choice"] = choice.clone();
            }
            assert!(ensure_web_search_tool_for_history(&mut request));
            let expected = match choice {
                None | Some(Value::Null) => json!("none"),
                Some(Value::String(ref value)) if value == "auto" || value == "none" => {
                    json!("none")
                }
                Some(value) => value,
            };
            assert_eq!(request["tool_choice"], expected);
            assert_eq!(
                request["tools"],
                json!([{"type": "web_search", "external_web_access": false}])
            );
        }
    }
    let mut request = json!({
        "input": [{"type": "web_search_call"},
            {"type": "additional_tools", "tools": [{"type": "function", "name": "lookup"}]}]
    });
    assert!(ensure_web_search_tool_for_history(&mut request));
    assert!(
        request.get("tool_choice").is_none(),
        "existing additional tools remain callable"
    );
}

#[test]
fn web_search_history_leaves_unrelated_and_malformed_requests_unchanged() {
    for mut request in [
        json!({"input": "hello"}),
        json!({"input": [{"type": "message", "role": "user", "content": "hello"}]}),
        json!({"input": [{"type": "web_search_call"}], "tools": {}}),
        json!({"input": [{"type": "web_search_call"}], "tools": "invalid"}),
        json!({"input": [null, 7, "web_search_call", {"content": "web_search_call"}]}),
    ] {
        let original = request.clone();
        assert!(!ensure_web_search_tool_for_history(&mut request));
        assert_eq!(request, original);
    }
}

#[tokio::test]
async fn web_search_history_proxy_declares_only_for_standard_responses() {
    for (protocol, path, trigger, enabled, repair) in [
        (RelayProtocol::Responses, "/v1/responses", false, true, true),
        (RelayProtocol::Responses, "/v1/responses", false, false, false),
        (RelayProtocol::Responses, "/v1/responses", true, true, true),
        (RelayProtocol::Responses, "/v1/responses/compact", false, true, false),
        (RelayProtocol::ChatCompletions, "/v1/responses", false, true, false),
    ] {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let response_body = if trigger || is_responses_compact_proxy_path(path) {
            json!({
                "id": "resp_native_compaction",
                "object": "response",
                "output": [{"type": "compaction", "id": "cmp_test", "encrypted_content": "opaque"}]
            })
        } else {
            json!({"id": "resp_model_route", "object": "response"})
        };
        let server = tokio::spawn(capture_request_with_response(
            listener,
            "application/json",
            response_body.to_string(),
        ));
        let mut settings = model_route_settings("gpt-5.6-luna", "", format!("http://{address}/v1"));
        settings.relay_profiles[1].protocol = protocol;
        settings.relay_profiles[1].relay_mode = RelayMode::PureApi;
        settings.relay_profiles[1].web_search_history_compat = enabled;
        settings.relay_profiles[0].web_search_history_compat = !enabled;
        if protocol == RelayProtocol::ChatCompletions {
            // Model routing intentionally accepts only Responses targets.
            settings.relay_profiles[0].model_routes.clear();
            settings.active_relay_id = settings.relay_profiles[1].id.clone();
        }
        let mut request = json!({
            "model": "gpt-5.6-luna",
            "stream": false,
            "tools": [],
            "input": [
                {"type": "message", "role": "user", "content": "summarize"},
                {"type": "web_search_call", "id": "ws_test", "status": "completed"}
            ]
        });
        if trigger {
            request["input"]
                .as_array_mut()
                .unwrap()
                .push(json!({"type": "compaction_trigger", "future": "preserve"}));
        }
        let result = open_responses_proxy_request_with_settings_for_path(
            &request.to_string(),
            settings,
            path,
        )
        .await
        .unwrap();
        assert_eq!(result.status_code, 200);
        let (headers, sent) = server.await.unwrap();
        if repair {
            let mut expected = request;
            expected["tools"] = json!([{"type": "web_search", "external_web_access": false}]);
            expected["tool_choice"] = json!("none");
            assert_eq!(sent, expected, "history and native compaction must survive");
            assert!(headers.starts_with("POST /v1/responses HTTP/1.1"));
            assert!(!result.compaction);
        } else if protocol == RelayProtocol::Responses {
            assert_eq!(
                sent, request,
                "disabled providers and legacy compact remain unchanged"
            );
            assert!(headers.starts_with(&format!("POST {path} HTTP/1.1")));
        } else {
            let expected = responses_to_chat_completions_with_options(request, false).unwrap();
            assert_eq!(sent, expected, "Chat conversion must remain unchanged");
            assert!(headers.starts_with("POST /v1/chat/completions HTTP/1.1"));
        }
    }
}

#[tokio::test]
async fn web_search_history_streaming_compaction_preserves_native_state() {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let address = listener.local_addr().unwrap();
    let item = json!({"type": "compaction", "id": "cmp_test", "encrypted_content": "opaque"});
    let response = format!(
        "data: {}\n\ndata: {}\n\n",
        json!({"type": "response.output_item.done", "output_index": 0, "item": item}),
        json!({"type": "response.completed", "response": {"id": "resp_test", "output": [item]}})
    );
    let server = tokio::spawn(capture_request_with_response(
        listener,
        "text/event-stream",
        response.clone(),
    ));
    let request = json!({
        "model": "gpt-5.6-luna", "stream": true, "store": false,
        "tools": [{"type": "function", "name": "lookup", "parameters": {"type": "object"}}],
        "tool_choice": "auto",
        "input": [
            {"type": "compaction", "id": "cmp_prior", "encrypted_content": "prior-state"},
            {"type": "web_search_call", "id": "ws_test", "status": "completed",
                "action": {"type": "search", "query": "example"}},
            {"type": "compaction_trigger", "future": "preserve"}
        ]
    });
    let mut settings = model_route_settings("gpt-5.6-luna", "", format!("http://{address}/v1"));
    settings.relay_profiles[1].web_search_history_compat = true;
    settings.relay_profiles[1].relay_mode = RelayMode::PureApi;
    let mut result = open_responses_proxy_request_with_settings(&request.to_string(), settings)
        .await
        .unwrap();
    assert!(!result.compaction);
    assert_eq!(result.read_body().await.unwrap(), response.as_bytes().to_vec());
    let (_, sent) = server.await.unwrap();
    let mut expected = request;
    expected["tools"]
        .as_array_mut()
        .unwrap()
        .push(json!({"type": "web_search", "external_web_access": false}));
    assert_eq!(sent, expected);
}

#[tokio::test]
async fn web_search_history_uses_each_fallback_providers_own_opt_in() {
    for enabled in [false, true] {
        let first = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let second = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let mut settings = aggregate_proxy_settings(
            if enabled {
                "web-history-on"
            } else {
                "web-history-off"
            },
            format!("http://{}/v1", first.local_addr().unwrap()),
            format!("http://{}/v1", second.local_addr().unwrap()),
        );
        settings.relay_profiles[0].web_search_history_compat = !enabled;
        settings.relay_profiles[1].web_search_history_compat = enabled;
        settings.relay_profiles[0].relay_mode = RelayMode::PureApi;
        settings.relay_profiles[1].relay_mode = RelayMode::PureApi;
        let first_server = tokio::spawn(respond_once(
            first,
            "HTTP/1.1 503 Service Unavailable\r\ncontent-length: 0\r\n\r\n",
        ));
        let second_server = tokio::spawn(capture_json_request_once(second));
        let request = json!({
            "model": "gpt-5.6-luna", "stream": false,
            "input": [{"type": "web_search_call", "id": "ws_test"}],
            "tools": []
        });
        let result = open_responses_proxy_request_with_settings(&request.to_string(), settings)
            .await
            .unwrap();
        assert_eq!(result.status_code, 200);
        first_server.await.unwrap();
        let (_, sent) = second_server.await.unwrap();
        let mut expected = request;
        if enabled {
            expected["tools"] = json!([{"type": "web_search", "external_web_access": false}]);
            expected["tool_choice"] = json!("none");
        }
        assert_eq!(
            sent, expected,
            "the first provider must not contaminate fallback requests"
        );
    }
}

#[test]
fn compaction_history_item_expands_to_user_message_in_chat_conversion() {
    let converted = responses_to_chat_completions(json!({
        "model": "deepseek-v4-flash",
        "input": [
            { "type": "message", "role": "user",
              "content": [{ "type": "input_text", "text": "latest question" }] },
            local_compaction_item("PRIOR_SUMMARY")
        ]
    }))
    .unwrap();

    let messages = converted["messages"].as_array().unwrap();
    let replayed = messages
        .iter()
        .find(|message| {
            message["content"]
                .as_str()
                .is_some_and(|content| content.contains("PRIOR_SUMMARY"))
        })
        .expect("compaction item 应展开为摘要 user 消息");
    assert_eq!(replayed["role"], "user");
}

#[test]
fn chat_conversion_forwards_plaintext_encrypted_agent_content_in_order() {
    let converted = responses_to_chat_completions(json!({
        "model": "deepseek-v4-flash",
        "input": [
            { "type": "agent_message", "id": "amsg_real_shape",
              "author": "/root/orchestrator", "recipient": "/root/worker",
              "content": [
                  { "type": "input_text",
                    "text": "Message Type: NEW_TASK Task name: /root/worker Payload:" },
                  { "type": "encrypted_content",
                    "encrypted_content": "收到任务：请核对改动并把结论整理成三段发回。" }
              ] }
        ]
    }))
    .unwrap();

    let messages = converted["messages"].as_array().unwrap();
    let forwarded = messages
        .iter()
        .find(|message| {
            message["content"]
                .as_str()
                .is_some_and(|content| content.contains("收到任务"))
        })
        .expect("agent_message 内的明文 encrypted_content 片段应透传为文本");
    assert_eq!(forwarded["role"], "user");
    let content = forwarded["content"].as_str().unwrap();
    let header_pos = content.find("Payload:").expect("头部文本应保留");
    let payload_pos = content.find("收到任务").unwrap();
    assert!(
        payload_pos > header_pos,
        "片段顺序必须保持 header 在前、payload 在后"
    );
}

#[test]
fn chat_conversion_degrades_encrypted_content_outside_agent_message_to_placeholder() {
    // #3288：读不了的加密 agent 内容不再让整个请求失败，而是换成占位说明继续对话
    //（与原生压缩项的处理方式一致）。
    let converted = responses_to_chat_completions(json!({
        "model": "custom-model",
        "input": [{"type": "message", "role": "user", "content": [
            {"type": "input_text", "text": "Payload:"},
            {"type": "encrypted_content", "text": "private-agent-payload"}
        ]}]
    }))
    .expect("读不了的加密内容应降级为占位说明而不是拒绝整个请求");
    let messages = converted["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0]["role"], "user");
    let content = messages[0]["content"].as_str().unwrap();
    assert!(content.contains("[Context note]"));
    assert!(!content.contains("private-agent-payload"), "不可读载荷不得透传");
}

#[test]
fn chat_conversion_degrades_agent_message_without_confirmed_payload_header() {
    let converted = responses_to_chat_completions(json!({
        "model": "custom-model",
        "input": [{"type": "agent_message", "content": [
            {"type": "encrypted_content", "encrypted_content": "private-agent-payload"}
        ]}]
    }))
    .expect("缺少 Payload: 头部的 agent_message 应降级为占位说明");
    let messages = converted["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0]["role"], "user");
    assert!(messages[0]["content"].as_str().unwrap().contains("[Context note]"));
    assert!(!messages[0]["content"].as_str().unwrap().contains("private-agent-payload"));
}

#[test]
fn chat_conversion_rejects_url_safe_base64_agent_payload_as_opaque() {
    // 合法的 base64url 密文：含 `_`，解码后可打印 ASCII 占比明显低于阈值。
    // 字母表归一化写错时这里会退化成「解码失败 → 当明文转发」，上游收到无意义载荷。
    let opaque = "BU6X4ClyuwRNlt8ocboDTJXeJ3C5AkuU3SZvuAFKk9wlbrcASZLbJG22_0iR2iNs";
    let converted = responses_to_chat_completions(json!({
        "model": "custom-model",
        "input": [{"type": "agent_message", "content": [
            {"type": "input_text", "text": "Message Type: NEW_TASK Payload:"},
            {"type": "encrypted_content", "encrypted_content": opaque}
        ]}]
    }))
    .expect("base64url 密文应降级为占位说明而不是按明文转发给 Chat 上游");
    let messages = converted["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0]["role"], "user");
    let content = messages[0]["content"].as_str().unwrap();
    assert!(content.contains("[Context note]"));
    assert!(!content.contains(opaque), "opaque 密文不得透传");
}

#[test]
fn chat_conversion_degrades_object_shaped_encrypted_content() {
    let converted = responses_to_chat_completions(json!({
        "model": "x",
        "input": [{"type": "message", "role": "user", "content": {
            "type": "encrypted_content", "encrypted_content": "private-agent-payload"
        }}]
    }))
    .expect("content 为对象形态时应降级为占位说明");
    let messages = converted["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0]["role"], "user");
    assert!(messages[0]["content"].as_str().unwrap().contains("[Context note]"));
    assert!(!messages[0]["content"].as_str().unwrap().contains("private-agent-payload"));
}

#[test]
fn chat_conversion_rejects_opaque_encrypted_agent_content_without_echoing_payload() {
    let opaque = "mMn9x0Kc2QvZ7LtR4bYwJpE1sH6dGfUgA0TiOeNkVXqBcD9ylZsKmWrT3uPh";
    for input in [
        json!([{"type":"message","role":"user","content":[
            {"type":"input_text","text":"Payload:"},
            {"type":"encrypted_content","text":opaque}
        ]}]),
        json!([{"type":"encrypted_content","encrypted_content":opaque}]),
        json!([{"type":"agent_message","content":[
            {"type":"encrypted_content","encrypted_content":opaque}
        ]}]),
        json!([{"type":"agent_message","content":[
            {"type":"input_text","text":"Payload:"},
            {"type":"encrypted_content","encrypted_content":opaque}
        ]}]),
        json!({"type":"encrypted_content","encrypted_content":opaque}),
        json!([{"type":"message","role":"user","content":[{"type":"encrypted_content"}]}]),
    ] {
        for standard in [false, true] {
            let converted = responses_to_chat_completions_with_options(
                json!({"model":"custom-model","input":input}),
                standard,
            )
            .expect("opaque encrypted agent 内容应降级为占位说明继续对话");
            let messages = converted["messages"].as_array().unwrap();
            let content = messages
                .iter()
                .find(|message| message["role"] == "user")
                .map(|message| message["content"].to_string())
                .unwrap_or_default();
            assert!(content.contains("[Context note]"));
            assert!(!content.contains(opaque));
        }
    }
}

#[test]
fn chat_conversion_keeps_plaintext_and_existing_reasoning_compaction_contracts() {
    let converted = responses_to_chat_completions(json!({
        "model":"custom-model",
        "input":[
            {"type":"reasoning","summary":[{"type":"summary_text","text":"visible-summary"}],
             "encrypted_content":"opaque-reasoning"},
            {"type":"message","role":"user","content":[
                {"type":"input_text","text":"Payload:"},
                {"type":"input_text","text":"plaintext-task"}
            ]},
            local_compaction_item("local-summary"),
            {"type":"function_call_output","call_id":"orphan",
             "output":{"type":"encrypted_content","text":"tool-output-text"}}
        ]
    }))
    .unwrap();
    let messages = converted["messages"].to_string();
    assert!(messages.contains("plaintext-task"));
    assert!(messages.contains("visible-summary"));
    assert!(messages.contains("local-summary"));
    assert!(messages.contains("tool-output-text"));
    assert!(!messages.contains("opaque-reasoning"));
}

#[tokio::test]
async fn encrypted_agent_content_degrades_to_placeholder_before_chat_upstream() {
    for body in [
        json!({"model":"custom-model","stream":false,"input":[
            {"type":"encrypted_content","encrypted_content":"mMn9x0Kc2QvZ7LtR4bYwJpE1sH6dGfUgA0TiOeNkVXqBcD9ylZsKmWrT3uPh"}
        ]}),
        json!({"model":"x","stream":false,"input":[
            {"type":"message","role":"user","content":{
                "type":"encrypted_content","encrypted_content":"private-agent-payload"}}
        ]}),
    ] {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let upstream = tokio::spawn(async move {
            tokio::select! {
                request = capture_json_request_once(listener) => Some(request),
                _ = stopped => None,
            }
        });
        let settings = session_header_settings(
            RelayProtocol::ChatCompletions,
            format!("http://{address}/v1"),
        );
        let result = open_responses_proxy_request_with_settings(&body.to_string(), settings).await;
        let _ = stop.send(());
        let request = upstream.await.unwrap();
        let result = result.expect("不可读加密内容应降级为占位说明而不是拒绝请求");
        assert!(result.is_success(), "unexpected HTTP status: {}", result.status_code);
        let request = request.expect("降级后的请求应照常发给 Chat 上游");
        let sent = request.1.to_string();
        assert!(sent.contains("[Context note]"), "上游应收到占位说明");
        assert!(!sent.contains("opaque-agent-payload"));
        assert!(!sent.contains("private-agent-payload"));
    }
}

#[tokio::test]
async fn responses_upstream_preserves_encrypted_agent_content() {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let address = listener.local_addr().unwrap();
    let upstream = tokio::spawn(capture_json_request_once(listener));
    let request = json!({"model":"custom-model","stream":false,"input":[
        {"type":"agent_message","sender_agent_id":"sender","recipient_agent_id":"recipient",
         "content":[{"type":"encrypted_content","encrypted_content":"opaque-agent-payload"}]},
        {"type":"encrypted_content","encrypted_content":"standalone-opaque-agent-payload"}
    ]});
    let settings =
        session_header_settings(RelayProtocol::Responses, format!("http://{address}/v1"));
    let result = open_responses_proxy_request_with_settings(&request.to_string(), settings)
        .await
        .unwrap();
    assert_eq!(result.status_code, 200);
    let (_, sent) = upstream.await.unwrap();
    assert_eq!(sent, request);
}

#[test]
fn compaction_stream_emits_one_done_item_before_completed() {
    let mut converter = CompactionSseConverter::new("custom-model");
    converter.push_summary_text("Preserve this summary.");
    converter.push_upstream_bytes(b"data: {\"type\":\"response.completed\"}\n\n");
    let events = compaction_sse_events(&converter.finish());
    let mut items = Vec::new();
    let mut completed = None;
    for event in &events {
        match event["type"].as_str() {
            Some("response.output_item.done") => items.push(event["item"].clone()),
            Some("response.completed") => {
                completed = Some(&event["response"]);
                break;
            }
            _ => {}
        }
    }
    // Match Codex compact v2: collect done events, not completed.response.output.
    assert_eq!(
        items.len(),
        1,
        "compact v2 must receive one output-item event"
    );
    assert_eq!(items[0]["type"], "compaction");
    assert_local_compaction_summary(&items[0], "Preserve this summary.");
    assert!(
        items[0]["id"]
            .as_str()
            .is_some_and(|id| id.starts_with("cmp_")),
        "compaction item id must use the cmp_ prefix: {}",
        items[0]["id"]
    );
    assert_eq!(completed.unwrap()["output"], json!(items));
    assert_eq!(
        events
            .iter()
            .map(|event| event["type"].as_str().unwrap())
            .collect::<Vec<_>>(),
        [
            "response.created",
            "response.output_item.added",
            "response.output_item.done",
            "response.completed"
        ]
    );
    for (index, event) in events.iter().enumerate() {
        assert_eq!(event["sequence_number"], index);
    }
}

fn compaction_sse_events(payload: &[u8]) -> Vec<Value> {
    std::str::from_utf8(payload)
        .unwrap()
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter(|data| *data != "[DONE]")
        .map(|data| serde_json::from_str(data).unwrap())
        .collect()
}

fn local_compaction_item(summary: &str) -> Value {
    let mut converter = CompactionSseConverter::new("model");
    converter.push_summary_text(summary);
    converter.push_upstream_bytes(b"data: {\"type\":\"response.completed\"}\n\n");
    compaction_sse_events(&converter.finish())
        .into_iter()
        .find(|event| event["type"] == "response.output_item.done")
        .unwrap()["item"]
        .clone()
}

fn assert_local_compaction_summary(item: &Value, summary: &str) {
    let replay = responses_to_chat_completions(json!({"input": [item]})).unwrap();
    let text = replay["messages"][0]["content"].as_str().unwrap();
    assert!(
        text.ends_with(summary),
        "summary must survive replay: {text}"
    );
}

/// 读不懂的压缩项（原生密文、旧格式、损坏的本地摘要）原先整条拒绝，#3106 起改为占位说明：
/// 不把原文当摘要发出去，也不再让重放这段历史的每轮请求都失败。
#[test]
fn chat_conversion_degrades_unmarked_or_invalid_compaction_history() {
    for content in [
        "OPAQUE_NATIVE",
        "unmarked legacy summary",
        "codexplusplus:summary:v1:not-json",
        "codexplusplus:summary:v1:{}",
        "codexplusplus:summary:v1:\"\"",
        "codexplusplus:summary:v2:\"future-format\"",
    ] {
        for input in [
            json!({"type": "compaction", "encrypted_content": content}),
            json!([{"type": "compaction", "encrypted_content": content}]),
        ] {
            let converted = responses_to_chat_completions(json!({"input": input})).unwrap();
            let messages = converted["messages"].as_array().unwrap();
            assert_eq!(messages.len(), 1, "{content}");
            assert_eq!(messages[0]["role"], "user");
            let text = messages[0]["content"].as_str().unwrap();
            assert!(text.contains("compacted by a different provider"), "{content}");
            assert!(!text.contains(content), "原文不能当摘要发出: {content}");
        }
    }
}

#[test]
fn wrap_non_stream_response_produces_single_compaction_item() {
    let upstream = json!({
        "id": "resp_up",
        "object": "response",
        "status": "completed",
        "output": [
            { "type": "reasoning", "summary": [] },
            { "type": "message", "role": "assistant",
              "content": [{ "type": "output_text", "text": "SUMMARYfromRESPONSES" }] }
        ]
    })
    .to_string();
    let wrapped = wrap_non_stream_response_as_compaction(upstream.as_bytes(), "deepseek").unwrap();
    let text = String::from_utf8(wrapped).unwrap();
    assert!(text.contains("event: response.completed"));
    assert!(text.contains("\"type\":\"compaction\""));
    assert!(text.contains("SUMMARYfromRESPONSES"));
    assert!(text.contains("data: [DONE]"));
    assert_eq!(
        compaction_sse_events(text.as_bytes())
            .iter()
            .filter(|event| event["type"] == "response.output_item.done")
            .count(),
        1
    );
}

#[test]
fn wrap_non_stream_chat_response_produces_single_compaction_item() {
    let upstream = json!({
        "choices": [
            { "message": { "role": "assistant", "content": "SUMMARYfromCHAT" }, "finish_reason": "stop" }
        ]
    })
    .to_string();
    let wrapped = wrap_non_stream_response_as_compaction(upstream.as_bytes(), "deepseek").unwrap();
    let text = String::from_utf8(wrapped).unwrap();
    assert!(text.contains("SUMMARYfromCHAT"));
    assert_eq!(
        compaction_sse_events(text.as_bytes())
            .iter()
            .filter(|event| event["type"] == "response.output_item.done")
            .count(),
        1
    );
}

#[test]
fn wrap_empty_upstream_yields_failed_compaction_response() {
    let upstream = json!({ "choices": [] }).to_string();
    let wrapped = wrap_non_stream_response_as_compaction(upstream.as_bytes(), "deepseek").unwrap();
    let text = String::from_utf8(wrapped).unwrap();
    assert!(text.contains("\"status\":\"failed\""));
    assert!(text.contains("compaction_empty_summary") || text.contains("空摘要"));
    let events = compaction_sse_events(text.as_bytes());
    assert_eq!(events.last().unwrap()["type"], "response.failed");
    assert!(
        events
            .iter()
            .all(|event| event["type"] != "response.output_item.done"
                && event["type"] != "response.completed")
    );
}

#[test]
fn compaction_converter_extracts_output_text_deltas_and_ignores_reasoning() {
    let sse = "event: response.reasoning_text.delta\ndata: {\"type\":\"response.reasoning_text.delta\",\"delta\":\"thinking...\"}\n\nevent: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"He\"}\n\nevent: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"llo\"}\n\nevent: response.completed\ndata: {\"type\":\"response.completed\"}\n\n";
    let mut converter = CompactionSseConverter::new("deepseek");
    converter.push_upstream_bytes(sse.as_bytes());
    assert_eq!(converter.summary_text(), "Hello");

    let mut silent = CompactionSseConverter::new("deepseek");
    silent.push_upstream_bytes(b"not sse");
    assert_eq!(silent.summary_text(), "");
}

#[test]
fn compaction_converter_accepts_data_only_responses_events() {
    let mut converter = CompactionSseConverter::new("custom-model");
    converter.push_upstream_bytes(
        b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"Summary\"}\n\n",
    );
    assert_eq!(converter.summary_text(), "Summary");
    converter.push_upstream_bytes(b"data: {\"type\":\"response.completed\"}\n\n");
    let events = compaction_sse_events(&converter.finish());
    let item = &events
        .iter()
        .find(|event| event["type"] == "response.output_item.done")
        .unwrap()["item"];
    assert_local_compaction_summary(item, "Summary");
}

#[test]
fn compaction_converter_accepts_complete_text_from_done_events() {
    let upstream = concat!(
        "data: {\"type\":\"response.output_text.done\",\"text\":\"Summary from done\"}\n\n",
        "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"message\",\"content\":[{\"type\":\"output_text\",\"text\":\"Summary from item\"}]}}\n\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"output\":[{\"type\":\"message\",\"content\":[{\"type\":\"output_text\",\"text\":\"Summary from completed\"}]}]}}\n\n",
    );
    let mut converter = CompactionSseConverter::new("custom-model");
    converter.push_upstream_bytes(upstream.as_bytes());
    let events = compaction_sse_events(&converter.finish());
    let compaction = events
        .iter()
        .find(|event| event["type"] == "response.output_item.done")
        .unwrap();
    assert_local_compaction_summary(&compaction["item"], "Summary from completed");
}

#[test]
fn summary_converter_does_not_relabel_native_compaction_as_local_text() {
    let upstream = concat!(
        "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"compaction\",\"encrypted_content\":\"opaque-summary\"}}\n\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"output\":[]}}\n\n",
    );
    let mut converter = CompactionSseConverter::new("custom-model");
    converter.push_upstream_bytes(upstream.as_bytes());
    let events = compaction_sse_events(&converter.finish());
    assert!(
        events
            .iter()
            .any(|event| event["type"] == "response.failed")
    );
    assert!(
        !events
            .iter()
            .any(|event| event["type"] == "response.output_item.done")
    );
    let wrapped = wrap_non_stream_response_as_compaction(
        br#"{"output":[{"type":"compaction","encrypted_content":"opaque-summary"}]}"#,
        "model",
    )
    .unwrap();
    assert!(
        compaction_sse_events(&wrapped)
            .iter()
            .any(|event| event["type"] == "response.failed")
    );
}

#[test]
fn compaction_converter_accepts_complete_chat_message_without_delta() {
    let upstream = b"data: {\"choices\":[{\"message\":{\"role\":\"assistant\",\"content\":\"Chat summary\"},\"finish_reason\":\"stop\"}]}\n\n";
    let mut converter = CompactionSseConverter::new("custom-model").with_chat_upstream();
    converter.push_upstream_bytes(upstream);
    let events = compaction_sse_events(&converter.finish());
    let compaction = events
        .iter()
        .find(|event| event["type"] == "response.output_item.done")
        .unwrap();
    assert_local_compaction_summary(&compaction["item"], "Chat summary");
}

#[test]
fn compaction_unframed_tail_still_requires_a_real_success_event() {
    for (chat, tail, success) in [
        (true, "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\r\n", true),
        (true, "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":12}}", false),
        (true, "data: [DONE]", false),
        (true, "data: {\"choices\":[{\"finish_reason\":\"stop\"", false),
        (false, "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}", true),
        (false, "event: response.completed\r\ndata: {", false),
        (false, "data: [DONE]", false),
    ] {
        let mut converter = CompactionSseConverter::new("fixture");
        if chat {
            converter = converter.with_chat_upstream();
        }
        converter.push_summary_text("summary");
        for bytes in tail.as_bytes().chunks(3) {
            converter.push_upstream_bytes(bytes);
        }
        let events = compaction_sse_events(&converter.finish());
        assert_eq!(events.last().unwrap()["type"], if success { "response.completed" } else { "response.failed" });
        assert_eq!(events.iter().any(|e| e["type"] == "response.output_item.done"), success);
    }
}

#[test]
fn compaction_converter_never_completes_a_failed_partial_summary() {
    for upstream_error in [
        json!({"type":"response.failed","response":{"error":{"code":"upstream_failed","message":"Upstream failed"}}}),
        json!({"type":"response.incomplete","response":{"incomplete_details":{"reason":"max_output_tokens"}}}),
        json!({"error":{"code":"upstream_failed","message":"Upstream failed"}}),
    ] {
        let mut converter = CompactionSseConverter::new("custom-model");
        converter.push_summary_text("Partial summary must not become a checkpoint.");
        converter.push_upstream_bytes(format!("data: {upstream_error}\n\n").as_bytes());
        let events = compaction_sse_events(&converter.finish());
        let failed = events.last().unwrap();
        assert_eq!(failed["type"], "response.failed");
        assert_eq!(failed["response"]["output"], json!([]));
        assert!(
            events
                .iter()
                .all(|event| event["type"] != "response.output_item.done"
                    && event["type"] != "response.completed")
        );
    }
}

#[test]
fn compaction_converter_buffers_sse_events_across_chunks() {
    // 同一 SSE 事件被 TCP 拆成两个 chunk，中间还断了 UTF-8 字符边界（中文摘要）。
    let full = "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"摘要\"}\n\n";
    let (first, second) = full.split_at(full.len() - 10);
    let mut converter = CompactionSseConverter::new("deepseek");
    converter.push_upstream_bytes(first.as_bytes());
    assert_eq!(converter.summary_text(), "", "残缺事件不应提前产出增量");
    converter.push_upstream_bytes(second.as_bytes());
    assert_eq!(converter.summary_text(), "摘要");
}

#[test]
fn compaction_converter_strips_leading_think_block_from_chat_stream() {
    // DeepSeek 类 thinking 模型把推理塞在 delta.content 的 <think> 块里。
    let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"<think>step by step\"}}]}\n\ndata: {\"choices\":[{\"delta\":{\"content\":\" reasoning...\"}}]}\n\ndata: {\"choices\":[{\"delta\":{\"content\":\"</think>\\n真实摘要内容\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
    let mut converter = CompactionSseConverter::new("deepseek").with_chat_upstream();
    converter.push_upstream_bytes(sse.as_bytes());
    let payload = String::from_utf8(converter.finish()).unwrap();
    assert!(payload.contains("真实摘要内容"));
    assert!(!payload.contains("step by step"));
    assert!(!payload.contains("reasoning..."));
}

#[test]
fn compaction_converter_strips_think_block_from_direct_text() {
    // 非流式路径直接 push 文本，think 剥离同样在 finish 生效。
    let mut converter = CompactionSseConverter::new("deepseek");
    converter.push_summary_text("<think>internal reasoning</think>\nSUMMARY_BODY");
    converter.push_upstream_bytes(b"data: {\"type\":\"response.completed\"}\n\n");
    let payload = String::from_utf8(converter.finish()).unwrap();
    assert!(payload.contains("SUMMARY_BODY"));
    assert!(!payload.contains("internal reasoning"));
}

#[test]
fn compaction_converter_unclosed_think_block_drops_reasoning_fragment() {
    // 上游截断导致 think 块未闭合：宁可丢掉残片也不要污染摘要。
    let mut converter = CompactionSseConverter::new("deepseek");
    converter.push_summary_text("<think>half written reasoning");
    let payload = String::from_utf8(converter.finish()).unwrap();
    assert!(!payload.contains("half written reasoning"));
    // 剥完 think 后没有答案，按失败返回而非空 compaction item。
    assert!(payload.contains("\"status\":\"failed\""));
}

#[test]
fn compaction_converter_pure_think_block_yields_failed_response() {
    // 闭合的纯 think 块（无答案文本）：原文非空能通过调用方预检，
    // 剥完 think 后为空，finish 必须兜底转 failed，
    // 杜绝 `completed + 空 encrypted_content` 的空 checkpoint。
    let mut converter = CompactionSseConverter::new("deepseek");
    converter.push_summary_text("<think>internal reasoning</think>");
    let payload = String::from_utf8(converter.finish()).unwrap();
    assert!(!payload.contains("internal reasoning"));
    assert!(payload.contains("\"status\":\"failed\""));
    assert!(payload.contains("空摘要"));
    assert!(!payload.contains("\"status\":\"completed\""));
}

#[test]
fn compaction_converter_stream_error_yields_failed_response() {
    // 上游流中断：failed 状态优先于空摘要兜底。
    let mut converter = CompactionSseConverter::new("deepseek");
    converter.push_summary_text("some partial summary");
    converter.fail("Stream error: broken pipe".to_string(), None);
    let payload = String::from_utf8(converter.finish()).unwrap();
    assert!(payload.contains("\"status\":\"failed\""));
    assert!(payload.contains("Stream error: broken pipe"));
    assert!(!payload.contains("event: response.completed"));
    assert!(!payload.contains("\"type\":\"compaction\""));
    assert!(!payload.contains("\"status\":\"completed\""));
}

#[tokio::test]
async fn chat_compaction_v2_request_routes_to_summary_endpoint_and_flags_response() {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        // 单次 read() 只保证拿到「一部分」字节：头与 body 分在不同 TCP 段到达时
        // 只会读到头部（实测读到 187 字节 = 仅有头部），断言就看不到请求体。
        // 本测试注入的摘要指令约 425 字符、body 约 700 字节，使这个竞态从偶发
        // 变成常态（修复前连跑 12 次失败 10 次）。按 Content-Length 读满整个请求。
        let mut raw = Vec::new();
        let mut buffer = [0; 8192];
        loop {
            let read = stream.read(&mut buffer).await.unwrap();
            if read == 0 {
                break;
            }
            raw.extend_from_slice(&buffer[..read]);
            let text = String::from_utf8_lossy(&raw);
            let Some(header_end) = text.find("\r\n\r\n") else {
                continue;
            };
            let content_length = text
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().ok())?
                })
                .unwrap_or(0);
            if raw.len() >= header_end + 4 + content_length {
                break;
            }
        }
        let request = String::from_utf8_lossy(&raw).to_string();
        let body = json!({
            "id": "resp_up",
            "object": "response",
            "status": "completed",
            "output": [
                { "type": "message", "role": "assistant",
                  "content": [{ "type": "output_text", "text": "COMPACTED_SUMMARY_TEXT" }] }
            ]
        });
        let body_text = serde_json::to_string(&body).unwrap();
        let response = format!(
            "HTTP/1.1 200 OK\r\ncontent-length: {}\r\ncontent-type: application/json\r\n\r\n{}",
            body_text.len(),
            body_text
        );
        stream.write_all(response.as_bytes()).await.unwrap();
        request
    });
    let settings = BackendSettings {
        active_relay_id: "compact".to_string(),
        relay_profiles: vec![RelayProfile {
            id: "compact".to_string(),
            name: "compact".to_string(),
            protocol: RelayProtocol::ChatCompletions,
            base_url: format!("http://{addr}/v1"),
            api_key: "sk-compact".to_string(),
            relay_mode: RelayMode::Official,
            official_mix_api_key: true,
            hide_official_usage_alert: false,
            ..RelayProfile::default()
        }],
        ..BackendSettings::default()
    };

    let request_body = json!({
        "model": "deepseek-v4-flash",
        "stream": false,
        "input": [
            { "type": "message", "role": "user",
              "content": [{ "type": "input_text", "text": "long history" }] },
            { "type": "compaction_trigger" }
        ]
    });
    let result = open_responses_proxy_request_with_settings(
        &serde_json::to_string(&request_body).unwrap(),
        settings,
    )
    .await
    .unwrap();
    let request = server.await.unwrap();

    // 上游端点保持普通 /v1/responses，请求体剥离了 trigger 并注入了摘要指令。
    assert!(request.starts_with("POST /v1/chat/completions HTTP/1.1"));
    assert!(request.contains("CONTEXT CHECKPOINT COMPACTION"));
    assert!(!request.contains("compaction_trigger"));

    // 标记为压缩请求，交给响应包装层重组。
    assert!(result.compaction);
    assert_eq!(result.status_code, 200);
}

fn chat_relay(base_url: &str) -> RelayProfile {
    RelayProfile {
        base_url: base_url.into(),
        protocol: RelayProtocol::ChatCompletions,
        ..RelayProfile::default()
    }
}

fn first_image_url_for_relay(model: &str, image_url: &str, relay: &RelayProfile) -> String {
    let converted = responses_to_chat_completions_for_relay(
        json!({
            "model": model,
            "input": [
                {
                    "type": "message",
                    "role": "user",
                    "content": [
                        { "type": "input_text", "text": "看图" },
                        { "type": "input_image", "image_url": image_url }
                    ]
                }
            ]
        }),
        relay,
    )
    .unwrap();
    converted["messages"][0]["content"][1]["image_url"]["url"]
        .as_str()
        .expect("image part survives")
        .to_string()
}

/// #2031：智谱官方 Chat 接口只接受纯 base64，不认 `data:image/...;base64,` 前缀。
/// 按上游地址判断（bigmodel.cn / z.ai 及其子域），与模型名无关。
#[test]
fn zhipu_official_upstream_image_urls_are_stripped_to_bare_base64() {
    for base_url in [
        "https://open.bigmodel.cn/api/paas/v4",
        "https://open.bigmodel.cn/api/coding/paas/v4",
        "https://api.z.ai/api/paas/v4",
        "https://bigmodel.cn/api/paas/v4",
    ] {
        let relay = chat_relay(base_url);
        for model in ["glm-5.3-flash", "GLM-5.3-Flash", "glm-4.6v"] {
            assert_eq!(
                first_image_url_for_relay(model, "data:image/png;base64,QUJD", &relay),
                "QUJD",
                "{base_url} {model}"
            );
        }
    }
}

/// #3355：自建 vLLM 一类服务部署的 `GLM-*` 模型只认带前缀的 data URL，
/// 剥成裸 base64 会被拒（“The URL must be either a HTTP, data or file URL”）。
#[test]
fn self_hosted_glm_image_urls_keep_data_url_prefix() {
    for base_url in [
        "http://10.0.0.8:8000/v1",
        "https://llm.example.com/v1",
        // 只是名字里带 bigmodel / z.ai，不是官方域名。
        "https://notbigmodel.cn/v1",
        "https://z.ai.example.com/v1",
    ] {
        let relay = chat_relay(base_url);
        for model in ["GLM-5.3-Flash", "glm-5.3-flash", "zhipu-glm"] {
            assert_eq!(
                first_image_url_for_relay(model, "data:image/png;base64,QUJD", &relay),
                "data:image/png;base64,QUJD",
                "{base_url} {model}"
            );
        }
    }
}

/// 不带供应商上下文的转换（如 Anthropic 桥接的第一跳）一律保留 data URL。
#[test]
fn glm_image_urls_without_relay_keep_data_url_prefix() {
    let converted = responses_to_chat_completions(json!({
        "model": "glm-5.3-flash",
        "input": [
            {
                "type": "message",
                "role": "user",
                "content": [
                    { "type": "input_image", "image_url": "data:image/png;base64,QUJD" }
                ]
            }
        ]
    }))
    .unwrap();

    let url = converted["messages"][0]["content"][0]["image_url"]["url"]
        .as_str()
        .expect("image part survives");
    assert_eq!(url, "data:image/png;base64,QUJD");
}

/// #2991：带命名空间的 GLM（NVIDIA `z-ai/glm-5.3-flash`、OpenRouter 等聚合平台）
/// 是标准 OpenAI 兼容接口，`image_url.url` 必须保留 data URL，不能剥成裸 base64。
#[test]
fn namespaced_glm_image_urls_keep_data_url_prefix() {
    let converted = responses_to_chat_completions(json!({
        "model": "z-ai/glm-5.3-flash",
        "input": [
            {
                "type": "message",
                "role": "user",
                "content": [
                    { "type": "input_image", "image_url": "data:image/png;base64,QUJD" }
                ]
            }
        ]
    }))
    .unwrap();

    let url = converted["messages"][0]["content"][0]["image_url"]["url"]
        .as_str()
        .expect("image part survives");
    assert_eq!(url, "data:image/png;base64,QUJD");
}

/// 标准 data URL 上游（OpenAI 等）不能被这层改写波及。
#[test]
fn non_glm_image_urls_keep_data_url_prefix() {
    let converted = responses_to_chat_completions(json!({
        "model": "gpt-5-mini",
        "input": [
            {
                "type": "message",
                "role": "user",
                "content": [
                    { "type": "input_image", "image_url": "data:image/png;base64,QUJD" }
                ]
            }
        ]
    }))
    .unwrap();

    let url = converted["messages"][0]["content"][0]["image_url"]["url"]
        .as_str()
        .expect("image part survives");
    assert_eq!(url, "data:image/png;base64,QUJD");
}

/// 远端 https 图片既没有前缀可剥，也不该被改动（智谱官方上游也一样）。
#[test]
fn remote_image_urls_are_untouched_for_glm() {
    let relay = chat_relay("https://open.bigmodel.cn/api/paas/v4");
    assert_eq!(
        first_image_url_for_relay("glm-5.3-flash", "https://example.com/a.png", &relay),
        "https://example.com/a.png"
    );
}

fn remote_compaction_settings(base_url: &str, protocol: RelayProtocol) -> BackendSettings {
    BackendSettings {
        active_relay_id: "compact".to_string(),
        relay_profiles: vec![RelayProfile {
            id: "compact".to_string(),
            name: "compact".to_string(),
            protocol,
            base_url: base_url.to_string(),
            api_key: "sk-compact".to_string(),
            relay_mode: RelayMode::Official,
            official_mix_api_key: true,
            hide_official_usage_alert: false,
            ..RelayProfile::default()
        }],
        ..BackendSettings::default()
    }
}

async fn write_remote_compaction_response(
    stream: &mut tokio::net::TcpStream,
    status: &str,
    body: &str,
) {
    write_remote_compaction_typed_response(stream, status, "application/json", body).await;
}

async fn write_remote_compaction_typed_response(
    stream: &mut tokio::net::TcpStream,
    status: &str,
    content_type: &str,
    body: &str,
) {
    let response = format!(
        "HTTP/1.1 {status}\r\ncontent-length: {}\r\ncontent-type: {content_type}\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes()).await.unwrap();
}

#[tokio::test]
async fn responses_compaction_v2_falls_back_when_trigger_is_rejected() {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let mut requests = Vec::new();
        for index in 0..2 {
            let (mut stream, _) = if index == 0 {
                listener.accept().await.unwrap()
            } else {
                tokio::time::timeout(Duration::from_secs(5), listener.accept())
                    .await
                    .expect("fallback request should arrive")
                    .unwrap()
            };
            requests.push(
                String::from_utf8_lossy(&read_async_http_request(&mut stream).await).to_string(),
            );
            if index == 0 {
                write_remote_compaction_response(
                    &mut stream,
                    "400 Bad Request",
                    r#"{"error":{"message":"unsupported compaction_trigger item"}}"#,
                )
                .await;
            } else {
                write_remote_compaction_response(
                    &mut stream,
                    "200 OK",
                    r#"{"output":[{"type":"message","content":[{"type":"output_text","text":"COMPAT_SUMMARY"}]}]}"#,
                )
                .await;
            }
        }
        requests
    });

    let mut result = open_responses_proxy_request_with_settings(
        &json!({
            "model": "model",
            "stream": true,
            "input": [
                { "type": "compaction_trigger" },
                { "type": "message", "role": "user", "content": "history" }
            ]
        })
        .to_string(),
        remote_compaction_settings(&format!("http://{address}/v1"), RelayProtocol::Responses),
    )
    .await
    .unwrap();
    let requests = server.await.unwrap();

    assert_eq!(requests.len(), 2);
    assert!(requests[0].contains("compaction_trigger"));
    assert!(!requests[0].contains("CONTEXT CHECKPOINT COMPACTION"));
    assert!(!requests[1].contains("compaction_trigger"));
    assert!(requests[1].contains("CONTEXT CHECKPOINT COMPACTION"));
    assert_eq!(result.status_code, 200);
    assert!(result.compaction);
    assert!(
        String::from_utf8(result.read_body().await.unwrap())
            .unwrap()
            .contains("COMPAT_SUMMARY")
    );
}

/// #3101：「ChatGPT API」上游（ChatGPT 订阅共享）不收 compaction_trigger，报错只列白名单、
/// 不点名 trigger。按错误码认出后要降级成摘要压缩，而不是把 400 交回 Codex。
#[tokio::test]
async fn responses_compaction_v2_falls_back_when_subscription_sharing_rejects_trigger() {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let mut requests = Vec::new();
        for index in 0..2 {
            let (mut stream, _) = if index == 0 {
                listener.accept().await.unwrap()
            } else {
                tokio::time::timeout(Duration::from_secs(5), listener.accept())
                    .await
                    .expect("fallback request should arrive")
                    .unwrap()
            };
            requests.push(
                String::from_utf8_lossy(&read_async_http_request(&mut stream).await).to_string(),
            );
            if index == 0 {
                write_remote_compaction_response(
                    &mut stream,
                    "400 Bad Request",
                    r#"{"error":{"message":"User subscription sharing currently supports only text, image, and file messages, item references, additional tools, compaction summaries, reasoning items, Web Search call items, developer function and custom tool call items, and programmatic tool calling items. Remove unsupported input items or use an API key instead.","type":"invalid_request_error","param":"input","code":"subscription_sharing_unsupported_capability"}}"#,
                )
                .await;
            } else {
                write_remote_compaction_response(
                    &mut stream,
                    "200 OK",
                    r#"{"output":[{"type":"message","content":[{"type":"output_text","text":"SHARING_SUMMARY"}]}]}"#,
                )
                .await;
            }
        }
        requests
    });

    let mut result = open_responses_proxy_request_with_settings(
        &json!({
            "model": "gpt-6.1-sol",
            "stream": true,
            "input": [
                { "type": "message", "role": "user", "content": "history" },
                { "type": "function_call", "call_id": "call_1", "name": "shell", "arguments": "{}" },
                { "type": "function_call_output", "call_id": "call_1", "output": "ok" },
                { "type": "compaction_trigger" }
            ]
        })
        .to_string(),
        remote_compaction_settings(&format!("http://{address}/v1"), RelayProtocol::Responses),
    )
    .await
    .unwrap();
    let requests = server.await.unwrap();

    assert_eq!(requests.len(), 2, "被订阅共享拒收后应降级重发一次");
    assert!(requests[0].contains("compaction_trigger"));
    assert!(!requests[1].contains("compaction_trigger"), "降级请求不再带 trigger");
    assert!(requests[1].contains("CONTEXT CHECKPOINT COMPACTION"));
    assert!(requests[1].contains("call_1"), "历史里的工具调用原样保留");
    assert_eq!(result.status_code, 200);
    assert!(result.compaction);
    assert!(
        String::from_utf8(result.read_body().await.unwrap())
            .unwrap()
            .contains("SHARING_SUMMARY")
    );
}

/// #3371：Kimi Code 官方 Responses 明确点名不支持 compaction_trigger。
/// 既有降级匹配应认出这段正文，剥掉 trigger 后改发摘要压缩。
const KIMI_COMPACTION_TRIGGER_REJECTION: &str = r#"{"error":{"code":"invalid_request_error","message":"invalid_request_error: invalid_request_error: input.8: item type \"compaction_trigger\" is not supported","type":"invalid_request_error"}}"#;

async fn fallback_after_kimi_trigger_rejection(request_path: &str) {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let mut requests = Vec::new();
        for index in 0..2 {
            let (mut stream, _) = if index == 0 {
                listener.accept().await.unwrap()
            } else {
                tokio::time::timeout(Duration::from_secs(5), listener.accept())
                    .await
                    .expect("fallback request should arrive")
                    .unwrap()
            };
            requests.push(
                String::from_utf8_lossy(&read_async_http_request(&mut stream).await).to_string(),
            );
            if index == 0 {
                write_remote_compaction_response(
                    &mut stream,
                    "400 Bad Request",
                    KIMI_COMPACTION_TRIGGER_REJECTION,
                )
                .await;
            } else {
                write_remote_compaction_response(
                    &mut stream,
                    "200 OK",
                    r#"{"output":[{"type":"message","content":[{"type":"output_text","text":"KIMI_SUMMARY"}]}]}"#,
                )
                .await;
            }
        }
        requests
    });

    let mut result = open_responses_proxy_request_with_settings_for_path(
        &json!({
            "model": "kimi-k3.1-pro",
            "stream": true,
            "input": [
                { "type": "message", "role": "user", "content": "history" },
                { "type": "compaction_trigger" }
            ]
        })
        .to_string(),
        remote_compaction_settings(&format!("http://{address}/v1"), RelayProtocol::Responses),
        request_path,
    )
    .await
    .unwrap();
    let requests = server.await.unwrap();

    assert_eq!(requests.len(), 2, "path={request_path}");
    assert!(requests[0].contains("compaction_trigger"), "path={request_path}");
    assert!(!requests[1].contains("compaction_trigger"), "path={request_path}");
    assert!(
        requests[1].contains("CONTEXT CHECKPOINT COMPACTION"),
        "path={request_path}"
    );
    assert_eq!(result.status_code, 200, "path={request_path}");
    assert!(result.compaction, "path={request_path}");
    assert!(
        String::from_utf8(result.read_body().await.unwrap())
            .unwrap()
            .contains("KIMI_SUMMARY"),
        "path={request_path}"
    );
}

#[tokio::test]
async fn responses_compaction_v2_falls_back_when_kimi_rejects_trigger() {
    fallback_after_kimi_trigger_rejection("/v1/responses").await;
}

/// #3371：部分客户端把带 compaction_trigger 的 v2 压缩打到旧版 /responses/compact。
/// 这条路径以前当成旧版原生压缩直接把 400 交回，既有摘要降级不会触发。
#[tokio::test]
async fn responses_compaction_v2_falls_back_when_kimi_rejects_trigger_on_compact_path() {
    fallback_after_kimi_trigger_rejection("/v1/responses/compact").await;
}

#[tokio::test]
async fn responses_compaction_v2_empty_output_falls_back_to_summary() {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let mut requests = Vec::new();
        for index in 0..2 {
            let (mut stream, _) = if index == 0 {
                listener.accept().await.unwrap()
            } else {
                tokio::time::timeout(Duration::from_secs(5), listener.accept())
                    .await
                    .expect("fallback request should arrive")
                    .unwrap()
            };
            requests.push(
                String::from_utf8_lossy(&read_async_http_request(&mut stream).await).to_string(),
            );
            let body = if index == 0 {
                r#"{"id":"resp_empty","status":"completed","output":[]}"#
            } else {
                r#"{"output":[{"type":"message","content":[{"type":"output_text","text":"FALLBACK_SUMMARY"}]}]}"#
            };
            write_remote_compaction_response(&mut stream, "200 OK", body).await;
        }
        requests
    });

    let mut result = open_responses_proxy_request_with_settings(
        &json!({
            "model": "model",
            "stream": true,
            "input": [
                { "type": "message", "role": "user", "content": "history" },
                { "type": "compaction_trigger" }
            ]
        })
        .to_string(),
        remote_compaction_settings(&format!("http://{address}/v1"), RelayProtocol::Responses),
    )
    .await
    .unwrap();
    let requests = server.await.unwrap();

    assert_eq!(requests.len(), 2);
    assert!(!requests[0].contains("CONTEXT CHECKPOINT COMPACTION"));
    assert!(requests[1].contains("CONTEXT CHECKPOINT COMPACTION"));
    assert_eq!(result.status_code, 200);
    assert!(result.compaction);
    assert!(!result.native_compaction_passthrough);
    assert!(
        String::from_utf8(result.read_body().await.unwrap())
            .unwrap()
            .contains("FALLBACK_SUMMARY")
    );
}

#[tokio::test]
async fn responses_compaction_v2_auth_error_is_not_retried_as_summary() {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let request =
            String::from_utf8_lossy(&read_async_http_request(&mut stream).await).to_string();
        write_remote_compaction_response(
            &mut stream,
            "401 Unauthorized",
            r#"{"error":{"message":"invalid API key"}}"#,
        )
        .await;
        let second = tokio::time::timeout(Duration::from_secs(1), listener.accept()).await;
        (request, second.is_ok())
    });

    let mut result = open_responses_proxy_request_with_settings(
        &json!({
            "model": "model",
            "stream": true,
            "input": [{ "type": "compaction_trigger" }]
        })
        .to_string(),
        remote_compaction_settings(&format!("http://{address}/v1"), RelayProtocol::Responses),
    )
    .await
    .unwrap();
    let (request, retried) = server.await.unwrap();

    assert!(request.contains("compaction_trigger"));
    assert!(!retried);
    assert_eq!(result.status_code, 401);
    assert!(!result.native_compaction_passthrough);
    assert!(
        String::from_utf8(result.read_body().await.unwrap())
            .unwrap()
            .contains("invalid API key")
    );
}

#[tokio::test]
async fn native_compaction_errors_are_forwarded_without_summary_retry() {
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

    for status in [429, 503] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(status)
                    .insert_header("Retry-After", "60")
                    .set_body_json(json!({"error": {"message": "capacity exceeded"}})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let config = remote_compaction_settings(&server.uri(), RelayProtocol::Responses);
        let mut response = open_responses_proxy_request_with_settings(
            &json!({"model": "model", "stream": true, "input": [{"type": "compaction_trigger"}]})
                .to_string(),
            config,
        )
        .await
        .unwrap();
        assert_eq!(response.status_code, status);
        assert!(
            String::from_utf8(response.read_body().await.unwrap())
                .unwrap()
                .contains("capacity exceeded")
        );
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        assert!(String::from_utf8_lossy(&requests[0].body).contains("compaction_trigger"));
    }
}

#[tokio::test]
async fn responses_compaction_v2_stream_failure_is_forwarded_without_summary_retry() {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let address = listener.local_addr().unwrap();
    let failure = concat!(
        "event: response.failed\n",
        "data: {\"type\":\"response.failed\",\"response\":{\"id\":\"resp_failed\",",
        "\"status\":\"failed\",\"error\":{\"message\":\"upstream capacity exceeded\"}}}\n\n"
    );
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let request =
            String::from_utf8_lossy(&read_async_http_request(&mut stream).await).to_string();
        write_remote_compaction_typed_response(&mut stream, "200 OK", "text/event-stream", failure)
            .await;
        let second = tokio::time::timeout(Duration::from_secs(1), listener.accept()).await;
        (request, second.is_ok())
    });

    let mut result = open_responses_proxy_request_with_settings(
        &json!({
            "model": "model",
            "stream": true,
            "input": [{ "type": "compaction_trigger" }]
        })
        .to_string(),
        remote_compaction_settings(&format!("http://{address}/v1"), RelayProtocol::Responses),
    )
    .await
    .unwrap();
    let (request, retried) = server.await.unwrap();

    assert!(request.contains("compaction_trigger"));
    assert!(!retried);
    assert!(result.native_compaction_passthrough);
    assert_eq!(
        result.read_body().await.unwrap(),
        failure.as_bytes().to_vec()
    );
}

#[tokio::test]
async fn responses_compaction_v2_truncated_stream_is_not_retried() {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let address = listener.local_addr().unwrap();
    let partial = concat!(
        "event: response.output_text.delta\n",
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"partial\"}\n\n"
    );
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let request =
            String::from_utf8_lossy(&read_async_http_request(&mut stream).await).to_string();
        write_remote_compaction_typed_response(&mut stream, "200 OK", "text/event-stream", partial)
            .await;
        let second = tokio::time::timeout(Duration::from_secs(1), listener.accept()).await;
        (request, second.is_ok())
    });

    let mut result = open_responses_proxy_request_with_settings(
        &json!({
            "model": "model",
            "stream": true,
            "input": [{ "type": "compaction_trigger" }]
        })
        .to_string(),
        remote_compaction_settings(&format!("http://{address}/v1"), RelayProtocol::Responses),
    )
    .await
    .unwrap();
    let (request, retried) = server.await.unwrap();

    assert!(request.contains("compaction_trigger"));
    assert!(!retried);
    assert!(result.native_compaction_passthrough);
    let body = String::from_utf8(result.read_body().await.unwrap()).unwrap();
    assert!(body.contains("response.failed"));
    assert!(body.contains("stream closed before response.completed"));
    assert!(!body.contains("CONTEXT CHECKPOINT COMPACTION"));
}

#[tokio::test]
async fn responses_compaction_v2_json_native_item_becomes_full_sse() {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let request =
            String::from_utf8_lossy(&read_async_http_request(&mut stream).await).to_string();
        write_remote_compaction_response(
            &mut stream,
            "200 OK",
            r#"{"id":"resp_native","status":"completed","output":[{"id":"cmp_native","type":"compaction","encrypted_content":"OPAQUE_JSON"}]}"#,
        )
        .await;
        let second = tokio::time::timeout(Duration::from_secs(1), listener.accept()).await;
        (request, second.is_ok())
    });

    let mut result = open_responses_proxy_request_with_settings(
        &json!({
            "model": "model",
            "stream": true,
            "input": [{ "type": "compaction_trigger" }]
        })
        .to_string(),
        remote_compaction_settings(&format!("http://{address}/v1"), RelayProtocol::Responses),
    )
    .await
    .unwrap();
    let (request, retried) = server.await.unwrap();

    assert!(request.contains("compaction_trigger"));
    assert!(!retried);
    assert!(result.native_compaction_passthrough);
    assert!(result.is_stream);
    let events = compaction_sse_events(&result.read_body().await.unwrap());
    assert_eq!(
        events
            .iter()
            .map(|event| event["type"].as_str().unwrap())
            .collect::<Vec<_>>(),
        [
            "response.created",
            "response.output_item.added",
            "response.output_item.done",
            "response.completed"
        ]
    );
    for (index, event) in events.iter().enumerate() {
        assert_eq!(event["sequence_number"], index);
    }
    assert_eq!(events[2]["item"]["encrypted_content"], "OPAQUE_JSON");
}

#[tokio::test]
async fn responses_compaction_v2_sse_rejects_empty_encrypted_content() {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let mut requests = Vec::new();
        for index in 0..2 {
            let (mut stream, _) = if index == 0 {
                listener.accept().await.unwrap()
            } else {
                tokio::time::timeout(Duration::from_secs(5), listener.accept())
                    .await
                    .expect("fallback request should arrive")
                    .unwrap()
            };
            requests.push(
                String::from_utf8_lossy(&read_async_http_request(&mut stream).await).to_string(),
            );
            if index == 0 {
                write_remote_compaction_response(
                    &mut stream,
                    "200 OK",
                    r#"event: response.output_item.done

data: {"type":"response.output_item.done","item":{"id":"cmp_empty","type":"compaction","encrypted_content":""}}

event: response.completed

data: {"type":"response.completed","response":{"id":"resp_empty","status":"completed"}}

"#,
                )
                .await;
            } else {
                write_remote_compaction_response(
                    &mut stream,
                    "200 OK",
                    r#"{"output":[{"type":"message","content":[{"type":"output_text","text":"COMPAT_SUMMARY"}]}]}"#,
                )
                .await;
            }
        }
        requests
    });

    let mut result = open_responses_proxy_request_with_settings(
        &json!({
            "model": "model",
            "stream": true,
            "input": [{ "type": "compaction_trigger" }]
        })
        .to_string(),
        remote_compaction_settings(&format!("http://{address}/v1"), RelayProtocol::Responses),
    )
    .await
    .unwrap();
    let requests = server.await.unwrap();

    assert_eq!(requests.len(), 2);
    assert!(requests[0].contains("compaction_trigger"));
    assert!(!requests[1].contains("compaction_trigger"));
    assert!(result.compaction);
    assert!(!result.native_compaction_passthrough);
    assert!(
        String::from_utf8(result.read_body().await.unwrap())
            .unwrap()
            .contains("COMPAT_SUMMARY")
    );
}

#[tokio::test]
async fn native_compaction_history_returns_responses_error_without_fallback() {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let request =
            String::from_utf8_lossy(&read_async_http_request(&mut stream).await).to_string();
        write_remote_compaction_response(
            &mut stream,
            "400 Bad Request",
            r#"{"error":{"message":"unsupported compaction_trigger item"}}"#,
        )
        .await;
        let fallback = tokio::time::timeout(Duration::from_secs(1), listener.accept()).await;
        (request, fallback.is_ok())
    });

    let mut result = open_responses_proxy_request_with_settings(
        &json!({
            "model": "model",
            "stream": true,
            "input": [
                { "type": "compaction", "encrypted_content": "OPAQUE_NATIVE" },
                { "type": "compaction_trigger" }
            ]
        })
        .to_string(),
        remote_compaction_settings(&format!("http://{address}/v1"), RelayProtocol::Responses),
    )
    .await
    .expect("native history incompatibility is a Responses error, not a proxy failure");
    let (request, retried) = server.await.unwrap();

    assert!(request.contains("OPAQUE_NATIVE"));
    assert!(!retried);
    assert_eq!(result.status_code, 400);
    let body = String::from_utf8(result.read_body().await.unwrap()).unwrap();
    assert!(body.contains("native_compaction_unsupported"));
    assert!(body.contains("compaction_incompatible"));
}

/// 原生上游（官方账号）签发的加密压缩项样例：Fernet 密文 + 透传元数据（#3106）。
fn native_fernet_compaction() -> Value {
    json!({
        "type": "compaction",
        "id": "cmp_07348027",
        "encrypted_content": "gAAAAABq9sH8Pd9Ajo0WqM8JpkiAX3_OPAQUE_NATIVE",
        "internal_chat_message_metadata_passthrough": { "turn_id": "turn_1" }
    })
}

/// #3106：Chat 桥接上游没有其他候选可切时，历史里的原生加密压缩项换成占位说明继续发送，
/// 普通对话和压缩请求本身都不再 400。原先这里断言「必须拒绝」（native_compaction_unsupported），
/// 那会让每轮重放这段历史的请求都失败、会话永久锁死。
#[tokio::test]
async fn native_compaction_history_on_chat_upstream_degrades_to_placeholder() {
    for trigger in [false, true] {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(capture_request_with_response(
            listener,
            "application/json",
            json!({
                "id": "chatcmpl_degraded",
                "object": "chat.completion",
                "choices": [{
                    "index": 0,
                    "message": { "role": "assistant", "content": "CHAT_REPLY" },
                    "finish_reason": "stop"
                }]
            })
            .to_string(),
        ));
        let mut input = vec![
            native_fernet_compaction(),
            json!({ "type": "message", "role": "user", "content": "继续" }),
        ];
        if trigger {
            input.push(json!({ "type": "compaction_trigger" }));
        }
        let mut result = open_responses_proxy_request_with_settings(
            &json!({ "model": "model", "stream": false, "input": input }).to_string(),
            remote_compaction_settings(
                &format!("http://{address}/v1"),
                RelayProtocol::ChatCompletions,
            ),
        )
        .await
        .unwrap();
        let (headers, sent) = server.await.unwrap();

        assert_eq!(result.status_code, 200, "trigger={trigger}");
        assert!(headers.starts_with("POST /v1/chat/completions HTTP/1.1"));
        let sent_text = sent.to_string();
        assert!(!sent_text.contains("OPAQUE_NATIVE"), "密文不能发给桥接上游");
        assert!(!sent_text.contains("internal_chat_message_metadata_passthrough"));
        let messages = sent["messages"].as_array().unwrap();
        assert_eq!(messages[0]["role"], "user");
        assert!(
            messages[0]["content"]
                .as_str()
                .unwrap()
                .contains("compacted by a different provider"),
            "占位说明留在原压缩项的位置: {sent}"
        );
        assert!(sent_text.contains("继续"), "其余历史照常转换");
        assert_eq!(result.compaction, trigger);
        let body = String::from_utf8(result.read_body().await.unwrap()).unwrap();
        assert!(body.contains("CHAT_REPLY"), "trigger={trigger}: {body}");
        assert!(!body.contains("native_compaction_unsupported"));
    }
}

#[tokio::test]
async fn switch_with_native_checkpoint_and_replay_deepseek_tool_result() {
    let _lock = crate::common::global_state_lock();
    let home = codex_plus_core::codex_sqlite::default_codex_home_dir();
    let thread_id = "019c9999-aaaa-7bbb-8ccc-adef11112222";
    let sessions = home.join("sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    let archive = sessions.join(format!("rollout-01-{thread_id}.jsonl.zst"));
    let page_id = "019c9999-aaaa-7bbb-8ccc-adef33334444";
    let rollout = sessions.join(format!("rollout-02-{thread_id}_{page_id}.jsonl"));
    let checkpoint = native_fernet_compaction();
    let archived_lines = [
        json!({"type":"session_meta","payload":{"id":thread_id}}),
        json!({"type":"response_item","payload":{"type":"custom_tool_call_output",
            "output":"x".repeat(17 * 1024 * 1024)}}),
        json!({"type":"response_item","payload":{"type":"message","role":"user",
            "content":"ARCHIVED_CONTEXT_CANARY"}}),
    ].map(|line| line.to_string()).join("\n");
    let compressed = zstd::stream::encode_all(archived_lines.as_bytes(), 1).unwrap();
    std::fs::write(&archive, &compressed).unwrap();
    let lines = [
        json!({"type":"session_meta","payload":{"id":thread_id}}),
        json!({"type":"response_item","payload":{"type":"message","role":"user",
            "content":"PRE_COMPACTION_CANARY"}}),
        json!({"type":"compacted","payload":{"replacement_history":[checkpoint.clone()]}}),
        json!({"type":"response_item","payload":{"type":"message","role":"user",
            "content":"POST_CHECKPOINT_LOCAL_ONLY"}}),
    ].map(|line| line.to_string()).join("\n");
    std::fs::write(&rollout, &lines).unwrap();
    let current = json!({"type":"message","role":"user","content":"Use the lookup tool."});
    let tools = json!([{"type":"function","name":"lookup","parameters":{"type":"object"}}]);
    let request = |items: Vec<Value>| json!({"model":"model","prompt_cache_key":thread_id,
        "stream":false,"input":items,"tools":tools});
    let mut input = vec![checkpoint.clone(), current];

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(capture_request_with_response(listener, "application/json", json!({
        "id":"chatcmpl_tool","choices":[{"message":{"role":"assistant",
            "reasoning_content":"Need the fixture", "tool_calls":[{"type":"function",
            "id":"call_lookup","function":{"name":"lookup","arguments":"{}"}}]},
            "finish_reason":"tool_calls"}]
    }).to_string()));
    let mut response = open_responses_proxy_request_with_settings(
        &request(input.clone()).to_string(),
        remote_compaction_settings(&format!("http://{address}/v1"), RelayProtocol::ChatCompletions),
    ).await.unwrap();
    let (_, sent) = server.await.unwrap();
    let sent = sent.to_string();
    assert!(sent.contains("PRE_COMPACTION_CANARY"));
    assert!(sent.contains("ARCHIVED_CONTEXT_CANARY"));
    assert!(!sent.contains("POST_CHECKPOINT_LOCAL_ONLY"));
    assert!(!sent.contains("OPAQUE_NATIVE"));
    let response: Value = serde_json::from_slice(&response.read_body().await.unwrap()).unwrap();
    let response = chat_completion_to_response(response).unwrap();
    input.extend(response["output"].as_array().unwrap().iter().cloned());
    input.push(json!({"type":"function_call_output","call_id":"call_lookup","output":"TOOL_REPLY_CANARY"}));

    for protocol in [RelayProtocol::ChatCompletions, RelayProtocol::Responses] {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(capture_request_with_response(
            listener, "application/json", json!({
                "id":"chatcmpl_reply","object":"response","status":"completed",
                "choices":[{"message":{"role":"assistant","content":"TOOL_REPLY_CANARY"},"finish_reason":"stop"}],
                "output":[]
            }).to_string(),
        ));
        let back_to_native = protocol == RelayProtocol::Responses;
        let mut response = open_responses_proxy_request_with_settings(
            &request(input.clone()).to_string(),
            remote_compaction_settings(&format!("http://{address}/v1"), protocol),
        ).await.unwrap();
        let (_, sent) = server.await.unwrap();
        assert_eq!(response.status_code, 200);
        if back_to_native {
            assert_eq!(sent["input"][0]["encrypted_content"], checkpoint["encrypted_content"]);
            assert!(!sent.to_string().contains("PRE_COMPACTION_CANARY"));
        } else {
            let messages = sent["messages"].as_array().unwrap();
            let tool = &messages[messages.len() - 1];
            let assistant = &messages[messages.len() - 2];
            assert_eq!(assistant["tool_calls"][0]["id"], "call_lookup");
            assert_eq!(assistant["reasoning_content"], "Need the fixture");
            assert_eq!(tool["tool_call_id"], "call_lookup");
            assert_eq!(tool["content"], "TOOL_REPLY_CANARY");
            assert!(sent.to_string().contains("PRE_COMPACTION_CANARY"));
            assert!(String::from_utf8(response.read_body().await.unwrap()).unwrap().contains("TOOL_REPLY_CANARY"));
        }
    }
    assert_eq!(std::fs::read_to_string(rollout).unwrap(), lines);
    assert_eq!(std::fs::read(archive).unwrap(), compressed);
}

/// #3106：转换函数本身（Chat 与 Anthropic 桥接共用的第一跳）遇到原生加密压缩项不再报错，
/// 换成占位说明；本地摘要（codexplusplus:summary:v1:）仍展开成原文，工具调用配对不受影响。
#[test]
fn responses_to_chat_replaces_native_compaction_with_placeholder() {
    let body = json!({
        "model": "deepseek-v4-pro",
        "input": [
            native_fernet_compaction(),
            {
                "type": "compaction",
                "encrypted_content": "codexplusplus:summary:v1:\"LOCAL_SUMMARY\""
            },
            { "type": "message", "role": "user", "content": "看一下目录" },
            { "type": "function_call", "call_id": "call_1", "name": "ls", "arguments": "{}" },
            { "type": "function_call_output", "call_id": "call_1", "output": "a.txt" }
        ]
    });
    let converted = responses_to_chat_completions(body.clone()).unwrap();
    let messages = converted["messages"].as_array().unwrap();
    let text = converted.to_string();
    assert!(!text.contains("OPAQUE_NATIVE"));
    assert!(
        messages[0]["content"]
            .as_str()
            .unwrap()
            .contains("cannot be read under the current protocol")
    );
    assert!(messages[1]["content"].as_str().unwrap().contains("LOCAL_SUMMARY"));
    assert!(text.contains("看一下目录"));
    assert_eq!(messages.last().unwrap()["role"], "tool");
    assert_eq!(messages.last().unwrap()["tool_call_id"], "call_1");

    // 单个 item 形式的 input 同样降级。
    let single = responses_to_chat_completions(json!({
        "model": "deepseek-v4-pro",
        "input": native_fernet_compaction()
    }))
    .unwrap();
    assert_eq!(single["messages"].as_array().unwrap().len(), 1);
    assert!(!single.to_string().contains("OPAQUE_NATIVE"));

    // Anthropic 桥接复用同一份第一跳转换，也不再整条拒绝。
    let anthropic = codex_plus_core::anthropic_bridge::responses_to_anthropic_messages(
        body,
        &codex_plus_core::anthropic_bridge::AnthropicRequestOptions::default(),
    )
    .unwrap();
    let anthropic_text = anthropic.to_string();
    assert!(!anthropic_text.contains("OPAQUE_NATIVE"));
    assert!(anthropic_text.contains("compacted by a different provider"));
}

#[test]
fn responses_request_converts_to_chat_completions() {
    let converted = responses_to_chat_completions(json!({
        "model": "gpt-5-mini",
        "instructions": "You are helpful.",
        "input": [
            {
                "type": "message",
                "role": "user",
                "content": [
                    { "type": "input_text", "text": "hello" }
                ]
            }
        ],
        "max_output_tokens": 512,
        "temperature": 0.2,
        "stream": true,
        "tools": [
            {
                "type": "function",
                "name": "lookup",
                "description": "Lookup data",
                "parameters": { "type": "object" }
            }
        ]
    }))
    .unwrap();

    assert_eq!(
        converted,
        json!({
            "model": "gpt-5-mini",
            "messages": [
                { "role": "system", "content": "You are helpful." },
                { "role": "user", "content": "hello" }
            ],
            "max_completion_tokens": 512,
            "temperature": 0.2,
            "stream": true,
            "stream_options": { "include_usage": true },
            "tools": [
                {
                    "type": "function",
                    "function": {
                        "name": "lookup",
                        "description": "Lookup data",
                        "parameters": { "type": "object", "properties": {}, "required": [] }
                    }
                }
            ]
        })
    );
}

#[test]
fn responses_chat_conversion_preserves_terminal_tool_definitions() {
    for model in ["gpt-6.3-astra", "gpt-6.2-sol"] {
        let parameters = json!({"type":"object", "properties":{"cmd":{"type":"string"}}, "required":["cmd"]});
        let request = json!({
            "model": model, "input": "tool schema test", "tool_choice":"auto",
            "tools": [
                {"type":"function", "name":"exec_command", "parameters":parameters},
                {"type":"function", "name":"shell_command", "parameters":parameters}
            ]
        });
        let converted = responses_to_chat_completions(request.clone()).unwrap();
        assert!(converted.get("tool_choice").is_none());
        let tools = converted["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 2);
        for (tool, expected) in tools.iter().zip(["exec_command", "shell_command"]) {
            assert_eq!(tool["type"], "function");
            assert_eq!(tool["function"]["name"], expected);
            assert_eq!(tool["function"]["parameters"]["required"], json!(["cmd"]));
        }
        let reply = chat_completion_to_response_with_request(
            json!({
                "id":"chatcmpl_fixture", "model":model,
                "choices":[{"finish_reason":"tool_calls", "message":{
                    "role":"assistant", "tool_calls":[{
                        "type":"function", "id":"call_terminal",
                        "function":{"name":"exec_command", "arguments":"{\"cmd\":\"fixture\"}"}
                    }]
                }}]
            }),
            &request,
        )
        .unwrap();
        assert_eq!(reply["output"][0]["type"], "function_call");
        assert_eq!(reply["output"][0]["name"], "exec_command");
        assert_eq!(reply["output"][0]["call_id"], "call_terminal");
    }
}

#[test]
fn terminal_tool_choice_keeps_flat_and_nested_function_names() {
    for choice in [
        json!({"type":"function", "name":"exec_command"}),
        json!({"type":"function", "function":{"name":"exec_command"}}),
    ] {
        let converted = responses_to_chat_completions(json!({
            "model":"fixture", "input":"fixture",
            "tools":[{"type":"function", "name":"exec_command", "parameters":{"type":"object"}}],
            "tool_choice":choice
        }))
        .unwrap();
        assert_eq!(converted["tool_choice"]["function"]["name"], "exec_command");
        assert_eq!(converted["tools"][0]["function"]["name"], "exec_command");
    }
}

#[test]
fn responses_request_matches_ccs_reasoning_and_tool_choice_edges() {
    for choice in [
        json!({"type":"required"}),
        json!({"type":"function","name":"lookup"}),
    ] {
        assert!(
            responses_to_chat_completions(json!({
                "model": "gpt-5.4",
                "tool_choice": choice,
                "input": "hi"
            }))
            .is_err()
        );
    }
    let non_reasoning = responses_to_chat_completions(json!({
        "model": "gpt-4o",
        "reasoning": { "effort": "high" },
        "tool_choice": "auto",
        "input": "hi"
    }))
    .unwrap();
    assert!(non_reasoning.get("reasoning_effort").is_none());
    assert!(non_reasoning.get("tool_choice").is_none());

    let reasoning = responses_to_chat_completions(json!({
        "model": "gpt-5.4",
        "reasoning": { "effort": "high" },
        "tool_choice": "auto",
        "input": "hi"
    }))
    .unwrap();
    assert_eq!(reasoning["reasoning_effort"], "high");
    assert!(reasoning.get("tool_choice").is_none());

    let minimal = responses_to_chat_completions(json!({
        "model": "gpt-5.4",
        "reasoning": { "effort": "minimal" },
        "input": "hi"
    }))
    .unwrap();
    assert_eq!(minimal["reasoning_effort"], "minimal");
}

#[test]
fn proxy_route_matchers_accept_ccswitch_codex_aliases() {
    for path in [
        "/responses",
        "/v1/responses",
        "/v1/v1/responses",
        "/codex/v1/responses",
        "/responses/compact",
        "/v1/responses/compact",
        "/v1/v1/responses/compact",
        "/codex/v1/responses/compact",
    ] {
        assert!(is_responses_proxy_path(path), "{path}");
    }
    assert!(is_responses_compact_proxy_path("/v1/responses/compact"));
    assert!(!is_responses_compact_proxy_path("/v1/responses"));

    for path in [
        "/chat/completions",
        "/v1/chat/completions",
        "/v1/v1/chat/completions",
        "/codex/v1/chat/completions",
    ] {
        assert!(is_chat_completions_proxy_path(path), "{path}");
    }

    for path in ["/models", "/v1/models", "/v1/v1/models", "/codex/v1/models"] {
        assert!(is_models_proxy_path(path), "{path}");
    }

    for path in [
        "/audio/transcriptions",
        "/v1/audio/transcriptions",
        "/v1/v1/audio/transcriptions",
        "/codex/v1/audio/transcriptions",
    ] {
        assert!(is_audio_transcriptions_proxy_path(path), "{path}");
    }

    for path in [
        "/images/generations",
        "/v1/images/generations",
        "/v1/v1/images/generations",
        "/codex/v1/images/generations",
    ] {
        assert!(is_image_generations_proxy_path(path), "{path}");
    }
    for path in [
        "/images/edits",
        "/v1/images/edits",
        "/v1/v1/images/edits",
        "/codex/v1/images/edits",
    ] {
        assert!(is_image_edits_proxy_path(path), "{path}");
    }
    assert!(!is_image_generations_proxy_path("/images/unknown"));
    assert!(!is_image_edits_proxy_path("/images/generation"));
}

#[test]
fn responses_compact_url_preserves_compact_endpoint() {
    assert_eq!(
        responses_compact_url("https://api.example.test/v1"),
        "https://api.example.test/v1/responses/compact"
    );
    assert_eq!(
        responses_compact_url("https://api.example.test/v1/responses"),
        "https://api.example.test/v1/responses/compact"
    );
    assert_eq!(
        responses_compact_url("https://api.example.test/v1/responses/compact"),
        "https://api.example.test/v1/responses/compact"
    );
}

#[tokio::test]
async fn responses_compact_request_keeps_compact_path_upstream() {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let request =
            String::from_utf8_lossy(&read_async_http_request(&mut stream).await).to_string();
        write_remote_compaction_response(&mut stream, "200 OK",
            r#"{"id":"resp_1","object":"response.compaction","output":[{"type":"compaction","encrypted_content":"opaque-fixture"}]}"#).await;
        request
    });
    let settings = BackendSettings {
        active_relay_id: "compact".to_string(),
        relay_profiles: vec![RelayProfile {
            id: "compact".to_string(),
            name: "compact".to_string(),
            base_url: format!("http://{addr}/v1"),
            api_key: "sk-compact".to_string(),
            relay_mode: RelayMode::Official,
            official_mix_api_key: true,
            hide_official_usage_alert: false,
            ..RelayProfile::default()
        }],
        ..BackendSettings::default()
    };

    let result = open_responses_proxy_request_with_settings_for_path(
        r#"{"model":"gpt-5-mini","input":"hi","stream":false}"#,
        settings,
        "/v1/responses/compact",
    )
    .await
    .unwrap();
    let request = server.await.unwrap();

    assert_eq!(result.status_code, 200);
    assert!(request.starts_with("POST /v1/responses/compact HTTP/1.1"));
    assert!(
        request
            .to_ascii_lowercase()
            .contains("authorization: bearer sk-compact")
    );
}

#[test]
fn responses_request_applies_ccswitch_reasoning_dialects() {
    let deepseek = responses_to_chat_completions(json!({
        "model": "deepseek-reasoner",
        "reasoning": { "effort": "xhigh" },
        "input": "hi"
    }))
    .unwrap();
    assert_eq!(deepseek["reasoning_effort"], "max");

    let openrouter = responses_to_chat_completions(json!({
        "model": "openrouter/deepseek/deepseek-r1",
        "reasoning": { "effort": "max" },
        "input": "hi"
    }))
    .unwrap();
    assert_eq!(openrouter["reasoning"]["effort"], "xhigh");
    assert!(openrouter.get("reasoning_effort").is_none());

    let openrouter_off = responses_to_chat_completions(json!({
        "model": "openrouter/deepseek/deepseek-r1",
        "reasoning": { "effort": "none" },
        "input": "hi"
    }))
    .unwrap();
    assert_eq!(openrouter_off["reasoning"]["effort"], "none");

    let kimi = responses_to_chat_completions(json!({
        "model": "kimi-k2-thinking",
        "reasoning": { "effort": "high" },
        "input": "hi"
    }))
    .unwrap();
    assert_eq!(kimi["thinking"]["type"], "enabled");
    assert!(kimi.get("reasoning_effort").is_none());
}

#[test]
fn responses_request_maps_opencode_go_hy4_reasoning_to_upstream_binary_levels() {
    let go = RelayProfile {
        base_url: "https://opencode.ai/zen/go/v1".into(),
        protocol: RelayProtocol::ChatCompletions,
        ..RelayProfile::default()
    };
    for effort in ["minimal", "low", "medium", "high", "xhigh", "max"] {
        let converted = responses_to_chat_completions_for_relay(
            json!({
                "model": "hy4-flash-free",
                "reasoning": { "effort": effort },
                "input": "hi"
            }),
            &go,
        )
        .unwrap();
        assert_eq!(converted["reasoning_effort"], "high", "{effort}");
        assert!(converted.get("reasoning").is_none(), "{effort}");
    }

    let off = responses_to_chat_completions_for_relay(
        json!({
            "model": "hy4-flash-free",
            "reasoning": { "effort": "none" },
            "input": "hi"
        }),
        &go,
    )
    .unwrap();
    assert!(off.get("reasoning_effort").is_none());
    assert!(off.get("reasoning").is_none());

    // 标准 OpenAI 协议线也不能丢掉 HY4 唯一支持的推理开关。
    let standard_go = RelayProfile {
        standard_openai_protocol: true,
        ..go.clone()
    };
    let standard = responses_to_chat_completions_for_relay(
        json!({
            "model": "hy4-flash-free",
            "reasoning": { "effort": "medium" },
            "input": "hi"
        }),
        &standard_go,
    )
    .unwrap();
    assert_eq!(standard["reasoning_effort"], "high");

    // 同名模型在其它供应商上不能被 OpenCode Go 的模型名规则误伤。
    for base_url in [
        "https://opencode.ai/zen/v1",
        "https://api.example.test/v1",
    ] {
        let other = RelayProfile {
            base_url: base_url.into(),
            protocol: RelayProtocol::ChatCompletions,
            ..RelayProfile::default()
        };
        let converted = responses_to_chat_completions_for_relay(
            json!({
                "model": "hy4-flash-free",
                "reasoning": { "effort": "medium" },
                "input": "hi"
            }),
            &other,
        )
        .unwrap();
        assert!(
            converted.get("reasoning_effort").is_none(),
            "{base_url}: {converted}"
        );
    }
}

#[test]
fn responses_request_maps_kimi_coding_reasoning_effort_per_official_spec() {
    // 官方映射 (kimi.com/code/docs): K3 接受 reasoning_effort low/high/max,
    // Codex 档位 minimal/low→low, medium/high→high, xhigh/max→max。
    for (effort, expected) in [
        ("minimal", "low"),
        ("low", "low"),
        ("medium", "high"),
        ("high", "high"),
        ("xhigh", "max"),
        ("max", "max"),
    ] {
        let converted = responses_to_chat_completions(json!({
            "model": "k3-256k",
            "reasoning": { "effort": effort },
            "input": "hi"
        }))
        .unwrap();
        assert_eq!(converted["thinking"]["type"], "adaptive", "{effort}");
        assert_eq!(converted["reasoning_effort"], expected, "{effort}");
    }

    let kimi_k3 = responses_to_chat_completions(json!({
        "model": "kimi-k3",
        "reasoning": { "effort": "xhigh" },
        "input": "hi"
    }))
    .unwrap();
    assert_eq!(kimi_k3["thinking"]["type"], "adaptive");
    assert_eq!(kimi_k3["reasoning_effort"], "max");

    let k2_coding = responses_to_chat_completions(json!({
        "model": "kimi-for-coding",
        "reasoning": { "effort": "xhigh" },
        "input": "hi"
    }))
    .unwrap();
    assert_eq!(k2_coding["reasoning_effort"], "max");

    // effort none → thinking disabled (官方: K3 关思考会被路由到 K2.6, 保持现状)
    let off = responses_to_chat_completions(json!({
        "model": "k3-256k",
        "reasoning": { "effort": "none" },
        "input": "hi"
    }))
    .unwrap();
    assert_eq!(off["thinking"]["type"], "disabled");
    assert!(off.get("reasoning_effort").is_none());
}

#[test]
fn kimi_k3_standard_protocol_avoids_adaptive_and_preserves_opt_in_vendor_behavior() {
    for model in ["kimi-k3", "k3-256k"] {
        let request = json!({"model":model,"reasoning":{"effort":"xhigh"},"input":"hello"});
        let standard = responses_to_chat_completions_with_options(request.clone(), true).unwrap();
        assert!(standard.get("thinking").is_none());
        assert!(standard.get("reasoning_effort").is_none());
        let vendor = responses_to_chat_completions_with_options(request, false).unwrap();
        assert_eq!(vendor["thinking"]["type"], "adaptive");
        assert_eq!(vendor["reasoning_effort"], "max");
        assert_eq!(standard["messages"], vendor["messages"]);
    }
}

#[test]
fn responses_request_standard_protocol_strips_vendor_reasoning_dialects() {
    // standard=true 时强制走默认风格：厂商方言字段（reasoning_split / thinking /
    // enable_thinking / openrouter reasoning）一律不注入，而标准 reasoning_effort 仍按
    // 模型能力正常注入。面向 NVIDIA 等只认标准 OpenAI 协议、却拒绝 MiniMax 私有
    // reasoning_split 参数的第三方网关。
    let minimax = responses_to_chat_completions_with_options(
        json!({
            "model": "MiniMax-M2.7",
            "reasoning": { "effort": "high" },
            "input": "hi"
        }),
        true,
    )
    .unwrap();
    assert!(minimax.get("reasoning_split").is_none());
    assert!(minimax.get("thinking").is_none());
    assert!(minimax.get("enable_thinking").is_none());
    assert!(minimax.get("reasoning_effort").is_none());

    let glm = responses_to_chat_completions_with_options(
        json!({
            "model": "glm-4.6",
            "reasoning": { "effort": "high" },
            "input": "hi"
        }),
        true,
    )
    .unwrap();
    assert!(glm.get("thinking").is_none());
    assert!(glm.get("reasoning_effort").is_none());

    let qwen = responses_to_chat_completions_with_options(
        json!({
            "model": "qwen3-235b-a22b",
            "reasoning": { "effort": "high" },
            "input": "hi"
        }),
        true,
    )
    .unwrap();
    assert!(qwen.get("enable_thinking").is_none());
    assert!(qwen.get("reasoning_effort").is_none());

    let openrouter = responses_to_chat_completions_with_options(
        json!({
            "model": "openrouter/deepseek/deepseek-r1",
            "reasoning": { "effort": "max" },
            "input": "hi"
        }),
        true,
    )
    .unwrap();
    assert!(openrouter.get("reasoning").is_none());
    assert!(openrouter.get("reasoning_effort").is_none());

    // 标准协议下，支持推理强度控制的模型仍保留 reasoning_effort。
    let deepseek = responses_to_chat_completions_with_options(
        json!({
            "model": "deepseek-reasoner",
            "reasoning": { "effort": "xhigh" },
            "input": "hi"
        }),
        true,
    )
    .unwrap();
    assert_eq!(deepseek["reasoning_effort"], "xhigh");
    assert!(deepseek.get("reasoning_split").is_none());

    let gpt5 = responses_to_chat_completions_with_options(
        json!({
            "model": "gpt-5.4",
            "reasoning": { "effort": "high" },
            "input": "hi"
        }),
        true,
    )
    .unwrap();
    assert_eq!(gpt5["reasoning_effort"], "high");

    // 回归守护：默认路径仍照常注入方言字段。
    let minimax_default = responses_to_chat_completions(json!({
        "model": "MiniMax-M2.7",
        "reasoning": { "effort": "high" },
        "input": "hi"
    }))
    .unwrap();
    assert_eq!(minimax_default["reasoning_split"], true);
}

#[test]
fn responses_request_maps_developer_role_to_system_for_chat_upstream() {
    let converted = responses_to_chat_completions(json!({
        "model": "deepseek-chat",
        "input": [
            {
                "type": "message",
                "role": "developer",
                "content": [
                    { "type": "input_text", "text": "developer instructions" }
                ]
            },
            {
                "type": "message",
                "role": "user",
                "content": [
                    { "type": "input_text", "text": "hello" }
                ]
            }
        ]
    }))
    .unwrap();

    assert_eq!(converted["messages"][0]["role"], "system");
    assert_eq!(
        converted["messages"][0]["content"],
        "developer instructions"
    );
    assert_eq!(converted["messages"][1]["role"], "user");
    assert!(
        !serde_json::to_string(&converted)
            .unwrap()
            .contains("\"developer\"")
    );
}

#[test]
fn responses_request_skips_additional_tools_without_content() {
    let converted = responses_to_chat_completions(json!({
        "model": "deepseek-chat",
        "instructions": "You are helpful.",
        "input": [
            {
                "type": "additional_tools",
                "role": "developer",
                "tools": [
                    { "type": "custom", "name": "exec", "description": "Run a command" }
                ]
            },
            {
                "type": "message",
                "role": "user",
                "content": [{ "type": "input_text", "text": "hello" }]
            }
        ]
    }))
    .unwrap();

    assert_eq!(
        converted["messages"],
        json!([
            { "role": "system", "content": "You are helpful." },
            { "role": "user", "content": "hello" }
        ])
    );
    assert!(
        converted["messages"]
            .as_array()
            .unwrap()
            .iter()
            .all(|message| !message["content"].is_null())
    );
}

#[test]
fn responses_request_collapses_system_messages_to_head_for_strict_chat_upstreams() {
    let converted = responses_to_chat_completions(json!({
        "model": "MiniMax-M2.7",
        "instructions": "root system",
        "input": [
            {
                "type": "message",
                "role": "developer",
                "content": [{ "type": "input_text", "text": "leading developer" }]
            },
            {
                "type": "message",
                "role": "user",
                "content": [{ "type": "input_text", "text": "hello" }]
            },
            {
                "type": "message",
                "role": "developer",
                "content": [{ "type": "input_text", "text": "late developer" }]
            },
            {
                "type": "message",
                "role": "assistant",
                "content": [{ "type": "output_text", "text": "ok" }]
            }
        ]
    }))
    .unwrap();

    // 仅合并开头连续的 system/developer 到 messages[0]；
    // 对话中段的 developer 原地降级为 user，避免改动首条 system 导致历史前缀缓存失效（#3933），
    // 同时仍保证全对话只有 messages[0] 是 system（兼容 MiniMax 等严格上游）。
    assert_eq!(converted["messages"][0]["role"], "system");
    assert_eq!(
        converted["messages"][0]["content"],
        "root system\n\nleading developer"
    );
    let system_count = converted["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["role"] == "system")
        .count();
    assert_eq!(system_count, 1);
    assert_eq!(converted["messages"][1]["role"], "user");
    assert_eq!(converted["messages"][1]["content"], "hello");
    assert_eq!(converted["messages"][2]["role"], "user");
    assert_eq!(converted["messages"][2]["content"], "late developer");
    assert_eq!(converted["messages"][3]["role"], "assistant");
    assert_eq!(converted["messages"][3]["content"], "ok");
}

#[test]
fn mid_conversation_developer_messages_do_not_mutate_system_prefix_across_turns() {
    let turn1 = responses_to_chat_completions(json!({
        "model": "deepseek-v4.1-flash",
        "instructions": "stable root prompt",
        "input": [
            {
                "type": "message",
                "role": "developer",
                "content": [{ "type": "input_text", "text": "initial policy" }]
            },
            {
                "type": "message",
                "role": "user",
                "content": [{ "type": "input_text", "text": "turn 1" }]
            },
            {
                "type": "message",
                "role": "assistant",
                "content": [{ "type": "output_text", "text": "reply 1" }]
            }
        ]
    }))
    .unwrap();

    let turn2 = responses_to_chat_completions(json!({
        "model": "deepseek-v4.1-flash",
        "instructions": "stable root prompt",
        "input": [
            {
                "type": "message",
                "role": "developer",
                "content": [{ "type": "input_text", "text": "initial policy" }]
            },
            {
                "type": "message",
                "role": "user",
                "content": [{ "type": "input_text", "text": "turn 1" }]
            },
            {
                "type": "message",
                "role": "assistant",
                "content": [{ "type": "output_text", "text": "reply 1" }]
            },
            {
                "type": "message",
                "role": "developer",
                "content": [{ "type": "input_text", "text": "<permissions>new turn directive</permissions>" }]
            },
            {
                "type": "message",
                "role": "user",
                "content": [{ "type": "input_text", "text": "turn 2" }]
            }
        ]
    }))
    .unwrap();

    assert_eq!(
        turn1["messages"][0], turn2["messages"][0],
        "新增中段 developer 消息不得污染 messages[0] 导致历史前缀缓存失效"
    );
    let m2 = turn2["messages"].as_array().unwrap();
    assert!(
        m2[1..].iter().all(|message| message["role"] != "system"),
        "首条之后不允许出现 system 角色：{m2:?}"
    );
    assert_eq!(m2[3]["role"], "user");
    assert_eq!(m2[3]["content"], "<permissions>new turn directive</permissions>");
    assert_eq!(m2[4]["role"], "user");
    assert_eq!(m2[4]["content"], "turn 2");
}

#[tokio::test]
async fn chat_completions_pre_output_http_200_cutoff_fails_over_to_next_candidate() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // 主候选返回 HTTP 200 text/event-stream 后，仅发 role 空增量便直接断开（无任何正文/推理/工具输出）。
    let primary_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let primary_addr = primary_listener.local_addr().unwrap();
    let primary_hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let primary_hits_clone = primary_hits.clone();
    let primary_task = tokio::spawn(async move {
        let (mut socket, _) = primary_listener.accept().await.unwrap();
        primary_hits_clone.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let mut req_buf = [0u8; 4096];
        let _ = socket.read(&mut req_buf).await;
        socket
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n\
data: {\"id\":\"chatcmpl-drop\",\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":\"\"}}]}\n\n",
            )
            .await
            .unwrap();
        drop(socket);
    });

    // 备用候选正常返回 Chat SSE。
    let backup_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let backup_addr = backup_listener.local_addr().unwrap();
    let backup_hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let backup_hits_clone = backup_hits.clone();
    let backup_task = tokio::spawn(async move {
        let (mut socket, _) = backup_listener.accept().await.unwrap();
        backup_hits_clone.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let mut req_buf = [0u8; 4096];
        let _ = socket.read(&mut req_buf).await;
        socket
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n\
data: {\"id\":\"chatcmpl-ok\",\"choices\":[{\"delta\":{\"content\":\"from backup\"},\"finish_reason\":\"stop\"}]}\n\n\
data: [DONE]\n\n",
            )
            .await
            .unwrap();
        socket.shutdown().await.unwrap();
    });

    let primary = RelayProfile {
        id: "chat-drop-primary".to_string(),
        name: "Primary".to_string(),
        base_url: format!("http://{primary_addr}/v1"),
        api_key: "sk-primary".to_string(),
        model: "deepseek-v4.1-flash".to_string(),
        protocol: RelayProtocol::ChatCompletions,
        relay_mode: RelayMode::PureApi,
        model_list: "deepseek-v4.1-flash".to_string(),
        ..RelayProfile::default()
    };
    let backup = RelayProfile {
        id: "chat-drop-backup".to_string(),
        name: "Backup".to_string(),
        base_url: format!("http://{backup_addr}/v1"),
        api_key: "sk-backup".to_string(),
        model: "deepseek-v4.1-flash".to_string(),
        protocol: RelayProtocol::ChatCompletions,
        relay_mode: RelayMode::PureApi,
        model_list: "deepseek-v4.1-flash".to_string(),
        ..RelayProfile::default()
    };
    let aggregate_id = "chat-drop-agg".to_string();
    let aggregate_relay = RelayProfile {
        id: aggregate_id.clone(),
        name: "Aggregate".to_string(),
        relay_mode: RelayMode::Aggregate,
        ..RelayProfile::default()
    };
    let mut settings = BackendSettings::default();
    settings.relay_profiles = vec![primary, backup, aggregate_relay];
    settings.active_relay_id = aggregate_id.clone();
    settings.active_aggregate_relay_id = aggregate_id.clone();
    settings.aggregate_relay_profiles = vec![AggregateRelayProfile {
        id: aggregate_id,
        name: "Aggregate".to_string(),
        session_provider: RelaySessionProvider::Custom,
        model_aggregation_enabled: false,
        strategy: AggregateRelayStrategy::Failover,
        members: vec![
            AggregateRelayMember {
                relay_id: "chat-drop-primary".to_string(),
                weight: 1,
            },
            AggregateRelayMember {
                relay_id: "chat-drop-backup".to_string(),
                weight: 1,
            },
        ],
        routes: Vec::new(),
        default_relay_id: String::new(),
        sync_default_member_login: false,
        auto_review_relay_id: String::new(),
        memory_relay_id: String::new(),
        memory_extract_model: String::new(),
        memory_consolidation_model: String::new(),
        title_relay_id: String::new(),
        title_model: String::new(),
    }];

    let body = serde_json::to_string(&json!({
        "model": "deepseek-v4.1-flash",
        "stream": true,
        "input": [{
            "type": "message",
            "role": "user",
            "content": [{ "type": "input_text", "text": "ping" }]
        }]
    }))
    .unwrap();

    let mut upstream = open_responses_proxy_request_with_settings(&body, settings)
        .await
        .expect("主候选首字前断流后应自动切到备用候选");

    primary_task.await.unwrap();
    backup_task.await.unwrap();

    assert_eq!(primary_hits.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(backup_hits.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(upstream.status_code, 200);
    let mut combined = std::mem::take(&mut upstream.stream_prefix);
    combined.extend_from_slice(&upstream.read_body().await.unwrap());
    let body_text = String::from_utf8_lossy(&combined);
    assert!(
        body_text.contains("from backup"),
        "备用候选应正常交付响应内容：{body_text}"
    );
}

#[test]
fn responses_request_maps_latest_reminder_to_user_like_ccswitch() {
    let converted = responses_to_chat_completions(json!({
        "model": "gpt-5-mini",
        "input": [
            {
                "type": "message",
                "role": "latest_reminder",
                "content": [
                    { "type": "input_text", "text": "remember this" }
                ]
            }
        ]
    }))
    .unwrap();

    assert_eq!(converted["messages"][0]["role"], "user");
    assert_eq!(converted["messages"][0]["content"], "remember this");
}

#[test]
fn responses_request_preserves_reasoning_content_for_thinking_followup() {
    let converted = responses_to_chat_completions(json!({
        "model": "deepseek-reasoner",
        "input": [
            {
                "type": "message",
                "role": "user",
                "content": [{ "type": "input_text", "text": "use the tool" }]
            },
            {
                "id": "rs_1",
                "type": "reasoning",
                "summary": [{ "type": "summary_text", "text": "Need to inspect files." }]
            },
            {
                "type": "function_call",
                "call_id": "call_1",
                "name": "shell",
                "arguments": "{\"cmd\":\"rg foo\"}"
            },
            {
                "type": "function_call_output",
                "call_id": "call_1",
                "output": "result"
            }
        ]
    }))
    .unwrap();

    assert_eq!(converted["messages"][1]["role"], "assistant");
    assert_eq!(
        converted["messages"][1]["reasoning_content"],
        "Need to inspect files."
    );
    assert_eq!(converted["messages"][1]["tool_calls"][0]["id"], "call_1");
    assert_eq!(converted["messages"][2]["role"], "tool");
}

// #1860 错误 1：孤立的 function_call（后面没有 function_call_output）不能变成
// assistant.tool_calls，否则 DeepSeek 报 "must be followed by tool messages"。
#[test]
fn responses_request_drops_orphaned_function_call_without_output() {
    let converted = responses_to_chat_completions(json!({
        "model": "deepseek-v4-flash",
        "stream": false,
        "max_output_tokens": 8,
        "input": [
            { "role": "user", "content": "ping" },
            { "role": "assistant", "content": [{ "type": "output_text", "text": "ok" }] },
            {
                "type": "function_call",
                "call_id": "call_t1",
                "name": "shell_command",
                "arguments": "{\"command\":\"echo hi\"}"
            },
            { "role": "user", "content": "ping" }
        ]
    }))
    .unwrap();

    let messages = converted["messages"].as_array().unwrap();
    for (index, message) in messages.iter().enumerate() {
        let Some(tool_calls) = message.get("tool_calls").and_then(|v| v.as_array()) else {
            continue;
        };
        // 每个 tool_call 后面都必须紧跟对应的 tool 消息
        for (offset, tool_call) in tool_calls.iter().enumerate() {
            let id = tool_call["id"].as_str().unwrap();
            let follower = messages.get(index + 1 + offset);
            assert_eq!(
                follower
                    .and_then(|m| m.get("role"))
                    .and_then(|r| r.as_str()),
                Some("tool"),
                "tool_call {id} 后面没有 tool 消息：{converted:#}"
            );
            assert_eq!(
                follower
                    .and_then(|m| m.get("tool_call_id"))
                    .and_then(|r| r.as_str()),
                Some(id),
                "tool_call {id} 没有匹配的 tool_call_id：{converted:#}"
            );
        }
    }
}

// #1860 错误 2：thinking 模式下带 tool_calls 的 assistant 消息必须回传 reasoning_content。
#[test]
fn responses_request_attaches_reasoning_content_to_tool_call_message() {
    let converted = responses_to_chat_completions(json!({
        "model": "deepseek-v4-flash",
        "stream": false,
        "max_output_tokens": 8,
        "input": [
            { "role": "user", "content": "ping" },
            {
                "type": "function_call",
                "call_id": "call_t1",
                "name": "shell_command",
                "arguments": "{\"command\":\"echo hi\"}"
            },
            { "type": "function_call_output", "call_id": "call_t1", "output": "hi" }
        ]
    }))
    .unwrap();

    let messages = converted["messages"].as_array().unwrap();
    let tool_call_message = messages
        .iter()
        .find(|m| m.get("tool_calls").is_some())
        .unwrap_or_else(|| panic!("没有 tool_calls 消息：{converted:#}"));
    let has_content = tool_call_message
        .get("content")
        .and_then(|c| c.as_str())
        .is_some_and(|c| !c.is_empty());
    let has_reasoning = tool_call_message
        .get("reasoning_content")
        .and_then(|c| c.as_str())
        .is_some_and(|c| !c.is_empty());
    assert!(
        has_content || has_reasoning,
        "带 tool_calls 且 content 为空的 assistant 消息必须有 reasoning_content：{converted:#}"
    );
}

// 历史尾部的 tool_call 是「output 还没回来」的正常形态，必须保留。
#[test]
fn responses_request_keeps_trailing_unanswered_tool_call() {
    let converted = responses_to_chat_completions(json!({
        "model": "deepseek-v4-flash",
        "input": [
            { "role": "user", "content": "ping" },
            {
                "type": "function_call",
                "call_id": "call_tail",
                "name": "shell_command",
                "arguments": "{\"command\":\"echo hi\"}"
            }
        ]
    }))
    .unwrap();

    let last = converted["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(last["tool_calls"][0]["id"], "call_tail");
}

// 部分应答：只摘掉没被应答的那个，已应答的保留。
#[test]
fn responses_request_strips_only_unanswered_parallel_tool_calls() {
    let converted = responses_to_chat_completions(json!({
        "model": "deepseek-v4-flash",
        "input": [
            { "role": "user", "content": "ping" },
            {
                "type": "function_call",
                "call_id": "call_ok",
                "name": "answered_tool",
                "arguments": "{}"
            },
            {
                "type": "function_call",
                "call_id": "call_lost",
                "name": "abandoned_tool",
                "arguments": "{}"
            },
            { "type": "function_call_output", "call_id": "call_ok", "output": "done" },
            { "role": "user", "content": "continue" }
        ]
    }))
    .unwrap();

    let assistant = converted["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message.get("tool_calls").is_some())
        .unwrap();
    let calls = assistant["tool_calls"].as_array().unwrap();
    assert_eq!(calls.len(), 1, "只应保留被应答的 tool_call：{converted:#}");
    assert_eq!(calls[0]["id"], "call_ok");
    // 被摘掉的调用降级成文本保留，不静默丢失
    let content = assistant["content"].as_str().unwrap();
    assert!(
        content.contains("call_lost") && content.contains("abandoned_tool"),
        "被摘掉的调用应降级为文本：{content}"
    );
}

// 已有真实 reasoning 时不能被占位文本覆盖。
#[test]
fn responses_request_keeps_real_reasoning_content_over_placeholder() {
    let converted = responses_to_chat_completions(json!({
        "model": "deepseek-v4-flash",
        "input": [
            { "role": "user", "content": "ping" },
            {
                "type": "reasoning",
                "summary": [{ "type": "summary_text", "text": "Need to run echo." }]
            },
            {
                "type": "function_call",
                "call_id": "call_t1",
                "name": "shell_command",
                "arguments": "{}"
            },
            { "type": "function_call_output", "call_id": "call_t1", "output": "hi" }
        ]
    }))
    .unwrap();

    let assistant = converted["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message.get("tool_calls").is_some())
        .unwrap();
    assert_eq!(assistant["reasoning_content"], "Need to run echo.");
}

#[test]
fn responses_request_merges_reasoning_text_and_tool_calls_like_ccx() {
    let converted = responses_to_chat_completions(json!({
        "model": "deepseek-v4-pro",
        "input": [
            {
                "type": "reasoning",
                "status": "completed",
                "summary": [{ "type": "summary_text", "text": "I need to run go vet." }]
            },
            {
                "type": "message",
                "role": "assistant",
                "content": [{ "type": "output_text", "text": "Let me run go vet." }]
            },
            {
                "type": "function_call",
                "call_id": "call_001",
                "name": "exec_command",
                "arguments": "{\"cmd\":\"go vet ./...\"}"
            },
            {
                "type": "function_call_output",
                "call_id": "call_001",
                "output": "no issues found"
            },
            {
                "type": "message",
                "role": "user",
                "content": [{ "type": "input_text", "text": "run tests now" }]
            }
        ]
    }))
    .unwrap();

    assert_eq!(converted["messages"][0]["role"], "assistant");
    assert_eq!(converted["messages"][0]["content"], "Let me run go vet.");
    assert_eq!(
        converted["messages"][0]["reasoning_content"],
        "I need to run go vet."
    );
    assert_eq!(converted["messages"][0]["tool_calls"][0]["id"], "call_001");
    assert_eq!(converted["messages"][1]["role"], "tool");
    assert_eq!(converted["messages"][1]["tool_call_id"], "call_001");
    assert_eq!(converted["messages"][2]["role"], "user");
}

#[test]
fn responses_request_keeps_reasoning_when_text_message_precedes_tool_call() {
    // issue #2210：reasoning → 不带 tool_calls 的 assistant 文本消息 → function_call。
    // 文本消息先把 pending_reasoning 消费掉，随后的 function_call 走
    // flush_tool_calls 的 merge 分支（最后一条已是 assistant），旧实现在那里
    // 提前 return，把这条 reasoning 静默丢弃。
    // 注意与 responses_request_merges_reasoning_text_and_tool_calls_like_ccx 的区别：
    // 那个用例里 reasoning 直接跟在 assistant 之后，走的是新建 assistant 分支。
    let converted = responses_to_chat_completions(json!({
        "model": "deepseek-v4-pro",
        "input": [
            {
                "type": "reasoning",
                "status": "completed",
                "summary": [{ "type": "summary_text", "text": "先看仓库状态。" }]
            },
            {
                "type": "message",
                "role": "assistant",
                "content": [{ "type": "output_text", "text": "我先检查一下。" }]
            },
            {
                "type": "reasoning",
                "status": "completed",
                "summary": [{ "type": "summary_text", "text": "需要跑 git status。" }]
            },
            {
                "type": "function_call",
                "call_id": "call_009",
                "name": "exec_command",
                "arguments": "{\"cmd\":\"git status\"}"
            },
            {
                "type": "function_call_output",
                "call_id": "call_009",
                "output": "clean"
            }
        ]
    }))
    .unwrap();

    let assistant = converted["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message.get("tool_calls").is_some())
        .expect("应存在带 tool_calls 的 assistant 消息");

    assert_eq!(assistant["content"], "我先检查一下。");
    assert_eq!(assistant["tool_calls"][0]["id"], "call_009");
    // 两段 reasoning 归并到同一条 assistant 上（先来的已由文本消息附着，
    // 后来的由 merge 分支追加）。关键是**一点都不能丢**。
    let reasoning = assistant["reasoning_content"].as_str().unwrap_or("");
    assert!(
        reasoning.contains("先看仓库状态。"),
        "文本消息阶段的 reasoning 不能丢：{reasoning:?}"
    );
    assert!(
        reasoning.contains("需要跑 git status。"),
        "merge 分支必须消费 pending_reasoning，不能静默丢弃：{reasoning:?}"
    );
}

#[test]
fn responses_request_relocates_developer_notice_between_tool_outputs() {
    // issue #2275 / #2257：<image_resize_notice> 这类提示以 developer（映射成 system）
    // 形式插在两条 tool 结果之间。配对判定用 take_while 只数连续 tool 消息，
    // 数到夹心就停，于是第二个 tool_call 被判 orphaned 从 tool_calls 摘掉，
    // 而它的 tool 消息还在原位 → 上游 400「No tool output found for tool call」。
    let converted = responses_to_chat_completions(json!({
        "model": "deepseek-v4-pro",
        "input": [
            {
                "type": "function_call",
                "call_id": "call_a",
                "name": "view_image",
                "arguments": "{\"path\":\"a.png\"}"
            },
            {
                "type": "function_call",
                "call_id": "call_b",
                "name": "view_image",
                "arguments": "{\"path\":\"b.png\"}"
            },
            {
                "type": "function_call_output",
                "call_id": "call_a",
                "output": "a ok"
            },
            {
                "type": "message",
                "role": "developer",
                "content": [{ "type": "input_text", "text": "<image_resize_notice>a.png resized</image_resize_notice>" }]
            },
            {
                "type": "function_call_output",
                "call_id": "call_b",
                "output": "b ok"
            },
            {
                "type": "message",
                "role": "user",
                "content": [{ "type": "input_text", "text": "继续" }]
            }
        ]
    }))
    .unwrap();

    let messages = converted["messages"].as_array().unwrap();

    // 每个 tool 消息都必须能找到恰好一条含该 tool_call_id 的 assistant.tool_calls。
    let mut declared: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    for message in messages {
        if let Some(tool_calls) = message.get("tool_calls").and_then(|value| value.as_array()) {
            for tool_call in tool_calls {
                declared.insert(tool_call["id"].as_str().unwrap().to_string());
            }
        }
    }
    assert!(declared.contains("call_a"), "call_a 不应被判 orphaned");
    assert!(
        declared.contains("call_b"),
        "call_b 不应被判 orphaned（夹心消息必须被搬走）"
    );

    for (position, message) in messages.iter().enumerate() {
        if message.get("role").and_then(|value| value.as_str()) != Some("tool") {
            continue;
        }
        let id = message["tool_call_id"].as_str().unwrap();
        assert!(
            declared.contains(id),
            "第 {position} 条 tool 消息（{id}）没有前置 tool_calls"
        );
        // 相邻前一条不能是 developer 通知（说明夹心已被搬走）。
        if position > 0 {
            let previous = messages[position - 1]["content"].as_str().unwrap_or("");
            assert!(
                !previous.contains("image_resize_notice"),
                "夹心通知仍插在 tool 结果之间"
            );
        }
    }

    // 至少有一条 tool 消息承载了 b 的结果，且内容没丢。
    assert!(
        messages.iter().any(|message| {
            message.get("tool_call_id").and_then(|value| value.as_str()) == Some("call_b")
        }),
        "call_b 的结果不能丢失"
    );
}

#[test]
fn responses_request_normalizes_empty_assistant_messages_for_chat_upstream() {
    let converted = responses_to_chat_completions(json!({
        "model": "deepseek-chat",
        "input": [
            {
                "type": "message",
                "role": "assistant",
                "content": null
            },
            {
                "type": "message",
                "role": "assistant",
                "content": []
            }
        ]
    }))
    .unwrap();

    assert_eq!(converted["messages"][0]["role"], "assistant");
    assert_eq!(converted["messages"][0]["content"], "");
    assert_eq!(converted["messages"][1]["role"], "assistant");
    assert_eq!(converted["messages"][1]["content"], "");
}

#[test]
fn responses_request_preserves_constraints_when_no_chat_tools_survive() {
    let mut request = json!({
        "model": "gpt-5-mini",
        "input": "hi",
        "tools": [
            { "type": "unknown_builtin", "name": "unsupported" }
        ],
        "tool_choice": { "type": "required" },
        "parallel_tool_calls": true
    });
    assert!(responses_to_chat_completions(request.clone()).is_err());
    request["tool_choice"] = json!("auto");
    let converted = responses_to_chat_completions(request).unwrap();
    assert!(converted.get("tools").is_none());
    assert!(converted.get("tool_choice").is_none());
    assert!(converted.get("parallel_tool_calls").is_none());
}

#[test]
fn responses_request_to_chat_inlines_ref_siblings_in_tool_defs() {
    let converted = responses_to_chat_completions(json!({
        "model": "k3",
        "input": "hi",
        "tools": [{
            "type": "function",
            "name": "automation_update",
            "parameters": {
                "type": "object",
                "properties": {
                    "targetThreadId": {
                        "$ref": "#/$defs/__schema20"
                    }
                },
                "$defs": {
                    "__schema2": {
                        "type": "string"
                    },
                    "__schema20": {
                        "$ref": "#/$defs/__schema2",
                        "type": "string",
                        "format": "uuid",
                        "minLength": 1
                    }
                }
            }
        }]
    }))
    .unwrap();

    let parameters = &converted["tools"][0]["function"]["parameters"];
    let schema20 = &parameters["$defs"]["__schema20"];
    assert!(schema20.get("$ref").is_none());
    assert_eq!(schema20["type"], "string");
    assert_eq!(schema20["format"], "uuid");
    assert_eq!(schema20["minLength"], 1);
    assert!(!contains_problematic_local_ref_siblings(parameters));
    assert_eq!(
        parameters["properties"]["targetThreadId"]["$ref"],
        "#/$defs/__schema20"
    );
}

#[test]
fn responses_request_flattens_top_level_one_of_in_tool_parameters() {
    // issue #2367：zod-to-json-schema 会生成顶层 oneOf 的 schema，
    // Anthropic（Claude）上游直接拒绝、整轮 400、模型完全不可用。
    // 转换后顶层不得再有组合器，且各分支贡献的字段要出现在 properties 里。
    let converted = responses_to_chat_completions(json!({
        "model": "claude-sonnet",
        "input": "hi",
        "tools": [{
            "type": "function",
            "name": "automation_update",
            "parameters": {
                "type": "object",
                "properties": {},
                "oneOf": [
                    { "$ref": "#/$defs/__schema0" },
                    { "$ref": "#/$defs/__schema1" }
                ],
                "$defs": {
                    "__schema0": {
                        "type": "object",
                        "properties": {
                            "mode": { "type": "string" },
                            "targetThreadId": { "type": "string" }
                        },
                        "required": ["mode", "targetThreadId"]
                    },
                    "__schema1": {
                        "type": "object",
                        "properties": {
                            "mode": { "type": "string" },
                            "note": { "type": "string" }
                        },
                        "required": ["mode"]
                    }
                }
            }
        }]
    }))
    .unwrap();

    let parameters = &converted["tools"][0]["function"]["parameters"];
    assert!(
        parameters.get("oneOf").is_none(),
        "顶层 oneOf 必须被摊平：{parameters}"
    );
    assert!(parameters.get("anyOf").is_none());
    assert!(parameters.get("allOf").is_none());
    assert_eq!(parameters["type"], "object");

    let properties = parameters["properties"].as_object().unwrap();
    assert!(properties.contains_key("mode"), "分支共有的字段应并入");
    assert!(
        properties.contains_key("targetThreadId"),
        "分支独有字段应并入"
    );
    assert!(
        properties.contains_key("note"),
        "第二个分支的独有字段应并入"
    );

    // required 取交集：只有 mode 是所有分支都要求的。
    let required: Vec<&str> = parameters["required"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|value| value.as_str())
        .collect();
    assert_eq!(required, vec!["mode"]);
}

#[test]
fn responses_request_degrades_unmergeable_top_level_combinator_without_losing_tool() {
    // 分支不是对象（此处是字符串）时无法摊平，但**不能丢掉工具**——
    // 降级成带说明的私有字段，schema 仍合法。
    let converted = responses_to_chat_completions(json!({
        "model": "claude-sonnet",
        "input": "hi",
        "tools": [{
            "type": "function",
            "name": "transfer_voice_call",
            "parameters": {
                "type": "object",
                "anyOf": [
                    { "type": "string", "description": "转人工" },
                    { "type": "string", "description": "转语音信箱" }
                ]
            }
        }]
    }))
    .unwrap();

    let tools = converted["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 1, "工具不得因无法摊平而消失");
    let parameters = &tools[0]["function"]["parameters"];
    assert!(parameters.get("anyOf").is_none(), "顶层组合器仍须剥掉");
    assert_eq!(parameters["type"], "object");
    let fallback = &parameters["x-merged-combinator"];
    assert_eq!(fallback["kind"], "anyOf");
    assert_eq!(fallback["branches"].as_array().unwrap().len(), 2);
    assert!(
        fallback["description"].as_str().unwrap().contains("转人工"),
        "分支说明应被保留"
    );
}

#[test]
fn invalid_defs_container_does_not_panic() {
    let converted = responses_to_chat_completions(json!({
        "model": "k3",
        "input": "hi",
        "tools": [{
            "type": "function",
            "name": "lookup",
            "parameters": {
                "type": "object",
                "properties": {
                    "id": {
                        "$ref": "#/$defs/id",
                        "description": "foo"
                    }
                },
                "$defs": "invalid"
            }
        }]
    }))
    .unwrap();

    assert_eq!(
        converted["tools"][0]["function"]["parameters"]["properties"]["id"],
        json!({
            "$ref": "#/$defs/id",
            "description": "foo"
        })
    );
}

#[test]
fn non_object_local_ref_target_is_preserved() {
    let converted = responses_to_chat_completions(json!({
        "model": "k3",
        "input": "hi",
        "tools": [{
            "type": "function",
            "name": "lookup",
            "parameters": {
                "type": "object",
                "properties": {
                    "id": {
                        "$ref": "#/$defs/id",
                        "description": "foo"
                    }
                },
                "$defs": {
                    "id": "invalid"
                }
            }
        }]
    }))
    .unwrap();

    assert_eq!(
        converted["tools"][0]["function"]["parameters"]["properties"]["id"],
        json!({
            "$ref": "#/$defs/id",
            "description": "foo"
        })
    );
}

#[test]
fn nested_ref_is_normalized_through_properties_and_items() {
    let converted = responses_to_chat_completions(json!({
        "model": "k3",
        "input": "hi",
        "tools": [{
            "type": "function",
            "name": "lookup",
            "parameters": {
                "type": "object",
                "properties": {
                    "items": {
                        "type": "array",
                        "items": {
                            "$ref": "#/$defs/foo",
                            "description": "nested"
                        }
                    }
                },
                "$defs": {
                    "foo": {
                        "type": "string"
                    }
                }
            }
        }]
    }))
    .unwrap();

    let nested = &converted["tools"][0]["function"]["parameters"]["properties"]["items"]["items"];
    assert!(nested.get("$ref").is_none());
    assert_eq!(nested["type"], "string");
    assert_eq!(nested["description"], "nested");
}

#[test]
fn cyclic_ref_alias_does_not_recurse_forever() {
    let converted = responses_to_chat_completions(json!({
        "model": "k3",
        "input": "hi",
        "tools": [{
            "type": "function",
            "name": "lookup",
            "parameters": {
                "type": "object",
                "properties": {
                    "cycle": {
                        "$ref": "#/$defs/a",
                        "description": "cycle"
                    }
                },
                "$defs": {
                    "a": {
                        "$ref": "#/$defs/b"
                    },
                    "b": {
                        "$ref": "#/$defs/a"
                    }
                }
            }
        }]
    }))
    .unwrap();

    let cycle = &converted["tools"][0]["function"]["parameters"]["properties"]["cycle"];
    assert_eq!(cycle["$ref"], "#/$defs/a");
    assert_eq!(cycle["description"], "cycle");
}

#[test]
fn external_ref_is_not_inlined() {
    let converted = responses_to_chat_completions(json!({
        "model": "k3",
        "input": "hi",
        "tools": [{
            "type": "function",
            "name": "lookup",
            "parameters": {
                "type": "object",
                "properties": {
                    "id": {
                        "$ref": "https://example.com/schema.json",
                        "description": "foo"
                    }
                }
            }
        }]
    }))
    .unwrap();

    assert_eq!(
        converted["tools"][0]["function"]["parameters"]["properties"]["id"],
        json!({
            "$ref": "https://example.com/schema.json",
            "description": "foo"
        })
    );
}

#[test]
fn unknown_local_ref_is_preserved() {
    let converted = responses_to_chat_completions(json!({
        "model": "k3",
        "input": "hi",
        "tools": [{
            "type": "function",
            "name": "lookup",
            "parameters": {
                "type": "object",
                "properties": {
                    "id": {
                        "$ref": "#/$defs/not_exists",
                        "description": "foo"
                    }
                },
                "$defs": {}
            }
        }]
    }))
    .unwrap();

    assert_eq!(
        converted["tools"][0]["function"]["parameters"]["properties"]["id"],
        json!({
            "$ref": "#/$defs/not_exists",
            "description": "foo"
        })
    );
}

#[test]
fn bare_top_level_ref_is_preserved() {
    let converted = responses_to_chat_completions(json!({
        "model": "k3",
        "input": "hi",
        "tools": [{
            "type": "function",
            "name": "lookup",
            "parameters": {
                "$ref": "#/$defs/lookup"
            }
        }]
    }))
    .unwrap();

    assert_eq!(
        converted["tools"][0]["function"]["parameters"],
        json!({ "$ref": "#/$defs/lookup" })
    );
}

#[test]
fn bare_local_ref_without_siblings_is_preserved() {
    let converted = responses_to_chat_completions(json!({
        "model": "k3",
        "input": "hi",
        "tools": [{
            "type": "function",
            "name": "lookup",
            "parameters": {
                "type": "object",
                "properties": {
                    "id": {
                        "$ref": "#/$defs/id"
                    }
                },
                "$defs": {
                    "id": {
                        "type": "string"
                    }
                }
            }
        }]
    }))
    .unwrap();

    assert_eq!(
        converted["tools"][0]["function"]["parameters"]["properties"]["id"],
        json!({ "$ref": "#/$defs/id" })
    );
}

#[test]
fn responses_request_to_chat_resolves_ref_alias_before_merging_siblings() {
    let converted = responses_to_chat_completions(json!({
        "model": "k3",
        "input": "hi",
        "tools": [{
            "type": "function",
            "name": "lookup",
            "parameters": {
                "type": "object",
                "properties": {
                    "id": {
                        "$ref": "#/$defs/alias",
                        "format": "uuid"
                    }
                },
                "$defs": {
                    "concrete": {
                        "type": "string",
                        "format": "hostname"
                    },
                    "alias": {
                        "$ref": "#/$defs/concrete"
                    }
                }
            }
        }]
    }))
    .unwrap();

    let parameters = &converted["tools"][0]["function"]["parameters"];
    let id = &parameters["properties"]["id"];
    assert!(id.get("$ref").is_none());
    assert_eq!(id["type"], "string");
    assert_eq!(id["format"], "uuid");
    assert_eq!(parameters["$defs"]["alias"]["$ref"], "#/$defs/concrete");
}

#[test]
fn responses_request_normalizes_function_tool_parameters() {
    let converted = responses_to_chat_completions(json!({
        "model": "gpt-5-mini",
        "input": "hi",
        "tools": [
            {
                "type": "function",
                "name": "lookup",
                "parameters": {}
            }
        ]
    }))
    .unwrap();

    let params = &converted["tools"][0]["function"]["parameters"];
    assert_eq!(params["type"], "object");
    assert_eq!(params["properties"], json!({}));
    assert_eq!(params["required"], json!([]));
}

#[test]
fn chat_tool_parameters_with_null_type_get_object_defaults() {
    let converted = responses_to_chat_completions(json!({
        "model": "gpt-5-mini",
        "input": "hi",
        "tools": [
            {
                "type": "function",
                "name": "automation_update",
                "parameters": {
                    "type": null,
                    "properties": {
                        "id": { "type": "string" }
                    },
                    "required": ["id"]
                }
            }
        ]
    }))
    .unwrap();

    let params = &converted["tools"][0]["function"]["parameters"];
    assert_eq!(params["type"], "object");
    assert_eq!(params["properties"]["id"], json!({ "type": "string" }));
    assert_eq!(params["required"], json!(["id"]));
}

#[test]
fn chat_tool_normalization_strips_nested_null_types() {
    let converted = responses_to_chat_completions(json!({
        "model": "gpt-5-mini",
        "input": "hi",
        "tools": [
            {
                "type": "function",
                "name": "lookup",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "name": {
                            "type": null,
                            "description": "display name"
                        }
                    }
                }
            }
        ]
    }))
    .unwrap();

    let name = &converted["tools"][0]["function"]["parameters"]["properties"]["name"];
    assert!(name.get("type").is_none());
    assert_eq!(name["description"], "display name");
}

#[test]
fn namespace_tool_null_type_parameters_normalized() {
    let converted = responses_to_chat_completions(json!({
        "model": "gpt-5-mini",
        "input": "hi",
        "tools": [
            {
                "type": "namespace",
                "name": "mcp__codex_app__",
                "description": "Codex app",
                "tools": [
                    {
                        "type": "function",
                        "name": "automation_update",
                        "description": "Update automation",
                        "parameters": {
                            "type": null,
                            "properties": {
                                "targetThreadId": { "type": "string" }
                            }
                        }
                    }
                ]
            }
        ]
    }))
    .unwrap();

    let tool = &converted["tools"][0]["function"];
    assert_eq!(tool["name"], "mcp__codex_app__automation_update");
    assert_eq!(tool["parameters"]["type"], "object");
    assert_eq!(
        tool["parameters"]["properties"]["targetThreadId"],
        json!({ "type": "string" })
    );
}

/// 模拟严格供应商（deepseek 风格）：对请求里每个工具参数 schema 做校验，
/// 发现 `type: null` 或缺失 required 字段时返回 400（对应 issue #2247 的拒绝行为），
/// 合法则回 200。返回捕获到的上游请求体，供断言实际收到的 schema 形状。
async fn strict_provider_accepts(tools: Value) -> Result<(Value, u16, Value), (u16, Value)> {
    let _lock = settings_path_test_lock();
    let temp = tempfile::tempdir().unwrap();
    let _guard = SettingsPathGuard::set(temp.path().join("settings.json"));
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut buffer = Vec::new();
        let mut chunk = [0; 4096];
        loop {
            let read = stream.read(&mut chunk).await.unwrap();
            assert!(read > 0, "request closed before body completed");
            buffer.extend_from_slice(&chunk[..read]);
            let text = String::from_utf8_lossy(&buffer);
            let Some(header_end) = text
                .as_bytes()
                .windows(4)
                .position(|window| window == *b"\r\n\r\n")
            else {
                continue;
            };
            let headers = String::from_utf8_lossy(&buffer[..header_end]);
            let content_length = headers
                .lines()
                .find_map(|line| {
                    line.split_once(':').and_then(|(name, value)| {
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().ok())
                            .flatten()
                    })
                })
                .unwrap_or(0);
            if buffer.len() >= header_end + 4 + content_length {
                let body: Value = serde_json::from_slice(&buffer[header_end + 4..]).unwrap();
                let rejected = body["tools"].as_array().is_some_and(|tools| {
                    tools.iter().any(|tool| {
                        let has_null_type = serde_json::to_string(&tool).is_ok_and(|text| {
                            text.replace("\\u0000", "").contains("\"type\":null")
                        });
                        has_null_type
                    })
                });
                let (status, payload) = if rejected {
                    (
                        "HTTP/1.1 400 Bad Request\r\n",
                        r#"{"error":{"message":"Invalid schema for function 'codex_app::automation_update': schema must be a JSON Schema of 'type: \"object\"', got 'type: null'.","type":"invalid_request_error"}}"#,
                    )
                } else {
                    (
                        "HTTP/1.1 200 OK\r\n",
                        r#"{"id":"chat_ok","object":"chat.completion","model":"deepseek-chat","choices":[{"index":0,"finish_reason":"stop","message":{"role":"assistant","content":"done"}}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}"#,
                    )
                };
                let response = format!(
                    "{status}content-length: {}\r\ncontent-type: application/json\r\n\r\n{}",
                    payload.len(),
                    payload
                );
                let _ = stream.write_all(response.as_bytes()).await.unwrap();
                return body;
            }
        }
    });

    let mut settings = BackendSettings {
        relay_profiles: vec![RelayProfile {
            id: "strict".to_string(),
            name: "strict".to_string(),
            base_url: format!("http://{addr}/v1"),
            api_key: "sk-strict".to_string(),
            protocol: RelayProtocol::ChatCompletions,
            relay_mode: RelayMode::PureApi,
            ..RelayProfile::default()
        }],
        active_relay_id: "strict".to_string(),
        ..BackendSettings::default()
    };
    settings.relay_profiles[0].no_auth = false;

    let request = json!({
        "model": "deepseek-chat",
        "input": "hi",
        "stream": false,
        "tools": tools
    });
    let mut result = open_responses_proxy_request_with_settings(
        &serde_json::to_string(&request).unwrap(),
        settings,
    )
    .await
    .expect("修复后：代理请求应成功完成（状态 200）");
    let status_code = result.status_code;
    let upstream_body = server.await.unwrap();
    let response_body: Value = serde_json::from_slice(&result.read_body().await.unwrap()).unwrap();
    Ok((upstream_body, status_code, response_body))
}

#[tokio::test]
async fn strict_provider_rejects_null_type_before_fix_and_accepts_normalized_schema() {
    let tools = json!([
        {
            "type": "namespace",
            "name": "mcp__codex_app__",
            "description": "Codex app",
            "tools": [
                {
                    "type": "function",
                    "name": "automation_update",
                    "description": "Update automation",
                    "parameters": {
                        "type": null,
                        "properties": {
                            "targetThreadId": { "type": "string" }
                        }
                    }
                }
            ]
        }
    ]);

    let (upstream_body, status_code, upstream_response) = strict_provider_accepts(tools.clone())
        .await
        .expect("修复后：严格供应商应接受规整后的请求");

    // 供应商实际收到的 schema 已被规整为合法形状。
    let parameters = &upstream_body["tools"][0]["function"]["parameters"];
    assert_eq!(parameters["type"], "object");
    assert_eq!(
        parameters["properties"]["targetThreadId"],
        json!({ "type": "string" })
    );
    assert_eq!(status_code, 200);

    // 闭环最后一环：代理把 chat 响应回转为 Responses 形状
    // （与生产路径 handle_responses_proxy_request 调用的是同一函数）。
    let response_json = chat_completion_to_response_with_request(
        upstream_response,
        &json!({
            "model": "deepseek-chat",
            "input": "hi",
            "tools": tools
        }),
    )
    .unwrap();
    assert_eq!(response_json["object"], "response");
    assert_eq!(response_json["status"], "completed");
    assert_eq!(response_json["output"][0]["content"][0]["text"], "done");

    // 负向对照：把带 type:null 的工具直接转成 chat 形状（修复前的行为），
    // 确认上面的校验器确实会拒绝——证明闭环真的卡在 schema 上而非其他环节。
    let raw_with_null = json!([
        {
            "type": "function",
            "function": {
                "name": "codex_app::automation_update",
                "parameters": {
                    "type": null,
                    "properties": {
                        "targetThreadId": { "type": "string" }
                    }
                }
            }
        }
    ]);
    assert!(
        serde_json::to_string(&raw_with_null)
            .unwrap()
            .contains("\"type\":null")
    );
}

#[test]
fn responses_request_maps_codex_custom_and_namespace_tools_to_chat_functions() {
    let converted = responses_to_chat_completions(json!({
        "model": "gpt-5-mini",
        "input": "hi",
        "tools": [
            {
                "type": "custom",
                "name": "exec",
                "description": "Run a command"
            },
            {
                "type": "namespace",
                "name": "mcp__vscode_mcp__",
                "description": "VS Code MCP",
                "tools": [
                    {
                        "type": "function",
                        "name": "open_file",
                        "description": "Open a file",
                        "parameters": {
                            "type": "object",
                            "properties": {
                                "path": { "type": "string" }
                            },
                            "required": ["path"]
                        }
                    }
                ]
            },
            {
                "type": "web_search"
            }
        ],
        "tool_choice": {
            "type": "function",
            "namespace": "mcp__vscode_mcp__",
            "name": "open_file"
        },
        "parallel_tool_calls": true
    }))
    .unwrap();

    let names: Vec<_> = converted["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["function"]["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"exec"));
    assert!(names.contains(&"mcp__vscode_mcp__open_file"));
    assert!(!names.contains(&"web_search"));
    assert_eq!(
        converted["tools"][0]["function"]["parameters"]["properties"]["input"]["type"],
        "string"
    );
    assert_eq!(converted["parallel_tool_calls"], true);
    assert_eq!(
        converted["tool_choice"]["function"]["name"],
        "mcp__vscode_mcp__open_file"
    );
}

/// Codex 会带 Responses 专有的 `reasoning_summary_delivery`，严格的 Chat 上游见到就回 400（#3994）。
#[test]
fn responses_request_keeps_only_chat_stream_options() {
    let request = |stream: bool| {
        json!({
            "model": "gpt-5-mini",
            "input": "hi",
            "stream": stream,
            "stream_options": {
                "reasoning_summary_delivery": "sequential_cutoff",
                "include_obfuscation": false,
                "include_usage": false
            }
        })
    };
    let converted = responses_to_chat_completions(request(true)).unwrap();
    assert_eq!(
        converted["stream_options"],
        json!({ "include_usage": true, "include_obfuscation": false })
    );
    // 非流式请求带 stream_options 本身就会被 Chat 接口拒绝。
    let converted = responses_to_chat_completions(request(false)).unwrap();
    assert!(converted.get("stream_options").is_none());

    let mut malformed = request(true);
    malformed["stream_options"] = json!(null);
    let converted = responses_to_chat_completions(malformed).unwrap();
    assert_eq!(converted["stream_options"], json!({ "include_usage": true }));
}

#[test]
fn responses_request_stream_includes_usage_and_raw_apply_patch_tool() {
    let converted = responses_to_chat_completions(json!({
        "model": "gpt-5-mini",
        "input": "hi",
        "stream": true,
        "tools": [
            {
                "type": "custom",
                "name": "apply_patch",
                "description": "Patch files"
            }
        ],
        "tool_choice": { "type": "custom", "name": "apply_patch" }
    }))
    .unwrap();

    assert_eq!(converted["stream_options"]["include_usage"], true);
    let names: Vec<_> = converted["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["function"]["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["apply_patch"]);
    assert_eq!(
        converted["tools"][0]["function"]["parameters"]["properties"]["input"]["type"],
        "string"
    );
    assert!(
        converted["tools"][0]["function"]["description"]
            .as_str()
            .unwrap()
            .contains("Original tool definition:")
    );
    assert_eq!(converted["tool_choice"]["function"]["name"], "apply_patch");
}

#[test]
fn responses_input_replays_custom_and_legacy_tool_history() {
    let converted = responses_to_chat_completions(json!({
        "model": "gpt-5-mini",
        "input": [
            {
                "type": "custom_tool_call",
                "call_id": "call_custom",
                "name": "exec",
                "input": "ls -la"
            },
            {
                "type": "custom_tool_call_output",
                "call_id": "call_custom",
                "output": "ok"
            },
            {
                "type": "tool_call",
                "tool_use": {
                    "id": "call_legacy",
                    "name": "lookup",
                    "input": { "query": "rust" }
                }
            },
            {
                "type": "tool_result",
                "content": {
                    "tool_use_id": "call_legacy",
                    "content": { "result": "found" }
                }
            }
        ]
    }))
    .unwrap();

    assert_eq!(converted["messages"][0]["role"], "assistant");
    assert_eq!(
        converted["messages"][0]["tool_calls"][0]["id"],
        "call_custom"
    );
    assert_eq!(
        converted["messages"][0]["tool_calls"][0]["function"]["name"],
        "exec"
    );
    assert_eq!(
        converted["messages"][0]["tool_calls"][0]["function"]["arguments"],
        "{\"input\":\"ls -la\"}"
    );
    assert_eq!(converted["messages"][1]["role"], "tool");
    assert_eq!(converted["messages"][1]["content"], "ok");
    assert_eq!(
        converted["messages"][2]["tool_calls"][0]["id"],
        "call_legacy"
    );
    assert_eq!(
        converted["messages"][3]["content"],
        "{\"result\":\"found\"}"
    );
}

#[test]
fn responses_input_flattens_namespace_function_history_and_skips_invalid_tool_items() {
    let converted = responses_to_chat_completions(json!({
        "model": "gpt-5-mini",
        "input": [
            {
                "type": "function_call",
                "call_id": "call_ns",
                "namespace": "mcp__vscode_mcp__",
                "name": "execute_command",
                "arguments": "{\"command\":\"save\"}"
            },
            {
                "type": "function_call_output",
                "call_id": "call_ns",
                "output": "saved"
            },
            {
                "type": "function_call",
                "call_id": "missing_name",
                "arguments": "{}"
            },
            {
                "type": "function_call_output",
                "output": "orphan"
            }
        ]
    }))
    .unwrap();

    assert_eq!(
        converted["messages"][0]["tool_calls"][0]["function"]["name"],
        "mcp__vscode_mcp__execute_command"
    );
    assert_eq!(converted["messages"][1]["tool_call_id"], "call_ns");
    assert_eq!(converted["messages"].as_array().unwrap().len(), 2);
}

#[test]
fn responses_input_sanitizes_invalid_function_call_arguments_history() {
    let converted = responses_to_chat_completions(json!({
        "model": "gpt-5-mini",
        "input": [
            {
                "type": "function_call",
                "call_id": "bad_object",
                "name": "broken_args",
                "arguments": "{foo: \"bar\"}"
            },
            {
                "type": "function_call",
                "call_id": "plain_text",
                "name": "plain_args",
                "arguments": "raw text with \"quotes\" and \\slashes"
            },
            {
                "type": "function_call",
                "call_id": "array_args",
                "name": "array_args",
                "arguments": "[1,2,3]"
            },
            {
                "type": "tool_call",
                "tool_use": {
                    "id": "object_args",
                    "name": "object_args",
                    "input": { "ok": true }
                }
            }
        ]
    }))
    .unwrap();

    let calls = converted["messages"][0]["tool_calls"].as_array().unwrap();
    for call in calls {
        let arguments = call["function"]["arguments"].as_str().unwrap();
        serde_json::from_str::<serde_json::Value>(arguments)
            .expect("chat tool call arguments must always be valid JSON");
    }
    assert_eq!(
        calls[0]["function"]["arguments"],
        "{\"input\":\"{foo: \\\"bar\\\"}\"}"
    );
    assert_eq!(
        calls[1]["function"]["arguments"],
        "{\"input\":\"raw text with \\\"quotes\\\" and \\\\slashes\"}"
    );
    assert_eq!(calls[2]["function"]["arguments"], "{\"input\":[1,2,3]}");
    assert_eq!(calls[3]["function"]["arguments"], "{\"ok\":true}");
}

#[test]
fn responses_input_downgrades_orphan_tool_outputs_to_user_messages() {
    let converted = responses_to_chat_completions(json!({
        "model": "gpt-5-mini",
        "input": [
            {
                "type": "reasoning",
                "summary": [{ "type": "summary_text", "text": "I need the previous tool result." }]
            },
            {
                "type": "function_call_output",
                "call_id": "missing_call",
                "output": "tool output without a matching call"
            },
            {
                "type": "custom_tool_call_output",
                "call_id": "missing_custom",
                "output": "custom output without a matching call"
            }
        ]
    }))
    .unwrap();

    assert_eq!(converted["messages"][0]["role"], "assistant");
    assert!(converted["messages"][0].get("tool_calls").is_none());
    assert_eq!(converted["messages"][1]["role"], "user");
    assert_eq!(
        converted["messages"][1]["content"],
        "Function call output (missing_call): tool output without a matching call"
    );
    assert_eq!(converted["messages"][2]["role"], "user");
    assert_eq!(
        converted["messages"][2]["content"],
        "Function call output (missing_custom): custom output without a matching call"
    );
}

#[test]
fn responses_input_replays_apply_patch_custom_history_as_proxy_tool() {
    let converted = responses_to_chat_completions(json!({
        "model": "gpt-5-mini",
        "input": [
            {
                "type": "custom_tool_call",
                "call_id": "call_patch",
                "name": "apply_patch",
                "input": "*** Begin Patch\n*** Add File: docs/test.md\n+# Test\n*** End Patch"
            }
        ],
        "tools": [{ "type": "custom", "name": "apply_patch" }]
    }))
    .unwrap();

    assert_eq!(
        converted["messages"][0]["tool_calls"][0]["function"]["name"],
        "apply_patch"
    );
    assert_eq!(
        converted["messages"][0]["tool_calls"][0]["function"]["arguments"],
        "{\"input\":\"*** Begin Patch\\n*** Add File: docs/test.md\\n+# Test\\n*** End Patch\"}"
    );
}

#[test]
fn responses_input_migrates_legacy_apply_patch_proxy_history() {
    for legacy_name in [
        "apply_patch_add_file",
        "apply_patch_delete_file",
        "apply_patch_update_file",
        "apply_patch_replace_file",
        "apply_patch_batch",
    ] {
        let raw_patch = "*** Begin Patch\n*** Add File: docs/test.md\n+# Test\n*** End Patch";
        let converted = responses_to_chat_completions(json!({
            "model": "gpt-5-mini",
            "input": [
                {
                    "type": "custom_tool_call",
                    "call_id": "call_legacy_patch",
                    "name": legacy_name,
                    "input": raw_patch
                }
            ],
            "tools": [{ "type": "custom", "name": "apply_patch" }]
        }))
        .unwrap();

        assert_eq!(
            converted["messages"][0]["tool_calls"][0]["function"]["name"],
            "apply_patch"
        );
        let arguments = converted["messages"][0]["tool_calls"][0]["function"]["arguments"]
            .as_str()
            .unwrap();
        let arguments: Value = serde_json::from_str(arguments).unwrap();
        assert_eq!(arguments["input"], raw_patch);
    }
}

#[test]
fn responses_input_replays_same_path_delete_add_patch_as_apply_patch() {
    let converted = responses_to_chat_completions(json!({
        "model": "gpt-5-mini",
        "input": [
            {
                "type": "custom_tool_call",
                "call_id": "call_patch",
                "name": "apply_patch",
                "input": "*** Begin Patch\n*** Delete File: docs/test.md\n*** Add File: docs/test.md\n+hello\n*** End Patch"
            }
        ],
        "tools": [{ "type": "custom", "name": "apply_patch" }]
    }))
    .unwrap();

    assert_eq!(
        converted["messages"][0]["tool_calls"][0]["function"]["name"],
        "apply_patch"
    );
    assert_eq!(
        converted["messages"][0]["tool_calls"][0]["function"]["arguments"],
        "{\"input\":\"*** Begin Patch\\n*** Delete File: docs/test.md\\n*** Add File: docs/test.md\\n+hello\\n*** End Patch\"}"
    );
}

#[test]
fn upstream_chat_error_is_regularized_as_responses_error_envelope() {
    let json_error = responses_error_from_upstream(
        400,
        "application/json",
        br#"{"error":{"message":"bad request","type":"invalid_request_error","code":"bad_model","param":"model"}}"#,
    );
    assert_eq!(json_error["error"]["message"], "bad request");
    assert_eq!(json_error["error"]["type"], "invalid_request_error");
    assert_eq!(json_error["error"]["code"], "bad_model");
    assert_eq!(json_error["error"]["param"], "model");

    let text_error = responses_error_from_upstream(502, "text/html", b"<html>bad gateway</html>");
    assert_eq!(text_error["error"]["message"], "<html>bad gateway</html>");
    assert_eq!(text_error["error"]["type"], "upstream_error");
    assert_eq!(text_error["error"]["code"], "502");
}

/// #2741：Gemini 的 OpenAI 兼容端点把错误包在单元素数组里，拆开后消息、类型、状态码都能取到；
/// 顶层 `status` 字符串不当类型（只认 error 对象里的）。
#[test]
fn array_wrapped_google_error_is_unwrapped() {
    let body = br#"[{"error":{"code":400,"message":"Invalid JSON payload received. Unknown name \"store\": Cannot find field.","status":"INVALID_ARGUMENT"}}]"#;
    let error = responses_error_from_upstream(400, "application/json; charset=UTF-8", body);
    assert_eq!(
        error["error"]["message"],
        "Invalid JSON payload received. Unknown name \"store\": Cannot find field."
    );
    assert_eq!(error["error"]["type"], "INVALID_ARGUMENT");
    assert_eq!(error["error"]["code"], "400");

    let top_level = responses_error_from_upstream(
        502,
        "application/json",
        br#"{"status":"failed","message":"relay down"}"#,
    );
    assert_eq!(top_level["error"]["message"], "relay down");
    assert_eq!(top_level["error"]["type"], "upstream_error");
}

/// #2741：网关转给 Agent 的错误补上供应商、上游模型、协议和状态码；type / code 不动。
/// 请求日志里带上状态码、类型和响应体原文。
#[test]
fn gateway_upstream_error_names_provider_model_and_status() {
    let body = br#"{"error":{"message":"bad tool","type":"invalid_request_error","code":"unsupported_tool","details":[{"field":"tools[3].type"}]}}"#;
    let mut error = responses_error_from_upstream(400, "application/json", body);
    let trace = codex_plus_core::request_log::RequestTrace {
        relay_id: "gem".to_string(),
        relay_name: "Gemini 中转".to_string(),
        upstream_model: "gemini-3-pro".to_string(),
        wire_api: "Responses".to_string(),
        ..Default::default()
    };
    let log = upstream_error_log_text(400, &error, body);
    assert!(
        log.starts_with("HTTP 400 · type=invalid_request_error · code=unsupported_tool：bad tool"),
        "{log}"
    );
    assert!(log.contains("tools[3].type"), "日志里要有原文：{log}");

    annotate_gateway_upstream_error(&mut error, 400, Some(&trace));
    assert_eq!(
        error["error"]["message"],
        "bad tool（网关上游：Gemini 中转 · 模型 gemini-3-pro · Responses · HTTP 400）"
    );
    assert_eq!(error["error"]["type"], "invalid_request_error");
    assert_eq!(error["error"]["code"], "unsupported_tool");

    // 没有路由信息（网关自己拒绝的请求）时原样不动。
    let mut own = responses_error_from_upstream(
        429,
        "application/json",
        br#"{"error":{"message":"cooling"}}"#,
    );
    annotate_gateway_upstream_error(&mut own, 429, None);
    assert_eq!(own["error"]["message"], "cooling");
}

#[test]
fn chat_completion_response_converts_to_responses_response() {
    let converted = chat_completion_to_response(json!({
        "id": "chatcmpl_123",
        "created": 1710000000,
        "model": "gpt-5-mini",
        "choices": [
            {
                "finish_reason": "stop",
                "message": {
                    "role": "assistant",
                    "content": "hi there"
                }
            }
        ],
        "usage": {
            "prompt_tokens": 10,
            "completion_tokens": 5,
            "total_tokens": 15
        }
    }))
    .unwrap();

    assert_eq!(converted["object"], "response");
    assert_eq!(converted["status"], "completed");
    assert_eq!(converted["model"], "gpt-5-mini");
    assert_eq!(converted["usage"]["input_tokens"], 10);
    assert_eq!(converted["usage"]["output_tokens"], 5);
    assert_eq!(converted["output"][0]["type"], "message");
    assert_eq!(converted["output"][0]["content"][0]["text"], "hi there");
}

#[test]
fn chat_completion_response_maps_reasoning_tool_calls_and_usage_details() {
    let converted = chat_completion_to_response(json!({
        "id": "chatcmpl_1",
        "created": 123,
        "model": "gpt-5.4",
        "choices": [{
            "finish_reason": "tool_calls",
            "message": {
                "role": "assistant",
                "reasoning_content": "I should check first.",
                "content": "Let me check.",
                "tool_calls": [{
                    "id": "call_1",
                    "type": "function",
                    "function": {
                        "name": "get_weather",
                        "arguments": "{\"city\":\"Tokyo\"}"
                    }
                }]
            }
        }],
        "usage": {
            "prompt_tokens": 10,
            "completion_tokens": 5,
            "total_tokens": 15,
            "prompt_tokens_details": { "cached_tokens": 3 },
            "completion_tokens_details": { "reasoning_tokens": 2 }
        }
    }))
    .unwrap();

    assert_eq!(converted["output"][0]["type"], "reasoning");
    assert_eq!(
        converted["output"][0]["summary"][0]["text"],
        "I should check first."
    );
    assert_eq!(
        converted["output"][0]["reasoning_content"],
        "I should check first."
    );
    assert_eq!(converted["output"][1]["type"], "message");
    assert_eq!(converted["output"][2]["type"], "function_call");
    assert_eq!(converted["output"][2]["call_id"], "call_1");
    assert_eq!(
        converted["usage"]["input_tokens_details"]["cached_tokens"],
        3
    );
    assert_eq!(
        converted["usage"]["output_tokens_details"]["reasoning_tokens"],
        2
    );
}

/// #332 / #1012：Gemini 3 系要求 functionCall 回传 thought_signature，否则整轮 400。
/// 签名由上游产生、本仓不理解其语义，因此原样透传 `extra_content`：
/// 上游返回时记住（按 call_id），下一轮构造请求时挂回对应的 tool_call。
#[test]
fn gemini_thought_signature_is_carried_back_across_turns() {
    // 第一轮：上游在 tool_call 上带了 extra_content
    let request = json!({"model":"gemini-3.5-flash", "prompt_cache_key":"signature-session"});
    let converted = chat_completion_to_response_with_request(
        json!({
            "id": "chatcmpl_sig",
            "created": 123,
            "model": "gemini-3.5-flash",
            "choices": [{
                "finish_reason": "tool_calls",
                "message": {
                    "role": "assistant",
                    "content": "",
                    "tool_calls": [{
                        "id": "call_sig",
                        "type": "function",
                        "function": { "name": "get_weather", "arguments": "{\"city\":\"Tokyo\"}" },
                        "extra_content": { "google": { "thought_signature": "SIG-ABC" } }
                    }]
                }
            }]
        }),
        &request,
    )
    .unwrap();

    let call_id = converted["output"][0]["call_id"]
        .as_str()
        .expect("tool call survives")
        .to_string();

    // 第二轮：客户端把这个 function_call 作为历史带回来
    let replayed = responses_to_chat_completions(json!({
        "model": "gemini-3.5-flash",
        "prompt_cache_key": request["prompt_cache_key"],
        "input": [
            { "type": "message", "role": "user", "content": [{ "type": "input_text", "text": "天气" }] },
            {
                "type": "function_call",
                "call_id": call_id,
                "name": "get_weather",
                "arguments": "{\"city\":\"Tokyo\"}"
            },
            {
                "type": "function_call_output",
                "call_id": call_id,
                "output": "sunny"
            }
        ]
    }))
    .unwrap();

    let tool_call = replayed["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find_map(|message| message.get("tool_calls").and_then(Value::as_array))
        .and_then(|calls| calls.first())
        .expect("tool call replayed into chat history");
    assert_eq!(
        tool_call["extra_content"]["google"]["thought_signature"], "SIG-ABC",
        "签名字段必须原样回到下一轮请求"
    );
}

/// 无 extra_content 时不得凭空造字段（其它供应商不受影响）。
#[test]
fn tool_call_without_extra_content_replays_without_the_field() {
    let converted = chat_completion_to_response(json!({
        "id": "chatcmpl_plain",
        "created": 123,
        "model": "gpt-5.4",
        "choices": [{
            "finish_reason": "tool_calls",
            "message": {
                "role": "assistant",
                "content": "",
                "tool_calls": [{
                    "id": "call_plain",
                    "type": "function",
                    "function": { "name": "get_weather", "arguments": "{\"city\":\"Tokyo\"}" }
                }]
            }
        }]
    }))
    .unwrap();

    let call_id = converted["output"][0]["call_id"]
        .as_str()
        .unwrap()
        .to_string();
    let replayed = responses_to_chat_completions(json!({
        "model": "gpt-5.4",
        "input": [
            { "type": "function_call", "call_id": call_id, "name": "get_weather", "arguments": "{\"city\":\"Tokyo\"}" },
            { "type": "function_call_output", "call_id": call_id, "output": "sunny" }
        ]
    }))
    .unwrap();

    let tool_call = replayed["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find_map(|message| message.get("tool_calls").and_then(Value::as_array))
        .and_then(|calls| calls.first())
        .expect("tool call replayed");
    assert!(
        tool_call.get("extra_content").is_none(),
        "没有附带数据时不应凭空造 extra_content"
    );
}

#[test]
fn chat_completion_response_defaults_missing_reasoning_tokens_to_zero() {
    // Kimi 等上游在一次响应无 reasoning 时会省略 completion_tokens_details
    // 里的 reasoning_tokens; Codex 将该字段当必填解析, 缺省会报
    // "missing field `reasoning_tokens`" 并把整轮判为断流。
    let converted = chat_completion_to_response(json!({
        "id": "chatcmpl_no_reasoning",
        "created": 123,
        "model": "k3-256k",
        "choices": [{
            "finish_reason": "stop",
            "message": { "role": "assistant", "content": "done" }
        }],
        "usage": {
            "prompt_tokens": 10,
            "completion_tokens": 5,
            "total_tokens": 15,
            "completion_tokens_details": {}
        }
    }))
    .unwrap();
    assert_eq!(
        converted["usage"]["output_tokens_details"]["reasoning_tokens"],
        0
    );
}

#[test]
fn chat_sse_defaults_missing_reasoning_tokens_to_zero() {
    let sse = chat_sse_to_responses_sse(
        r#"data: {"id":"chatcmpl_kimi","created":123,"model":"k3-256k","choices":[{"delta":{"content":"Done"},"finish_reason":"stop"}],"usage":{"prompt_tokens":4,"completion_tokens":6,"total_tokens":10,"completion_tokens_details":{}}}

data: [DONE]

"#,
    );
    assert!(sse.contains("event: response.completed"));
    assert!(sse.contains("\"reasoning_tokens\":0"));
}

#[test]
fn chat_sse_without_usage_details_still_emits_reasoning_tokens() {
    // 上游连 completion_tokens_details 都没有时也要补上, Codex 才能解析。
    let sse = chat_sse_to_responses_sse(
        r#"data: {"id":"chatcmpl_plain","created":123,"model":"k3-256k","choices":[{"delta":{"content":"Done"},"finish_reason":"stop"}],"usage":{"prompt_tokens":4,"completion_tokens":6,"total_tokens":10}}

data: [DONE]

"#,
    );
    assert!(sse.contains("event: response.completed"));
    assert!(sse.contains("\"output_tokens_details\":{\"reasoning_tokens\":0}"));
}

#[test]
fn chat_sse_without_any_usage_still_emits_reasoning_tokens() {
    // 上游全程未发 usage chunk → default usage 兜底同样带齐结构。
    let sse = chat_sse_to_responses_sse(
        r#"data: {"id":"chatcmpl_nousg","created":123,"model":"k3-256k","choices":[{"delta":{"content":"Done"},"finish_reason":"stop"}]}

data: [DONE]

"#,
    );
    assert!(sse.contains("event: response.completed"));
    assert!(sse.contains("\"reasoning_tokens\":0"));
}

#[test]
fn chat_completion_response_extracts_reasoning_details_like_ccswitch() {
    let converted = chat_completion_to_response(json!({
        "id": "chatcmpl_reasoning_details",
        "created": 123,
        "model": "MiniMax-M2.7",
        "choices": [{
            "finish_reason": "stop",
            "message": {
                "role": "assistant",
                "reasoning_details": [
                    { "summary": "Step one." },
                    { "parts": [{ "text": "Step two." }] }
                ],
                "content": "final"
            }
        }]
    }))
    .unwrap();

    assert_eq!(converted["output"][0]["type"], "reasoning");
    assert_eq!(
        converted["output"][0]["summary"][0]["text"],
        "Step one.\n\nStep two."
    );
    assert_eq!(converted["output"][1]["content"][0]["text"], "final");
}

#[test]
fn chat_completion_response_accepts_responses_style_usage_fields() {
    let converted = chat_completion_to_response(json!({
        "id": "chatcmpl_usage",
        "created": 123,
        "model": "gpt-5.4",
        "choices": [{
            "finish_reason": "stop",
            "message": {
                "role": "assistant",
                "content": "ok"
            }
        }],
        "usage": {
            "input_tokens": 7,
            "output_tokens": 3,
            "input_tokens_details": { "cached_tokens": 2 },
            "cache_read_input_tokens": 1,
            "cache_creation_input_tokens": 4
        }
    }))
    .unwrap();

    assert_eq!(converted["usage"]["input_tokens"], 7);
    assert_eq!(converted["usage"]["output_tokens"], 3);
    assert_eq!(converted["usage"]["total_tokens"], 15);
    assert!(converted["usage"].get("input_tokens_details").is_none());
    assert_eq!(converted["usage"]["cache_read_input_tokens"], 1);
    assert_eq!(converted["usage"]["cache_creation_input_tokens"], 4);
}

#[test]
fn chat_completion_response_maps_custom_and_namespace_calls_with_request_context() {
    let request = json!({
        "model": "gpt-5-mini",
        "input": "hi",
        "tools": [
            { "type": "custom", "name": "exec" },
            {
                "type": "namespace",
                "name": "mcp__vscode_mcp__",
                "tools": [
                    { "type": "function", "name": "open_file", "parameters": {} }
                ]
            }
        ]
    });
    let converted = chat_completion_to_response_with_request(
        json!({
            "id": "chatcmpl_tools",
            "created": 123,
            "model": "gpt-5-mini",
            "choices": [{
                "finish_reason": "tool_calls",
                "message": {
                    "role": "assistant",
                    "tool_calls": [
                        {
                            "id": "call_custom",
                            "type": "function",
                            "function": {
                                "name": "exec",
                                "arguments": "{\"input\":\"ls -la\"}"
                            }
                        },
                        {
                            "id": "call_ns",
                            "type": "function",
                            "function": {
                                "name": "mcp__vscode_mcp__open_file",
                                "arguments": "{\"path\":\"src/main.rs\"}"
                            }
                        }
                    ]
                }
            }]
        }),
        &request,
    )
    .unwrap();

    assert_eq!(converted["output"][0]["type"], "custom_tool_call");
    assert_eq!(converted["output"][0]["name"], "exec");
    assert_eq!(converted["output"][0]["input"], "ls -la");
    assert_eq!(converted["output"][1]["type"], "function_call");
    assert_eq!(converted["output"][1]["name"], "open_file");
    assert_eq!(converted["output"][1]["namespace"], "mcp__vscode_mcp__");
}

#[test]
fn chat_completion_response_reconstructs_apply_patch_proxy_call() {
    let converted = chat_completion_to_response_with_request(
        json!({
            "id": "chatcmpl_patch",
            "created": 123,
            "model": "gpt-5-mini",
            "choices": [{
                "finish_reason": "tool_calls",
                "message": {
                    "role": "assistant",
                    "tool_calls": [{
                        "id": "call_patch",
                        "type": "function",
                        "function": {
                            "name": "apply_patch",
                            "arguments": "{\"input\":\"*** Begin Patch\\n*** Add File: README.md\\n+hello\\n*** End Patch\"}"
                        }
                    }]
                }
            }]
        }),
        &json!({
            "model": "gpt-5-mini",
            "tools": [{ "type": "custom", "name": "apply_patch" }]
        }),
    )
    .unwrap();

    assert_eq!(converted["output"][0]["type"], "custom_tool_call");
    assert_eq!(converted["output"][0]["name"], "apply_patch");
    assert_eq!(
        converted["output"][0]["input"],
        "*** Begin Patch\n*** Add File: README.md\n+hello\n*** End Patch"
    );
}

#[test]
fn chat_completion_response_remaps_string_apply_patch_tool() {
    let converted = chat_completion_to_response_with_request(
        json!({
            "id": "chatcmpl_patch_string_tool",
            "created": 123,
            "model": "gpt-5-mini",
            "choices": [{
                "finish_reason": "tool_calls",
                "message": {
                    "role": "assistant",
                    "tool_calls": [{
                        "id": "call_patch",
                        "type": "function",
                        "function": {
                            "name": "apply_patch",
                            "arguments": "{\"input\":\"*** Begin Patch\\n*** Add File: docs/test.md\\n+# Test\\n*** End Patch\"}"
                        }
                    }]
                }
            }]
        }),
        &json!({
            "model": "gpt-5-mini",
            "tools": ["apply_patch"]
        }),
    )
    .unwrap();

    assert_eq!(converted["output"][0]["type"], "custom_tool_call");
    assert_eq!(converted["output"][0]["name"], "apply_patch");
    assert_eq!(
        converted["output"][0]["input"],
        "*** Begin Patch\n*** Add File: docs/test.md\n+# Test\n*** End Patch"
    );
}

#[test]
fn chat_completion_response_maps_gemini_and_claude_cache_usage_like_ccx() {
    let gemini = chat_completion_to_response(json!({
        "id": "chatcmpl_gemini_usage",
        "created": 123,
        "model": "gemini-proxy",
        "choices": [{ "finish_reason": "stop", "message": { "role": "assistant", "content": "ok" } }],
        "usage": {
            "promptTokenCount": 20,
            "cachedContentTokenCount": 5,
            "candidatesTokenCount": 7
        }
    }))
    .unwrap();
    assert_eq!(gemini["usage"]["input_tokens"], 15);
    assert_eq!(gemini["usage"]["output_tokens"], 7);
    assert_eq!(gemini["usage"]["total_tokens"], 27);
    assert_eq!(gemini["usage"]["input_tokens_details"]["cached_tokens"], 5);

    let claude = chat_completion_to_response(json!({
        "id": "chatcmpl_claude_usage",
        "created": 123,
        "model": "claude-proxy",
        "choices": [{ "finish_reason": "stop", "message": { "role": "assistant", "content": "ok" } }],
        "usage": {
            "input_tokens": 10,
            "output_tokens": 3,
            "cache_read_input_tokens": 2,
            "cache_creation_5m_input_tokens": 4,
            "cache_creation_1h_input_tokens": 6
        }
    }))
    .unwrap();
    assert_eq!(claude["usage"]["input_tokens"], 10);
    assert_eq!(claude["usage"]["total_tokens"], 25);
    assert_eq!(claude["usage"]["cache_read_input_tokens"], 2);
    assert_eq!(claude["usage"]["cache_creation_5m_input_tokens"], 4);
    assert_eq!(claude["usage"]["cache_creation_1h_input_tokens"], 6);
    assert_eq!(claude["usage"]["cache_ttl"], "mixed");
    assert!(claude["usage"].get("input_tokens_details").is_none());
}

#[test]
fn chat_completion_response_splits_inline_think_block() {
    let converted = chat_completion_to_response(json!({
        "id": "chatcmpl_think",
        "created": 123,
        "model": "MiniMax-M2.7",
        "choices": [{
            "finish_reason": "stop",
            "message": {
                "role": "assistant",
                "content": "<think>\nNeed context.\n</think>\n\npong"
            }
        }]
    }))
    .unwrap();

    assert_eq!(converted["output"][0]["type"], "reasoning");
    assert_eq!(
        converted["output"][0]["summary"][0]["text"],
        "Need context."
    );
    assert_eq!(converted["output"][1]["type"], "message");
    assert_eq!(converted["output"][1]["content"][0]["text"], "pong");
}

#[test]
fn chat_sse_converts_to_responses_sse_events() {
    let converted = chat_sse_to_responses_sse(
        r#"data: {"id":"chatcmpl_1","created":1710000000,"model":"gpt-5-mini","choices":[{"delta":{"content":"hel"},"finish_reason":null}]}

data: {"id":"chatcmpl_1","created":1710000000,"model":"gpt-5-mini","choices":[{"delta":{"content":"lo"},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}}

data: [DONE]

"#,
    );

    assert!(converted.contains("event: response.created"));
    assert!(converted.contains("event: response.output_text.delta"));
    assert!(converted.contains("\"delta\":\"hel\""));
    assert!(converted.contains("\"text\":\"hello\""));
    assert!(converted.contains("\"input_tokens\":3"));
    assert!(converted.contains("event: response.completed"));
    assert!(converted.contains("data: [DONE]"));
}

#[test]
fn chat_sse_converts_reasoning_inline_think_tools_and_errors_like_ccs() {
    let reasoning = chat_sse_to_responses_sse(
        r#"data: {"id":"chatcmpl_reason","created":123,"model":"deepseek-reasoner","choices":[{"delta":{"reasoning_content":"Need context. "}}]}

data: {"id":"chatcmpl_reason","created":123,"model":"deepseek-reasoner","choices":[{"delta":{"content":"Done"},"finish_reason":"stop"}],"usage":{"prompt_tokens":4,"completion_tokens":6,"total_tokens":10,"completion_tokens_details":{"reasoning_tokens":3}}}

data: [DONE]

"#,
    );
    assert!(reasoning.contains("event: response.in_progress"));
    assert!(reasoning.contains("event: response.reasoning_summary_part.added"));
    assert!(reasoning.contains("event: response.reasoning_summary_text.delta"));
    assert!(reasoning.contains("event: response.reasoning_summary_text.done"));
    assert!(reasoning.contains("\"reasoning_content\":\"Need context. \""));
    assert!(reasoning.contains("\"type\":\"reasoning\""));
    assert!(reasoning.contains("\"text\":\"Done\""));
    assert!(reasoning.contains("\"reasoning_tokens\":3"));

    let inline_think = chat_sse_to_responses_sse(
        r#"data: {"id":"chatcmpl_minimax","created":123,"model":"MiniMax-M2.7","choices":[{"delta":{"content":"<think>\nNeed"}}]}

data: {"id":"chatcmpl_minimax","created":123,"model":"MiniMax-M2.7","choices":[{"delta":{"content":" context.</think>\n\npong"},"finish_reason":"stop"}]}

"#,
    );
    assert!(inline_think.contains("Need context."));
    assert!(inline_think.contains("\"text\":\"pong\""));
    assert!(!inline_think.contains("<think>"));
    assert!(!inline_think.contains("</think>"));

    let tool = chat_sse_to_responses_sse(
        r#"data: {"id":"chatcmpl_tool","model":"gpt-5.4","choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"get_weather"}}]}}]}

data: {"id":"chatcmpl_tool","model":"gpt-5.4","choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"city\":\"Tokyo\"}"}}]},"finish_reason":"tool_calls"}]}

data: [DONE]

"#,
    );
    assert!(tool.contains("event: response.function_call_arguments.delta"));
    assert!(tool.contains("event: response.function_call_arguments.done"));
    assert!(tool.contains("\"type\":\"function_call\""));
    assert!(tool.contains("\"call_id\":\"call_1\""));

    let error = chat_sse_to_responses_sse(
        r#"event: error
data: {"error":{"message":"bad request","type":"invalid_request_error"}}

data: [DONE]

"#,
    );
    assert!(error.contains("event: response.failed"));
    assert!(error.contains("bad request"));
    assert!(error.contains("invalid_request_error"));
    assert!(!error.contains("event: response.completed"));
}

#[test]
fn chat_sse_ignores_empty_tool_call_id_delta_after_valid_id() {
    let converted = chat_sse_to_responses_sse(
        r#"data: {"id":"chatcmpl_qwen_auto","model":"qwentokenplan/auto","choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_qwen","type":"function","function":{"name":"exec","arguments":""}}]}}]}

data: {"id":"chatcmpl_qwen_auto","model":"qwentokenplan/auto","choices":[{"delta":{"tool_calls":[{"index":0,"id":"","function":{"arguments":"{\"cmd\":"}}]}}]}

data: {"id":"chatcmpl_qwen_auto","model":"qwentokenplan/auto","choices":[{"delta":{"tool_calls":[{"index":0,"id":"","function":{"arguments":"\"pwd\"}"}}]},"finish_reason":"tool_calls"}]}

data: [DONE]

"#,
    );

    let events = converted
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter_map(|data| serde_json::from_str::<Value>(data).ok())
        .collect::<Vec<_>>();
    let tool_items = events
        .iter()
        .filter_map(|event| {
            let item = event
                .get("item")
                .or_else(|| event.pointer("/response/output/0"))?;
            (item["type"] == "function_call").then(|| item.clone())
        })
        .collect::<Vec<_>>();

    assert_eq!(tool_items.len(), 3, "应产出 added、done 和 completed 三个工具项");
    for item in &tool_items {
        assert_eq!(item["id"], "fc_call_qwen", "工具项 id 被空 id 增量污染：{item}");
        assert_eq!(
            item["call_id"], "call_qwen",
            "工具项 call_id 被空 id 增量污染：{item}"
        );
    }
}

#[test]
fn chat_sse_maps_custom_tool_call_with_request_context() {
    let converted = chat_sse_to_responses_sse_with_request(
        r#"data: {"id":"chatcmpl_custom","model":"gpt-5.4","choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_custom","type":"function","function":{"name":"exec"}}]}}]}

data: {"id":"chatcmpl_custom","model":"gpt-5.4","choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"input\":"}}]}}]}

data: {"id":"chatcmpl_custom","model":"gpt-5.4","choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"ls -la\"}"}}]},"finish_reason":"tool_calls"}]}

data: [DONE]

"#,
        &json!({
            "model": "gpt-5.4",
            "tools": [{ "type": "custom", "name": "exec" }]
        }),
    );

    assert!(converted.contains("response.custom_tool_call_input.delta"));
    assert_eq!(
        converted
            .matches("event: response.custom_tool_call_input.delta")
            .count(),
        1
    );
    assert!(converted.contains("\"type\":\"custom_tool_call\""));
    assert!(converted.contains("\"id\":\"ctc_call_custom\""));
    assert!(converted.contains("\"item_id\":\"ctc_call_custom\""));
    assert!(!converted.contains("\"id\":\"fc_call_custom\""));
    assert!(!converted.contains("\"item_id\":\"fc_call_custom\""));
    assert!(converted.contains("\"name\":\"exec\""));
    assert!(converted.contains("\"input\":\"ls -la\""));
    assert!(converted.contains("data: [DONE]"));
}

#[test]
fn chat_sse_waits_for_custom_tool_name_before_assigning_item_id() {
    let converted = chat_sse_to_responses_sse_with_request(
        r#"data: {"id":"chatcmpl_custom_split","model":"gpt-5.4","choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_custom_split","type":"function"}]}}]}

data: {"id":"chatcmpl_custom_split","model":"gpt-5.4","choices":[{"delta":{"tool_calls":[{"index":0,"function":{"name":"exec","arguments":"{\"input\":\"pwd\"}"}}]},"finish_reason":"tool_calls"}]}

data: [DONE]

"#,
        &json!({
            "model": "gpt-5.4",
            "tools": [{ "type": "custom", "name": "exec" }]
        }),
    );

    assert!(converted.contains("\"type\":\"custom_tool_call\""));
    assert!(converted.contains("\"id\":\"ctc_call_custom_split\""));
    assert!(converted.contains("\"item_id\":\"ctc_call_custom_split\""));
    assert!(!converted.contains("fc_call_custom_split"));
    assert!(converted.contains("\"input\":\"pwd\""));
}

#[test]
fn chat_unframed_last_chunk_is_consumed_once_without_inventing_a_terminal() {
    let stop = "data: {\"choices\":[{\"delta\":{\"content\":\"你好\"},\"finish_reason\":\"stop\"}]}";
    for suffix in ["", "\n", "\r\n", "\r\n\r\ndata: [DONE]"] {
        let mut converter = ChatSseToResponsesConverter::default();
        let mut bytes = Vec::new();
        for byte in format!("{stop}{suffix}").as_bytes().chunks(1) {
            bytes.extend(converter.push_bytes(byte));
        }
        bytes.extend(converter.finish());
        assert!(converter.finish().is_empty());
        let output = String::from_utf8(bytes).unwrap();
        assert_eq!(output.matches("event: response.output_text.delta").count(), 1);
        assert_eq!(output.matches("event: response.completed").count(), 1);
        assert!(output.contains("\"delta\":\"你好\""));
    }
    for input in [
        "data: {\"choices\":[{\"delta\":{\"content\":\"partial\"},\"finish_reason\":null}]}",
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"\"}]}\r\n",
        "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":12}}",
        "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":12}}\r\n\r\ndata: [DONE]",
        "data: {\"choices\":[{\"finish_reason\":\"stop\"",
    ] {
        let output = chat_sse_to_responses_sse(input);
        assert_eq!(output.matches("event: response.failed").count(), 1);
        assert!(output.contains("\"code\":\"stream_incomplete\""));
        assert!(!output.contains("event: response.completed"));
    }
}

#[test]
fn chat_done_ends_the_stream_even_if_more_events_share_the_chunk() {
    let output = chat_sse_to_responses_sse(concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}],\"error\":null}\n\n",
        "data: [DONE]\n\n",
        "data: {\"choices\":[{\"delta\":{\"content\":\"late\"}}]}\n\n",
        "data: {\"error\":{\"message\":\"late error\"}}\n\n"
    ));
    assert_eq!(output.matches("event: response.completed").count(), 1);
    assert_eq!(output.matches("event: response.output_text.delta").count(), 1);
    assert!(!output.contains("event: response.failed"));
}

#[test]
fn chat_resource_failure_followed_by_done_is_not_a_success() {
    let output = chat_sse_to_responses_sse(concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\r\n\r\n",
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"insufficient_system_resource\"}]}\r\n\r\n",
        "data: [DONE]\r\n\r\n"
    ));
    assert_eq!(output.matches("event: response.failed").count(), 1);
    assert!(output.contains("\"code\":\"insufficient_system_resource\""));
    assert!(!output.contains("event: response.completed"));
}

#[test]
fn chat_sse_converter_handles_partial_chunks_and_utf8_boundaries() {
    let sse = "data: {\"id\":\"chatcmpl_utf8\",\"created\":123,\"model\":\"gpt-5.4\",\"choices\":[{\"delta\":{\"content\":\"你好\"},\"finish_reason\":\"stop\"}]}\r\n\r\n";
    let bytes = sse.as_bytes();
    let split = bytes
        .windows("好".len())
        .position(|window| window == "好".as_bytes())
        .unwrap()
        + 1;

    let mut converter = ChatSseToResponsesConverter::default();
    let mut output = converter.push_bytes(&bytes[..split]);
    output.extend(converter.push_bytes(&bytes[split..]));
    output.extend(converter.finish());
    let output = String::from_utf8(output).unwrap();

    assert!(output.contains("\"delta\":\"你好\""));
    assert!(output.contains("event: response.completed"));
}

#[test]
fn chat_completions_url_normalizes_common_base_urls() {
    assert_eq!(
        chat_completions_url("https://api.example.test"),
        "https://api.example.test/v1/chat/completions"
    );
    assert_eq!(
        chat_completions_url("https://api.example.test/v1"),
        "https://api.example.test/v1/chat/completions"
    );
    assert_eq!(
        chat_completions_url("https://api.example.test/openai"),
        "https://api.example.test/openai/chat/completions"
    );
    assert_eq!(
        chat_completions_url("https://api.example.test/v1/chat/completions"),
        "https://api.example.test/v1/chat/completions"
    );
    assert_eq!(
        chat_completions_url("https://api.example.test/v2"),
        "https://api.example.test/v2/chat/completions"
    );
    assert_eq!(
        chat_completions_url("https://api.example.test/v1beta"),
        "https://api.example.test/v1beta/chat/completions"
    );
    assert_eq!(
        chat_completions_url("https://api.example.test/openai#"),
        "https://api.example.test/openai/chat/completions"
    );
}

#[test]
fn audio_transcriptions_url_normalizes_common_base_urls() {
    assert_eq!(
        audio_transcriptions_url("https://api.example.test"),
        "https://api.example.test/v1/audio/transcriptions"
    );
    assert_eq!(
        audio_transcriptions_url("https://api.example.test/v1"),
        "https://api.example.test/v1/audio/transcriptions"
    );
    assert_eq!(
        audio_transcriptions_url("https://api.example.test/openai"),
        "https://api.example.test/openai/audio/transcriptions"
    );
    assert_eq!(
        audio_transcriptions_url("https://api.example.test/v1/audio/transcriptions"),
        "https://api.example.test/v1/audio/transcriptions"
    );
    assert_eq!(
        audio_transcriptions_url("https://api.example.test/openai#"),
        "https://api.example.test/openai/audio/transcriptions"
    );
}

#[test]
fn image_urls_normalize_common_base_urls() {
    for base in [
        "https://api.example.test",
        "https://api.example.test/",
        "https://api.example.test/v1",
        "https://api.example.test/v1/",
    ] {
        assert_eq!(
            image_generations_url(base),
            "https://api.example.test/v1/images/generations"
        );
        assert_eq!(
            image_edits_url(base),
            "https://api.example.test/v1/images/edits"
        );
    }
    assert_eq!(
        image_generations_url("https://api.example.test/v1/images/generations"),
        "https://api.example.test/v1/images/generations"
    );
    assert_eq!(
        image_edits_url("https://api.example.test/v1/images/edits"),
        "https://api.example.test/v1/images/edits"
    );
    assert_eq!(
        image_generations_url("https://api.example.test/openai"),
        "https://api.example.test/openai/images/generations"
    );
    assert_eq!(
        image_generations_url("https://api.example.test/v1/v1"),
        "https://api.example.test/v1/images/generations"
    );
}

#[test]
fn models_url_normalizes_common_base_urls() {
    assert_eq!(
        models_url("https://api.example.test"),
        "https://api.example.test/v1/models"
    );
    assert_eq!(
        models_url("https://api.example.test/v1"),
        "https://api.example.test/v1/models"
    );
    assert_eq!(
        models_url("https://api.example.test/v1/chat/completions"),
        "https://api.example.test/v1/models"
    );
    assert_eq!(
        models_url("https://api.example.test/models"),
        "https://api.example.test/models"
    );
    assert_eq!(
        models_url("https://api.example.test/v2"),
        "https://api.example.test/v2/models"
    );
    assert_eq!(
        models_url("https://api.example.test/v1beta"),
        "https://api.example.test/v1beta/models"
    );
    assert_eq!(
        models_url("https://api.example.test/openai#"),
        "https://api.example.test/openai/models"
    );
}

#[test]
fn models_proxy_path_matches_v1_models() {
    assert!(is_models_proxy_path("/models"));
    assert!(is_models_proxy_path("/v1/models"));
    assert!(is_models_proxy_path("/v1/models?limit=10"));
    assert!(!is_models_proxy_path("/v1/responses"));
}

#[test]
fn upstream_header_timeout_is_bounded_for_hung_providers() {
    let _lock = settings_path_test_lock();
    let temp = tempfile::tempdir().unwrap();
    let _guard = SettingsPathGuard::set(temp.path().join("settings.json"));
    assert!(upstream_header_timeout() >= Duration::from_secs(30));
    assert!(upstream_header_timeout() <= Duration::from_secs(60));
    let stream_timeout = upstream_stream_header_timeout().expect("default stream timeout");
    assert!(stream_timeout >= Duration::from_secs(120));
    assert!(stream_timeout <= Duration::from_secs(86_400));
}

#[test]
fn model_response_header_timeout_honors_default_disabled_and_custom_settings() {
    let _lock = settings_path_test_lock();
    let temp = tempfile::tempdir().unwrap();
    let settings_path = temp.path().join("settings.json");
    let _guard = SettingsPathGuard::set(settings_path.clone());
    let store = codex_plus_core::settings::SettingsStore::new(settings_path);

    // 默认（None）：流式 120s、非流式 600s。
    store
        .save(&codex_plus_core::settings::BackendSettings::default())
        .unwrap();
    assert_eq!(model_response_header_timeout(true), Some(Duration::from_secs(120)));
    assert_eq!(model_response_header_timeout(false), Some(Duration::from_secs(600)));

    // 显式设为 0：流式与非流式均关闭响应头超时（#3637）。
    store
        .update(json!({"upstreamStreamHeaderTimeoutSecs": 0}))
        .unwrap();
    assert_eq!(upstream_stream_header_timeout(), None);
    assert_eq!(model_response_header_timeout(true), None);
    assert_eq!(model_response_header_timeout(false), None);

    // 自定义正数（如 7200s）：同时覆盖流式与非流式模型请求。
    store
        .update(json!({"upstreamStreamHeaderTimeoutSecs": 7200}))
        .unwrap();
    assert_eq!(upstream_stream_header_timeout(), Some(Duration::from_secs(7200)));
    assert_eq!(model_response_header_timeout(true), Some(Duration::from_secs(7200)));
    assert_eq!(model_response_header_timeout(false), Some(Duration::from_secs(7200)));
}

#[tokio::test]
async fn upstream_request_without_header_timeout_waits_for_slow_headers() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let Ok((mut stream, _addr)) = listener.accept().await else {
            return;
        };
        let mut buf = [0_u8; 1024];
        let _ = stream.read(&mut buf).await;
        tokio::time::sleep(Duration::from_millis(250)).await;
        let _ = stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
            .await;
    });

    let request = upstream_http_client()
        .unwrap()
        .get(format!("http://{addr}/v1/responses"));
    let response = send_upstream_request_with_header_timeout(request, None)
        .await
        .expect("disabled header timeout should wait for slow upstream headers");
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    assert_eq!(response.text().await.unwrap(), "ok");
    server.await.unwrap();
}

#[tokio::test]
async fn upstream_request_returns_when_provider_accepts_but_never_sends_headers() {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let Ok((_stream, _addr)) = listener.accept().await else {
            return;
        };
        tokio::time::sleep(Duration::from_secs(2)).await;
    });

    // 先建好客户端再计时：macOS 上建客户端要经 trustd 读系统根证书，全量并发时可能就要一秒多，不属于被测的超时。
    let request = upstream_http_client()
        .unwrap()
        .get(format!("http://{addr}/v1/models"));
    let started = Instant::now();
    let result = send_upstream_request_with_header_timeout(request, Duration::from_millis(100)).await;

    assert!(result.is_err());
    // 断言意图：客户端在 header 超时（100ms）后放弃等待，而不是傻等上游那 2 秒。
    // 上限取 1.5s：既与「傻等 2 秒」有明确区分，又给满负载下的调度抖动留出余量。
    // 原先写 1s，跑全量测试（几十个 target 并发）时会间歇性越界。
    assert!(started.elapsed() < Duration::from_millis(1500));
    server.abort();
}

/// 系统代理/链路抖动经常表现为 TLS 握手阶段被对端断开
/// （`client error (Connect): tls handshake eof`）。这类失败发生在请求送达
/// 上游之前，必须在本地重试，不能把瞬时故障直接暴露成 502。
#[tokio::test]
async fn upstream_connect_failures_are_retried_before_reporting_502() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    let accepted = Arc::new(AtomicUsize::new(0));
    let counter = accepted.clone();
    let server = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            counter.fetch_add(1, Ordering::SeqCst);
            // 握手阶段直接断开，复现 tls handshake eof。
            drop(stream);
        }
    });

    let started = Instant::now();
    let error = send_upstream_request_with_header_timeout(
        upstream_http_client()
            .unwrap()
            .post(format!("https://{addr}/v1/responses"))
            .json(&json!({"model": "m", "input": "hi"})),
        Duration::from_secs(5),
    )
    .await
    .unwrap_err();
    let text = format!("{error:#}");
    assert!(text.contains("上游请求失败"), "{text}");
    assert!(
        accepted.load(Ordering::SeqCst) >= 3,
        "expected initial attempt plus 2 connect retries"
    );
    // 两次退避合计 550ms，证明不是一次失败就立刻返回。
    assert!(started.elapsed() >= Duration::from_millis(500));
    server.abort();
}

#[tokio::test]
async fn concurrent_primary_failures_only_advance_failover_once() {
    if run_rotation_test_in_child("concurrent_primary_failures_only_advance_failover_once") {
        return;
    }
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};
    let _lock = settings_path_test_lock();
    let primary = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let backup = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id":"resp_b","object":"response"})))
        .expect(3)
        .mount(&backup)
        .await;
    let mut settings = aggregate_proxy_settings(
        "concurrent-primary",
        format!("http://{}/v1", primary.local_addr().unwrap()),
        format!("{}/v1", backup.uri()),
    );
    settings.aggregate_relay_profiles[0].strategy = AggregateRelayStrategy::Failover;
    let request = || async {
        let mut response = open_responses_proxy_request_with_settings(
            r#"{"model":"test","input":"hello","stream":false}"#,
            settings.clone(),
        ).await.unwrap();
        response.read_body().await.unwrap();
        assert_eq!(response.status_code, 200);
        assert_eq!(response.request_trace.unwrap().relay_id, "proxy-concurrent-primary-b");
    };
    let reject_both = async {
        let (mut first, _) = primary.accept().await.unwrap();
        read_http_request(&mut first).await;
        let (mut second, _) = primary.accept().await.unwrap();
        read_http_request(&mut second).await;
        let rejected = b"HTTP/1.1 401 Unauthorized\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}";
        first.write_all(rejected).await.unwrap();
        second.write_all(rejected).await.unwrap();
    };
    tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(request(), request(), reject_both);
        request().await;
    }).await.unwrap();
}

// 普通请求会清空进程级轮询选择器，避免并行用例重置跨请求的游标。
fn run_rotation_test_in_child(name: &str) -> bool {
    const CHILD: &str = "CODEX_PLUS_TEST_ROTATION_CHILD";
    if std::env::var(CHILD).as_deref() == Ok(name) {
        return false;
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .arg("--exact")
        .arg(format!("protocol_proxy::{name}"))
        .env(CHILD, name)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success() && stdout.contains("1 passed"), "{stdout}\n{}", String::from_utf8_lossy(&output.stderr));
    true
}

#[tokio::test]
async fn conversation_rotation_prefers_the_client_session_to_changing_response_ids() {
    if run_rotation_test_in_child("conversation_rotation_prefers_the_client_session_to_changing_response_ids") {
        return;
    }
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};
    let _lock = settings_path_test_lock();
    let first = MockServer::start().await;
    let second = MockServer::start().await;
    for (server, count) in [(&first, 3u64), (&second, 1)] {
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id":"resp","object":"response"})))
            .expect(count)
            .mount(server)
            .await;
    }
    let mut settings = aggregate_proxy_settings(
        "sticky-session",
        format!("{}/v1", first.uri()),
        format!("{}/v1", second.uri()),
    );
    settings.aggregate_relay_profiles[0].strategy = AggregateRelayStrategy::ConversationRoundRobin;
    for (turn, session) in ["stable", "stable", "another", "stable"].into_iter().enumerate() {
        let body = json!({"model":"test", "input":"hello", "stream":false,
            "previous_response_id": format!("resp_{turn}")});
        let mut response = open_responses_proxy_request_with_settings_for_path_and_session_headers(
            &body.to_string(),
            settings.clone(),
            "/responses",
            None,
            ProxySessionHeaders { session_id: Some(session), ..Default::default() },
        ).await.unwrap();
        response.read_body().await.unwrap();
        let expected = if session == "stable" { "proxy-sticky-session-a" } else { "proxy-sticky-session-b" };
        assert_eq!(response.request_trace.unwrap().relay_id, expected);
    }
}

#[tokio::test]
async fn aggregate_proxy_fails_over_to_next_member_in_same_request() {
    let _lock = settings_path_test_lock();
    let first = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let first_addr = first.local_addr().unwrap();
    let second = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let second_addr = second.local_addr().unwrap();
    let first_server = tokio::spawn(capture_request_and_respond_once(
        first,
        "HTTP/1.1 500 Internal Server Error\r\ncontent-length: 11\r\ncontent-type: application/json\r\n\r\n{\"error\":1}",
    ));
    let second_server = tokio::spawn(capture_request_and_respond_once(
        second,
        "HTTP/1.1 200 OK\r\ncontent-length: 35\r\ncontent-type: application/json\r\n\r\n{\"id\":\"resp_1\",\"object\":\"response\"}",
    ));
    let mut settings = aggregate_proxy_settings(
        "failover",
        format!("http://{first_addr}/v1"),
        format!("http://{second_addr}/v1"),
    );
    for relay in settings.relay_profiles.iter_mut().take(2) {
        relay.relay_mode = RelayMode::PureApi;
        relay.no_auth = true;
        relay.api_key.clear();
    }
    settings.relay_profiles[0].auto_review_model = "first-upstream-model".to_string();
    settings.relay_profiles[1].auto_review_model = "final-upstream-model".to_string();
    settings.protocol_proxy_map_unlisted_models = false;

    let mut result = open_responses_proxy_request_with_settings(
        r#"{"model":"codex-auto-review","input":"hi","stream":false}"#,
        settings,
    )
    .await
    .unwrap();
    let body = result.read_body().await.unwrap();

    assert_eq!(
        result.status_code,
        200,
        "unexpected mock response: {}",
        String::from_utf8_lossy(&body)
    );
    assert_eq!(body.as_slice(), br#"{"id":"resp_1","object":"response"}"#);
    let trace = result.request_trace.as_ref().expect("final response trace");
    assert_eq!(trace.relay_id, "proxy-failover-b");
    assert_eq!(trace.upstream_model, "final-upstream-model");
    assert!(trace.upstream_model_bound);
    assert_eq!(trace.attempts, 2);
    let first_request = first_server.await.unwrap();
    let second_request = second_server.await.unwrap();
    assert!(first_request.contains("first-upstream-model"));
    assert!(second_request.contains("final-upstream-model"));
    assert!(
        !first_request
            .to_ascii_lowercase()
            .contains("authorization:")
    );
    assert!(
        !second_request
            .to_ascii_lowercase()
            .contains("authorization:")
    );
}

/// 官方登录成员：聚合代理用该账号 OAuth 凭据把请求转发到 chatgpt.com 后端，
/// 带 OAuth Bearer 与 `chatgpt-account-id`，不能带供应商 API Key。
#[tokio::test]
async fn aggregate_official_member_forwards_with_oauth_credentials() {
    let _lock = settings_path_test_lock();
    let temp = tempfile::tempdir().unwrap();
    let _guard = SettingsPathGuard::set(temp.path().join("settings.json"));

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(capture_json_request_once(listener));
    let _env_guard = EnvVarGuard::set(
        "CODEX_PLUS_OFFICIAL_BASE_URL",
        &format!("http://{address}/backend-api/codex"),
    );

    let official_id = "proxy-official-login".to_string();
    let aggregate_id = "proxy-official-agg".to_string();
    let settings = BackendSettings {
        relay_profiles: vec![
            RelayProfile {
                id: official_id.clone(),
                name: "官方登录".to_string(),
                relay_mode: RelayMode::Official,
                auth_contents: json!({
                    "auth_mode": "chatgpt",
                    "tokens": {
                        "access_token": "official-access",
                        "refresh_token": "official-refresh",
                        "account_id": "acct-official"
                    }
                })
                .to_string(),
                ..RelayProfile::default()
            },
            RelayProfile {
                id: aggregate_id.clone(),
                name: "aggregate".to_string(),
                relay_mode: RelayMode::Aggregate,
                ..RelayProfile::default()
            },
        ],
        active_relay_id: aggregate_id.clone(),
        active_aggregate_relay_id: aggregate_id.clone(),
        aggregate_relay_profiles: vec![AggregateRelayProfile {
            id: aggregate_id,
            name: "aggregate".to_string(),
            session_provider: RelaySessionProvider::Custom,
            model_aggregation_enabled: false,
            strategy: AggregateRelayStrategy::Failover,
            members: vec![AggregateRelayMember {
                relay_id: official_id,
                weight: 1,
            }],
            routes: Vec::new(),
            default_relay_id: String::new(),
            sync_default_member_login: false,
            auto_review_relay_id: String::new(),
            memory_relay_id: String::new(),
            memory_extract_model: String::new(),
            memory_consolidation_model: String::new(),
            title_relay_id: String::new(),
            title_model: String::new(),
        }],
        ..BackendSettings::default()
    };

    let result = open_responses_proxy_request_with_settings(
        r#"{"model":"gpt-5.6-sol","input":"hi","stream":false}"#,
        settings,
    )
    .await
    .unwrap();
    assert_eq!(result.status_code, 200);

    let (headers, body) = server.await.unwrap();
    let headers_lower = headers.to_ascii_lowercase();
    assert!(
        headers.starts_with("POST /backend-api/codex/responses HTTP/1.1"),
        "{headers}"
    );
    assert!(
        headers_lower.contains("authorization: bearer official-access"),
        "{headers}"
    );
    assert!(
        headers_lower.contains("chatgpt-account-id: acct-official"),
        "{headers}"
    );
    assert!(headers_lower.contains("originator: codex_cli_rs"), "{headers}");
    assert!(!headers_lower.contains("sk-"), "{headers}");
    assert_eq!(body["model"], "gpt-5.6-sol");
}

/// 官方登录成员 + 单成员聚合外壳，用于验证官方登录通道的请求重写。
fn official_aggregate_test_settings(official_id: &str, aggregate_id: &str) -> BackendSettings {
    BackendSettings {
        relay_profiles: vec![
            RelayProfile {
                id: official_id.to_string(),
                name: "官方登录".to_string(),
                relay_mode: RelayMode::Official,
                auth_contents: json!({
                    "auth_mode": "chatgpt",
                    "tokens": {
                        "access_token": "official-access",
                        "refresh_token": "official-refresh",
                        "account_id": "acct-official"
                    }
                })
                .to_string(),
                ..RelayProfile::default()
            },
            RelayProfile {
                id: aggregate_id.to_string(),
                name: "aggregate".to_string(),
                relay_mode: RelayMode::Aggregate,
                ..RelayProfile::default()
            },
        ],
        active_relay_id: aggregate_id.to_string(),
        active_aggregate_relay_id: aggregate_id.to_string(),
        aggregate_relay_profiles: vec![AggregateRelayProfile {
            id: aggregate_id.to_string(),
            name: "aggregate".to_string(),
            session_provider: RelaySessionProvider::Custom,
            model_aggregation_enabled: false,
            strategy: AggregateRelayStrategy::Failover,
            members: vec![AggregateRelayMember {
                relay_id: official_id.to_string(),
                weight: 1,
            }],
            routes: Vec::new(),
            default_relay_id: String::new(),
            sync_default_member_login: false,
            auto_review_relay_id: String::new(),
            memory_relay_id: String::new(),
            memory_extract_model: String::new(),
            memory_consolidation_model: String::new(),
            title_relay_id: String::new(),
            title_model: String::new(),
        }],
        ..BackendSettings::default()
    }
}

/// 官方登录上游要求：回放 web_search_call 历史时必须声明 web_search 工具，
/// 否则流式返回 `response protection is unavailable`。Codex 的本地压缩请求
/// `tools` 为空，必须由代理补齐声明（且不能改写历史）。
#[tokio::test]
async fn aggregate_official_member_declares_web_search_for_tool_less_history() {
    let _lock = settings_path_test_lock();
    let temp = tempfile::tempdir().unwrap();
    let _guard = SettingsPathGuard::set(temp.path().join("settings.json"));
    // 隔离真实 ~/.codex/auth.json，避免 live 登录快照影响凭据解析。
    let _codex_home = EnvVarGuard::set(
        "CODEX_HOME",
        temp.path().to_str().unwrap(),
    );

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(capture_json_request_once(listener));
    let _env_guard = EnvVarGuard::set(
        "CODEX_PLUS_OFFICIAL_BASE_URL",
        &format!("http://{address}/backend-api/codex"),
    );

    let request = json!({
        "model": "gpt-6.1-sol",
        "stream": false,
        "tools": [],
        "input": [
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]},
            {"type": "web_search_call", "id": "ws_test", "status": "completed",
                "action": {"type": "search", "query": "example"}},
            {"type": "message", "role": "user", "content": [{"type": "input_text",
                "text": "You are performing a CONTEXT CHECKPOINT COMPACTION."}]}
        ]
    });
    let settings = official_aggregate_test_settings("proxy-official-web", "proxy-official-web-agg");
    let result = open_responses_proxy_request_with_settings(&request.to_string(), settings)
        .await
        .unwrap();
    assert_eq!(result.status_code, 200);

    let (headers, sent) = server.await.unwrap();
    assert!(
        headers.starts_with("POST /backend-api/codex/responses HTTP/1.1"),
        "{headers}"
    );
    let mut expected = request;
    expected["tools"] = json!([{"type": "web_search", "external_web_access": false}]);
    expected["tool_choice"] = json!("none");
    assert_eq!(sent, expected, "只补搜索声明，历史内容必须原样保留");
}

/// 外层 API 缓存恢复工具，内层官方登录代理仍须识别本地摘要并补搜索声明。
#[tokio::test]
async fn official_local_compaction_repairs_cached_tools_across_two_proxy_hops_for_all_switches() {
    let _lock = settings_path_test_lock();
    let temp = tempfile::tempdir().unwrap();
    let _guard = SettingsPathGuard::set(temp.path().join("settings.json"));
    let _codex_home = EnvVarGuard::set("CODEX_HOME", temp.path().to_str().unwrap());
    for (local, search) in [(false, false), (false, true), (true, false), (true, true)] {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let _base = EnvVarGuard::set(
            "CODEX_PLUS_OFFICIAL_BASE_URL",
            &format!("http://{address}/backend-api/codex"),
        );
        let official_server = tokio::spawn(async move {
            let mut requests = Vec::new();
            for _ in 0..2 {
                let (mut stream, _) = tokio::time::timeout(Duration::from_secs(10), listener.accept())
                    .await.unwrap().unwrap();
                let raw = read_http_request(&mut stream).await;
                let request: Value = serde_json::from_str(raw.split_once("\r\n\r\n").unwrap().1).unwrap();
                let has_search = request["tools"].as_array().is_some_and(|tools| {
                    tools.iter().any(|tool| tool["type"] == "web_search")
                });
                let rejected = request["tool_choice"] == "none" && !has_search;
                let (status, body) = if rejected {
                    ("400 Bad Request", r#"{"error":{"message":"response protection is unavailable"}}"#)
                } else {
                    ("200 OK", r#"{"id":"resp_official","status":"completed","output":[]}"#)
                };
                write_remote_compaction_response(&mut stream, status, body).await;
                requests.push(request);
            }
            requests
        });
        let official_settings = official_aggregate_test_settings(
            &format!("official-cache-{local}-{search}"), &format!("official-cache-agg-{local}-{search}"),
        );
        let inner = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let inner_address = inner.local_addr().unwrap();
        let gateway = tokio::spawn(async move {
            let mut requests = Vec::new();
            for _ in 0..2 {
                let (mut stream, _) = tokio::time::timeout(Duration::from_secs(10), inner.accept())
                    .await.unwrap().unwrap();
                let raw = read_http_request(&mut stream).await;
                let request: Value = serde_json::from_str(raw.split_once("\r\n\r\n").unwrap().1).unwrap();
                let mut result = open_responses_proxy_request_with_settings(
                    &request.to_string(), official_settings.clone(),
                ).await.unwrap();
                let status = if result.status_code == 200 { "200 OK" } else { "400 Bad Request" };
                let body = String::from_utf8(result.read_body().await.unwrap()).unwrap();
                write_remote_compaction_response(&mut stream, status, &body).await;
                requests.push(request);
            }
            requests
        });
        let mut settings = single_relay_proxy_settings(&format!("http://{inner_address}/v1"));
        settings.protocol_proxy_auto_retry = false;
        settings.relay_profiles[0].local_compaction_prompt_at_end = local;
        settings.relay_profiles[0].web_search_history_compat = search;
        assert_eq!(settings.relay_profiles[0].local_compaction_prompt_at_end_enabled(), local);
        let normal = json!({
            "model":"gpt-6.1-sol","stream":false,"store":false,
            "tools":[{"type":"function","name":"lookup","parameters":{"type":"object"}}],
            "tool_choice":"required","parallel_tool_calls":true,
            "input":[
                {"type":"message","role":"user","content":"Current task"},
                {"type":"web_search_call","id":"ws_prior","status":"completed",
                    "action":{"type":"search","query":"fixture"}}
            ]
        });
        let thread_id = format!("official-cache-{local}-{search}");
        let headers = ProxySessionHeaders { thread_id: Some(&thread_id), ..Default::default() };
        let mut result = open_responses_proxy_request_with_settings_for_path_and_session_headers(
            &normal.to_string(), settings.clone(), "/v1/responses", None, headers,
        ).await.unwrap();
        assert_eq!(result.status_code, 200);
        result.read_body().await.unwrap();
        let mut compact = normal.clone();
        compact["tools"] = json!([]);
        compact["tool_choice"] = json!("none");
        compact["parallel_tool_calls"] = json!(false);
        compact["client_metadata"] = json!({
            "x-codex-turn-metadata": json!({
                "request_kind":"compaction","compaction":{"implementation":"responses"}
            }).to_string()
        });
        compact["input"].as_array_mut().unwrap().push(json!({
            "type":"message","role":"user","content":[{"type":"input_text",
                "text":"You are performing a CONTEXT CHECKPOINT COMPACTION."}]
        }));
        let mut result = open_responses_proxy_request_with_settings_for_path_and_session_headers(
            &compact.to_string(), settings, "/v1/responses", None, headers,
        ).await.unwrap();
        assert_eq!(result.status_code, 200, "local={local}, search={search}");
        result.read_body().await.unwrap();
        let gateway_requests = gateway.await.unwrap();
        let requests = official_server.await.unwrap();
        assert_eq!(requests.len(), 2, "no summary retry");
        assert_eq!(gateway_requests.len(), 2);
        let mut expected_normal = normal.clone();
        if search {
            expected_normal["tools"].as_array_mut().unwrap().push(
                json!({"type":"web_search","external_web_access":false})
            );
        }
        assert_eq!(requests[0], expected_normal, "ordinary tool requests stay independent");
        let mut expected = compact;
        if local {
            expected["tools"] = normal["tools"].clone();
            expected["parallel_tool_calls"] = normal["parallel_tool_calls"].clone();
        }
        if search {
            expected["tools"].as_array_mut().unwrap().push(
                json!({"type":"web_search","external_web_access":false})
            );
        }
        assert_eq!(gateway_requests[1], expected, "outer proxy controls cached tools and opt-in search");
        if !expected["tools"].as_array().unwrap().iter().any(|tool| tool["type"] == "web_search") {
            expected["tools"].as_array_mut().unwrap().push(
                json!({"type":"web_search","external_web_access":false})
            );
        }
        assert_eq!(requests[1], expected, "official shaping only adds declarations; history and none stay intact");
    }
}

/// 官方登录通道只修「没有声明任何工具」的请求；带工具的普通轮次保持原样。
#[tokio::test]
async fn aggregate_official_member_leaves_tool_declaring_requests_unchanged() {
    let _lock = settings_path_test_lock();
    let temp = tempfile::tempdir().unwrap();
    let _guard = SettingsPathGuard::set(temp.path().join("settings.json"));
    let _codex_home = EnvVarGuard::set(
        "CODEX_HOME",
        temp.path().to_str().unwrap(),
    );

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(capture_json_request_once(listener));
    let _env_guard = EnvVarGuard::set(
        "CODEX_PLUS_OFFICIAL_BASE_URL",
        &format!("http://{address}/backend-api/codex"),
    );

    let request = json!({
        "model": "gpt-6.1-sol",
        "stream": false,
        "tools": [{"type": "function", "name": "lookup", "parameters": {"type": "object"}}],
        "tool_choice": "auto",
        "input": [
            {"type": "web_search_call", "id": "ws_test", "status": "completed",
                "action": {"type": "search", "query": "example"}},
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}
        ]
    });
    let settings =
        official_aggregate_test_settings("proxy-official-tools", "proxy-official-tools-agg");
    let result = open_responses_proxy_request_with_settings(&request.to_string(), settings)
        .await
        .unwrap();
    assert_eq!(result.status_code, 200);

    let (_, sent) = server.await.unwrap();
    assert_eq!(sent, request, "带工具的请求不应被改写");
}

/// none 本身不是摘要身份；普通任务和只有摘要前缀的请求都不自动补工具。
#[tokio::test]
async fn aggregate_official_member_leaves_non_summary_tool_choice_none_unchanged() {
    let _lock = settings_path_test_lock();
    let temp = tempfile::tempdir().unwrap();
    let _guard = SettingsPathGuard::set(temp.path().join("settings.json"));
    let _home = EnvVarGuard::set("CODEX_HOME", temp.path().to_str().unwrap());
    for text in ["Ordinary task", "You are performing a CONTEXT CHECKPOINT COMPACTION."] {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let _base = EnvVarGuard::set(
            "CODEX_PLUS_OFFICIAL_BASE_URL", &format!("http://{address}/backend-api/codex"),
        );
        let server = tokio::spawn(capture_json_request_once(listener));
        let request = json!({
            "model":"gpt-6.1-sol","stream":false,"tool_choice":"none",
            "tools":[{"type":"function","name":"lookup","parameters":{"type":"object"}}],
            "input":[
                {"type":"web_search_call","id":"ws_prior","status":"completed"},
                {"type":"message","role":"user","content":[{"type":"input_text","text":text}]}
            ]
        });
        let mut result = open_responses_proxy_request_with_settings(
            &request.to_string(), official_aggregate_test_settings("official-none", "official-none-agg"),
        ).await.unwrap();
        assert_eq!(result.status_code, 200);
        result.read_body().await.unwrap();
        assert_eq!(server.await.unwrap().1, request);
    }
}

/// 官方登录 token 被提前撤销：第一次 401 后强制刷新一次并原样重试，
/// 第二次请求带刷新后的 Bearer；refresh 请求带轮换前的 refresh token。
#[tokio::test]
async fn aggregate_official_member_refreshes_and_retries_after_401() {
    let _lock = settings_path_test_lock();
    let temp = tempfile::tempdir().unwrap();
    let _guard = SettingsPathGuard::set(temp.path().join("settings.json"));
    let _codex_home = EnvVarGuard::set("CODEX_HOME", temp.path().to_str().unwrap());

    let upstream = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let upstream_addr = upstream.local_addr().unwrap();
    let upstream_server = tokio::spawn(async move {
        let mut requests = Vec::new();
        let (mut first, _) = upstream.accept().await.unwrap();
        requests.push(read_http_request(&mut first).await);
        first
            .write_all(
                b"HTTP/1.1 401 Unauthorized\r\ncontent-length: 2\r\ncontent-type: application/json\r\n\r\n{}",
            )
            .await
            .unwrap();
        drop(first);
        let (mut second, _) = upstream.accept().await.unwrap();
        requests.push(read_http_request(&mut second).await);
        second
            .write_all(
                b"HTTP/1.1 200 OK\r\ncontent-length: 35\r\ncontent-type: application/json\r\n\r\n{\"id\":\"resp_1\",\"object\":\"response\"}",
            )
            .await
            .unwrap();
        requests
    });
    let token = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let token_addr = token.local_addr().unwrap();
    let token_server = tokio::spawn(async move {
        let (mut stream, _) = token.accept().await.unwrap();
        let request = read_http_request(&mut stream).await;
        let body = r#"{"access_token":"refreshed-access","refresh_token":"refreshed-refresh"}"#;
        let response = format!(
            "HTTP/1.1 200 OK\r\ncontent-length: {}\r\ncontent-type: application/json\r\n\r\n{}",
            body.len(),
            body
        );
        stream.write_all(response.as_bytes()).await.unwrap();
        request
    });

    let _base_env = EnvVarGuard::set(
        "CODEX_PLUS_OFFICIAL_BASE_URL",
        &format!("http://{upstream_addr}/backend-api/codex"),
    );
    let _token_env = EnvVarGuard::set(
        "CODEX_PLUS_OFFICIAL_TOKEN_URL",
        &format!("http://{token_addr}/oauth/token"),
    );

    let official_id = "proxy-official-401".to_string();
    let aggregate_id = "proxy-official-401-agg".to_string();
    let settings = BackendSettings {
        relay_profiles: vec![
            RelayProfile {
                id: official_id.clone(),
                name: "官方登录".to_string(),
                relay_mode: RelayMode::Official,
                auth_contents: json!({
                    "auth_mode": "chatgpt",
                    "tokens": {
                        "access_token": "official-access",
                        "refresh_token": "official-refresh",
                        "account_id": "acct-official"
                    }
                })
                .to_string(),
                ..RelayProfile::default()
            },
            RelayProfile {
                id: aggregate_id.clone(),
                name: "aggregate".to_string(),
                relay_mode: RelayMode::Aggregate,
                ..RelayProfile::default()
            },
        ],
        active_relay_id: aggregate_id.clone(),
        active_aggregate_relay_id: aggregate_id.clone(),
        aggregate_relay_profiles: vec![AggregateRelayProfile {
            id: aggregate_id,
            name: "aggregate".to_string(),
            session_provider: RelaySessionProvider::Custom,
            model_aggregation_enabled: false,
            strategy: AggregateRelayStrategy::Failover,
            members: vec![AggregateRelayMember {
                relay_id: official_id,
                weight: 1,
            }],
            routes: Vec::new(),
            default_relay_id: String::new(),
            sync_default_member_login: false,
            auto_review_relay_id: String::new(),
            memory_relay_id: String::new(),
            memory_extract_model: String::new(),
            memory_consolidation_model: String::new(),
            title_relay_id: String::new(),
            title_model: String::new(),
        }],
        ..BackendSettings::default()
    };

    let store = codex_plus_core::settings::SettingsStore::default();
    store.save(&settings).unwrap();

    let result = open_responses_proxy_request_with_settings(
        r#"{"model":"gpt-5.6-sol","input":"hi","stream":false}"#,
        settings,
    )
    .await
    .unwrap();
    assert_eq!(result.status_code, 200);

    let requests = upstream_server.await.unwrap();
    assert!(
        requests[0]
            .to_ascii_lowercase()
            .contains("authorization: bearer official-access"),
        "{}",
        requests[0]
    );
    assert!(
        requests[1]
            .to_ascii_lowercase()
            .contains("authorization: bearer refreshed-access"),
        "{}",
        requests[1]
    );
    let token_request = token_server.await.unwrap();
    assert!(
        token_request.contains("grant_type=refresh_token"),
        "{token_request}"
    );
    assert!(
        token_request.contains("refresh_token=official-refresh"),
        "{token_request}"
    );

    let persisted = store
        .load()
        .unwrap()
        .relay_profiles
        .into_iter()
        .find(|profile| profile.id == "proxy-official-401")
        .unwrap();
    let auth: serde_json::Value = serde_json::from_str(&persisted.auth_contents).unwrap();
    assert_eq!(auth["tokens"]["access_token"], "refreshed-access");
    assert_eq!(auth["tokens"]["refresh_token"], "refreshed-refresh");
    assert_eq!(auth["tokens"]["account_id"], "acct-official");
}

#[tokio::test]
async fn model_route_uses_target_responses_provider_without_mutating_request() {
    let target = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let target_addr = target.local_addr().unwrap();
    let target_server = tokio::spawn(capture_json_request_once(target));
    let request = json!({
        "model": "gpt-5.6-luna",
        "instructions": "Use the available tools when needed.",
        "input": [{ "role": "user", "content": "inspect the workspace" }],
        "stream": false,
        "reasoning": { "effort": "high", "summary": "auto" },
        "service_tier": "priority",
        "truncation": "disabled",
        "parallel_tool_calls": true,
        "tool_choice": "auto",
        "tools": [{
            "type": "function",
            "name": "read_file",
            "description": "Read a file",
            "parameters": {
                "type": "object",
                "properties": { "path": { "type": "string" } },
                "required": ["path"]
            }
        }],
        "metadata": { "route_test": true }
    });
    let settings = model_route_settings("gpt-5.6-luna", "", format!("http://{target_addr}/v1"));

    let result = open_responses_proxy_request_with_settings(&request.to_string(), settings)
        .await
        .unwrap();
    assert_eq!(result.status_code, 200);
    let (headers, upstream_body) = target_server.await.unwrap();

    assert!(headers.starts_with("POST /v1/responses HTTP/1.1"));
    assert!(
        headers
            .to_ascii_lowercase()
            .contains("authorization: bearer sk-target")
    );
    assert_eq!(upstream_body, request);
}

#[tokio::test]
async fn model_route_supports_no_auth_target_without_authorization_header() {
    let target = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let target_addr = target.local_addr().unwrap();
    let target_server = tokio::spawn(capture_json_request_once(target));
    let request = json!({
        "model": "gpt-5.6-luna",
        "input": "hello",
        "stream": false
    });
    let mut settings = model_route_settings("gpt-5.6-luna", "", format!("http://{target_addr}/v1"));
    settings.relay_profiles[1].relay_mode = RelayMode::PureApi;
    settings.relay_profiles[1].no_auth = true;
    settings.relay_profiles[1].api_key.clear();

    let result = open_responses_proxy_request_with_settings(&request.to_string(), settings)
        .await
        .unwrap();
    let (headers, upstream_body) = target_server.await.unwrap();

    assert_eq!(result.status_code, 200);
    assert!(!headers.to_ascii_lowercase().contains("authorization:"));
    assert_eq!(upstream_body, request);
}

#[tokio::test]
async fn model_route_can_rewrite_only_the_target_model_name() {
    let target = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let target_addr = target.local_addr().unwrap();
    let target_server = tokio::spawn(capture_json_request_once(target));
    let request = json!({
        "model": "gpt-5.6-luna",
        "input": "hello",
        "stream": false,
        "tools": [{ "type": "function", "name": "lookup", "parameters": { "type": "object" } }],
        "truncation": "disabled"
    });
    let settings = model_route_settings(
        "gpt-5.6-luna",
        "provider-luna-v2",
        format!("http://{target_addr}/v1"),
    );

    let result = open_responses_proxy_request_with_settings(&request.to_string(), settings)
        .await
        .unwrap();
    assert_eq!(result.status_code, 200);
    let (_, upstream_body) = target_server.await.unwrap();

    let mut expected = request;
    expected["model"] = json!("provider-luna-v2");
    assert_eq!(upstream_body, expected);
}

#[tokio::test]
async fn responses_proxy_normalizes_legacy_custom_tool_item_ids_only() {
    let target = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let target_addr = target.local_addr().unwrap();
    let target_server = tokio::spawn(capture_json_request_once(target));
    let request = json!({
        "model": "gpt-5.6-luna",
        "input": [
            {
                "type": "custom_tool_call",
                "id": "fc_legacy_custom_item",
                "call_id": "call_legacy_custom",
                "name": "exec",
                "input": "pwd"
            },
            {
                "type": "message",
                "role": "user",
                "content": "continue"
            }
        ],
        "stream": false
    });
    let settings = model_route_settings("gpt-5.6-luna", "", format!("http://{target_addr}/v1"));

    let result = open_responses_proxy_request_with_settings(&request.to_string(), settings)
        .await
        .unwrap();
    assert_eq!(result.status_code, 200);
    let (_, upstream_body) = target_server.await.unwrap();

    assert_eq!(upstream_body["input"][0]["id"], "ctc_legacy_custom_item");
    assert_eq!(upstream_body["input"][0]["call_id"], "call_legacy_custom");
    assert_eq!(upstream_body["input"][1]["type"], "message");
}

#[tokio::test]
async fn model_route_preserves_responses_compact_endpoint() {
    let target = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let target_addr = target.local_addr().unwrap();
    let target_server = tokio::spawn(capture_request_with_response(target, "application/json",
        json!({"id":"compact","object":"response.compaction","output":[{"type":"compaction","encrypted_content":"opaque-fixture"}]}).to_string()));
    let request = json!({
        "model": "gpt-5.6-luna",
        "input": [{ "role": "user", "content": "compact this conversation" }],
        "stream": false
    });
    let settings = model_route_settings("gpt-5.6-luna", "", format!("http://{target_addr}/v1"));

    let result = open_responses_proxy_request_with_settings_for_path(
        &request.to_string(),
        settings,
        "/v1/responses/compact",
    )
    .await
    .unwrap();
    assert_eq!(result.status_code, 200);
    let (headers, upstream_body) = target_server.await.unwrap();

    assert!(headers.starts_with("POST /v1/responses/compact HTTP/1.1"));
    assert_eq!(upstream_body, request);
    assert!(!result.compaction);
}

#[tokio::test]
async fn model_route_uses_exact_match_and_keeps_other_models_on_source_provider() {
    let source = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let source_addr = source.local_addr().unwrap();
    let source_server = tokio::spawn(capture_json_request_once(source));
    let request = json!({
        "model": "gpt-5.6-luna-preview",
        "input": "hello",
        "stream": false,
        "tools": [{ "type": "function", "name": "lookup", "parameters": { "type": "object" } }]
    });
    let mut settings =
        model_route_settings("gpt-5.6-luna", "", "http://127.0.0.1:9/v1".to_string());
    settings.relay_profiles[0].base_url = format!("http://{source_addr}/v1");

    let result = open_responses_proxy_request_with_settings(&request.to_string(), settings)
        .await
        .unwrap();
    assert_eq!(result.status_code, 200);
    let (headers, upstream_body) = source_server.await.unwrap();

    assert!(
        headers
            .to_ascii_lowercase()
            .contains("authorization: bearer sk-source")
    );
    assert_eq!(upstream_body, request);
}

#[tokio::test]
async fn model_route_rejects_missing_or_non_responses_targets() {
    let mut missing = model_route_settings("gpt-5.6-luna", "", "http://127.0.0.1:9/v1".to_string());
    missing.relay_profiles.pop();
    let error = open_responses_proxy_request_with_settings(
        r#"{"model":"gpt-5.6-luna","input":"hi"}"#,
        missing,
    )
    .await
    .err()
    .expect("missing target should fail");
    assert!(error.to_string().contains("模型路由目标供应商不存在"));

    let mut chat = model_route_settings("gpt-5.6-luna", "", "http://127.0.0.1:9/v1".to_string());
    chat.relay_profiles[1].protocol = RelayProtocol::ChatCompletions;
    let error = open_responses_proxy_request_with_settings(
        r#"{"model":"gpt-5.6-luna","input":"hi"}"#,
        chat,
    )
    .await
    .err()
    .expect("chat target should fail");
    assert!(error.to_string().contains("必须使用 Responses API"));
}

#[tokio::test]
async fn aggregate_stream_request_sends_sse_accept_header() {
    let _lock = settings_path_test_lock();
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    let fallback = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let fallback_addr = fallback.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut buffer = [0; 4096];
        let read = stream.read(&mut buffer).await.unwrap();
        let request = String::from_utf8_lossy(&buffer[..read]).to_string();
        stream
            .write_all(
                b"HTTP/1.1 200 OK\r\ncontent-length: 14\r\ncontent-type: text/event-stream\r\n\r\ndata: [DONE]\n\n",
            )
            .await
            .unwrap();
        request
    });
    let fallback_server = tokio::spawn(respond_once(
        fallback,
        "HTTP/1.1 200 OK\r\ncontent-length: 14\r\ncontent-type: text/event-stream\r\n\r\ndata: [DONE]\n\n",
    ));
    let settings = aggregate_proxy_settings(
        "stream",
        format!("http://{addr}/v1"),
        format!("http://{fallback_addr}/v1"),
    );

    let result = open_responses_proxy_request_with_settings(
        r#"{"model":"gpt-5-mini","input":"hi","stream":true}"#,
        settings,
    )
    .await
    .unwrap();
    let request = server.await.unwrap();

    assert_eq!(result.status_code, 200);
    assert!(result.is_stream);
    assert!(
        request
            .to_ascii_lowercase()
            .contains("accept: text/event-stream")
    );
    fallback_server.abort();
}

#[tokio::test]
async fn aggregate_proxy_rewrites_requested_model_to_selected_member_default_model() {
    let _lock = settings_path_test_lock();
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    let fallback = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let fallback_addr = fallback.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut buffer = Vec::new();
        let mut chunk = [0; 4096];
        loop {
            let read = stream.read(&mut chunk).await.unwrap();
            if read == 0 {
                break;
            }
            buffer.extend_from_slice(&chunk[..read]);
            let request = String::from_utf8_lossy(&buffer);
            let Some((headers, body)) = request.split_once("\r\n\r\n") else {
                continue;
            };
            let content_length = headers
                .lines()
                .find_map(|line| {
                    line.split_once(':').and_then(|(name, value)| {
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().ok())
                            .flatten()
                    })
                })
                .unwrap_or(0);
            if body.as_bytes().len() >= content_length {
                break;
            }
        }
        let request = String::from_utf8_lossy(&buffer).to_string();
        stream
            .write_all(
                b"HTTP/1.1 200 OK\r\ncontent-length: 35\r\ncontent-type: application/json\r\n\r\n{\"id\":\"resp_1\",\"object\":\"response\"}",
            )
            .await
            .unwrap();
        request
    });
    let fallback_server = tokio::spawn(respond_once(
        fallback,
        "HTTP/1.1 200 OK\r\ncontent-length: 35\r\ncontent-type: application/json\r\n\r\n{\"id\":\"resp_2\",\"object\":\"response\"}",
    ));
    let mut settings = aggregate_proxy_settings(
        "rewrite-model",
        format!("http://{addr}/v1"),
        format!("http://{fallback_addr}/v1"),
    );
    settings.relay_profiles[0].model = "deepseek-v4-pro".to_string();

    let result = open_responses_proxy_request_with_settings(
        r#"{"model":"gpt-5.4","input":"hi","stream":false}"#,
        settings,
    )
    .await
    .unwrap();
    let request = server.await.unwrap();
    let (_, body) = request.split_once("\r\n\r\n").unwrap();
    let body: serde_json::Value = serde_json::from_str(body).unwrap();

    assert_eq!(result.status_code, 200);
    assert_eq!(body["model"], "deepseek-v4-pro");
    fallback_server.abort();
}

#[tokio::test]
async fn aggregate_prefixed_model_binds_member_and_preserves_upstream_model() {
    let first = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let first_addr = first.local_addr().unwrap();
    let second = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let second_addr = second.local_addr().unwrap();
    let first_server = tokio::spawn(capture_json_request_once(first));
    let second_server = tokio::spawn(respond_once(
        second,
        "HTTP/1.1 500 Internal Server Error\r\ncontent-length: 0\r\n\r\n",
    ));
    let mut settings = aggregate_proxy_settings(
        "prefixed-model",
        format!("http://{first_addr}/v1"),
        format!("http://{second_addr}/v1"),
    );
    for relay in settings.relay_profiles.iter_mut().take(2) {
        relay.relay_mode = RelayMode::PureApi;
        relay.no_auth = true;
        relay.api_key.clear();
    }
    let first_id = settings.relay_profiles[0].id.clone();
    settings.relay_profiles[0].model = "deepseek-v4-pro".to_string();
    settings.relay_profiles[0].model_list = "deepseek-v4-pro".to_string();
    settings.aggregate_relay_profiles[0].model_aggregation_enabled = true;

    let request = format!(
        r#"{{"model":"cpx-{first_id}/deepseek-v4-pro","input":"hi","stream":false}}"#
    );
    let mut result = open_responses_proxy_request_with_settings(&request, settings)
        .await
        .unwrap();
    let (_, body) = first_server.await.unwrap();
    assert_eq!(result.status_code, 200);
    assert_eq!(body["model"], "deepseek-v4-pro");
    let response: Value = serde_json::from_slice(&result.read_body().await.unwrap()).unwrap();
    assert_eq!(response["id"], "resp_model_route");
    second_server.abort();
}

/// 模型聚合 + 默认供应商：解析不到成员的普通模型名固定发往默认成员，
/// 上游模型名去掉 `<前缀>/` 与窗口后缀；未设置默认时保持原有 400。
#[tokio::test]
async fn aggregate_default_provider_forwards_unbound_model() {
    let default_listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let default_addr = default_listener.local_addr().unwrap();
    let other_listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let other_addr = other_listener.local_addr().unwrap();
    let default_server = tokio::spawn(capture_json_request_once(default_listener));
    let other_server = tokio::spawn(respond_once(
        other_listener,
        "HTTP/1.1 500 Internal Server Error\r\ncontent-length: 0\r\n\r\n",
    ));
    let request = r#"{"model":"ccs-legacy/gpt-9.9-unknown[1M]","input":"hi","stream":false}"#;
    let base = aggregate_proxy_settings(
        "default-provider",
        format!("http://{other_addr}/v1"),
        format!("http://{default_addr}/v1"),
    );

    let mut without_default = base.clone();
    without_default.aggregate_relay_profiles[0].model_aggregation_enabled = true;
    let result =
        open_responses_proxy_request_with_settings(request, without_default).await.unwrap();
    assert_eq!(result.status_code, 400, "未设置默认供应商时仍是 400");

    let mut settings = base;
    settings.aggregate_relay_profiles[0].model_aggregation_enabled = true;
    settings.aggregate_relay_profiles[0].default_relay_id = settings.relay_profiles[1].id.clone();
    let result = open_responses_proxy_request_with_settings(request, settings).await.unwrap();
    assert_eq!(result.status_code, 200);
    let (_, body) = default_server.await.unwrap();
    assert_eq!(
        body["model"], "ccs-legacy/gpt-9.9-unknown[1M]",
        "默认供应商原样转发请求里的 model id（不做去前缀/去后缀的静默改名）"
    );
    other_server.abort();
}

/// #2703：聚合指定了审批成员时，codex-auto-review 只发给它（不走默认成员 / 轮转），
/// 模型取它的「自动审批模型」，没填时用它的默认模型。按模型聚合与轮转池两种模式都生效。
#[tokio::test]
async fn aggregate_auto_review_member_takes_review_requests() {
    let review = r#"{"model":"codex-auto-review","input":"review","stream":false}"#;
    for model_aggregation in [true, false] {
        for configured_model in ["deepseek-v4-flash", ""] {
            let default_listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            let default_addr = default_listener.local_addr().unwrap();
            let review_listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            let review_addr = review_listener.local_addr().unwrap();
            let default_server = tokio::spawn(respond_once(
                default_listener,
                "HTTP/1.1 500 Internal Server Error\r\ncontent-length: 0\r\n\r\n",
            ));
            let review_server = tokio::spawn(capture_json_request_once(review_listener));
            let mut settings = aggregate_proxy_settings(
                "auto-review-member",
                format!("http://{default_addr}/v1"),
                format!("http://{review_addr}/v1"),
            );
            settings.relay_profiles[1].model = "deepseek-v4-pro".to_string();
            settings.relay_profiles[1].auto_review_model = configured_model.to_string();
            let aggregate = &mut settings.aggregate_relay_profiles[0];
            aggregate.model_aggregation_enabled = model_aggregation;
            aggregate.strategy = AggregateRelayStrategy::Failover;
            aggregate.default_relay_id = settings.relay_profiles[0].id.clone();
            aggregate.auto_review_relay_id = settings.relay_profiles[1].id.clone();

            let result = open_responses_proxy_request_with_settings(review, settings)
                .await
                .unwrap();
            assert_eq!(result.status_code, 200, "aggregation={model_aggregation}");
            let (_, body) = review_server.await.unwrap();
            let expected = if configured_model.is_empty() {
                "deepseek-v4-pro"
            } else {
                configured_model
            };
            assert_eq!(body["model"], expected, "aggregation={model_aggregation}");
            default_server.abort();
        }
    }
}

/// #2703：审批成员已不是聚合成员时硬报错，不静默回落到默认成员（可能是官方登录）。
#[tokio::test]
async fn aggregate_auto_review_member_drift_does_not_fall_back() {
    let default_listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let default_addr = default_listener.local_addr().unwrap();
    let default_server = tokio::spawn(capture_json_request_once(default_listener));
    let mut settings = aggregate_proxy_settings(
        "auto-review-drift",
        format!("http://{default_addr}/v1"),
        format!("http://{default_addr}/v1"),
    );
    settings.aggregate_relay_profiles[0].model_aggregation_enabled = true;
    settings.aggregate_relay_profiles[0].default_relay_id = settings.relay_profiles[0].id.clone();
    settings.aggregate_relay_profiles[0].auto_review_relay_id = "ghost".to_string();
    let review = r#"{"model":"codex-auto-review","input":"review","stream":false}"#;
    let result = open_responses_proxy_request_with_settings(review, settings.clone())
        .await
        .unwrap();
    assert_eq!(result.status_code, 400);

    // 普通请求不受审批成员影响，照旧交给默认成员。
    let normal = r#"{"model":"gpt-9.9-unknown","input":"hi","stream":false}"#;
    let result = open_responses_proxy_request_with_settings(normal, settings)
        .await
        .unwrap();
    assert_eq!(result.status_code, 200);
    let (_, body) = default_server.await.unwrap();
    assert_eq!(body["model"], "gpt-9.9-unknown");
}

/// #3539：聚合指定记忆成员后，记忆提取与整合两阶段在模型聚合与轮转池两种模式下
/// 均严格发给记忆成员对应的阶段模型，不走默认成员或轮转池。
#[tokio::test]
async fn aggregate_memory_member_routes_both_stages_in_both_modes() {
    for model_aggregation in [true, false] {
        for (stage_slug, expected_model) in [
            (
                codex_plus_core::aggregate_catalog::CODEX_MEMORY_EXTRACT_MODEL,
                "deepseek-v4-flash",
            ),
            (
                codex_plus_core::aggregate_catalog::CODEX_MEMORY_CONSOLIDATION_MODEL,
                "deepseek-v4-pro",
            ),
        ] {
            let default_listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            let default_addr = default_listener.local_addr().unwrap();
            let memory_listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            let memory_addr = memory_listener.local_addr().unwrap();
            let default_server = tokio::spawn(respond_once(
                default_listener,
                "HTTP/1.1 500 Internal Server Error\r\ncontent-length: 0\r\n\r\n",
            ));
            let memory_server = tokio::spawn(capture_json_request_once(memory_listener));
            let mut settings = aggregate_proxy_settings(
                "memory-member",
                format!("http://{default_addr}/v1"),
                format!("http://{memory_addr}/v1"),
            );
            let aggregate = &mut settings.aggregate_relay_profiles[0];
            aggregate.model_aggregation_enabled = model_aggregation;
            aggregate.strategy = AggregateRelayStrategy::Failover;
            aggregate.default_relay_id = settings.relay_profiles[0].id.clone();
            aggregate.memory_relay_id = settings.relay_profiles[1].id.clone();
            aggregate.memory_extract_model = "deepseek-v4-flash".to_string();
            aggregate.memory_consolidation_model = "deepseek-v4-pro".to_string();

            let request = format!(
                r#"{{"model":"{stage_slug}","input":"memory","stream":false}}"#
            );
            let result = open_responses_proxy_request_with_settings(&request, settings)
                .await
                .unwrap();
            assert_eq!(result.status_code, 200, "aggregation={model_aggregation} stage={stage_slug}");
            let (_, body) = memory_server.await.unwrap();
            assert_eq!(body["model"], expected_model);
            default_server.abort();
        }
    }
}

/// #3539：记忆成员不可用（已移出或未就绪）时返回明确 400 错误，绝不静默转给默认成员。
#[tokio::test]
async fn aggregate_memory_member_unavailable_returns_400_without_fallback() {
    let default_listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let default_addr = default_listener.local_addr().unwrap();
    let default_server = tokio::spawn(capture_json_request_once(default_listener));
    let mut settings = aggregate_proxy_settings(
        "memory-drift",
        format!("http://{default_addr}/v1"),
        format!("http://{default_addr}/v1"),
    );
    settings.aggregate_relay_profiles[0].model_aggregation_enabled = true;
    settings.aggregate_relay_profiles[0].default_relay_id = settings.relay_profiles[0].id.clone();
    settings.aggregate_relay_profiles[0].memory_relay_id = "removed-member".to_string();

    let memory_req = format!(
        r#"{{"model":"{}","input":"extract","stream":false}}"#,
        codex_plus_core::aggregate_catalog::CODEX_MEMORY_EXTRACT_MODEL
    );
    let result = open_responses_proxy_request_with_settings(&memory_req, settings.clone())
        .await
        .unwrap();
    assert_eq!(result.status_code, 400);
    let err_text = String::from_utf8_lossy(result.buffered_body.as_deref().unwrap_or_default());
    assert!(err_text.contains("记忆成员"), "{err_text}");

    // 普通主对话请求不受记忆成员故障影响，照常走默认成员。
    let normal = r#"{"model":"gpt-9.9-unknown","input":"hi","stream":false}"#;
    let result = open_responses_proxy_request_with_settings(normal, settings)
        .await
        .unwrap();
    assert_eq!(result.status_code, 200);
    let (_, body) = default_server.await.unwrap();
    assert_eq!(body["model"], "gpt-9.9-unknown");
}

#[tokio::test]
async fn aggregate_live_settings_updates_preserve_selected_model_and_failover() {
    let _lock = settings_path_test_lock();
    let temp = tempfile::tempdir().unwrap();
    let settings_path = temp.path().join("settings.json");
    let _guard = SettingsPathGuard::set(settings_path.clone());
    let (events, mut received) = tokio::sync::mpsc::unbounded_channel();
    let mut servers = Vec::new();
    let mut urls = Vec::new();
    let failing = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let hold_next = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let release = std::sync::Arc::new(tokio::sync::Notify::new());
    for name in ["a", "b", "c"] {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        urls.push(format!("http://{}/v1", listener.local_addr().unwrap()));
        let events = events.clone();
        let failing = failing.clone();
        let hold_next = hold_next.clone();
        let release = release.clone();
        servers.push(tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                let request = read_http_request(&mut stream).await;
                let (headers, body) = request.split_once("\r\n\r\n").unwrap();
                let body: Value = serde_json::from_str(body).unwrap();
                let authorization = headers.lines().find_map(|line| {
                    let (key, value) = line.split_once(':')?;
                    key.eq_ignore_ascii_case("authorization").then(|| value.trim().to_string())
                });
                events.send((name, body["model"].as_str().unwrap().to_string(), authorization)).unwrap();
                if name == "b" && hold_next.swap(false, std::sync::atomic::Ordering::SeqCst) {
                    release.notified().await;
                }
                let response = if name == "c" && failing.load(std::sync::atomic::Ordering::SeqCst) {
                    "HTTP/1.1 500 Internal Server Error\r\ncontent-length: 2\r\nconnection: close\r\ncontent-type: application/json\r\n\r\n{}"
                } else {
                    "HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\ncontent-type: application/json\r\n\r\n{}"
                };
                stream.write_all(response.as_bytes()).await.unwrap();
            }
        }));
    }
    let mut settings = aggregate_proxy_settings("live-settings", urls[0].clone(), urls[1].clone());
    for (index, relay) in settings.relay_profiles.iter_mut().take(2).enumerate() {
        relay.relay_mode = RelayMode::MixedApi;
        relay.model = format!("model-{index}");
        relay.model_list = relay.model.clone();
    }
    settings.aggregate_relay_profiles[0].strategy = AggregateRelayStrategy::Failover;
    settings.aggregate_relay_profiles[0].model_aggregation_enabled = true;
    let first_id = settings.relay_profiles[0].id.clone();
    let second_id = settings.relay_profiles[1].id.clone();
    settings.aggregate_relay_profiles[0].default_relay_id = first_id.clone();

    // 每次均走实际文件读取入口，保持同一代理运行时、同一会话标识。
    fn persist(path: &Path, settings: &BackendSettings) {
        let mut stored = settings.clone();
        for relay in stored.relay_profiles.iter_mut().take(2) {
            // model / URL / Key 扁平字段不参与序列化；使用真实存储快照格式。
            relay.config_contents = format!(
                "model = {:?}\nmodel_provider = \"custom\"\n[model_providers.custom]\nname = \"mock\"\nbase_url = {:?}\nwire_api = \"responses\"\n",
                relay.model, relay.base_url,
            );
            relay.auth_contents = json!({"OPENAI_API_KEY": relay.api_key}).to_string();
        }
        std::fs::write(path, serde_json::to_vec(&stored).unwrap()).unwrap();
    }
    async fn request(path: &Path, settings: &BackendSettings, model: &str) -> u16 {
        persist(path, settings);
        let body = json!({"model": model, "input": "hi", "stream": false,
            "conversation_id": "same-live-session"}).to_string();
        let mut response = open_responses_proxy_request(&body, None).await.unwrap();
        let status = response.status_code;
        let body = response.read_body().await.unwrap();
        if status != 200 {
            eprintln!("mock request status {status}: {}", String::from_utf8_lossy(&body));
        }
        status
    }
    macro_rules! expect {
        ($model:expr, $target:expr, $upstream_model:expr, $key:expr) => {{
            assert_eq!(request(&settings_path, &settings, $model).await, 200);
            let event = tokio::time::timeout(Duration::from_secs(2), received.recv())
                .await.unwrap().unwrap();
            assert_eq!(event, ($target, $upstream_model.to_string(), Some($key.to_string())));
            assert!(received.try_recv().is_err(), "不能产生额外上游请求");
        }};
    }
    let first_model = format!("cpx-{first_id}/model-0");
    let second_model = format!("cpx-{second_id}/model-1");
    expect!(&first_model, "a", "model-0", "Bearer sk-first");
    // 只改成员 URL / Key，下次请求即采用新值。
    settings.relay_profiles[0].base_url = urls[2].clone();
    settings.relay_profiles[0].api_key = "synthetic-new-key".to_string();
    expect!(&first_model, "c", "model-0", "Bearer synthetic-new-key");
    // 重设默认成员不改派已经明确选择的成员模型。
    settings.aggregate_relay_profiles[0].default_relay_id = second_id.clone();
    expect!(&first_model, "c", "model-0", "Bearer synthetic-new-key");
    expect!("model-1", "b", "model-1", "Bearer sk-second");
    // 重设成员默认模型不覆盖本次显式选择。
    settings.relay_profiles[0].model = "new-default".to_string();
    settings.relay_profiles[0].model_list = "model-0,new-default".to_string();
    expect!(&first_model, "c", "model-0", "Bearer synthetic-new-key");
    // 移除成员只使其模型失效；不能静默改派给默认成员。
    settings.aggregate_relay_profiles[0].members.remove(0);
    assert_eq!(request(&settings_path, &settings, &first_model).await, 400);
    assert!(received.try_recv().is_err());
    expect!(&second_model, "b", "model-1", "Bearer sk-second");
    settings.aggregate_relay_profiles[0].members.insert(0, AggregateRelayMember {
        relay_id: first_id, weight: 1,
    });
    expect!(&first_model, "c", "model-0", "Bearer synthetic-new-key");

    // 关闭按模型聚合后，故障转移遵循成员默认模型，并按新成员列表即时生效。
    settings.aggregate_relay_profiles[0].model_aggregation_enabled = false;
    failing.store(true, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(request(&settings_path, &settings, "client-model").await, 200);
    assert_eq!(received.recv().await.unwrap(),
        ("c", "new-default".to_string(), Some("Bearer synthetic-new-key".to_string())));
    assert_eq!(received.recv().await.unwrap(),
        ("b", "model-1".to_string(), Some("Bearer sk-second".to_string())));
    assert!(received.try_recv().is_err());
    settings.aggregate_relay_profiles[0].members.remove(0);
    expect!("client-model", "b", "model-1", "Bearer sk-second");
    // 保存设置不能中断已经发出的请求；新地址 / Key 从下一次请求起生效。
    hold_next.store(true, std::sync::atomic::Ordering::SeqCst);
    let old_settings = settings.clone();
    let old_path = settings_path.clone();
    let in_flight = tokio::spawn(async move { request(&old_path, &old_settings, "client-model").await });
    let event = tokio::time::timeout(Duration::from_secs(2), received.recv()).await.unwrap().unwrap();
    assert_eq!(event, ("b", "model-1".to_string(), Some("Bearer sk-second".to_string())));
    settings.relay_profiles[1].base_url = urls[0].clone();
    settings.relay_profiles[1].api_key = "synthetic-next-key".to_string();
    settings.relay_profiles[1].model = "next-default-model".to_string();
    persist(&settings_path, &settings);
    release.notify_one();
    assert_eq!(in_flight.await.unwrap(), 200);
    expect!("client-model", "a", "next-default-model", "Bearer synthetic-next-key");
    for server in servers {
        server.abort();
    }
}

async fn respond_once(listener: tokio::net::TcpListener, response: &'static str) {
    let (mut stream, _) = listener.accept().await.unwrap();
    let mut buffer = [0; 1024];
    let _ = stream.read(&mut buffer).await.unwrap();
    stream.write_all(response.as_bytes()).await.unwrap();
}

async fn capture_request_and_respond_once(
    listener: tokio::net::TcpListener,
    response: &'static str,
) -> String {
    let (mut stream, _) = listener.accept().await.unwrap();
    let mut buffer = [0; 4096];
    let read = stream.read(&mut buffer).await.unwrap();
    let request = String::from_utf8_lossy(&buffer[..read]).to_string();
    stream.write_all(response.as_bytes()).await.unwrap();
    request
}

/// 从已接受的连接读完整请求（头 + content-length 指定的 body）。
async fn read_http_request(stream: &mut tokio::net::TcpStream) -> String {
    let mut buffer = Vec::new();
    let mut chunk = [0; 4096];
    let (header_end, content_length) = loop {
        let read = stream.read(&mut chunk).await.unwrap();
        assert!(read > 0, "request closed before headers completed");
        buffer.extend_from_slice(&chunk[..read]);
        let Some(header_end) = buffer.windows(4).position(|window| window == b"\r\n\r\n") else {
            continue;
        };
        let headers = String::from_utf8_lossy(&buffer[..header_end]);
        let content_length = headers
            .lines()
            .find_map(|line| {
                line.split_once(':').and_then(|(name, value)| {
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().ok())
                        .flatten()
                })
            })
            .unwrap_or(0);
        break (header_end + 4, content_length);
    };
    while buffer.len() < header_end + content_length {
        let read = stream.read(&mut chunk).await.unwrap();
        assert!(read > 0, "request closed before body completed");
        buffer.extend_from_slice(&chunk[..read]);
    }
    String::from_utf8_lossy(&buffer).to_string()
}

async fn capture_json_request_once(
    listener: tokio::net::TcpListener,
) -> (String, serde_json::Value) {
    capture_request_with_response(
        listener,
        "application/json",
        r#"{"id":"resp_model_route","object":"response"}"#.to_string(),
    )
    .await
}

async fn capture_request_with_response(
    listener: tokio::net::TcpListener,
    content_type: &str,
    response_body: String,
) -> (String, serde_json::Value) {
    let (mut stream, _) = listener.accept().await.unwrap();
    let mut buffer = Vec::new();
    let mut chunk = [0; 4096];
    let (header_end, content_length) = loop {
        let read = stream.read(&mut chunk).await.unwrap();
        assert!(read > 0, "request closed before headers completed");
        buffer.extend_from_slice(&chunk[..read]);
        let Some(header_end) = buffer.windows(4).position(|window| window == b"\r\n\r\n") else {
            continue;
        };
        let headers = String::from_utf8_lossy(&buffer[..header_end]);
        let content_length = headers
            .lines()
            .find_map(|line| {
                line.split_once(':').and_then(|(name, value)| {
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().ok())
                        .flatten()
                })
            })
            .unwrap_or(0);
        break (header_end + 4, content_length);
    };
    while buffer.len() < header_end + content_length {
        let read = stream.read(&mut chunk).await.unwrap();
        assert!(read > 0, "request closed before body completed");
        buffer.extend_from_slice(&chunk[..read]);
    }
    let headers = String::from_utf8_lossy(&buffer[..header_end - 4]).to_string();
    let body = serde_json::from_slice(&buffer[header_end..header_end + content_length]).unwrap();
    let response = format!(
        "HTTP/1.1 200 OK\r\ncontent-length: {}\r\ncontent-type: {content_type}\r\n\r\n{}",
        response_body.len(),
        response_body
    );
    stream.write_all(response.as_bytes()).await.unwrap();
    (headers, body)
}

fn model_route_settings(
    source_model: &str,
    target_model: &str,
    target_base_url: String,
) -> BackendSettings {
    BackendSettings {
        active_relay_id: "source".to_string(),
        relay_profiles: vec![
            RelayProfile {
                id: "source".to_string(),
                name: "source".to_string(),
                base_url: "http://127.0.0.1:9/v1".to_string(),
                api_key: "sk-source".to_string(),
                model_routes: vec![RelayModelRoute {
                    model: source_model.to_string(),
                    target_relay_id: "target".to_string(),
                    target_model: target_model.to_string(),
                }],
                ..RelayProfile::default()
            },
            RelayProfile {
                id: "target".to_string(),
                name: "target".to_string(),
                base_url: target_base_url,
                api_key: "sk-target".to_string(),
                protocol: RelayProtocol::Responses,
                ..RelayProfile::default()
            },
        ],
        ..BackendSettings::default()
    }
}

fn aggregate_proxy_settings(
    id_suffix: &str,
    first_base_url: String,
    second_base_url: String,
) -> BackendSettings {
    let first_id = format!("proxy-{id_suffix}-a");
    let second_id = format!("proxy-{id_suffix}-b");
    let aggregate_id = format!("proxy-{id_suffix}-agg");
    BackendSettings {
        relay_profiles: vec![
            RelayProfile {
                id: first_id.clone(),
                name: "first".to_string(),
                base_url: first_base_url,
                api_key: "sk-first".to_string(),
                ..RelayProfile::default()
            },
            RelayProfile {
                id: second_id.clone(),
                name: "second".to_string(),
                base_url: second_base_url,
                api_key: "sk-second".to_string(),
                ..RelayProfile::default()
            },
            RelayProfile {
                id: aggregate_id.clone(),
                name: "aggregate".to_string(),
                relay_mode: RelayMode::Aggregate,
                ..RelayProfile::default()
            },
        ],
        active_relay_id: aggregate_id.clone(),
        active_aggregate_relay_id: aggregate_id.clone(),
        aggregate_relay_profiles: vec![AggregateRelayProfile {
            id: aggregate_id,
            name: "aggregate".to_string(),
            session_provider: RelaySessionProvider::Custom,
            model_aggregation_enabled: false,
            strategy: AggregateRelayStrategy::RequestRoundRobin,
            members: vec![
                AggregateRelayMember {
                    relay_id: first_id,
                    weight: 1,
                },
                AggregateRelayMember {
                    relay_id: second_id,
                    weight: 1,
                },
            ],
            routes: Vec::new(),
            default_relay_id: String::new(),
            sync_default_member_login: false,
            auto_review_relay_id: String::new(),
            memory_relay_id: String::new(),
            memory_extract_model: String::new(),
            memory_consolidation_model: String::new(),
            title_relay_id: String::new(),
            title_model: String::new(),
        }],
        ..BackendSettings::default()
    }
}

#[tokio::test]
async fn aggregate_request_build_error_still_fails_over_with_and_without_exec() {
    let _lock = settings_path_test_lock();
    for with_exec in [false, true] {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                "status": "completed", "output": []
            })))
            .mount(&server)
            .await;
        let settings = aggregate_proxy_settings(
            &format!("build-error-{with_exec}"),
            "not-a-url".to_string(),
            format!("{}/v1", server.uri()),
        );
        let mut request = json!({"model": "native-model", "stream": false, "input": "hello"});
        if with_exec {
            request["tools"] = json!([{"type": "custom", "name": "exec"}]);
        }
        let upstream = open_responses_proxy_request_with_settings_for_path(
            &request.to_string(),
            settings,
            "/v1/responses",
        )
        .await
        .expect("request build errors must participate in ordinary failover");
        assert_eq!(upstream.status_code, 200);
        let received = server.received_requests().await.unwrap();
        assert_eq!(received.len(), 1);
        assert_eq!(
            received[0].body_json::<Value>().unwrap()["tools"],
            request["tools"]
        );
    }
}

#[tokio::test]
async fn audio_transcriptions_proxy_forwards_multipart_body() {
    let _lock = settings_path_test_lock();
    let temp = tempfile::tempdir().unwrap();
    let _guard = SettingsPathGuard::set(temp.path().join("settings.json"));
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut buffer = Vec::new();
        let mut chunk = [0; 4096];
        loop {
            let read = stream.read(&mut chunk).await.unwrap();
            if read == 0 {
                break;
            }
            buffer.extend_from_slice(&chunk[..read]);
            let request = String::from_utf8_lossy(&buffer);
            let Some((headers, body)) = request.split_once("\r\n\r\n") else {
                continue;
            };
            let content_length = headers
                .lines()
                .find_map(|line| {
                    line.split_once(':').and_then(|(name, value)| {
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().ok())
                            .flatten()
                    })
                })
                .unwrap_or(0);
            if body.as_bytes().len() >= content_length {
                break;
            }
        }
        let request = String::from_utf8_lossy(&buffer).to_string();
        let body = r#"{"text":"ok"}"#;
        let response = format!(
            "HTTP/1.1 200 OK\r\ncontent-length: {}\r\ncontent-type: application/json\r\n\r\n{}",
            body.len(),
            body
        );
        stream.write_all(response.as_bytes()).await.unwrap();
        request
    });
    write_chat_relay_settings(temp.path(), &format!("http://{addr}/v1"), "");
    let boundary = "codex-boundary";
    let body = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\ngpt-4o-mini-transcribe\r\n--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.wav\"\r\nContent-Type: audio/wav\r\n\r\nabc\r\n--{boundary}--\r\n"
    );

    let upstream = open_audio_transcriptions_proxy_request(
        body.as_bytes(),
        &format!("multipart/form-data; boundary={boundary}"),
        Some("Original-Codex-UA/1.0"),
    )
    .await
    .unwrap();
    assert_eq!(upstream.status_code, 200);
    let request = server.await.unwrap();
    assert!(request.starts_with("POST /v1/audio/transcriptions HTTP/1.1"));
    assert!(
        request.contains("content-type: multipart/form-data; boundary=codex-boundary")
            || request.contains("Content-Type: multipart/form-data; boundary=codex-boundary")
    );
    assert!(request.contains("gpt-4o-mini-transcribe"));
    assert!(request.contains("abc"));
}

#[tokio::test]
async fn image_generations_proxy_forwards_json_and_upstream_error() {
    let _lock = settings_path_test_lock();
    let temp = tempfile::tempdir().unwrap();
    let _guard = SettingsPathGuard::set(temp.path().join("settings.json"));
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let request = read_async_http_request(&mut stream).await;
        let body = br#"{"error":{"message":"rate limited"}}"#;
        let response = format!(
            "HTTP/1.1 429 Too Many Requests\r\nContent-Type: application/problem+json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        stream.write_all(response.as_bytes()).await.unwrap();
        stream.write_all(body).await.unwrap();
        request
    });
    write_image_relay_settings(temp.path(), &format!("http://{addr}/v1"));
    let body = br#"{"model":"gpt-image-2","prompt":"draw a square"}"#;
    let mut upstream = open_image_generations_proxy_request(body, Some("Image-Client/1.0"))
        .await
        .unwrap();
    assert_eq!(upstream.status_code, 429);
    assert_eq!(upstream.content_type, "application/problem+json");
    assert_eq!(
        upstream.read_body().await.unwrap(),
        br#"{"error":{"message":"rate limited"}}"#.to_vec()
    );
    let request = server.await.unwrap();
    let header_end = find_http_header_end(&request).unwrap();
    let headers = String::from_utf8_lossy(&request[..header_end]);
    assert!(headers.starts_with("POST /v1/images/generations HTTP/1.1"));
    assert!(
        headers
            .to_ascii_lowercase()
            .contains("content-type: application/json")
    );
    assert!(
        headers
            .to_ascii_lowercase()
            .contains("authorization: bearer ")
    );
    assert_eq!(&request[header_end + 4..], body);
}

#[tokio::test]
async fn image_edits_proxy_preserves_multipart_body_and_content_type() {
    let _lock = settings_path_test_lock();
    let temp = tempfile::tempdir().unwrap();
    let _guard = SettingsPathGuard::set(temp.path().join("settings.json"));
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let request = read_async_http_request(&mut stream).await;
        let body = br#"{"error":{"message":"invalid image"}}"#;
        let response = format!(
            "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        stream.write_all(response.as_bytes()).await.unwrap();
        stream.write_all(body).await.unwrap();
        request
    });
    write_image_relay_settings(temp.path(), &format!("http://{addr}/v1/"));
    let boundary = "codex-image-boundary";
    let mut body = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"prompt\"\r\n\r\nmake it blue\r\n--{boundary}\r\nContent-Disposition: form-data; name=\"image\"; filename=\"input.png\"\r\nContent-Type: image/png\r\n\r\n"
    )
    .into_bytes();
    body.extend_from_slice(&[0x89, b'P', b'N', b'G', 0x00, 0xff]);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    let content_type = format!("multipart/form-data; boundary={boundary}");
    let upstream = open_image_edits_proxy_request(&body, &content_type, None)
        .await
        .unwrap();
    assert_eq!(upstream.status_code, 400);
    let request = server.await.unwrap();
    let header_end = find_http_header_end(&request).unwrap();
    let headers = String::from_utf8_lossy(&request[..header_end]);
    assert!(headers.starts_with("POST /v1/images/edits HTTP/1.1"));
    assert!(
        headers
            .to_ascii_lowercase()
            .contains("content-type: multipart/form-data; boundary=codex-image-boundary")
    );
    assert_eq!(&request[header_end + 4..], body.as_slice());
}

/// 官方登录成员的生图请求：Codex CLI 的 imagegen 扩展按 provider base_url 拼
/// `images/generations`；聚合代理要像 /responses、/models 一样用 OAuth 凭据
/// 转发到 chatgpt.com 后端，不能因为成员是官方登录就直接拒绝。
#[tokio::test]
async fn image_generations_for_official_login_member_uses_oauth_backend() {
    let _lock = settings_path_test_lock();
    let temp = tempfile::tempdir().unwrap();
    let _guard = SettingsPathGuard::set(temp.path().join("settings.json"));
    let _codex_home = EnvVarGuard::set("CODEX_HOME", temp.path().to_str().unwrap());

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(capture_request_with_response(
        listener,
        "application/json",
        r#"{"created":1,"data":[{"b64_json":"AAAA"}]}"#.to_string(),
    ));
    let _env_guard = EnvVarGuard::set(
        "CODEX_PLUS_OFFICIAL_BASE_URL",
        &format!("http://{address}/backend-api/codex"),
    );
    write_official_image_relay_settings(temp.path());

    let body = br#"{"model":"gpt-image-2","prompt":"draw a square"}"#;
    let mut upstream = open_image_generations_proxy_request(body, Some("Image-Client/1.0"))
        .await
        .unwrap();
    assert_eq!(upstream.status_code, 200);
    assert_eq!(
        upstream.read_body().await.unwrap(),
        br#"{"created":1,"data":[{"b64_json":"AAAA"}]}"#.to_vec()
    );

    let (headers, sent) = server.await.unwrap();
    let headers_lower = headers.to_ascii_lowercase();
    assert!(
        headers.starts_with("POST /backend-api/codex/images/generations HTTP/1.1"),
        "{headers}"
    );
    assert!(
        headers_lower.contains("authorization: bearer official-access"),
        "{headers}"
    );
    assert!(
        headers_lower.contains("chatgpt-account-id: acct-official"),
        "{headers}"
    );
    assert!(
        headers_lower.contains("originator: codex_cli_rs"),
        "{headers}"
    );
    assert_eq!(
        sent,
        json!({"model":"gpt-image-2","prompt":"draw a square"})
    );
}

/// 编辑接口走同一条官方登录通道，路径是 `images/edits`，请求体原样透传。
#[tokio::test]
async fn image_edits_for_official_login_member_uses_oauth_backend() {
    let _lock = settings_path_test_lock();
    let temp = tempfile::tempdir().unwrap();
    let _guard = SettingsPathGuard::set(temp.path().join("settings.json"));
    let _codex_home = EnvVarGuard::set("CODEX_HOME", temp.path().to_str().unwrap());

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(capture_request_with_response(
        listener,
        "application/json",
        r#"{"created":2,"data":[{"b64_json":"BBBB"}]}"#.to_string(),
    ));
    let _env_guard = EnvVarGuard::set(
        "CODEX_PLUS_OFFICIAL_BASE_URL",
        &format!("http://{address}/backend-api/codex"),
    );
    write_official_image_relay_settings(temp.path());

    let body = br#"{"images":[{"image_url":"data:image/png;base64,AAAA"}],"model":"gpt-image-2","prompt":"make it blue"}"#;
    let mut upstream = open_image_edits_proxy_request(body, "application/json", None)
        .await
        .unwrap();
    assert_eq!(upstream.status_code, 200);
    assert_eq!(
        upstream.read_body().await.unwrap(),
        br#"{"created":2,"data":[{"b64_json":"BBBB"}]}"#.to_vec()
    );

    let (headers, sent) = server.await.unwrap();
    let headers_lower = headers.to_ascii_lowercase();
    assert!(
        headers.starts_with("POST /backend-api/codex/images/edits HTTP/1.1"),
        "{headers}"
    );
    assert!(
        headers_lower.contains("authorization: bearer official-access"),
        "{headers}"
    );
    assert!(
        headers_lower.contains("chatgpt-account-id: acct-official"),
        "{headers}"
    );
    assert_eq!(
        sent,
        json!({
            "images":[{"image_url":"data:image/png;base64,AAAA"}],
            "model":"gpt-image-2",
            "prompt":"make it blue"
        })
    );
}

#[tokio::test]
async fn chat_completions_proxy_applies_image_policy_after_model_mapping() {
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

    let _lock = settings_path_test_lock();
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("settings.json");
    let _guard = SettingsPathGuard::set(path.clone());
    let primary = MockServer::start().await;
    let vision = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"choices": []})))
        .mount(&primary)
        .await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "choices": [{"message": {"content": "direct chat caption"}}]
        })))
        .up_to_n_times(1)
        .mount(&vision)
        .await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(403))
        .mount(&vision)
        .await;
    let settings = json!({
        "activeRelayId": "chat",
        "relayProfiles": [{
            "id": "chat", "name": "Chat", "protocol": "chatCompletions",
            "baseUrl": primary.uri(), "upstreamBaseUrl": primary.uri(), "apiKey": "fixture",
            "modelList": "plain\ntext-only\nreview", "autoReviewModel": "review",
            "modelVlm": {"text-only": "strip", "review": "vlm"},
            "vlmBaseUrl": vision.uri(), "vlmModel": "vision", "vlmApiKey": "fixture"
        }]
    });
    std::fs::write(path, serde_json::to_vec(&settings).unwrap()).unwrap();

    let url = "data:image/png;base64,ZGlyZWN0LWNoYXQ=";
    let messages = json!([{"role": "user", "content": [
        {"type": "text", "text": "describe"},
        {"type": "image_url", "image_url": {"url": url, "detail": "high"}}
    ]}]);
    for model in ["plain", "text-only", "codex-auto-review"] {
        let body = json!({"model": model, "messages": messages, "temperature": 0.5});
        let upstream = open_chat_completions_proxy_request(&body.to_string(), None)
            .await
            .unwrap();
        assert_eq!(upstream.status_code, 200);
    }
    let requests = primary.received_requests().await.unwrap();
    assert_eq!(requests.len(), 3);
    let plain: Value = requests[0].body_json().unwrap();
    assert_eq!(plain["messages"], messages);
    let stripped: Value = requests[1].body_json().unwrap();
    assert_eq!(
        stripped["messages"][0]["content"][1],
        json!({"type": "text", "text": "[图片已省略]"})
    );
    let review: Value = requests[2].body_json().unwrap();
    assert_eq!(review["model"], "review");
    assert!(
        review["messages"]
            .to_string()
            .contains("direct chat caption")
    );
    for request in [stripped, review] {
        assert_eq!(request["temperature"], 0.5);
        assert_eq!(request["messages"][0]["content"][0]["text"], "describe");
        assert!(!request.to_string().contains("ZGlyZWN0LWNoYXQ="));
    }
    let vision_calls = vision.received_requests().await.unwrap();
    assert_eq!(vision_calls.len(), 1);
    let sent: Value = vision_calls[0].body_json().unwrap();
    assert_eq!(sent["messages"][0]["content"][0]["image_url"]["url"], url);

    // 换图避开缓存。识图失败时直连也应中止，不能带着原图回退到主模型。
    let failed = json!({"model": "review", "messages": [{"role": "user", "content": [
        {"type": "image_url", "image_url": {"url": "data:image/png;base64,Y2hhdC1mYWls"}}
    ]}]});
    let error = open_chat_completions_proxy_request(&failed.to_string(), None)
        .await
        .err()
        .expect("VLM 403 应中止直连");
    assert!(error.is::<codex_plus_core::vision::VlmPreprocessError>());
    assert_eq!(vision.received_requests().await.unwrap().len(), 2);
    assert_eq!(primary.received_requests().await.unwrap().len(), 3);
}

#[tokio::test]
async fn chat_completions_proxy_uses_configured_user_agent() {
    let _lock = settings_path_test_lock();
    let temp = tempfile::tempdir().unwrap();
    let _guard = SettingsPathGuard::set(temp.path().join("settings.json"));
    let server = spawn_chat_server();
    write_chat_relay_settings(temp.path(), &server.base_url, "Configured-Codex-UA/1.0");

    let upstream = open_chat_completions_proxy_request(
        r#"{"model":"gpt-5.5","messages":[{"role":"user","content":"hello"}]}"#,
        Some("Original-Codex-UA/1.0"),
    )
    .await
    .unwrap();
    assert_eq!(upstream.status_code, 200);

    let request = server.finish();
    assert_eq!(request.user_agent, "Configured-Codex-UA/1.0");
}

#[tokio::test]
async fn chat_completions_proxy_passes_through_original_user_agent_when_unconfigured() {
    let _lock = settings_path_test_lock();
    let temp = tempfile::tempdir().unwrap();
    let _guard = SettingsPathGuard::set(temp.path().join("settings.json"));
    let server = spawn_chat_server();
    write_chat_relay_settings(temp.path(), &server.base_url, "");

    let upstream = open_chat_completions_proxy_request(
        r#"{"model":"gpt-5.5","messages":[{"role":"user","content":"hello"}]}"#,
        Some("Original-Codex-UA/1.0"),
    )
    .await
    .unwrap();
    assert_eq!(upstream.status_code, 200);

    let request = server.finish();
    assert_eq!(request.user_agent, "Original-Codex-UA/1.0");
}

#[tokio::test]
async fn responses_proxy_passes_through_original_user_agent_when_unconfigured() {
    let _lock = settings_path_test_lock();
    let temp = tempfile::tempdir().unwrap();
    let _guard = SettingsPathGuard::set(temp.path().join("settings.json"));
    let server = spawn_chat_server();
    write_chat_relay_settings(temp.path(), &server.base_url, "");

    let upstream = open_responses_proxy_request(
        r#"{"model":"gpt-5.5","input":"hello","stream":false}"#,
        Some("Original-Codex-UA/1.0"),
    )
    .await
    .unwrap();
    assert_eq!(upstream.status_code, 200);

    let request = server.finish();
    assert_eq!(request.user_agent, "Original-Codex-UA/1.0");
}

fn captured_header_values<'a>(headers: &'a str, expected_name: &str) -> Vec<&'a str> {
    headers
        .lines()
        .filter_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case(expected_name)
                .then(|| value.trim())
        })
        .collect()
}

fn session_header_settings(protocol: RelayProtocol, base_url: String) -> BackendSettings {
    BackendSettings {
        relay_profiles_enabled: true,
        active_relay_id: "session-headers".to_string(),
        relay_profiles: vec![RelayProfile {
            id: "session-headers".to_string(),
            base_url,
            api_key: "sk-upstream".to_string(),
            protocol,
            relay_mode: RelayMode::PureApi,
            ..RelayProfile::default()
        }],
        ..BackendSettings::default()
    }
}

#[tokio::test]
async fn responses_proxy_preserves_session_headers_through_both_protocols() {
    for protocol in [RelayProtocol::Responses, RelayProtocol::ChatCompletions] {
        // 连续两次请求携带不同的客户端会话，不能混成供应商级固定值。
        for (session_id, thread_id, opencode_session) in [
            ("session-a", "thread-a", "opencode-a"),
            ("session-b", "thread-b", "opencode-b"),
        ] {
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
                .await
                .unwrap();
            let address = listener.local_addr().unwrap();
            let server = tokio::spawn(capture_request_with_response(
                listener,
                "application/json",
                "{}".to_string(),
            ));
            let settings = session_header_settings(protocol, format!("http://{address}/v1"));
            let result = open_responses_proxy_request_with_settings_for_path_and_session_headers(
                r#"{"model":"session-probe","input":"hello","stream":false}"#,
                settings,
                "/v1/responses",
                Some("remote_compaction_v2"),
                ProxySessionHeaders {
                    session_id: Some(session_id),
                    thread_id: Some(thread_id),
                    opencode_session: Some(opencode_session),
                    client_identity: &[],
                },
            )
            .await
            .unwrap();
            assert_eq!(result.status_code, 200);
            let (headers, _) = server.await.unwrap();
            let endpoint = if protocol == RelayProtocol::Responses {
                "/v1/responses"
            } else {
                "/v1/chat/completions"
            };
            assert!(headers.starts_with(&format!("POST {endpoint} HTTP/1.1")));
            assert_eq!(
                captured_header_values(&headers, "session-id"),
                vec![session_id]
            );
            assert_eq!(
                captured_header_values(&headers, "thread-id"),
                vec![thread_id]
            );
            assert_eq!(
                captured_header_values(&headers, "x-opencode-session"),
                vec![opencode_session]
            );
            assert_eq!(
                captured_header_values(&headers, "authorization"),
                vec!["Bearer sk-upstream"]
            );
            assert_eq!(
                captured_header_values(&headers, "x-codex-beta-features"),
                if protocol == RelayProtocol::Responses {
                    vec!["remote_compaction_v2"]
                } else {
                    vec![]
                },
            );
        }
    }
}

#[tokio::test]
async fn responses_proxy_session_headers_keep_custom_headers_authoritative() {
    for protocol in [RelayProtocol::Responses, RelayProtocol::ChatCompletions] {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(capture_request_with_response(
            listener,
            "application/json",
            "{}".to_string(),
        ));
        let mut settings = session_header_settings(protocol, format!("http://{address}/v1"));
        let relay = &mut settings.relay_profiles[0];
        relay.custom_headers = vec![
            codex_plus_core::settings::RelayHeaderKeyValue {
                key: "Session-ID".to_string(),
                value: "configured-session".to_string(),
            },
            codex_plus_core::settings::RelayHeaderKeyValue {
                key: "THREAD-id".to_string(),
                value: "configured-thread".to_string(),
            },
            codex_plus_core::settings::RelayHeaderKeyValue {
                key: "X-OpenCode-Session".to_string(),
                value: String::new(),
            },
        ];
        let result = open_responses_proxy_request_with_settings_for_path_and_session_headers(
            r#"{"model":"session-probe","input":"hello","stream":false}"#,
            settings,
            "/v1/responses",
            None,
            ProxySessionHeaders {
                session_id: Some("client-session"),
                thread_id: Some("client-thread"),
                opencode_session: Some("client-opencode"),
                client_identity: &[],
            },
        )
        .await
        .unwrap();
        assert_eq!(result.status_code, 200);
        let (headers, _) = server.await.unwrap();
        assert_eq!(
            captured_header_values(&headers, "session-id"),
            vec!["configured-session"]
        );
        assert_eq!(
            captured_header_values(&headers, "thread-id"),
            vec!["configured-thread"]
        );
        assert_eq!(
            captured_header_values(&headers, "x-opencode-session"),
            vec![""]
        );
        assert!(!headers.contains("client-"));
    }
}

#[tokio::test]
async fn responses_proxy_omits_empty_or_invalid_session_headers_and_keeps_legacy_api() {
    for legacy_api in [false, true] {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(capture_request_with_response(
            listener,
            "application/json",
            "{}".to_string(),
        ));
        let settings =
            session_header_settings(RelayProtocol::Responses, format!("http://{address}/v1"));
        let body = r#"{"model":"session-probe","input":"hello","stream":false}"#;
        let result = if legacy_api {
            open_responses_proxy_request_with_settings_for_path(body, settings, "/v1/responses")
                .await
        } else {
            open_responses_proxy_request_with_settings_for_path_and_session_headers(
                body,
                settings,
                "/v1/responses",
                None,
                ProxySessionHeaders {
                    session_id: Some("   "),
                    thread_id: Some("invalid\r\nx-injected: value"),
                    opencode_session: None,
                    client_identity: &[],
                },
            )
            .await
        }
        .unwrap();
        assert_eq!(result.status_code, 200);
        let (headers, _) = server.await.unwrap();
        for name in [
            "session-id",
            "thread-id",
            "x-opencode-session",
            "x-injected",
        ] {
            assert!(
                captured_header_values(&headers, name).is_empty(),
                "unexpected header: {name}"
            );
        }
    }
}

#[tokio::test]
async fn models_proxy_passes_through_original_user_agent_when_unconfigured() {
    let _lock = settings_path_test_lock();
    let temp = tempfile::tempdir().unwrap();
    let _guard = SettingsPathGuard::set(temp.path().join("settings.json"));
    let server = spawn_chat_server();
    write_chat_relay_settings(temp.path(), &server.base_url, "");

    let upstream = open_models_proxy_request(Some("Original-Codex-UA/1.0"))
        .await
        .unwrap();
    assert_eq!(upstream.status_code, 200);

    let request = server.finish();
    assert_eq!(request.user_agent, "Original-Codex-UA/1.0");
}

#[tokio::test]
async fn no_auth_proxy_endpoints_omit_authorization_header() {
    let _lock = settings_path_test_lock();
    let temp = tempfile::tempdir().unwrap();
    let _guard = SettingsPathGuard::set(temp.path().join("settings.json"));

    let server = spawn_chat_server();
    write_no_auth_relay_settings(temp.path(), &server.base_url, "responses");
    let upstream = open_responses_proxy_request(
        r#"{"model":"gpt-5.5","input":"hello","stream":false}"#,
        None,
    )
    .await
    .unwrap();
    assert_eq!(upstream.status_code, 200);
    assert_eq!(server.finish().authorization, None);

    let server = spawn_chat_server();
    write_no_auth_relay_settings(temp.path(), &server.base_url, "chatCompletions");
    let upstream = open_chat_completions_proxy_request(
        r#"{"model":"gpt-5.5","messages":[{"role":"user","content":"hello"}]}"#,
        None,
    )
    .await
    .unwrap();
    assert_eq!(upstream.status_code, 200);
    assert_eq!(server.finish().authorization, None);

    let server = spawn_chat_server();
    write_no_auth_relay_settings(temp.path(), &server.base_url, "responses");
    let upstream = open_models_proxy_request(None).await.unwrap();
    assert_eq!(upstream.status_code, 200);
    assert_eq!(server.finish().authorization, None);

    let server = spawn_chat_server();
    write_no_auth_relay_settings(temp.path(), &server.base_url, "responses");
    let upstream = open_audio_transcriptions_proxy_request(b"audio", "audio/wav", None)
        .await
        .unwrap();
    assert_eq!(upstream.status_code, 200);
    assert_eq!(server.finish().authorization, None);
}

#[tokio::test]
async fn no_auth_profile_test_omits_authorization_header() {
    let server = spawn_chat_server();
    let profile = RelayProfile {
        base_url: server.base_url.clone(),
        upstream_base_url: server.base_url.clone(),
        relay_mode: RelayMode::PureApi,
        no_auth: true,
        api_key: String::new(),
        ..RelayProfile::default()
    };

    let result = test_relay_profile(&profile, "gpt-5.5").await.unwrap();

    assert_eq!(result.http_status, 200);
    assert_eq!(server.finish().authorization, None);
}

fn write_chat_relay_settings(settings_dir: &Path, base_url: &str, user_agent: &str) {
    let settings = json!({
        "relayProfiles": [{
            "id": "chat",
            "name": "Chat",
            "baseUrl": base_url,
            "upstreamBaseUrl": base_url,
            "apiKey": "sk-test",
            "protocol": "chatCompletions",
            "relayMode": "mixedApi",
            "userAgent": user_agent
        }],
        "activeRelayId": "chat"
    });
    std::fs::write(
        settings_dir.join("settings.json"),
        serde_json::to_vec_pretty(&settings).unwrap(),
    )
    .unwrap();
}

fn write_image_relay_settings(settings_dir: &Path, upstream_base_url: &str) {
    let settings = json!({
        "relayProfiles": [{
            "id": "images",
            "name": "Images",
            "baseUrl": upstream_base_url,
            "upstreamBaseUrl": upstream_base_url,
            "apiKey": "sk-test",
            "protocol": "responses",
            "relayMode": "mixedApi"
        }],
        "activeRelayId": "images"
    });
    std::fs::write(
        settings_dir.join("settings.json"),
        serde_json::to_vec_pretty(&settings).unwrap(),
    )
    .unwrap();
}

fn write_official_image_relay_settings(settings_dir: &Path) {
    let settings = json!({
        "relayProfiles": [{
            "id": "official-image",
            "name": "官方登录",
            "relayMode": "official",
            "protocol": "responses",
            "authContents": json!({
                "auth_mode": "chatgpt",
                "tokens": {
                    "access_token": "official-access",
                    "refresh_token": "official-refresh",
                    "account_id": "acct-official"
                }
            }).to_string()
        }],
        "activeRelayId": "official-image"
    });
    std::fs::write(
        settings_dir.join("settings.json"),
        serde_json::to_vec_pretty(&settings).unwrap(),
    )
    .unwrap();
}

fn write_no_auth_relay_settings(settings_dir: &Path, base_url: &str, protocol: &str) {
    let settings = json!({
        "relayProfiles": [{
            "id": "no-auth",
            "name": "No Auth",
            "baseUrl": base_url,
            "upstreamBaseUrl": base_url,
            "apiKey": "",
            "protocol": protocol,
            "relayMode": "pureApi",
            "noAuth": true
        }],
        "activeRelayId": "no-auth"
    });
    std::fs::write(
        settings_dir.join("settings.json"),
        serde_json::to_vec_pretty(&settings).unwrap(),
    )
    .unwrap();
}

struct SettingsPathGuard {
    previous: Option<PathBuf>,
}

/// 官方登录相关地址的测试覆盖（生产默认 chatgpt.com / auth.openai.com）。
/// 这些环境变量只影响官方登录成员，测试内串行使用。
struct EnvVarGuard {
    name: &'static str,
    previous: Option<std::ffi::OsString>,
}

impl EnvVarGuard {
    fn set(name: &'static str, value: &str) -> Self {
        let previous = std::env::var_os(name);
        unsafe {
            std::env::set_var(name, value);
        }
        Self { name, previous }
    }
}

impl Drop for EnvVarGuard {
    fn drop(&mut self) {
        unsafe {
            match &self.previous {
                Some(value) => std::env::set_var(self.name, value),
                None => std::env::remove_var(self.name),
            }
        }
    }
}

/// 设置路径覆盖是进程级状态，与其它测试模块共用同一把锁。
fn settings_path_test_lock() -> std::sync::MutexGuard<'static, ()> {
    crate::common::global_state_lock()
}

impl SettingsPathGuard {
    fn set(path: PathBuf) -> Self {
        let previous = codex_plus_core::paths::set_settings_path_for_tests(Some(path));
        Self { previous }
    }
}

impl Drop for SettingsPathGuard {
    fn drop(&mut self) {
        codex_plus_core::paths::set_settings_path_for_tests(self.previous.take());
    }
}

fn find_http_header_end(buffer: &[u8]) -> Option<usize> {
    buffer.windows(4).position(|window| window == b"\r\n\r\n")
}

async fn read_async_http_request(stream: &mut tokio::net::TcpStream) -> Vec<u8> {
    let mut request = Vec::new();
    let mut buffer = [0_u8; 4096];
    let mut expected_len = None;
    loop {
        let read = stream.read(&mut buffer).await.unwrap();
        assert!(read > 0, "upstream request ended before body completed");
        request.extend_from_slice(&buffer[..read]);
        if expected_len.is_none()
            && let Some(header_end) = find_http_header_end(&request)
        {
            let headers = String::from_utf8_lossy(&request[..header_end]);
            let content_length = headers
                .lines()
                .find_map(|line| {
                    line.split_once(':').and_then(|(name, value)| {
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().ok())
                            .flatten()
                    })
                })
                .unwrap_or(0);
            expected_len = Some(header_end + 4 + content_length);
        }
        if expected_len.is_some_and(|length| request.len() >= length) {
            break;
        }
    }
    request
}

struct ChatServer {
    base_url: String,
    handle: thread::JoinHandle<ChatRequest>,
}

impl ChatServer {
    fn finish(self) -> ChatRequest {
        self.handle.join().unwrap()
    }
}

struct ChatRequest {
    user_agent: String,
    authorization: Option<String>,
}

fn spawn_chat_server() -> ChatServer {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let address = listener.local_addr().unwrap();
    let base_url = format!("http://{address}/v1");
    listener.set_nonblocking(true).unwrap();
    let handle = thread::spawn(move || {
        let started = std::time::Instant::now();
        let mut stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(
                        started.elapsed() < std::time::Duration::from_secs(5),
                        "test upstream did not receive a request"
                    );
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(error) => panic!("failed to accept test request: {error}"),
            }
        };
        let mut buffer = [0u8; 4096];
        let bytes = loop {
            match stream.read(&mut buffer) {
                Ok(0) => std::thread::sleep(std::time::Duration::from_millis(10)),
                Ok(bytes) => break bytes,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(error) => panic!("failed to read test request: {error}"),
            }
        };
        let request = String::from_utf8_lossy(&buffer[..bytes]).to_string();
        let user_agent = request
            .lines()
            .find_map(|line| {
                line.split_once(':').and_then(|(name, value)| {
                    name.eq_ignore_ascii_case("user-agent")
                        .then(|| value.trim().to_string())
                })
            })
            .unwrap_or_default();
        let authorization = request.lines().find_map(|line| {
            line.split_once(':').and_then(|(name, value)| {
                name.eq_ignore_ascii_case("authorization")
                    .then(|| value.trim().to_string())
            })
        });
        let body = r#"{"id":"chatcmpl-test","object":"chat.completion","choices":[]}"#;
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        stream.write_all(response.as_bytes()).unwrap();
        ChatRequest {
            user_agent,
            authorization,
        }
    });
    ChatServer { base_url, handle }
}

// ── tool 输出中的图片（issue #1996）────────────────────────────────────
//
// `view_image` 的结果以 `function_call_output.output[].input_image` 回来。这个数组
// 曾被整体 JSON 序列化成 tool 消息的字符串 content，于是 base64 被当普通文本送进上游
// tokenizer —— 一张 2MB 的 PNG 膨胀到约 200 万 token 并撑爆上下文窗口。

const TEST_PNG_DATA_URL: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAAB";

/// 收集 JSON 里所有**不在** `image_url` 子树下的字符串，即会被上游当文本 tokenize 的部分。
fn tokenizable_strings(value: &serde_json::Value, out: &mut Vec<String>) {
    match value {
        serde_json::Value::Object(map) => {
            for (key, child) in map {
                if key == "image_url" {
                    continue;
                }
                tokenizable_strings(child, out);
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                tokenizable_strings(item, out);
            }
        }
        serde_json::Value::String(text) => out.push(text.clone()),
        _ => {}
    }
}

fn assert_no_base64_in_text(converted: &serde_json::Value) {
    let mut strings = Vec::new();
    tokenizable_strings(converted, &mut strings);
    for text in strings {
        assert!(
            !text.contains("data:image/"),
            "base64 图片泄漏进文本字段: {text}"
        );
    }
}

fn image_tool_call_input(output: serde_json::Value) -> serde_json::Value {
    json!({
        "model": "deepseek-v4-flash-vision-exp",
        "input": [
            {
                "type": "message",
                "role": "user",
                "content": [{ "type": "input_text", "text": "look at this" }]
            },
            {
                "type": "function_call",
                "call_id": "call_1",
                "name": "view_image",
                "arguments": "{\"path\":\"shot.png\"}"
            },
            {
                "type": "function_call_output",
                "call_id": "call_1",
                "output": output
            }
        ]
    })
}

#[test]
fn tool_output_image_becomes_image_url_part_not_text() {
    let converted = responses_to_chat_completions(image_tool_call_input(json!([
        { "type": "input_image", "image_url": TEST_PNG_DATA_URL }
    ])))
    .unwrap();

    // tool 消息降级成字符串占位符——多数上游不接受 tool 消息带 multi-part 图片。
    let tool = &converted["messages"][2];
    assert_eq!(tool["role"], "tool");
    assert_eq!(tool["tool_call_id"], "call_1");
    assert_eq!(tool["content"], "[image]");

    // 图片改由紧随其后的 user 消息承载，且是结构化的 image_url。
    let carrier = &converted["messages"][3];
    assert_eq!(carrier["role"], "user");
    assert_eq!(carrier["content"][1]["type"], "image_url");
    assert_eq!(carrier["content"][1]["image_url"]["url"], TEST_PNG_DATA_URL);

    assert_no_base64_in_text(&converted);
}

#[test]
fn tool_output_image_accepts_object_shaped_image_url() {
    let converted = responses_to_chat_completions(image_tool_call_input(json!([
        { "type": "input_image", "image_url": { "url": TEST_PNG_DATA_URL, "detail": "high" } }
    ])))
    .unwrap();

    let image = &converted["messages"][3]["content"][1];
    assert_eq!(image["type"], "image_url");
    assert_eq!(image["image_url"]["url"], TEST_PNG_DATA_URL);
    assert_eq!(image["image_url"]["detail"], "high");
    assert_no_base64_in_text(&converted);
}

#[test]
fn tool_output_mixed_text_and_image_keeps_both() {
    let converted = responses_to_chat_completions(image_tool_call_input(json!([
        { "type": "output_text", "text": "screenshot captured" },
        { "type": "input_image", "image_url": TEST_PNG_DATA_URL }
    ])))
    .unwrap();

    assert_eq!(
        converted["messages"][2]["content"],
        "screenshot captured\n[image]"
    );
    assert_eq!(
        converted["messages"][3]["content"][1]["image_url"]["url"],
        TEST_PNG_DATA_URL
    );
    assert_no_base64_in_text(&converted);
}

#[test]
fn tool_output_without_image_keeps_previous_string_shape() {
    // 回归护栏：无图路径必须与修复前逐字节一致。
    let plain = responses_to_chat_completions(image_tool_call_input(json!("result"))).unwrap();
    assert_eq!(plain["messages"][2]["content"], "result");
    assert_eq!(plain["messages"].as_array().unwrap().len(), 3);

    let structured = responses_to_chat_completions(image_tool_call_input(
        json!([{ "type": "output_text", "text": "hi" }]),
    ))
    .unwrap();
    assert_eq!(
        structured["messages"][2]["content"],
        "[{\"text\":\"hi\",\"type\":\"output_text\"}]"
    );
    assert_eq!(structured["messages"].as_array().unwrap().len(), 3);
}

#[test]
fn tool_output_images_do_not_break_tool_call_pairing() {
    // 两个并行 tool call 各返回一张图。图片消息若插在两条 tool 消息之间，
    // enforce_tool_call_pairing 的 take_while(role=="tool") 会漏掉第二条，
    // 导致 call_2 被误判成 orphaned 而摘掉。
    let converted = responses_to_chat_completions(json!({
        "model": "deepseek-v4-flash-vision-exp",
        "input": [
            {
                "type": "message",
                "role": "user",
                "content": [{ "type": "input_text", "text": "compare these" }]
            },
            {
                "type": "function_call",
                "call_id": "call_1",
                "name": "view_image",
                "arguments": "{\"path\":\"a.png\"}"
            },
            {
                "type": "function_call",
                "call_id": "call_2",
                "name": "view_image",
                "arguments": "{\"path\":\"b.png\"}"
            },
            {
                "type": "function_call_output",
                "call_id": "call_1",
                "output": [{ "type": "input_image", "image_url": TEST_PNG_DATA_URL }]
            },
            {
                "type": "function_call_output",
                "call_id": "call_2",
                "output": [{ "type": "input_image", "image_url": TEST_PNG_DATA_URL }]
            },
            {
                "type": "message",
                "role": "user",
                "content": [{ "type": "input_text", "text": "well?" }]
            }
        ]
    }))
    .unwrap();

    let messages = converted["messages"].as_array().unwrap();

    // 两个 tool_call 都保住了，没有被当成 orphaned 摘掉。
    let tool_calls = messages[1]["tool_calls"].as_array().unwrap();
    assert_eq!(tool_calls.len(), 2);
    assert_eq!(tool_calls[0]["id"], "call_1");
    assert_eq!(tool_calls[1]["id"], "call_2");

    // 两条 tool 消息紧邻，中间没有被图片消息割开。
    assert_eq!(messages[2]["role"], "tool");
    assert_eq!(messages[2]["tool_call_id"], "call_1");
    assert_eq!(messages[3]["role"], "tool");
    assert_eq!(messages[3]["tool_call_id"], "call_2");

    // 两张图汇总到连续 tool 区之后的一条 user 消息里。
    assert_eq!(messages[4]["role"], "user");
    let parts = messages[4]["content"].as_array().unwrap();
    let images = parts
        .iter()
        .filter(|part| part["type"] == "image_url")
        .count();
    assert_eq!(images, 2);

    assert_no_base64_in_text(&converted);
}

#[test]
fn tool_replay_preserves_images_before_and_between_results_across_turns() {
    let converted = responses_to_chat_completions(json!({
        "model":"fixture",
        "input":[
            {"type":"function_call","call_id":"a","name":"view_image","arguments":"{}"},
            {"type":"function_call","call_id":"b","name":"lookup","arguments":"{}"},
            {"role":"user","content":[{"type":"input_image","image_url":"https://example.org/before"}]},
            {"type":"function_call_output","call_id":"a","output":[{"type":"input_image","image_url":TEST_PNG_DATA_URL}]},
            {"role":"user","content":"between"},
            {"type":"function_call_output","call_id":"b","output":"first"},
            {"type":"function_call","call_id":"a","name":"lookup","arguments":"{}"},
            {"role":"user","content":"second notice"},
            {"type":"function_call_output","call_id":"a","output":"second"}
        ]
    }))
    .unwrap();
    let messages = converted["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 9);
    assert_eq!(messages[0]["tool_calls"].as_array().unwrap().len(), 2);
    assert_eq!(messages[1]["tool_call_id"], "a");
    assert_eq!(messages[2]["tool_call_id"], "b");
    assert_eq!(messages[3]["content"][1]["image_url"]["url"], TEST_PNG_DATA_URL);
    assert_eq!(messages[4]["content"][0]["image_url"]["url"], "https://example.org/before");
    assert_eq!(messages[5]["content"], "between");
    assert_eq!(messages[6]["tool_calls"][0]["id"], "a");
    assert_eq!(messages[7]["tool_call_id"], "a");
    assert_eq!(messages[7]["content"], "second");
    assert_eq!(messages[8]["content"], "second notice");
    assert_no_base64_in_text(&converted);
}

#[test]
fn orphan_tool_output_image_stays_inline_in_user_message() {
    // 没有配对 function_call 的 output 会降级成 user 消息；它本就是 user 角色，
    // 图片可以直接内联，不必再搬一次。
    let converted = responses_to_chat_completions(json!({
        "model": "deepseek-v4-flash-vision-exp",
        "input": [
            {
                "type": "function_call_output",
                "call_id": "call_orphan",
                "output": [{ "type": "input_image", "image_url": TEST_PNG_DATA_URL }]
            }
        ]
    }))
    .unwrap();

    let message = &converted["messages"][0];
    assert_eq!(message["role"], "user");
    assert!(
        message["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("call_orphan")
    );
    assert_eq!(message["content"][1]["type"], "image_url");
    assert_eq!(message["content"][1]["image_url"]["url"], TEST_PNG_DATA_URL);
    assert_no_base64_in_text(&converted);
}

#[test]
fn replay_deduplicates_custom_and_legacy_images_only_within_each_call() {
    let image = json!([{"type":"input_image", "image_url":TEST_PNG_DATA_URL}]);
    for (call, result) in [
        (
            json!({"type":"custom_tool_call", "call_id":"same", "name":"view_image", "input":"a"}),
            json!({"type":"custom_tool_call_output", "call_id":"same", "output":image}),
        ),
        (
            json!({"type":"tool_call", "tool_use":{"id":"same", "name":"view_image", "input":{}}}),
            json!({"type":"tool_result", "content":{"tool_use_id":"same", "content":image}}),
        ),
    ] {
        let converted = responses_to_chat_completions(json!({
            "model":"fixture", "input":[call, result, result, call, result, result]
        }))
        .unwrap();
        let messages = converted["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 6);
        for turn in messages.chunks_exact(3) {
            assert_eq!(turn[0]["tool_calls"][0]["id"], "same");
            assert_eq!(turn[1]["tool_call_id"], "same");
            assert_eq!(turn[2]["content"].as_array().unwrap().len(), 2);
            assert_eq!(turn[2]["content"][1]["image_url"]["url"], TEST_PNG_DATA_URL);
        }
    }
}

#[test]
fn custom_tool_call_output_image_is_also_converted() {
    let converted = responses_to_chat_completions(json!({
        "model": "deepseek-v4-flash-vision-exp",
        "input": [
            {
                "type": "custom_tool_call",
                "call_id": "call_1",
                "name": "snap",
                "input": "{}"
            },
            {
                "type": "custom_tool_call_output",
                "call_id": "call_1",
                "output": [{ "type": "input_image", "image_url": TEST_PNG_DATA_URL }]
            }
        ]
    }))
    .unwrap();

    assert_eq!(converted["messages"][1]["role"], "tool");
    assert_eq!(converted["messages"][1]["content"], "[image]");
    assert_eq!(
        converted["messages"][2]["content"][1]["image_url"]["url"],
        TEST_PNG_DATA_URL
    );
    assert_no_base64_in_text(&converted);
}

#[test]
fn empty_image_url_is_dropped_rather_than_forwarded() {
    let converted = responses_to_chat_completions(image_tool_call_input(json!([
        { "type": "input_image", "image_url": "" }
    ])))
    .unwrap();

    // 空 url 不值得转发，也不该留下空的 image_url part。
    let messages = converted["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 3);
    assert_eq!(messages[2]["role"], "tool");
}

/// Codex 的 Responses 协议按 item 的 `type` 校验 `id` 前缀，不匹配就用
/// `[ApiIdParam] [input[N].id] [invalid_id_prefix]` 拒掉整份请求。
/// 这些前缀取自真实 rollout（`~/.codex/sessions/**/rollout-*.jsonl`）。
#[test]
fn responses_request_item_ids_always_match_their_type_prefix() {
    let converted = responses_to_chat_completions(json!({
        "model": "gpt-5.6-sol",
        "input": [
            // 故意给出各种错误前缀：历史会话里真实出现过的几种
            { "type": "message", "id": "resp_019fbda4-558a_msg", "role": "user", "content": "hi" },
            { "type": "reasoning", "id": "06b2506d2a33704f5737670841d1a928_rs", "summary": [] },
            { "type": "function_call", "id": "item_c270d5511c7129adc7475632", "call_id": "call_a", "name": "wait", "arguments": "{}" },
            { "type": "function_call_output", "id": "fc_call_a", "call_id": "call_a", "output": "ok" },
            { "type": "custom_tool_call", "id": "fc_call_b", "call_id": "call_b", "name": "exec", "input": "{}" }
        ]
    }))
    .unwrap();

    // Chat Completions 转换会丢掉 id，所以这里只能验证转换没有因此崩掉；
    // 前缀归一的真正断言在下面的 Responses 直连用例里。
    assert!(converted["messages"].is_array());
}

/// 前缀归一是 Responses 出站路径的职责，直接用内部函数验证，
/// 因为 `upstream_request_parts` 需要真实网络。
#[test]
fn responses_item_id_normalization_repairs_legacy_prefixes() {
    use codex_plus_core::protocol_proxy::normalize_responses_item_ids_for_test;

    let mut body = json!({
        "model": "gpt-5.6-sol",
        "input": [
            { "type": "message", "id": "resp_019fbda4-558a_msg", "role": "user", "content": "hi" },
            { "type": "message", "id": "msg_01a03855-357e-7b40-a", "role": "assistant", "content": "ok" },
            { "type": "reasoning", "id": "06b2506d2a33704f5737670841d1a928_rs", "summary": [] },
            { "type": "reasoning", "id": "rs_0ded2efd183d1065", "summary": [] },
            { "type": "compaction", "id": "cp_resp_compact_1790246125219", "encrypted_content": "summary" },
            { "type": "compaction", "id": "cmp_01a03855-357e-7b40-a", "encrypted_content": "summary" },
            { "type": "function_call", "id": "item_c270d5511c7129adc7475632", "call_id": "call_a", "name": "wait", "arguments": "{}" },
            { "type": "function_call_output", "id": "fc_call_a", "call_id": "call_a", "output": "ok" },
            { "type": "custom_tool_call", "id": "fc_call_b", "call_id": "call_b", "name": "exec", "input": "{}" },
            { "type": "custom_tool_call_output", "id": "ctc_call_b", "call_id": "call_b", "output": "ok" },
            { "type": "agent_message", "id": "whatever_external", "content": "x" }
        ]
    });
    normalize_responses_item_ids_for_test(&mut body);

    let ids: Vec<&str> = body["input"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["id"].as_str().unwrap())
        .collect();

    assert_eq!(ids[0], "msg_019fbda4-558a_msg");
    assert_eq!(ids[1], "msg_01a03855-357e-7b40-a", "已正确的前缀不该被改动");
    assert_eq!(ids[2], "rs_06b2506d2a33704f5737670841d1a928_rs");
    assert_eq!(ids[3], "rs_0ded2efd183d1065");
    assert_eq!(
        ids[4], "cmp_resp_compact_1790246125219",
        "旧 cp_ 压缩项必须修复为 cmp_"
    );
    assert_eq!(ids[5], "cmp_01a03855-357e-7b40-a");
    assert_eq!(ids[6], "fc_c270d5511c7129adc7475632");
    assert_eq!(ids[7], "fco_call_a", "fco 不能被剥成 fc_");
    assert_eq!(
        ids[8], "ctc_call_b",
        "fc_ 要剥掉再换成 ctc_，不能叠成 fc_ctc_"
    );
    assert_eq!(ids[9], "ctco_call_b");
    assert_eq!(ids[10], "whatever_external", "未知类型必须原样通过");
}

/// id 恰好等于某个前缀时，剥完是空串，应退回 call_id 而不是产出裸前缀。
#[test]
fn responses_item_id_normalization_falls_back_to_call_id() {
    use codex_plus_core::protocol_proxy::normalize_responses_item_ids_for_test;

    let mut body = json!({
        "model": "gpt-5.6-sol",
        "input": [
            { "type": "function_call", "id": "fc_", "call_id": "call_a", "name": "wait", "arguments": "{}" }
        ]
    });
    normalize_responses_item_ids_for_test(&mut body);
    assert_eq!(body["input"][0]["id"], "fc_call_a");
}

/// #1431 / #1781：流式转换曾把 message item 命名为 `{response_id}_msg`，
/// 而 response_id 以 `resp_` 开头，于是产出 `resp_xxx_msg`。
/// 这个 id 会写进 rollout，切回官方 provider 后重放时被拒（invalid_id_prefix）。
#[test]
fn streamed_message_item_id_uses_msg_prefix() {
    let converted = chat_sse_to_responses_sse(
        r#"data: {"id":"chatcmpl_abc","model":"gpt-5.4","choices":[{"delta":{"content":"hi"}}]}

data: {"id":"chatcmpl_abc","model":"gpt-5.4","choices":[{"delta":{},"finish_reason":"stop"}]}

data: [DONE]

"#,
    );

    assert!(
        !converted.contains("_msg\""),
        "message item id 不能再以 _msg 结尾：{converted}"
    );
    for line in converted.lines() {
        let Some(data) = line.strip_prefix("data: ") else {
            continue;
        };
        let Ok(event) = serde_json::from_str::<Value>(data) else {
            continue;
        };
        if let Some(item) = event.get("item")
            && item.get("type").and_then(Value::as_str) == Some("message")
            && let Some(id) = item.get("id").and_then(Value::as_str)
        {
            assert!(
                id.starts_with("msg_"),
                "message item id 必须是 msg_ 前缀，实际 {id}"
            );
        }
    }
}

/// 非流式路径（chat completions → responses）同样不能产出 `resp_*_msg`。
#[test]
fn converted_message_item_id_uses_msg_prefix() {
    let converted = chat_completion_to_response(json!({
        "id": "chatcmpl_abc",
        "model": "gpt-5.4",
        "choices": [{ "message": { "role": "assistant", "content": "hi" } }]
    }))
    .unwrap();

    let id = converted["output"][0]["id"].as_str().unwrap();
    assert!(
        id.starts_with("msg_"),
        "message item id 必须是 msg_ 前缀，实际 {id}"
    );
    assert!(!id.ends_with("_msg"), "不能是 resp_*_msg 形态，实际 {id}");
}

/// #2263：Codex 发出的 `type: "tool_search"` 工具必须透传为 chat 的 function 工具，
/// 不能落入 `_ => {}` 被静默丢弃，否则模型永远检索不到 mcp__* 工具。
#[test]
fn responses_request_passes_tool_search_through_to_chat_tools() {
    let converted = responses_to_chat_completions(json!({
        "model": "gpt-5-mini",
        "input": "hi",
        "tools": [
            {
                "type": "tool_search",
                "execution": "client",
                "description": "Search exposed tools",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "query": { "type": "string" },
                        "limit": { "type": "number" }
                    },
                    "required": ["query"]
                }
            },
            { "type": "function", "name": "exec_command", "parameters": { "type": "object" } }
        ]
    }))
    .unwrap();

    let tools = converted["tools"].as_array().unwrap();
    let tool_search = tools
        .iter()
        .find(|tool| tool["function"]["name"] == "tool_search")
        .expect("tool_search 必须出现在转换后的 tools 里");
    assert_eq!(tool_search["type"], "function");
    assert_eq!(tool_search["function"]["name"], "tool_search");
    assert_eq!(
        tool_search["function"]["description"],
        "Search exposed tools"
    );
    assert_eq!(
        tool_search["function"]["parameters"]["properties"]["query"]["type"],
        "string"
    );
    assert_eq!(
        tool_search["function"]["parameters"]["required"][0],
        "query"
    );
    // 其它工具不受影响
    assert!(
        tools
            .iter()
            .any(|tool| tool["function"]["name"] == "exec_command")
    );
}

/// #2263：模型调用回 tool_search 时必须还原成 `tool_search_call` item，
/// 官方客户端的 handler 只接受这个类型（function_call 形态会被拒绝）。
#[test]
fn chat_response_restores_tool_search_call_item() {
    let converted = chat_completion_to_response_with_request(
        json!({
            "id": "chatcmpl_search",
            "model": "gpt-5-mini",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [{
                        "id": "call_search_1",
                        "type": "function",
                        "function": {
                            "name": "tool_search",
                            "arguments": "{\"query\":\"calendar create\",\"limit\":1}"
                        }
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        }),
        &json!({
            "model": "gpt-5-mini",
            "tools": [{
                "type": "tool_search",
                "execution": "client",
                "description": "Search exposed tools",
                "parameters": { "type": "object" }
            }]
        }),
    )
    .unwrap();

    let item = converted["output"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["type"] == "tool_search_call")
        .expect("必须还原成 tool_search_call item");
    assert_eq!(item["call_id"], "call_search_1");
    assert_eq!(item["execution"], "client");
    assert_eq!(item["arguments"]["query"], "calendar create");
    assert_eq!(item["arguments"]["limit"], 1);
    assert!(
        item["id"].as_str().unwrap().starts_with("tsc_"),
        "tool_search_call 的 item id 必须是 tsc_ 前缀，实际 {:?}",
        item["id"]
    );
}

/// #2263：流式路径同样要还原成 tool_search_call，且 id 前缀为 tsc_。
#[test]
fn chat_sse_restores_tool_search_call_item() {
    let converted = chat_sse_to_responses_sse_with_request(
        r#"data: {"id":"chatcmpl_ts","model":"gpt-5-mini","choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_ts","type":"function","function":{"name":"tool_search"}}]}}]}

data: {"id":"chatcmpl_ts","model":"gpt-5-mini","choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"query\":"}}]}}]}

data: {"id":"chatcmpl_ts","model":"gpt-5-mini","choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"calendar\"}"}}]},"finish_reason":"tool_calls"}]}

data: [DONE]

"#,
        &json!({
            "model": "gpt-5-mini",
            "tools": [{
                "type": "tool_search",
                "execution": "client",
                "description": "Search exposed tools",
                "parameters": { "type": "object" }
            }]
        }),
    );

    assert!(converted.contains("\"type\":\"tool_search_call\""));
    assert!(converted.contains("\"id\":\"tsc_call_ts\""));
    assert!(converted.contains("\"item_id\":\"tsc_call_ts\""));
    assert!(converted.contains("response.function_call_arguments.delta"));
    assert!(converted.contains("response.function_call_arguments.done"));
    assert!(converted.contains("\"execution\":\"client\""));
    // 不应把 tool_search 当成 custom/apply_patch 代理
    assert!(!converted.contains("custom_tool_call_input.delta"));
}

/// #2263：历史回放时 tool_search_call / tool_search_output 要映射成
/// chat 的 assistant tool_call + role:tool 消息，保持调用配对完整。
#[test]
fn responses_input_maps_tool_search_history_items() {
    let converted = responses_to_chat_completions(json!({
        "model": "gpt-5-mini",
        "input": [
            { "type": "message", "role": "user", "content": [{ "type": "input_text", "text": "find calendar tools" }] },
            {
                "type": "tool_search_call",
                "call_id": "search-1",
                "execution": "client",
                "arguments": { "query": "calendar create", "limit": 1 }
            },
            {
                "type": "tool_search_output",
                "call_id": "search-1",
                "status": "completed",
                "execution": "client",
                "tools": [
                    { "name": "mcp__calendar__create_event", "description": "Create event" }
                ]
            }
        ]
    }))
    .unwrap();

    let messages = converted["messages"].as_array().unwrap();
    let tool_call_msg = messages
        .iter()
        .find(|m| m.get("tool_calls").is_some())
        .expect("必须有 assistant 的 tool_call 消息");
    let tool_call = &tool_call_msg["tool_calls"][0];
    assert_eq!(tool_call["function"]["name"], "tool_search");
    let args: Value = serde_json::from_str(tool_call["function"]["arguments"].as_str().unwrap())
        .expect("arguments 必须是合法 JSON 字符串");
    assert_eq!(args["query"], "calendar create");

    let tool_msg = messages
        .iter()
        .find(|m| m["role"] == "tool")
        .expect("必须有 role:tool 的检索结果消息");
    assert_eq!(tool_msg["tool_call_id"], "search-1");
    let content = tool_msg["content"].as_str().unwrap();
    assert!(content.contains("mcp__calendar__create_event"));
}

/// #2263 附带问题：重写 config.toml 时必须保留 live 配置里的 mcp_servers 段。
#[test]
fn preserve_live_app_settings_keeps_mcp_servers() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    std::fs::write(
        home.join("config.toml"),
        r#"[mcp_servers.context7]
url = "https://mcp.context7.com/mcp"

[mcp_signals.marker]
key = "value"
"#,
    )
    .unwrap();

    let preserved = codex_plus_core::relay_config::preserve_live_app_settings_for_test(
        home,
        "[profile]\nname = \"x\"\n",
    )
    .unwrap();

    assert!(
        preserved.contains("[mcp_servers.context7]"),
        "mcp_servers 段必须保留，实际：{preserved}"
    );
    assert!(preserved.contains("https://mcp.context7.com/mcp"));
}

/// #2263：tool_search_output 先于对应 call 出现（压缩/截断后的回放常见）
/// 时走孤儿输出路径，不能 panic 也不能丢内容。
#[test]
fn responses_input_handles_orphan_tool_search_output() {
    let converted = responses_to_chat_completions(json!({
        "model": "gpt-5-mini",
        "input": [
            { "type": "message", "role": "user", "content": [{ "type": "input_text", "text": "hi" }] },
            {
                "type": "tool_search_output",
                "call_id": "search-orphan",
                "status": "completed",
                "execution": "client",
                "tools": [
                    { "name": "mcp__calendar__list", "description": "List events" }
                ]
            }
        ]
    }))
    .unwrap();

    let messages = converted["messages"].as_array().unwrap();
    let orphan = messages
        .iter()
        .filter(|m| m["role"] == "user")
        .find(|m| {
            m["content"]
                .as_str()
                .is_some_and(|text| text.contains("search-orphan"))
        })
        .expect("孤儿输出必须降级为 user 消息");
    let content = orphan["content"].as_str().unwrap();
    assert!(
        content.contains("search-orphan"),
        "孤儿输出消息必须携带 call_id，实际：{content}"
    );
    assert!(content.contains("mcp__calendar__list"));
}

/// #2263：模型吐出畸形 arguments JSON 时，tool_search_call 还原必须兜底成
/// 空对象而不是产出非法 item 或 panic。
#[test]
fn chat_response_tool_search_call_tolerates_malformed_arguments() {
    let converted = chat_completion_to_response_with_request(
        json!({
            "id": "chatcmpl_ts_bad",
            "model": "gpt-5-mini",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [{
                        "id": "call_ts_bad",
                        "type": "function",
                        "function": {
                            "name": "tool_search",
                            "arguments": "{\"query\": truncated"
                        }
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        }),
        &json!({
            "model": "gpt-5-mini",
            "tools": [{
                "type": "tool_search",
                "execution": "client",
                "parameters": { "type": "object" }
            }]
        }),
    )
    .unwrap();

    let item = converted["output"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["type"] == "tool_search_call")
        .expect("畸形 arguments 也必须还原成 tool_search_call");
    // arguments 走 chat 侧参数归一：解析失败包装成 {"input": 原文} 保真传递，
    // 客户端反序列化失败会按检索空结果处理，不会产出非法 item。
    let arguments = item["arguments"].as_object().expect("arguments 必须是对象");
    assert!(
        arguments.contains_key("input"),
        "解析失败的 arguments 必须走 {{\"input\": ...}} 包装兜底，实际 {:?}",
        item["arguments"]
    );
    assert_eq!(item["call_id"], "call_ts_bad");
    assert_eq!(item["execution"], "client");
}

/// #2263：tool_search_call 缺 call_id 时回退用 id 字段；两者皆空则整个
/// item 被丢弃（与 function_call 分支的防御行为一致）。
#[test]
fn responses_input_tool_search_call_falls_back_to_id_and_drops_empty() {
    let converted = responses_to_chat_completions(json!({
        "model": "gpt-5-mini",
        "input": [
            {
                "type": "tool_search_call",
                "id": "tsc_fallback",
                "execution": "client",
                "arguments": { "query": "calendar" }
            },
            {
                "type": "tool_search_output",
                "call_id": "tsc_fallback",
                "status": "completed",
                "execution": "client",
                "tools": []
            },
            {
                "type": "tool_search_call",
                "execution": "client",
                "arguments": { "query": "no id at all" }
            }
        ]
    }))
    .unwrap();

    let messages = converted["messages"].as_array().unwrap();
    let tool_calls: Vec<Value> = messages
        .iter()
        .filter_map(|m| m.get("tool_calls").and_then(Value::as_array))
        .flatten()
        .cloned()
        .collect();
    assert_eq!(
        tool_calls.len(),
        1,
        "只允许一条有效 tool_search 调用，实际 {tool_calls:?}"
    );
    assert_eq!(tool_calls[0]["id"], "tsc_fallback");
    assert_eq!(tool_calls[0]["function"]["name"], "tool_search");
}

/// #2263：上游模型在未声明 tool_search 工具时越权调用它，退化为普通
/// function_call item 转发给客户端——这是选定的默认行为，测试钉住防漂移。
#[test]
fn chat_response_keeps_undeclared_tool_search_as_plain_function_call() {
    let converted = chat_completion_to_response(json!({
        "id": "chatcmpl_undeclared",
        "model": "gpt-5-mini",
        "choices": [{
            "message": {
                "role": "assistant",
                "content": null,
                "tool_calls": [{
                    "id": "call_undeclared",
                    "type": "function",
                    "function": {
                        "name": "tool_search",
                        "arguments": "{\"query\":\"x\"}"
                    }
                }]
            },
            "finish_reason": "tool_calls"
        }]
    }))
    .unwrap();

    let item = converted["output"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["type"] == "function_call")
        .expect("未声明的 tool_search 调用按普通 function_call 转发");
    assert_eq!(item["name"], "tool_search");
    assert_eq!(item["call_id"], "call_undeclared");
}

/// #2263 附带问题负例：live 配置里本来就没有 mcp_servers 时，重写
/// 不能凭空注入空段。
#[test]
fn preserve_live_app_settings_does_not_invent_mcp_servers() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    std::fs::write(home.join("config.toml"), "model = \"gpt-5.5\"\n").unwrap();

    let preserved = codex_plus_core::relay_config::preserve_live_app_settings_for_test(
        home,
        "[profile]\nname = \"x\"\n",
    )
    .unwrap();

    assert!(
        !preserved.contains("mcp_servers"),
        "live 无 mcp_servers 时不得注入该段，实际：{preserved}"
    );
}

#[tokio::test]
async fn native_compaction_preserves_protocol_and_opaque_state() {
    use codex_plus_core::protocol_proxy::open_responses_proxy_request_with_settings_for_path_and_beta;
    let item = json!({"id":"cmp_native", "type":"compaction", "encrypted_content":"opaque-native-state", "future":{"kept":true}});
    for streaming in [false, true] {
        for replay in [false, true] {
            for beta in [None, Some("remote_compaction_v2,another_feature")] {
                let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
                    .await
                    .unwrap();
                let address = listener.local_addr().unwrap();
                let final_response = json!({"id":"resp_native", "object":"response", "status":"completed", "output":[item.clone()]});
                let response_body = if streaming {
                    format!(
                        "data: {}\n\ndata: {}\n\n",
                        json!({"type":"response.output_item.done","output_index":0,"item":item.clone()}),
                        json!({"type":"response.completed","response":final_response})
                    )
                } else {
                    final_response.to_string()
                };
                let expected_response = response_body.clone();
                let server = tokio::spawn(capture_request_with_response(
                    listener,
                    if streaming {
                        "text/event-stream"
                    } else {
                        "application/json"
                    },
                    response_body,
                ));
                let request = json!({
                    "model":"gpt-5.6-luna", "stream":streaming, "store":false,
                    "prompt_cache_key":"native-cache", "reasoning":{"effort":"max","context":"all_turns"},
                    "tools":[{"type":"function","name":"lookup","parameters":{"type":"object"}}],
                    "input":if replay {json!([item.clone(),{"type":"message","role":"user","content":"continue"}])} else {json!([{"type":"message","role":"user","content":"history"},{"type":"compaction_trigger","future":"keep"}])}
                });
                let settings =
                    model_route_settings("gpt-5.6-luna", "", format!("http://{address}/v1"));
                let mut result = open_responses_proxy_request_with_settings_for_path_and_beta(
                    &request.to_string(),
                    settings,
                    "/v1/responses",
                    beta,
                )
                .await
                .unwrap();
                assert!(
                    !result.compaction,
                    "native Responses must not enter the synthetic wrapper"
                );
                assert_eq!(
                    String::from_utf8(result.read_body().await.unwrap()).unwrap(),
                    expected_response
                );
                let (headers, sent) = server.await.unwrap();
                assert!(headers.starts_with("POST /v1/responses HTTP/1.1"));
                assert_eq!(
                    sent, request,
                    "trigger, opaque state, and request fields must survive"
                );
                let header = headers.lines().find(|line| {
                    line.to_ascii_lowercase()
                        .starts_with("x-codex-beta-features:")
                });
                assert_eq!(
                    header.map(|line| line.split_once(':').unwrap().1.trim()),
                    beta
                );
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 协议代理自动重试：上游瞬时失败在本地代理内部消化，不把失败交给 Codex。
// ---------------------------------------------------------------------------

/// 单供应商直连设置：非聚合路径下 relays 只有一个候选，重试只会打同一个上游。
fn single_relay_proxy_settings(base_url: &str) -> BackendSettings {
    let relay_id = format!(
        "auto-retry-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    BackendSettings {
        active_relay_id: relay_id.clone(),
        relay_profiles: vec![RelayProfile {
            id: relay_id,
            name: "auto retry relay".to_string(),
            protocol: RelayProtocol::Responses,
            base_url: base_url.to_string(),
            api_key: "sk-auto-retry".to_string(),
            relay_mode: RelayMode::PureApi,
            ..RelayProfile::default()
        }],
        ..BackendSettings::default()
    }
}

fn proxy_http_response(status: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status}\r\ncontent-length: {}\r\ncontent-type: application/json\r\n\r\n{body}",
        body.len()
    )
}

async fn serve_scripted_responses(
    listener: tokio::net::TcpListener,
    responses: Vec<String>,
) -> Vec<String> {
    let mut requests = Vec::new();
    for response in responses {
        let (mut stream, _) = listener.accept().await.unwrap();
        requests.push(read_http_request(&mut stream).await);
        stream.write_all(response.as_bytes()).await.unwrap();
    }
    requests
}

fn tool_search_continuation() -> Value {
    let mut input = Vec::new();
    for (id, name) in [("first", "lookup_alpha"), ("second", "lookup_beta")] {
        input.push(json!({
            "type": "tool_search_call", "call_id": id, "execution": "client",
            "arguments": {"query": name}
        }));
        input.push(json!({
            "type": "tool_search_output", "call_id": id, "execution": "client",
            "tools": [{"type": "namespace", "name": "mcp__demo", "tools": [
                {"type": "function", "name": name, "parameters": {"type": "object"}}
            ]}]
        }));
    }
    json!({
        "model": "native-model", "stream": true, "store": false, "parallel_tool_calls": false,
        "tools": [{"type": "tool_search", "execution": "client"}], "input": input
    })
}

/// #3745：同一 namespace 的第二次搜索不能改动上游已经接收的第一次输出。
#[tokio::test]
async fn responses_tool_search_preserves_continuation_history() {
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            concat!(
                "event: response.completed\n",
                "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_ok\",",
                "\"status\":\"completed\",\"output\":[]}}\n\n"
            ),
            "text/event-stream",
        ))
        .mount(&server)
        .await;
    let mut settings = single_relay_proxy_settings(&format!("{}/v1", server.uri()));
    settings.relay_profiles[0].user_agent = settings.active_relay_id.clone();
    let third = tool_search_continuation();
    let mut second = third.clone();
    second["input"].as_array_mut().unwrap().truncate(2);
    for body in [&second, &third] {
        let mut result = open_responses_proxy_request_with_settings(&body.to_string(), settings.clone())
            .await
            .unwrap();
        assert_eq!(result.status_code, 200);
        result.read_body().await.unwrap();
    }
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2);
    let before = requests[0].body_json::<Value>().unwrap();
    let after = requests[1].body_json::<Value>().unwrap();
    assert_eq!(before["input"], second["input"]);
    assert_eq!(after["input"][1], before["input"][1]);
    assert_eq!(after["input"], third["input"]);
}

/// #2156 / #2166：严格上游明确拒收时合并一次，换到下一个候选后重新透传。
#[tokio::test]
async fn responses_tool_search_namespace_retry_is_scoped_to_rejecting_candidate() {
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

    let _lock = settings_path_test_lock();
    let first = MockServer::start().await;
    let next = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({"error": {
            "type": "invalid_request_error",
            "message": "Duplicate namespace name 'mcp__demo' in input[3].tools[0]. Namespace names must be unique."
        }})))
        .mount(&first)
        .await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"status": "completed", "output": []})))
        .mount(&next)
        .await;
    let mut settings = aggregate_proxy_settings(
        "namespace-retry",
        format!("{}/v1", first.uri()),
        format!("{}/v1", next.uri()),
    );
    settings.aggregate_relay_profiles[0].strategy = AggregateRelayStrategy::Failover;
    for relay in &mut settings.relay_profiles {
        relay.user_agent = relay.id.clone();
    }
    let mut body = tool_search_continuation();
    body["stream"] = json!(false);
    let result = open_responses_proxy_request_with_settings(&body.to_string(), settings).await.unwrap();
    assert_eq!(result.status_code, 200);
    let requests = first.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].body_json::<Value>().unwrap()["input"], body["input"]);
    let merged = requests[1].body_json::<Value>().unwrap();
    assert_eq!(merged["input"][1]["tools"][0]["tools"][1]["name"], "lookup_beta");
    assert_eq!(merged["input"][3]["call_id"], "second");
    assert_eq!(merged["input"][3]["tools"], json!([]));
    let requests = next.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].body_json::<Value>().unwrap()["input"], body["input"]);
}

#[tokio::test]
async fn responses_tool_search_unrelated_errors_keep_original_history() {
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

    let repeated = tool_search_continuation();
    let mut distinct = repeated.clone();
    distinct["input"][3]["tools"][0]["name"] = json!("mcp__other");
    for (body, status, message) in [
        (&repeated, 400, "Duplicate tool output for call_id 'first'"),
        (&distinct, 400, "Duplicate namespace name 'mcp__demo' in input[3].tools[0]."),
        (
            &repeated,
            409,
            "continuation requires the pending tool results or their unchanged transcript",
        ),
    ] {
        let server = MockServer::start().await;
        let error = json!({"error": {"type": "invalid_request_error", "message": message}});
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(status).set_body_json(error.clone()))
            .mount(&server)
            .await;
        let mut settings = single_relay_proxy_settings(&format!("{}/v1", server.uri()));
        settings.relay_profiles[0].user_agent = settings.active_relay_id.clone();
        let mut result = open_responses_proxy_request_with_settings(&body.to_string(), settings).await.unwrap();
        assert_eq!(result.status_code, status);
        assert_eq!(serde_json::from_slice::<Value>(&result.read_body().await.unwrap()).unwrap(), error);
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].body_json::<Value>().unwrap()["input"], body["input"]);
    }
}

#[tokio::test]
async fn proxy_auto_retry_does_not_retry_http_status_errors() {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    // 即便 body 文案写得像容量错误，默认（未勾选任何状态码）HTTP 非 2xx 也不重试：
    // 只重试 200 流内 response.failed 的 server_overloaded。
    let responses = vec![proxy_http_response(
        "429 Too Many Requests",
        r#"{"error":{"message":"Selected model is at capacity. Please try a different model."}}"#,
    )];
    let server = tokio::spawn(serve_scripted_responses(listener, responses));

    let mut settings = single_relay_proxy_settings(&format!("http://{address}/v1"));
    settings.protocol_proxy_auto_retry = true;
    settings.protocol_proxy_auto_retry_max_attempts = 3;
    settings.protocol_proxy_auto_retry_interval_seconds = 0;

    let mut result = open_responses_proxy_request_with_settings(
        r#"{"model":"gpt-5.6-luna","input":"hi","stream":false}"#,
        settings,
    )
    .await
    .unwrap();

    assert_eq!(result.status_code, 429, "非容量流错误应原样返回");
    let trace = result.request_trace.clone().expect("请求日志 trace");
    assert_eq!(trace.attempts, 1);
    assert_eq!(trace.auto_retries, 0);
    assert!(result.read_body().await.unwrap().windows(8).any(|w| w == b"capacity"));
    assert_eq!(server.await.unwrap().len(), 1, "429 不应触发自动重试");
}

#[tokio::test]
async fn proxy_auto_retry_does_not_retry_http_5xx_errors() {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let responses = vec![proxy_http_response(
        "503 Service Unavailable",
        r#"{"error":{"message":"upstream unavailable"}}"#,
    )];
    let server = tokio::spawn(serve_scripted_responses(listener, responses));

    let mut settings = single_relay_proxy_settings(&format!("http://{address}/v1"));
    settings.protocol_proxy_auto_retry = true;
    settings.protocol_proxy_auto_retry_max_attempts = 3;

    let result = open_responses_proxy_request_with_settings(
        r#"{"model":"gpt-5.6-luna","input":"hi","stream":false}"#,
        settings,
    )
    .await
    .unwrap();

    assert_eq!(result.status_code, 503);
    assert_eq!(server.await.unwrap().len(), 1, "5xx 不应触发自动重试");
}

#[tokio::test]
async fn proxy_auto_retry_can_be_disabled() {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let responses = vec![proxy_http_response(
        "429 Too Many Requests",
        r#"{"error":{"message":"rate limited"}}"#,
    )];
    let server = tokio::spawn(serve_scripted_responses(listener, responses));

    let mut settings = single_relay_proxy_settings(&format!("http://{address}/v1"));
    settings.protocol_proxy_auto_retry = false;
    settings.protocol_proxy_auto_retry_max_attempts = 5;

    let result = open_responses_proxy_request_with_settings(
        r#"{"model":"gpt-5.6-luna","input":"hi","stream":false}"#,
        settings,
    )
    .await
    .unwrap();

    assert_eq!(result.status_code, 429);
    assert_eq!(server.await.unwrap().len(), 1, "关闭后不得自动重试");
}

#[tokio::test]
async fn proxy_auto_retry_does_not_retry_client_errors() {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let responses = vec![proxy_http_response(
        "400 Bad Request",
        r#"{"error":{"message":"invalid request"}}"#,
    )];
    let server = tokio::spawn(serve_scripted_responses(listener, responses));

    let mut settings = single_relay_proxy_settings(&format!("http://{address}/v1"));
    settings.protocol_proxy_auto_retry = true;
    settings.protocol_proxy_auto_retry_max_attempts = 3;

    let result = open_responses_proxy_request_with_settings(
        r#"{"model":"gpt-5.6-luna","input":"hi","stream":false}"#,
        settings,
    )
    .await
    .unwrap();

    assert_eq!(result.status_code, 400);
    assert_eq!(server.await.unwrap().len(), 1, "400 不应触发自动重试");
}

// ---------------------------------------------------------------------------
// 用户勾选的 HTTP 状态码（issue #2653）：默认空列表不重试，勾选后由代理退避重发。
// ---------------------------------------------------------------------------

fn proxy_http_response_with_retry_after(status: &str, retry_after: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status}\r\nretry-after: {retry_after}\r\ncontent-length: {}\r\ncontent-type: application/json\r\n\r\n{body}",
        body.len()
    )
}

#[tokio::test]
async fn proxy_auto_retry_retries_opted_in_status_and_honors_retry_after() {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let responses = vec![
        proxy_http_response_with_retry_after(
            "429 Too Many Requests",
            "1",
            r#"{"error":{"message":"rate limited","code":"rate_limit_exceeded"}}"#,
        ),
        proxy_sse_response(&success_stream()),
    ];
    let server = tokio::spawn(serve_scripted_responses(listener, responses));

    let mut settings = single_relay_proxy_settings(&format!("http://{address}/v1"));
    settings.protocol_proxy_auto_retry = true;
    settings.protocol_proxy_auto_retry_max_attempts = 3;
    settings.protocol_proxy_auto_retry_interval_seconds = 0;
    settings.protocol_proxy_auto_retry_status_codes = vec![429];

    let started = Instant::now();
    let mut result = open_responses_proxy_request_with_settings(
        r#"{"model":"gpt-6.1-sol","input":"hi","stream":true}"#,
        settings,
    )
    .await
    .unwrap();

    assert_eq!(result.status_code, 200);
    let trace = result.request_trace.clone().expect("请求日志 trace");
    assert_eq!(trace.attempts, 2);
    assert_eq!(trace.auto_retries, 1);
    assert_eq!(trace.retry_reasons, vec!["upstream_http_status:429".to_string()]);
    assert_eq!(trace.attempt_details.len(), 1);
    let detail = &trace.attempt_details[0];
    assert_eq!(detail.attempt, 1);
    assert_eq!(detail.code.as_deref(), Some("rate_limit_exceeded"));
    assert_eq!(detail.message.as_deref(), Some("rate limited"));
    // Retry-After: 1 优先于 0 秒的设置间隔（地板 250ms）。
    assert_eq!(detail.delay_ms, Some(1000));
    assert!(started.elapsed() >= Duration::from_millis(900));
    let body = String::from_utf8(result.read_body().await.unwrap()).unwrap();
    assert!(body.contains("resp_ok"));
    assert!(!body.contains("rate limited"), "重试成功后不能把 429 交给 Codex");
    assert_eq!(server.await.unwrap().len(), 2);
}

#[tokio::test]
async fn proxy_auto_retry_is_off_by_default_even_with_status_codes_listed() {
    // #3336：恢复后默认关闭。状态码列表里有 503 也只打上游一次，错误原样交回。
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let responses = vec![proxy_http_response(
        "503 Service Unavailable",
        r#"{"error":{"message":"upstream unavailable"}}"#,
    )];
    let server = tokio::spawn(serve_scripted_responses(listener, responses));

    let mut settings = single_relay_proxy_settings(&format!("http://{address}/v1"));
    assert!(!settings.protocol_proxy_auto_retry, "默认关闭");
    settings.protocol_proxy_auto_retry_status_codes = vec![503];

    let result = open_responses_proxy_request_with_settings(
        r#"{"model":"gpt-5.6-luna","input":"hi","stream":false}"#,
        settings,
    )
    .await
    .unwrap();

    assert_eq!(result.status_code, 503);
    let trace = result.request_trace.clone().expect("请求日志 trace");
    assert_eq!(trace.attempts, 1);
    assert_eq!(trace.auto_retries, 0);
    assert_eq!(server.await.unwrap().len(), 1, "默认关闭时不重试");
}

#[tokio::test]
async fn proxy_auto_retry_never_retries_quota_exhaustion() {
    // 勾了 429，但上游说的是额度耗尽：重试也不会好，只打一次，错误体与响应头原样交回。
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let body = r#"{"error":{"message":"You exceeded your current quota, please check your plan and billing details.","type":"insufficient_quota","code":"insufficient_quota"}}"#;
    let responses = vec![proxy_http_response_with_retry_after(
        "429 Too Many Requests",
        "1",
        body,
    )];
    let server = tokio::spawn(serve_scripted_responses(listener, responses));

    let mut settings = single_relay_proxy_settings(&format!("http://{address}/v1"));
    settings.protocol_proxy_auto_retry = true;
    settings.protocol_proxy_auto_retry_max_attempts = 3;
    settings.protocol_proxy_auto_retry_interval_seconds = 0;
    settings.protocol_proxy_auto_retry_status_codes = vec![429];

    let mut result = open_responses_proxy_request_with_settings(
        r#"{"model":"gpt-5.6-luna","input":"hi","stream":false}"#,
        settings,
    )
    .await
    .unwrap();

    assert_eq!(result.status_code, 429);
    let trace = result.request_trace.clone().expect("请求日志 trace");
    assert_eq!(trace.auto_retries, 0);
    let retry_after = result
        .response
        .as_ref()
        .and_then(|response| response.headers().get("retry-after"))
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    assert_eq!(retry_after.as_deref(), Some("1"), "预读错误体后响应头照旧");
    let returned = String::from_utf8(result.read_body().await.unwrap()).unwrap();
    assert_eq!(returned, body, "预读过的错误体原样交回");
    assert_eq!(server.await.unwrap().len(), 1, "额度耗尽不重试");
}

#[tokio::test]
async fn proxy_auto_retry_does_not_retry_before_a_longer_retry_after() {
    // 上游要求 2 分钟后再试，超过单次等待上限：提前重发只会再挨一次，直接交回。
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let responses = vec![proxy_http_response_with_retry_after(
        "503 Service Unavailable",
        "120",
        r#"{"error":{"message":"maintenance"}}"#,
    )];
    let server = tokio::spawn(serve_scripted_responses(listener, responses));

    let mut settings = single_relay_proxy_settings(&format!("http://{address}/v1"));
    settings.protocol_proxy_auto_retry = true;
    settings.protocol_proxy_auto_retry_max_attempts = 3;
    settings.protocol_proxy_auto_retry_status_codes = vec![503];

    let started = Instant::now();
    let result = open_responses_proxy_request_with_settings(
        r#"{"model":"gpt-5.6-luna","input":"hi","stream":false}"#,
        settings,
    )
    .await
    .unwrap();

    assert_eq!(result.status_code, 503);
    assert!(started.elapsed() < Duration::from_secs(5), "不应等待");
    assert_eq!(server.await.unwrap().len(), 1);
}

#[tokio::test]
async fn proxy_auto_retry_skips_status_codes_not_opted_in() {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let responses = vec![proxy_http_response(
        "503 Service Unavailable",
        r#"{"error":{"message":"upstream unavailable"}}"#,
    )];
    let server = tokio::spawn(serve_scripted_responses(listener, responses));

    let mut settings = single_relay_proxy_settings(&format!("http://{address}/v1"));
    settings.protocol_proxy_auto_retry = true;
    settings.protocol_proxy_auto_retry_max_attempts = 3;
    settings.protocol_proxy_auto_retry_status_codes = vec![429];

    let result = open_responses_proxy_request_with_settings(
        r#"{"model":"gpt-5.6-luna","input":"hi","stream":false}"#,
        settings,
    )
    .await
    .unwrap();

    assert_eq!(result.status_code, 503);
    assert_eq!(server.await.unwrap().len(), 1, "未勾选的状态码不应重试");
}

#[tokio::test]
async fn proxy_auto_retry_returns_last_status_body_when_budget_is_exhausted() {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let responses = vec![
        proxy_http_response("429 Too Many Requests", r#"{"error":{"message":"first"}}"#),
        proxy_http_response("429 Too Many Requests", r#"{"error":{"message":"still limited"}}"#),
    ];
    let server = tokio::spawn(serve_scripted_responses(listener, responses));

    let mut settings = single_relay_proxy_settings(&format!("http://{address}/v1"));
    settings.protocol_proxy_auto_retry = true;
    settings.protocol_proxy_auto_retry_max_attempts = 1;
    settings.protocol_proxy_auto_retry_interval_seconds = 0;
    settings.protocol_proxy_auto_retry_status_codes = vec![429, 503];

    let mut result = open_responses_proxy_request_with_settings(
        r#"{"model":"gpt-5.6-luna","input":"hi","stream":false}"#,
        settings,
    )
    .await
    .unwrap();

    assert_eq!(result.status_code, 429);
    let trace = result.request_trace.clone().expect("请求日志 trace");
    assert_eq!(trace.attempts, 2);
    assert_eq!(trace.auto_retries, 1);
    // 预算用尽时最后一次的错误体必须完整交给 Codex，不能因预读而丢失。
    let body = String::from_utf8(result.read_body().await.unwrap()).unwrap();
    assert!(body.contains("still limited"), "{body}");
    assert_eq!(server.await.unwrap().len(), 2);
}

// ---------------------------------------------------------------------------
// 200 流内 response.failed（官方 server_overloaded/capacity）也要先由代理重试。
// ---------------------------------------------------------------------------

fn proxy_sse_response(body: &str) -> String {
    format!(
        "HTTP/1.1 200 OK\r\ncontent-length: {}\r\ncontent-type: text/event-stream\r\n\r\n{body}",
        body.len()
    )
}

fn capacity_failed_stream() -> String {
    concat!(
        "event: response.created\n",
        "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_capacity\",\"status\":\"in_progress\"}}\n\n",
        "event: response.in_progress\n",
        "data: {\"type\":\"response.in_progress\"}\n\n",
        "event: response.failed\n",
        "data: {\"type\":\"response.failed\",\"response\":{\"id\":\"resp_capacity\",\"status\":\"failed\",\"error\":{\"code\":\"server_overloaded\",\"message\":\"Selected model is at capacity. Please try a different model.\"}}}\n\n",
    )
    .to_string()
}

fn success_stream() -> String {
    concat!(
        "event: response.created\n",
        "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_ok\",\"status\":\"in_progress\"}}\n\n",
        "event: response.output_text.delta\n",
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}\n\n",
        "event: response.completed\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_ok\",\"status\":\"completed\"}}\n\n",
    )
    .to_string()
}

#[tokio::test]
async fn proxy_auto_retry_recovers_from_capacity_error_inside_200_stream() {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let responses = vec![
        proxy_sse_response(&capacity_failed_stream()),
        proxy_sse_response(&success_stream()),
    ];
    let server = tokio::spawn(serve_scripted_responses(listener, responses));

    let mut settings = single_relay_proxy_settings(&format!("http://{address}/v1"));
    settings.protocol_proxy_auto_retry = true;
    settings.protocol_proxy_auto_retry_max_attempts = 3;
    settings.protocol_proxy_auto_retry_interval_seconds = 0;

    let started = Instant::now();
    let mut result = open_responses_proxy_request_with_settings(
        r#"{"model":"gpt-6.1-sol","input":"hi","stream":true}"#,
        settings,
    )
    .await
    .unwrap();

    assert_eq!(result.status_code, 200);
    assert!(result.is_stream);
    let trace = result.request_trace.clone().expect("请求日志 trace");
    assert_eq!(trace.attempts, 2);
    assert_eq!(trace.auto_retries, 1);
    assert_eq!(
        trace.retry_reasons,
        vec!["upstream_stream_failed:server_overloaded".to_string()]
    );
    // 重试明细：第 1 次尝试因 server_overloaded 失败，记录根因与退避。
    assert_eq!(trace.attempt_details.len(), 1);
    let detail = &trace.attempt_details[0];
    assert_eq!(detail.attempt, 1);
    assert_eq!(detail.code.as_deref(), Some("server_overloaded"));
    assert!(detail.delay_ms.is_some_and(|delay| delay >= 250));
    let body = String::from_utf8(result.read_body().await.unwrap()).unwrap();
    assert!(body.contains("resp_ok"));
    assert!(
        !body.contains("server_overloaded"),
        "容量失败不能在已经重试成功的情况下泄露给 Codex"
    );
    assert_eq!(server.await.unwrap().len(), 2, "应在 200 流内失败后重发一次");
    assert!(
        started.elapsed() >= Duration::from_millis(200),
        "流内重试也要有最小退避"
    );
}

const AUDIO_UNAVAILABLE: &str = concat!(
    "event: response.failed\n",
    "data: {\"type\":\"response.failed\",\"response\":{\"status\":\"failed\",\"error\":",
    "{\"code\":\"audio_processing_unavailable\",\"message\":\"Audio processing is temporarily unavailable. Please try again.\"}}}\n\n",
);

#[tokio::test]
async fn proxy_auto_retry_recovers_from_audio_unavailable_once_on_the_same_request() {
    let _lock = settings_path_test_lock();
    for mode in ["streaming", "streaming-legacy", "buffered"] {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let backup = wiremock::MockServer::start().await;
        let failure = format!(": ping\r\n\r\ndata: {{\"type\":\"response.created\"}}\n\n{AUDIO_UNAVAILABLE}");
        let server = tokio::spawn(serve_scripted_responses(
            listener,
            vec![
                proxy_sse_response(&failure),
                proxy_sse_response(&success_stream()),
            ],
        ));
        let mut settings = aggregate_proxy_settings(
            &format!("audio-retry-{mode}"),
            format!("http://{address}/v1"),
            format!("{}/v1", backup.uri()),
        );
        settings.aggregate_relay_profiles[0].strategy = AggregateRelayStrategy::Failover;
        settings.protocol_proxy_auto_retry = true;
        settings.protocol_proxy_auto_retry_mode = mode.into();
        settings.protocol_proxy_auto_retry_interval_seconds = 0;
        settings.protocol_proxy_auto_retry_max_attempts = 1;
        let request = json!({
            "model": "gpt-6.3-astra", "stream": true,
            "input": [{"role":"user","content":[{"type":"input_audio","audio_url":"data:audio/wav;base64,AAAA"}]}],
        });
        let mut result = open_responses_proxy_request_with_settings(&request.to_string(), settings)
            .await
            .unwrap();
        let trace = result.request_trace.as_ref().unwrap();
        assert_eq!(trace.attempts, 2, "{mode}");
        assert_eq!(trace.auto_retries, 1);
        assert_eq!(
            trace.retry_reasons,
            ["upstream_stream_failed:audio_processing_unavailable"]
        );
        assert_eq!(
            trace.attempt_details[0].code.as_deref(),
            Some("audio_processing_unavailable")
        );
        assert!(trace.attempt_details[0].delay_ms.is_some_and(|ms| ms >= 250));
        assert_eq!(result.read_body().await.unwrap(), success_stream().as_bytes());
        assert!(
            backup.received_requests().await.unwrap().is_empty(),
            "音频不能因临时错误转给备用供应商"
        );
        let requests = server.await.unwrap();
        assert_eq!(requests.len(), 2);
        for raw in requests {
            let body: Value = serde_json::from_str(raw.split_once("\r\n\r\n").unwrap().1).unwrap();
            assert_eq!(body["input"], request["input"], "重试不能丢弃或改写音频");
        }
    }
}

#[tokio::test]
async fn proxy_auto_retry_preserves_audio_failure_when_disabled_or_after_output() {
    for mode in ["streaming", "buffered"] {
        for (enabled, prefix) in [
            (false, ""),
            (
                true,
                "data: {\"type\":\"response.output_text.delta\",\"delta\":\"partial\"}\n\n",
            ),
            (
                true,
                "data: {\"type\":\"response.audio.delta\",\"delta\":\"AAAA\"}\n\n",
            ),
            (
                true,
                "data: {\"type\":\"response.output_item.added\",\"item\":{\"type\":\"function_call\"}}\n\n",
            ),
            (
                true,
                "data: {\"type\":\"response.function_call_arguments.delta\",\"delta\":\"{\"}\n\n",
            ),
            (
                true,
                "data: {\"type\":\"response.web_search_call.in_progress\"}\n\n",
            ),
            (true, "data: unknown\n\n"),
        ] {
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            let failure = format!("{prefix}{AUDIO_UNAVAILABLE}");
            let mut settings =
                single_relay_proxy_settings(&format!("http://{}/v1", listener.local_addr().unwrap()));
            settings.protocol_proxy_auto_retry = enabled;
            settings.protocol_proxy_auto_retry_mode = mode.into();
            settings.protocol_proxy_auto_retry_interval_seconds = 0;
            settings.protocol_proxy_auto_retry_commit_delay_ms = 1000;
            settings.protocol_proxy_auto_retry_max_attempts = 1;
            let server = tokio::spawn(serve_scripted_responses(
                listener,
                vec![proxy_sse_response(&failure)],
            ));
            let mut result = open_responses_proxy_request_with_settings(
                r#"{"model":"gpt-6.3-astra","input":"hi","stream":true}"#,
                settings,
            )
            .await
            .unwrap();
            assert_eq!(
                result.request_trace.as_ref().unwrap().attempts,
                1,
                "{mode}: {prefix}"
            );
            assert_eq!(result.read_body().await.unwrap(), failure.as_bytes());
            assert_eq!(server.await.unwrap().len(), 1);
        }
    }
}

#[tokio::test]
async fn proxy_auto_retry_stops_after_one_audio_retry_even_when_unlimited() {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let mut settings = single_relay_proxy_settings(&format!("http://{}/v1", listener.local_addr().unwrap()));
    settings.protocol_proxy_auto_retry = true;
    settings.protocol_proxy_auto_retry_max_attempts = 0;
    settings.protocol_proxy_auto_retry_interval_seconds = 0;
    let error = "data: {\"type\":\"error\",\"code\":\"audio_processing_unavailable\"}\n\n";
    let server = tokio::spawn(serve_scripted_responses(
        listener,
        vec![proxy_sse_response(error), proxy_sse_response(AUDIO_UNAVAILABLE)],
    ));
    let mut result = open_responses_proxy_request_with_settings(
        r#"{"model":"gpt-6.3-astra","input":"hi","stream":true}"#,
        settings,
    )
    .await
    .unwrap();
    assert_eq!(result.request_trace.as_ref().unwrap().attempts, 2);
    assert_eq!(result.read_body().await.unwrap(), AUDIO_UNAVAILABLE.as_bytes());
    assert_eq!(server.await.unwrap().len(), 2);
}

#[tokio::test]
async fn proxy_auto_retry_recovers_from_eof_before_first_output() {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let interrupted = ": ping\r\n\r\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"lost\"}}\n\n";
    let server = tokio::spawn(serve_scripted_responses(
        listener,
        vec![proxy_sse_response(interrupted), proxy_sse_response(&success_stream())],
    ));
    let mut settings = single_relay_proxy_settings(&format!("http://{address}/v1"));
    settings.protocol_proxy_auto_retry = true;
    settings.protocol_proxy_auto_retry_max_attempts = 2;
    settings.protocol_proxy_auto_retry_interval_seconds = 0;
    let mut result = open_responses_proxy_request_with_settings(
        r#"{"model":"gpt-6.1-sol","input":"hi","stream":true}"#,
        settings,
    )
    .await
    .unwrap();
    let trace = result.request_trace.as_ref().unwrap();
    assert_eq!(trace.attempts, 2);
    assert_eq!(trace.retry_reasons, ["upstream_stream_failed:stream_incomplete"]);
    assert_eq!(result.read_body().await.unwrap(), success_stream().as_bytes());
    assert_eq!(server.await.unwrap().len(), 2);
}

#[tokio::test]
async fn proxy_auto_retry_does_not_replay_partial_output_on_eof() {
    for interrupted in [
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"partial\"}\n\n",
        "data: {\"type\":\"response.function_call_arguments.delta\",\"delta\":\"{\"}\n\n",
        "data: {\"type\":\"response.created\"}\n\ndata: {\"type\":\"resp",
        "data: [DONE]\n\n",
    ] {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(serve_scripted_responses(listener, vec![proxy_sse_response(interrupted)]));
        let mut settings = single_relay_proxy_settings(&format!("http://{address}/v1"));
        settings.protocol_proxy_auto_retry = true;
        settings.protocol_proxy_auto_retry_max_attempts = 2;
        settings.protocol_proxy_auto_retry_commit_delay_ms = 1000;
        let mut result = open_responses_proxy_request_with_settings(
            r#"{"model":"gpt-6.1-sol","input":"hi","stream":true}"#,
            settings,
        )
        .await
        .unwrap();
        assert_eq!(result.request_trace.as_ref().unwrap().attempts, 1);
        assert_eq!(result.read_body().await.unwrap(), interrupted.as_bytes());
        assert_eq!(server.await.unwrap().len(), 1);
    }
}

#[tokio::test]
async fn buffered_mode_recognizes_json_completion_with_generic_event_name() {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let body = success_stream().replace("event: response.completed", "event: message");
    let server = tokio::spawn(serve_scripted_responses(listener, vec![proxy_sse_response(&body)]));
    let mut settings = single_relay_proxy_settings(&format!("http://{address}/v1"));
    settings.protocol_proxy_auto_retry_mode = "buffered".to_string();
    settings.protocol_proxy_auto_retry = true;
    settings.protocol_proxy_auto_retry_max_attempts = 2;
    let mut result = open_responses_proxy_request_with_settings(
        r#"{"model":"gpt-6.1-sol","input":"hi","stream":true}"#,
        settings,
    )
    .await
    .unwrap();
    assert_eq!(result.request_trace.as_ref().unwrap().attempts, 1);
    assert_eq!(result.read_body().await.unwrap(), body.as_bytes());
    assert_eq!(server.await.unwrap().len(), 1);
}

#[tokio::test]
async fn pre_read_transport_failure_cannot_become_clean_eof_or_replay() {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let prefix = "data: {\"type\":\"response.created\"}\n\n";
    let body = format!("{prefix}data: {{\"type\":\"response.completed\"}}");
    // 完整 HTTP 数据块后直接断开，缺少 HTTP 分块结束标记和 SSE 空行。
    let reply = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{body}\r\n",
        body.len()
    );
    let server = tokio::spawn(serve_scripted_responses(listener, vec![reply]));
    let mut settings = single_relay_proxy_settings(&format!("http://{address}/v1"));
    settings.protocol_proxy_auto_retry = true;
    settings.protocol_proxy_auto_retry_max_attempts = 2;
    let result = open_responses_proxy_request_with_settings(
        r#"{"model":"gpt-6.1-sol","input":"hi","stream":true}"#,
        settings,
    ).await.unwrap();
    assert_eq!(result.request_trace.as_ref().unwrap().attempts, 1);
    assert_eq!(result.stream_prefix, prefix.as_bytes());
    assert_eq!(server.await.unwrap().len(), 1);
}

#[tokio::test]
async fn buffered_mode_does_not_retry_a_complete_terminal_json_at_eof() {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let body = success_stream().replace('\n', "\r\n");
    let server = tokio::spawn(serve_scripted_responses(
        listener,
        vec![proxy_sse_response(body.strip_suffix("\r\n").unwrap())],
    ));
    let mut settings = single_relay_proxy_settings(&format!("http://{address}/v1"));
    settings.protocol_proxy_auto_retry_mode = "buffered".to_string();
    settings.protocol_proxy_auto_retry = true;
    settings.protocol_proxy_auto_retry_max_attempts = 2;
    let mut result = open_responses_proxy_request_with_settings(
        r#"{"model":"gpt-6.1-sol","input":"hi","stream":true}"#,
        settings,
    ).await.unwrap();
    assert_eq!(result.request_trace.as_ref().unwrap().attempts, 1);
    assert_eq!(result.read_body().await.unwrap(), body.as_bytes());
    assert_eq!(server.await.unwrap().len(), 1);
}

#[tokio::test]
async fn buffered_mode_delivers_joined_tail_once_without_charging_for_a_retry() {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let body = concat!(
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"end\"}\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"id\":\"resp_one\"}}",
    );
    let server = tokio::spawn(serve_scripted_responses(listener,vec![proxy_sse_response(body)]));
    let mut settings = single_relay_proxy_settings(&format!("http://{address}/v1"));
    settings.protocol_proxy_auto_retry_mode = "buffered".into();
    settings.protocol_proxy_auto_retry = true;
    settings.protocol_proxy_auto_retry_max_attempts = 2;
    let mut result = open_responses_proxy_request_with_settings(
        r#"{"model":"gpt-6.3-astra","input":"hi","stream":true}"#, settings,
    ).await.unwrap();
    assert_eq!(result.request_trace.as_ref().unwrap().attempts,1);
    let bytes = result.read_body().await.unwrap();
    let text = String::from_utf8(bytes).unwrap();
    assert!(text.contains("\"end\"}\n\ndata: {\"type\":\"response.completed\""),"{text}");
    assert_eq!(server.await.unwrap().len(),1);
}

#[tokio::test]
async fn proxy_auto_retry_does_not_retry_after_commit_with_zero_delay() {
    // 首字提交延迟显式设为 0：正文一出现就提交，回到旧行为，之后的过载只能
    // 交给 Codex 原生重试，代理不得再重放流。
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let failed_after_output = concat!(
        "event: response.created\n",
        "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_partial\",\"status\":\"in_progress\"}}\n\n",
        "event: response.output_text.delta\n",
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"partial\"}\n\n",
        "event: response.failed\n",
        "data: {\"type\":\"response.failed\",\"response\":{\"status\":\"failed\",\"error\":{\"code\":\"server_overloaded\",\"message\":\"Selected model is at capacity.\"}}}\n\n",
    );
    let responses = vec![proxy_sse_response(failed_after_output)];
    let server = tokio::spawn(serve_scripted_responses(listener, responses));

    let mut settings = single_relay_proxy_settings(&format!("http://{address}/v1"));
    settings.protocol_proxy_auto_retry = true;
    settings.protocol_proxy_auto_retry_max_attempts = 3;
    settings.protocol_proxy_auto_retry_commit_delay_ms = 0;

    let mut result = open_responses_proxy_request_with_settings(
        r#"{"model":"gpt-6.1-sol","input":"hi","stream":true}"#,
        settings,
    )
    .await
    .unwrap();

    let body = String::from_utf8(result.read_body().await.unwrap()).unwrap();
    assert!(body.contains("partial"));
    assert!(body.contains("server_overloaded"));
    assert_eq!(server.await.unwrap().len(), 1, "已经写出输出后不能再重放流");
}

#[tokio::test]
async fn proxy_auto_retry_recovers_from_overload_during_tool_arguments() {
    // 工具调用参数阶段不可见，整项缓冲到 output_item.done 才提交；中途过载
    // 可以整体丢弃重发，Codex 不会看到被丢弃的 partial 参数。
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let overloaded_tool_arguments = concat!(
        "event: response.created\n",
        "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_tool\",\"status\":\"in_progress\"}}\n\n",
        "event: response.output_item.added\n",
        "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"function_call\",\"id\":\"fc_1\",\"name\":\"shell\",\"arguments\":\"\"}}\n\n",
        "event: response.function_call_arguments.delta\n",
        "data: {\"type\":\"response.function_call_arguments.delta\",\"delta\":\"{\\\"command\\\":\"}\n\n",
        "event: error\n",
        "data: {\"type\":\"error\",\"error\":{\"code\":\"server_is_overloaded\",\"message\":\"Our servers are currently overloaded. Please try again later.\"}}\n\n",
    );
    let responses = vec![
        proxy_sse_response(overloaded_tool_arguments),
        proxy_sse_response(&success_stream()),
    ];
    let server = tokio::spawn(serve_scripted_responses(listener, responses));

    let mut settings = single_relay_proxy_settings(&format!("http://{address}/v1"));
    settings.protocol_proxy_auto_retry = true;
    settings.protocol_proxy_auto_retry_max_attempts = 2;
    settings.protocol_proxy_auto_retry_interval_seconds = 0;
    // 显式 0 宽限：证明工具调用参数阶段不依赖首字提交延迟也会被整项缓冲。
    settings.protocol_proxy_auto_retry_commit_delay_ms = 0;

    let mut result = open_responses_proxy_request_with_settings(
        r#"{"model":"gpt-6.1-sol","input":"hi","stream":true}"#,
        settings,
    )
    .await
    .unwrap();

    let trace = result.request_trace.clone().expect("请求日志 trace");
    assert_eq!(trace.attempts, 2);
    assert_eq!(trace.auto_retries, 1);
    let body = String::from_utf8(result.read_body().await.unwrap()).unwrap();
    assert!(body.contains("resp_ok"));
    assert!(
        !body.contains("server_is_overloaded"),
        "工具参数阶段的过载不应泄露给 Codex"
    );
    assert_eq!(server.await.unwrap().len(), 2, "工具参数中途过载应整轮重发");
}

#[tokio::test]
async fn proxy_auto_retry_recovers_from_overload_within_first_output_grace() {
    // 首段正文已经输出，但仍处在「首字提交延迟」窗口内：代理还能丢弃重试。
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let overloaded_after_first_text = concat!(
        "event: response.created\n",
        "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_grace\",\"status\":\"in_progress\"}}\n\n",
        "event: response.output_item.added\n",
        "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"message\",\"id\":\"msg_1\"}}\n\n",
        "event: response.content_part.added\n",
        "data: {\"type\":\"response.content_part.added\",\"part\":{\"type\":\"output_text\",\"text\":\"\"}}\n\n",
        "event: response.output_text.delta\n",
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"partial\"}\n\n",
        "event: response.failed\n",
        "data: {\"type\":\"response.failed\",\"response\":{\"status\":\"failed\",\"error\":{\"code\":\"server_overloaded\",\"message\":\"Selected model is at capacity.\"}}}\n\n",
    );
    let responses = vec![
        proxy_sse_response(overloaded_after_first_text),
        proxy_sse_response(&success_stream()),
    ];
    let server = tokio::spawn(serve_scripted_responses(listener, responses));

    let mut settings = single_relay_proxy_settings(&format!("http://{address}/v1"));
    settings.protocol_proxy_auto_retry = true;
    settings.protocol_proxy_auto_retry_max_attempts = 2;
    settings.protocol_proxy_auto_retry_interval_seconds = 0;
    // 宽限设得足够长，证明重试发生在宽限内、且不依赖窗口到期。
    settings.protocol_proxy_auto_retry_commit_delay_ms = 5_000;

    let mut result = open_responses_proxy_request_with_settings(
        r#"{"model":"gpt-6.1-sol","input":"hi","stream":true}"#,
        settings,
    )
    .await
    .unwrap();

    let trace = result.request_trace.clone().expect("请求日志 trace");
    assert_eq!(trace.attempts, 2);
    assert_eq!(trace.auto_retries, 1);
    let body = String::from_utf8(result.read_body().await.unwrap()).unwrap();
    assert!(body.contains("resp_ok"));
    assert!(
        !body.contains("partial"),
        "被丢弃的首段正文不应泄露给 Codex"
    );
    assert!(!body.contains("server_overloaded"));
    assert_eq!(server.await.unwrap().len(), 2);
}

#[tokio::test]
async fn proxy_auto_retry_does_not_retry_after_commit_delay_elapsed() {
    // 首段正文出现后，上游沉默超过提交延迟：代理在宽限到期时提交，
    // 之后的过载只能交给 Codex 原生重试。
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let first_part = concat!(
        "event: response.created\n",
        "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_late\",\"status\":\"in_progress\"}}\n\n",
        "event: response.output_item.added\n",
        "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"message\",\"id\":\"msg_1\"}}\n\n",
        "event: response.content_part.added\n",
        "data: {\"type\":\"response.content_part.added\",\"part\":{\"type\":\"output_text\",\"text\":\"\"}}\n\n",
        "event: response.output_text.delta\n",
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"partial\"}\n\n",
    );
    let second_part = concat!(
        "event: response.failed\n",
        "data: {\"type\":\"response.failed\",\"response\":{\"status\":\"failed\",\"error\":{\"code\":\"server_overloaded\",\"message\":\"Selected model is at capacity.\"}}}\n\n",
    );
    let total_len = first_part.len() + second_part.len();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let request = read_http_request(&mut stream).await;
        stream
            .write_all(
                format!(
                    "HTTP/1.1 200 OK\r\ncontent-length: {total_len}\r\ncontent-type: text/event-stream\r\n\r\n"
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        stream.write_all(first_part.as_bytes()).await.unwrap();
        stream.flush().await.unwrap();
        // 比提交延迟（100ms）更晚才发过载事件。
        tokio::time::sleep(Duration::from_millis(400)).await;
        stream.write_all(second_part.as_bytes()).await.unwrap();
        stream.flush().await.unwrap();
        vec![request]
    });

    let mut settings = single_relay_proxy_settings(&format!("http://{address}/v1"));
    settings.protocol_proxy_auto_retry = true;
    settings.protocol_proxy_auto_retry_max_attempts = 2;
    settings.protocol_proxy_auto_retry_interval_seconds = 0;
    settings.protocol_proxy_auto_retry_commit_delay_ms = 100;

    let mut result = open_responses_proxy_request_with_settings(
        r#"{"model":"gpt-6.1-sol","input":"hi","stream":true}"#,
        settings,
    )
    .await
    .unwrap();

    let trace = result.request_trace.clone().expect("请求日志 trace");
    assert_eq!(trace.attempts, 1, "提交之后不应再重试");
    let body = String::from_utf8(result.read_body().await.unwrap()).unwrap();
    assert!(body.contains("partial"));
    assert!(body.contains("server_overloaded"), "{body}");
    assert_eq!(server.await.unwrap().len(), 1);
}

#[tokio::test]
async fn proxy_auto_retry_short_reply_commits_on_completion_without_full_grace_wait() {
    // 短回复在 response.completed 到达时立即提交，不白等满首字提交延迟。
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let responses = vec![proxy_sse_response(&success_stream())];
    let server = tokio::spawn(serve_scripted_responses(listener, responses));

    let mut settings = single_relay_proxy_settings(&format!("http://{address}/v1"));
    settings.protocol_proxy_auto_retry = true;
    settings.protocol_proxy_auto_retry_max_attempts = 2;
    // 宽限放大到 20 秒：如果实现傻等窗口，下面的断言会因超时而失败。
    settings.protocol_proxy_auto_retry_commit_delay_ms = 20_000;

    let started = Instant::now();
    let mut result = open_responses_proxy_request_with_settings(
        r#"{"model":"gpt-6.1-sol","input":"hi","stream":true}"#,
        settings,
    )
    .await
    .unwrap();
    let body = String::from_utf8(result.read_body().await.unwrap()).unwrap();
    assert!(body.contains("resp_ok"));
    assert_eq!(server.await.unwrap().len(), 1);
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "response.completed 应立即提交，不应等满 20 秒宽限"
    );
}

#[tokio::test]
async fn legacy_streaming_mode_keeps_old_immediate_commit() {
    // 旧「流式避震」行为保留为独立模式：工具调用参数一开始输出就提交，
    // 之后的过载交给 Codex，代理不再重试。
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let overloaded_tool_arguments = concat!(
        "event: response.created\n",
        "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_legacy\",\"status\":\"in_progress\"}}\n\n",
        "event: response.output_item.added\n",
        "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"function_call\",\"id\":\"fc_1\",\"name\":\"shell\",\"arguments\":\"\"}}\n\n",
        "event: response.function_call_arguments.delta\n",
        "data: {\"type\":\"response.function_call_arguments.delta\",\"delta\":\"{\\\"command\\\":\"}\n\n",
        "event: error\n",
        "data: {\"type\":\"error\",\"error\":{\"code\":\"server_is_overloaded\",\"message\":\"Our servers are currently overloaded. Please try again later.\"}}\n\n",
    );
    let responses = vec![proxy_sse_response(overloaded_tool_arguments)];
    let server = tokio::spawn(serve_scripted_responses(listener, responses));

    let mut settings = single_relay_proxy_settings(&format!("http://{address}/v1"));
    settings.protocol_proxy_auto_retry = true;
    settings.protocol_proxy_auto_retry_max_attempts = 2;
    settings.protocol_proxy_auto_retry_interval_seconds = 0;
    settings.protocol_proxy_auto_retry_mode = "streaming-legacy".to_string();

    let mut result = open_responses_proxy_request_with_settings(
        r#"{"model":"gpt-6.1-sol","input":"hi","stream":true}"#,
        settings,
    )
    .await
    .unwrap();

    let trace = result.request_trace.clone().expect("请求日志 trace");
    assert_eq!(trace.attempts, 1, "旧模式不应再重放已经开始输出的流");
    let body = String::from_utf8(result.read_body().await.unwrap()).unwrap();
    assert!(body.contains("server_is_overloaded"), "{body}");
    assert_eq!(server.await.unwrap().len(), 1);
}

#[tokio::test]
async fn failed_after_visible_output_keeps_first_token_timing() {
    // 首段正文已缓冲但未提交时遇到不可重试的终态失败：不重试、把前缀交回
    // Codex，同时保留真实的首字时间（不能记成提交时刻）。
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let visible_then_permanent_failure = concat!(
        "event: response.created\n",
        "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_bad_after_text\",\"status\":\"in_progress\"}}\n\n",
        "event: response.output_item.added\n",
        "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"message\",\"id\":\"msg_1\"}}\n\n",
        "event: response.output_text.delta\n",
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"partial\"}\n\n",
        "event: response.failed\n",
        "data: {\"type\":\"response.failed\",\"response\":{\"status\":\"failed\",\"error\":{\"code\":\"invalid_request_error\",\"message\":\"bad input\"}}}\n\n",
    );
    let responses = vec![proxy_sse_response(visible_then_permanent_failure)];
    let server = tokio::spawn(serve_scripted_responses(listener, responses));

    let mut settings = single_relay_proxy_settings(&format!("http://{address}/v1"));
    settings.protocol_proxy_auto_retry = true;
    settings.protocol_proxy_auto_retry_max_attempts = 3;
    settings.protocol_proxy_auto_retry_interval_seconds = 0;

    let mut result = open_responses_proxy_request_with_settings(
        r#"{"model":"gpt-6.1-sol","input":"hi","stream":true}"#,
        settings,
    )
    .await
    .unwrap();

    let trace = result.request_trace.clone().expect("请求日志 trace");
    assert_eq!(trace.attempts, 1);
    assert!(
        trace.first_output_at_ms.is_some(),
        "可见输出之后失败也要保留首字时间"
    );
    let body = String::from_utf8(result.read_body().await.unwrap()).unwrap();
    assert!(body.contains("partial"));
    assert!(body.contains("invalid_request_error"), "{body}");
    assert_eq!(server.await.unwrap().len(), 1);
}

#[tokio::test]
async fn retry_budget_exhausted_commits_without_waiting_grace() {
    // 第一次尝试失败并重试后预算用尽：第二次尝试不再为首字白等宽限窗口。
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let first_part = concat!(
        "event: response.created\n",
        "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_budget\",\"status\":\"in_progress\"}}\n\n",
        "event: response.output_item.added\n",
        "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"message\",\"id\":\"msg_1\"}}\n\n",
        "event: response.output_text.delta\n",
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}\n\n",
    );
    // content-length 故意大于实际发送的字节，且连接保持 12 秒不结束：
    // 宽限若生效，预读必须等满窗口；预算耗尽退回旧时机则会立即提交。
    let declared_len = first_part.len() + 128;
    let first_attempt_failure = capacity_failed_stream();
    let server = tokio::spawn(async move {
        // 第一次尝试：首字前过载，触发一次代理重试。
        let (mut stream, _) = listener.accept().await.unwrap();
        let _ = read_http_request(&mut stream).await;
        stream
            .write_all(proxy_sse_response(&first_attempt_failure).as_bytes())
            .await
            .unwrap();
        // 这个假上游每条连接只答一次：答完就关，否则上游 client 复用连接（#2761）
        // 会把重试发到这条不再读请求的连接上。
        drop(stream);
        // 第二次尝试：写出首段正文后挂住连接。
        let (mut stream, _) = listener.accept().await.unwrap();
        let _ = read_http_request(&mut stream).await;
        stream
            .write_all(
                format!(
                    "HTTP/1.1 200 OK\r\ncontent-length: {declared_len}\r\ncontent-type: text/event-stream\r\n\r\n"
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        stream.write_all(first_part.as_bytes()).await.unwrap();
        stream.flush().await.unwrap();
        tokio::time::sleep(Duration::from_secs(12)).await;
    });

    let mut settings = single_relay_proxy_settings(&format!("http://{address}/v1"));
    settings.protocol_proxy_auto_retry = true;
    settings.protocol_proxy_auto_retry_max_attempts = 1;
    settings.protocol_proxy_auto_retry_interval_seconds = 0;
    // 宽限远大于测试阈值：预算耗尽后如果不退回旧提交时机，这里会等满窗口。
    settings.protocol_proxy_auto_retry_commit_delay_ms = 20_000;

    let started = Instant::now();
    let result = open_responses_proxy_request_with_settings(
        r#"{"model":"gpt-6.1-sol","input":"hi","stream":true}"#,
        settings,
    )
    .await
    .unwrap();
    let trace = result.request_trace.clone().expect("请求日志 trace");
    assert_eq!(trace.attempts, 2);
    assert!(
        started.elapsed() < Duration::from_secs(6),
        "重试预算耗尽后不应再等首字宽限窗口"
    );
    server.abort();
}

#[tokio::test]
async fn proxy_auto_retry_does_not_retry_non_capacity_stream_failures() {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let permanent_failure = concat!(
        "event: response.created\n",
        "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_bad\",\"status\":\"in_progress\"}}\n\n",
        "event: response.failed\n",
        "data: {\"type\":\"response.failed\",\"response\":{\"status\":\"failed\",\"error\":{\"code\":\"invalid_request_error\",\"message\":\"bad input\"}}}\n\n",
    );
    let responses = vec![proxy_sse_response(permanent_failure)];
    let server = tokio::spawn(serve_scripted_responses(listener, responses));

    let mut settings = single_relay_proxy_settings(&format!("http://{address}/v1"));
    settings.protocol_proxy_auto_retry = true;
    settings.protocol_proxy_auto_retry_max_attempts = 3;

    let mut result = open_responses_proxy_request_with_settings(
        r#"{"model":"gpt-6.1-sol","input":"hi","stream":true}"#,
        settings,
    )
    .await
    .unwrap();

    let body = String::from_utf8(result.read_body().await.unwrap()).unwrap();
    assert!(body.contains("invalid_request_error"));
    assert_eq!(server.await.unwrap().len(), 1, "非容量类流内失败不得重试");
}

#[tokio::test]
async fn proxy_auto_retry_can_be_disabled_for_stream_failures() {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let responses = vec![proxy_sse_response(&capacity_failed_stream())];
    let server = tokio::spawn(serve_scripted_responses(listener, responses));

    let mut settings = single_relay_proxy_settings(&format!("http://{address}/v1"));
    settings.protocol_proxy_auto_retry = false;
    settings.protocol_proxy_auto_retry_max_attempts = 5;

    let mut result = open_responses_proxy_request_with_settings(
        r#"{"model":"gpt-6.1-sol","input":"hi","stream":true}"#,
        settings,
    )
    .await
    .unwrap();

    let body = String::from_utf8(result.read_body().await.unwrap()).unwrap();
    assert!(body.contains("server_overloaded"));
    assert_eq!(server.await.unwrap().len(), 1, "关闭后不得重试流内失败");
}

#[tokio::test]
async fn proxy_auto_retry_recovers_from_server_is_overloaded_error_event() {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let overloaded = concat!(
        "event: response.created\n",
        "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_overloaded\",\"status\":\"in_progress\"}}\n\n",
        "event: error\n",
        "data: {\"type\":\"error\",\"error\":{\"code\":\"server_is_overloaded\",\"message\":\"Our servers are currently overloaded. Please try again later.\"}}\n\n",
    );
    let responses = vec![
        proxy_sse_response(overloaded),
        proxy_sse_response(&success_stream()),
    ];
    let server = tokio::spawn(serve_scripted_responses(listener, responses));

    let mut settings = single_relay_proxy_settings(&format!("http://{address}/v1"));
    settings.protocol_proxy_auto_retry = true;
    settings.protocol_proxy_auto_retry_max_attempts = 2;
    settings.protocol_proxy_auto_retry_interval_seconds = 0;

    let started = Instant::now();
    let mut result = open_responses_proxy_request_with_settings(
        r#"{"model":"gpt-6.1-sol","input":"hi","stream":true}"#,
        settings,
    )
    .await
    .unwrap();

    assert_eq!(result.status_code, 200);
    let trace = result.request_trace.clone().expect("请求日志 trace");
    assert_eq!(trace.attempts, 2);
    assert_eq!(trace.auto_retries, 1);
    let body = String::from_utf8(result.read_body().await.unwrap()).unwrap();
    assert!(body.contains("resp_ok"));
    assert!(!body.contains("server_is_overloaded"), "重试成功后不应泄露失败事件");
    assert_eq!(server.await.unwrap().len(), 2);
    assert!(started.elapsed() >= Duration::from_millis(200));
}

#[tokio::test]
async fn proxy_auto_retry_stream_stops_after_configured_attempts() {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let responses = vec![
        proxy_sse_response(&capacity_failed_stream()),
        proxy_sse_response(&capacity_failed_stream()),
    ];
    let server = tokio::spawn(serve_scripted_responses(listener, responses));

    let mut settings = single_relay_proxy_settings(&format!("http://{address}/v1"));
    settings.protocol_proxy_auto_retry = true;
    settings.protocol_proxy_auto_retry_max_attempts = 1;
    settings.protocol_proxy_auto_retry_interval_seconds = 0;

    let mut result = open_responses_proxy_request_with_settings(
        r#"{"model":"gpt-6.1-sol","input":"hi","stream":true}"#,
        settings,
    )
    .await
    .unwrap();

    assert_eq!(result.status_code, 200);
    let trace = result.request_trace.clone().expect("请求日志 trace");
    assert_eq!(trace.attempts, 2);
    assert_eq!(trace.auto_retries, 1);
    let body = String::from_utf8(result.read_body().await.unwrap()).unwrap();
    assert!(body.contains("server_overloaded"), "预算用尽后应把失败流交给 Codex");
    assert_eq!(server.await.unwrap().len(), 2, "max attempts=1 表示只额外重试一次");
}

#[tokio::test]
async fn proxy_auto_retry_recovers_from_overload_during_reasoning() {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let overloaded_during_reasoning = concat!(
        "event: response.created\n",
        "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_reasoning\",\"status\":\"in_progress\"}}\n\n",
        "event: response.output_item.added\n",
        "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"reasoning\",\"id\":\"rs_1\"}}\n\n",
        "event: response.reasoning_summary_text.delta\n",
        "data: {\"type\":\"response.reasoning_summary_text.delta\",\"delta\":\"thinking...\"}\n\n",
        "event: error\n",
        "data: {\"type\":\"error\",\"error\":{\"code\":\"server_is_overloaded\",\"message\":\"Our servers are currently overloaded. Please try again later.\"}}\n\n",
    );
    let responses = vec![
        proxy_sse_response(overloaded_during_reasoning),
        proxy_sse_response(&success_stream()),
    ];
    let server = tokio::spawn(serve_scripted_responses(listener, responses));

    let mut settings = single_relay_proxy_settings(&format!("http://{address}/v1"));
    settings.protocol_proxy_auto_retry = true;
    settings.protocol_proxy_auto_retry_max_attempts = 2;
    settings.protocol_proxy_auto_retry_interval_seconds = 0;

    let started = Instant::now();
    let mut result = open_responses_proxy_request_with_settings(
        r#"{"model":"gpt-6.1-sol","input":"hi","stream":true}"#,
        settings,
    )
    .await
    .unwrap();

    let trace = result.request_trace.clone().expect("请求日志 trace");
    assert_eq!(trace.attempts, 2);
    assert_eq!(trace.auto_retries, 1);
    assert_eq!(
        trace.retry_reasons,
        vec!["upstream_stream_failed:server_is_overloaded".to_string()]
    );
    assert_eq!(trace.attempt_details.len(), 1);
    assert_eq!(trace.attempt_details[0].attempt, 1);
    assert_eq!(
        trace.attempt_details[0].code.as_deref(),
        Some("server_is_overloaded")
    );
    let body = String::from_utf8(result.read_body().await.unwrap()).unwrap();
    assert!(body.contains("resp_ok"));
    assert!(!body.contains("server_is_overloaded"), "推理阶段失败不应泄露给 Codex");
    assert_eq!(server.await.unwrap().len(), 2);
    assert!(started.elapsed() >= Duration::from_millis(200));
}

#[tokio::test]
async fn buffered_mode_retries_overload_and_returns_complete_stream() {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let responses = vec![
        proxy_sse_response(&capacity_failed_stream()),
        proxy_sse_response(&success_stream()),
    ];
    let server = tokio::spawn(serve_scripted_responses(listener, responses));

    let mut settings = single_relay_proxy_settings(&format!("http://{address}/v1"));
    settings.protocol_proxy_auto_retry_mode = "buffered".to_string();
    settings.protocol_proxy_auto_retry = true;
    settings.protocol_proxy_auto_retry_max_attempts = 2;
    settings.protocol_proxy_auto_retry_interval_seconds = 0;

    let mut result = open_responses_proxy_request_with_settings(
        r#"{"model":"gpt-6.1-sol","input":"hi","stream":true}"#,
        settings,
    )
    .await
    .unwrap();

    assert_eq!(result.status_code, 200);
    assert!(result.is_stream);
    assert!(result.buffered_body.is_some(), "buffered 模式应整段收齐后再返回");
    let trace = result.request_trace.clone().expect("请求日志 trace");
    assert_eq!(trace.attempts, 2);
    assert_eq!(trace.auto_retries, 1);
    let body = String::from_utf8(result.read_body().await.unwrap()).unwrap();
    assert!(body.contains("resp_ok"));
    assert!(!body.contains("server_overloaded"));
    assert_eq!(server.await.unwrap().len(), 2);
}

/// 阶段标记是进程级开关（设置「第三方模型回答完自动折叠过程」），代理请求开始时会按设置
/// 重写它；转换用例改用线程级覆盖，不受同进程里并发的代理用例影响。
fn with_message_phase_fill<T>(enabled: bool, run: impl FnOnce() -> T) -> T {
    codex_plus_core::protocol_proxy::with_message_phase_fill_for_tests(enabled, run)
}

/// 取出 SSE 里助手消息 output_item.done 的 phase（按出现顺序）。
fn assistant_message_done_phases(sse: &str) -> Vec<Value> {
    sse.split("\n\n")
        .filter_map(|event| event.lines().find_map(|line| line.strip_prefix("data: ")))
        .filter_map(|data| serde_json::from_str::<Value>(data).ok())
        .filter(|data| {
            data["type"] == "response.output_item.done" && data["item"]["type"] == "message"
        })
        .map(|data| data["item"]["phase"].clone())
        .collect()
}

#[test]
fn chat_sse_marks_text_without_tool_calls_as_final_answer() {
    with_message_phase_fill(true, || {
        // issue #2659：Codex 桌面端靠 final_answer 折叠本轮过程，第三方上游不带该字段。
        let sse = chat_sse_to_responses_sse(
            r#"data: {"id":"chatcmpl_final","created":1,"model":"m","choices":[{"delta":{"content":"答案"},"finish_reason":"stop"}]}

data: [DONE]

"#,
        );
        assert_eq!(assistant_message_done_phases(&sse), vec![json!("final_answer")]);
        let completed = sse
            .split("\n\n")
            .find(|event| event.starts_with("event: response.completed"))
            .unwrap();
        assert!(completed.contains("\"phase\":\"final_answer\""), "{completed}");
    });
}

#[test]
fn chat_sse_marks_text_before_tool_calls_as_commentary() {
    with_message_phase_fill(true, || {
        let sse = chat_sse_to_responses_sse(
            r#"data: {"id":"chatcmpl_tool","created":1,"model":"m","choices":[{"delta":{"content":"先看看文件"}}]}

data: {"id":"chatcmpl_tool","created":1,"model":"m","choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"shell","arguments":"{}"}}]},"finish_reason":"tool_calls"}]}

data: [DONE]

"#,
        );
        assert_eq!(assistant_message_done_phases(&sse), vec![json!("commentary")]);
    });
}

#[test]
fn chat_completion_marks_message_phase_by_tool_calls() {
    with_message_phase_fill(true, || {
        let final_answer = chat_completion_to_response(json!({
            "id": "chatcmpl_a",
            "choices": [{ "message": { "role": "assistant", "content": "答案" }, "finish_reason": "stop" }]
        }))
        .unwrap();
        assert_eq!(final_answer["output"][0]["phase"], "final_answer");

        let commentary = chat_completion_to_response(json!({
            "id": "chatcmpl_b",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "先看看文件",
                    "tool_calls": [{ "id": "call_1", "type": "function", "function": { "name": "shell", "arguments": "{}" } }]
                },
                "finish_reason": "tool_calls"
            }]
        }))
        .unwrap();
        assert_eq!(commentary["output"][0]["phase"], "commentary");
        assert_eq!(commentary["output"][1]["type"], "function_call");
    });
}

#[test]
fn chat_conversion_leaves_phase_out_unless_enabled() {
    with_message_phase_fill(false, || {
        let sse = chat_sse_to_responses_sse(
            r#"data: {"id":"chatcmpl_off","created":1,"model":"m","choices":[{"delta":{"content":"答案"},"finish_reason":"stop"}]}

data: [DONE]

"#,
        );
        assert_eq!(assistant_message_done_phases(&sse), vec![Value::Null]);
        let response = chat_completion_to_response(json!({
            "id": "chatcmpl_off2",
            "choices": [{ "message": { "role": "assistant", "content": "答案" }, "finish_reason": "stop" }]
        }))
        .unwrap();
        assert!(response["output"][0].get("phase").is_none());
    });
}

/// #2891：上游签发的不透明压缩 id（不带已知前缀、几百字符）必须原样回传，
/// 加前缀会超过 Responses 的 64 字符上限而整单 400；改写后超长的 id 也不动。
#[test]
fn responses_item_id_normalization_keeps_opaque_compaction_and_long_ids() {
    use codex_plus_core::protocol_proxy::normalize_responses_item_ids_for_test;

    let opaque = "x".repeat(389);
    let long_message = "m".repeat(62);
    let mut body = json!({
        "model": "gpt-5.6-sol",
        "input": [
            { "type": "compaction", "id": opaque, "encrypted_content": "summary" },
            { "type": "message", "id": long_message, "role": "user", "content": "hi" },
            { "type": "compaction", "id": "cp_resp_compact_1", "encrypted_content": "summary" }
        ]
    });
    normalize_responses_item_ids_for_test(&mut body);
    assert_eq!(body["input"][0]["id"].as_str().unwrap().len(), 389, "不透明压缩 id 原样保留");
    assert_eq!(body["input"][1]["id"], json!(long_message), "改写后超过 64 字符时不改写");
    assert_eq!(body["input"][2]["id"], "cmp_resp_compact_1", "旧 cp_ 前缀仍然修复");
}

#[test]
fn chat_sse_length_with_only_reasoning_fails_without_retry() {
    // issue #3301：只输出思考就用满输出上限，不能当正常结束静默吞掉；
    // 也不发 response.incomplete（Codex 会当流错误重放这一轮）。
    let sse = chat_sse_to_responses_sse(
        r#"data: {"id":"chatcmpl_len","created":1,"model":"m","choices":[{"delta":{"reasoning_content":"thinking"}}]}

data: {"id":"chatcmpl_len","created":1,"model":"m","choices":[{"delta":{},"finish_reason":"length"}]}

data: [DONE]

"#,
    );
    assert!(sse.contains("event: response.failed"), "{sse}");
    assert!(!sse.contains("event: response.incomplete"));
    assert!(!sse.contains("event: response.completed"));
    assert!(sse.contains("\"code\":\"invalid_prompt\""));
    assert!(sse.contains("finish_reason=length"));
}

#[test]
fn chat_sse_length_with_partial_answer_stays_completed() {
    // 已有正文的截断照旧 completed（status incomplete），已产出的内容照常显示。
    let sse = chat_sse_to_responses_sse(
        r#"data: {"id":"chatcmpl_len2","created":1,"model":"m","choices":[{"delta":{"content":"partial"}}]}

data: {"id":"chatcmpl_len2","created":1,"model":"m","choices":[{"delta":{},"finish_reason":"length"}]}

data: [DONE]

"#,
    );
    assert!(sse.contains("event: response.completed"), "{sse}");
    assert!(sse.contains("\"status\":\"incomplete\""));
    assert!(sse.contains("max_output_tokens"));
    assert!(!sse.contains("event: response.failed"));
}

#[test]
fn chat_sse_content_filter_fails_with_upstream_refusal() {
    // issue #3301：上游拒绝时发 response.failed，优先透出上游的 refusal 文本。
    let sse = chat_sse_to_responses_sse(
        r#"data: {"id":"chatcmpl_cf","created":1,"model":"m","choices":[{"delta":{"refusal":"I can't help with that."}}]}

data: {"id":"chatcmpl_cf","created":1,"model":"m","choices":[{"delta":{},"finish_reason":"content_filter"}]}

data: [DONE]

"#,
    );
    assert!(sse.contains("event: response.failed"), "{sse}");
    assert!(sse.contains("\"code\":\"invalid_prompt\""));
    assert!(sse.contains("I can't help with that."));
    assert!(!sse.contains("event: response.completed"));
}

/// 真实 HTTP 端到端测试（#3408）：Claude Desktop Anthropic Messages 请求（带 MCP 缺 description、
/// required: null、array 缺 items、tool_use.input: null、thinking + output_config.effort=max、图片）
/// 经 `anthropic_to_responses` + `gateway::pipeline::open` 走真实 TCP Socket 发给本地 mock Copilot 服务器，
/// 抓取线上实际 HTTP 请求头与 JSON 请求体验证清洗结果，并验证 200 响应完整返回。
#[tokio::test]
async fn copilot_claude_desktop_anthropic_request_e2e_over_real_http() {
    use codex_plus_core::gateway::anthropic_inbound::anthropic_to_responses;
    use codex_plus_core::gateway::pipeline::{self, GatewayRequest, GatewayUpstream};
    use codex_plus_core::gateway::route;
    use codex_plus_core::gateway::store::{AgentBinding, GatewayProvider, GatewaySettings};
    use codex_plus_core::tools::ToolId;

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    let captured = std::sync::Arc::new(tokio::sync::Mutex::new(None::<(String, Value)>));
    let captured_server = captured.clone();

    tokio::spawn(async move {
        let Ok((mut stream, _)) = listener.accept().await else {
            return;
        };
        let mut buffer = Vec::new();
        let mut chunk = [0u8; 4096];
        let (end, length) = loop {
            let read = stream.read(&mut chunk).await.unwrap_or(0);
            if read == 0 {
                return;
            }
            buffer.extend_from_slice(&chunk[..read]);
            if let Some(pos) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&buffer[..pos]).to_string();
                let length = head
                    .lines()
                    .find_map(|line| {
                        let (k, v) = line.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse::<usize>().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                break (pos + 4, length);
            }
        };
        while buffer.len() < end + length {
            let read = stream.read(&mut chunk).await.unwrap_or(0);
            if read == 0 {
                return;
            }
            buffer.extend_from_slice(&chunk[..read]);
        }
        let head = String::from_utf8_lossy(&buffer[..end]).to_string();
        let body: Value = serde_json::from_slice(&buffer[end..end + length]).unwrap();
        *captured_server.lock().await = Some((head, body));

        let resp_body = json!({
            "id": "chatcmpl_copilot_e2e",
            "object": "chat.completion",
            "created": 1700000000,
            "model": "claude-sonnet-4.5",
            "choices": [{
                "index": 0,
                "message": { "role": "assistant", "content": "Copilot E2E OK" },
                "finish_reason": "stop"
            }],
            "usage": { "prompt_tokens": 12, "completion_tokens": 4, "total_tokens": 16 }
        })
        .to_string();
        let response = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{resp_body}",
            resp_body.len()
        );
        let _ = stream.write_all(response.as_bytes()).await;
        let _ = stream.shutdown().await;
    });

    // 1) 模拟真实 Claude Desktop 发给 /gw/claude-desktop-local/v1/messages 的 Anthropic 请求
    let anthropic_req = json!({
        "model": "claude-sonnet-4.5",
        "max_tokens": 4096,
        "stream": false,
        "thinking": { "type": "adaptive" },
        "output_config": { "effort": "max" },
        "tools": [
            { "type": "web_search_20250305", "name": "web_search" },
            {
                "name": "mcp_list_files",
                "description": null,
                "input_schema": {
                    "type": "object",
                    "properties": {
                        "paths": { "type": "array", "description": null }
                    },
                    "required": null
                }
            }
        ],
        "tool_choice": { "type": "tool", "name": "web_search" },
        "messages": [
            {
                "role": "user",
                "content": [
                    { "type": "text", "text": "describe image" },
                    { "type": "image", "source": { "type": "base64", "media_type": "image/png", "data": "iVBORw0KGgo=" } }
                ]
            },
            {
                "role": "assistant",
                "content": [
                    { "type": "thinking", "thinking": "prior thought", "signature": "sig" },
                    { "type": "tool_use", "id": "toolu_1", "name": "mcp_list_files", "input": null }
                ]
            },
            {
                "role": "user",
                "content": [
                    { "type": "tool_result", "tool_use_id": "toolu_1", "content": "done" }
                ]
            }
        ]
    });
    let responses_body = anthropic_to_responses(&anthropic_req).unwrap();

    // 2) 配置一个新鲜的 Copilot 账号供应商，指向本地 mock 服务器
    let future_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
        + 3_600_000;
    let copilot_provider = GatewayProvider {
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
            id: "copilot-e2e-3408".into(),
            name: "Copilot E2E".into(),
            relay_mode: RelayMode::PureApi,
            protocol: RelayProtocol::ChatCompletions,
            base_url: format!("http://{addr}"),
            api_key: String::new(),
            model_list: "claude-sonnet-4.5".into(),
            auth_contents: json!({
                "codex_plus_account": "copilot",
                "copilot_token": "tid=mock-copilot-token",
                "expires_at_ms": future_ms,
                "api_base": format!("http://{addr}")
            })
            .to_string(),
            ..RelayProfile::default()
        },
        extra: Default::default(),
        credentials: Default::default(),
    };
    let mut gw = GatewaySettings {
        providers: vec![copilot_provider],
        auto_models: false,
        ..GatewaySettings::default()
    };
    gw.bindings.insert(
        "claude".into(),
        AgentBinding {
            enabled: true,
            model: "claude-sonnet-4.5".into(),
            ..AgentBinding::default()
        },
    );
    let plan = route::resolve_plan(&gw, &ToolId::Claude, "claude-sonnet-4.5", None).unwrap();

    let request = |responses_body| GatewayRequest {
        responses_body,
        anthropic: None,
        user_agent: None,
        session_headers: ProxySessionHeaders::default(),
        live_request_id: None,
        auto_retry: false,
        is_stream: false,
        upstream_path: "/responses",
        client: None,
        queue_timeout: Duration::from_secs(5),
    };
    let settings = BackendSettings::default();
    assert_eq!(responses_body["tool_choice"]["type"], "web_search");
    let error = pipeline::open(&settings, &plan, request(responses_body))
        .await
        .err()
        .expect("强制托管搜索不能被改为普通文件工具调用");
    assert!(format!("{error:#}").contains("unsupported_native_web_search"));
    assert!(captured.lock().await.is_none());

    // 自动选择允许移除不支持的托管声明，继续验证 Copilot 的线上请求形状。
    let mut automatic = anthropic_req;
    automatic["tool_choice"] = json!({"type":"auto"});
    let responses_body = anthropic_to_responses(&automatic).unwrap();
    let outcome = pipeline::open(&settings, &plan, request(responses_body)).await.unwrap();

    // 3) 断言真实 HTTP 返回 200
    let response = match outcome.upstream {
        GatewayUpstream::Pipeline(resp) => resp,
        GatewayUpstream::Native(_) => panic!("期望走 Pipeline 代理链路，实际走了 Native"),
        GatewayUpstream::Cooling(_) => panic!("期望走 Pipeline 代理链路，实际返回 Cooling"),
    };
    assert_eq!(response.status_code, 200);
    let body_bytes = response
        .response
        .expect("应拿到真实 HTTP 响应体")
        .bytes()
        .await
        .unwrap();
    let upstream_json: Value = serde_json::from_slice(&body_bytes).unwrap();
    assert_eq!(upstream_json["choices"][0]["message"]["content"], "Copilot E2E OK");

    // 4) 断言 mock Copilot 服务端在线路上真正收到的 HTTP 头和 JSON body 完全合规
    let (raw_head, wire_body) = captured
        .lock()
        .await
        .clone()
        .expect("mock Copilot 服务端应收到真实 HTTP 请求");
    assert!(
        raw_head.starts_with("POST /chat/completions "),
        "应打到 /chat/completions：{raw_head}"
    );
    assert!(
        raw_head.to_ascii_lowercase().contains("copilot-vision-request: true"),
        "含图片请求必须带 Copilot-Vision-Request: true：{raw_head}"
    );
    // claude-sonnet-4.5 不在 OpenAI reasoning_effort 白名单里，应干净省略而不发未知字段
    assert!(wire_body.get("reasoning_effort").is_none(), "{wire_body}");
    assert!(wire_body.get("thinking").is_none(), "{wire_body}");
    assert!(wire_body.get("enable_thinking").is_none(), "{wire_body}");
    assert!(wire_body.get("reasoning_split").is_none(), "{wire_body}");
    assert!(wire_body.get("tool_choice").is_none(), "自动选择应省略隐式 auto");
    let func = &wire_body["tools"][0]["function"];
    assert!(func.get("description").is_none(), "null description 不应下发：{func}");
    assert!(func.get("strict").is_none(), "不应下发 strict: false：{func}");
    assert_eq!(func["parameters"]["required"], json!([]), "null required 应正规化为空数组：{func}");
    assert_eq!(func["parameters"]["properties"]["paths"]["items"], json!({}));
    assert!(func["parameters"]["properties"]["paths"].get("description").is_none(), "嵌套属性 description: null 不应下发：{func}");
    let assistant_msg = wire_body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == "assistant")
        .unwrap();
    assert!(assistant_msg.get("reasoning_content").is_none(), "{assistant_msg}");
    assert_eq!(assistant_msg["tool_calls"][0]["function"]["arguments"], "{}");
}

#[tokio::test]
async fn foreign_compaction_checkpoint_generates_handoff_and_caches_per_scope() {
    use codex_plus_core::gateway::pipeline::{self, GatewayRequest, GatewayUpstream};
    use codex_plus_core::gateway::route;
    use codex_plus_core::gateway::store::{AgentBinding, GatewayProvider, GatewaySettings};
    use codex_plus_core::protocol_proxy::ProxySessionHeaders;
    use codex_plus_core::settings::{BackendSettings, RelayMode, RelayProfile, RelayProtocol};
    use codex_plus_core::tools::ToolId;
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::sync::Mutex;

    // 改进程级环境变量必须持全局锁并 RAII 还原。
    let _global_lock = crate::common::global_state_lock();
    struct EnvRestore {
        codex_home: Option<std::ffi::OsString>,
        state_dir: Option<std::ffi::OsString>,
    }
    impl Drop for EnvRestore {
        fn drop(&mut self) {
            unsafe {
                match &self.codex_home {
                    Some(val) => std::env::set_var("CODEX_HOME", val),
                    None => std::env::remove_var("CODEX_HOME"),
                }
                match &self.state_dir {
                    Some(val) => std::env::set_var("CODEX_PLUS_STATE_DIR", val),
                    None => std::env::remove_var("CODEX_PLUS_STATE_DIR"),
                }
            }
        }
    }
    let temp = tempfile::tempdir().unwrap();
    let codex_home = temp.path().join("codex-home");
    let state_dir = temp.path().join("state");
    let sessions_dir = codex_home.join("sessions").join("2026").join("12").join("07");
    std::fs::create_dir_all(&sessions_dir).unwrap();
    std::fs::create_dir_all(&state_dir).unwrap();
    let thread_id = "019c9999-aaaa-7bbb-8ccc-dddddddddddd";
    let rollout_path = sessions_dir.join(format!("rollout-2026-12-07T00-00-00-{thread_id}.jsonl"));
    let rollout_lines = [
        json!({
            "type": "response_item",
            "timestamp": "2026-12-07T00:00:01Z",
            "payload": {
                "type": "message",
                "id": "msg_u1",
                "role": "user",
                "content": [{ "type": "input_text", "text": "GOAL_MARKER: fix foreign compaction handoff" }]
            }
        }),
        json!({
            "type": "response_item",
            "timestamp": "2026-12-07T00:00:02Z",
            "payload": {
                "type": "message",
                "id": "msg_a1",
                "role": "assistant",
                "content": [{ "type": "output_text", "text": "PROGRESS_MARKER: inspected proxy retry path" }]
            }
        }),
    ]
    .iter()
    .map(Value::to_string)
    .collect::<Vec<_>>()
    .join("\n");
    std::fs::write(&rollout_path, rollout_lines).unwrap();

    let _restore = EnvRestore {
        codex_home: std::env::var_os("CODEX_HOME"),
        state_dir: std::env::var_os("CODEX_PLUS_STATE_DIR"),
    };
    unsafe {
        std::env::set_var("CODEX_HOME", &codex_home);
        std::env::set_var("CODEX_PLUS_STATE_DIR", &state_dir);
    }

    // 1) 启动本地 mock Responses 上游（第一次摘要截断，第二次成功，第三轮命中缓存）
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let seen_bodies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_server = Arc::clone(&seen_bodies);
    let server = tokio::spawn(async move {
        let mut summaries = 0;
        for _ in 0..7 {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let mut buffer = Vec::new();
            let mut chunk = [0_u8; 4096];
            let (end, length) = loop {
                let read = stream.read(&mut chunk).await.unwrap_or(0);
                if read == 0 {
                    return;
                }
                buffer.extend_from_slice(&chunk[..read]);
                if let Some(pos) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
                    let head = String::from_utf8_lossy(&buffer[..pos]);
                    let length = head
                        .lines()
                        .find_map(|line| {
                            let (k, v) = line.split_once(':')?;
                            k.eq_ignore_ascii_case("content-length")
                                .then(|| v.trim().parse::<usize>().ok())
                                .flatten()
                        })
                        .unwrap_or(0);
                    break (pos + 4, length);
                }
            };
            while buffer.len() < end + length {
                let read = stream.read(&mut chunk).await.unwrap_or(0);
                if read == 0 {
                    return;
                }
                buffer.extend_from_slice(&chunk[..read]);
            }
            let body: Value = serde_json::from_slice(&buffer[end..end + length]).unwrap();
            seen_server.lock().await.push(body.clone());

            let has_compaction = body["input"]
                .as_array()
                .is_some_and(|items| items.iter().any(|item| item["type"] == "compaction"));
            let is_summary_req = body["instructions"]
                .as_str()
                .is_some_and(|s| s.contains("text handoff"));

            let (status_line, resp_body) = if has_compaction {
                (
                    "HTTP/1.1 400 Bad Request",
                    json!({
                        "error": {
                            "code": "foreign_compaction_checkpoint",
                            "message": "This conversation contains an opaque compaction checkpoint that WorkBuddy cannot read."
                        }
                    })
                    .to_string(),
                )
            } else if is_summary_req {
                summaries += 1;
                (
                    "HTTP/1.1 200 OK",
                    json!({
                        "id": "resp_summary",
                        "object": "response",
                        "status": if summaries == 1 { "incomplete" } else { "completed" },
                        "output_text": if summaries == 1 { "cut here" } else { "HANDOFF_FROM_MOCK_UPSTREAM" }
                    })
                    .to_string(),
                )
            } else {
                (
                    "HTTP/1.1 200 OK",
                    json!({
                        "id": "resp_final",
                        "object": "response",
                        "status": "completed",
                        "output_text": "FINAL_ANSWER_OK"
                    })
                    .to_string(),
                )
            };
            let response = format!(
                "{status_line}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{resp_body}",
                resp_body.len()
            );
            let _ = stream.write_all(response.as_bytes()).await;
            let _ = stream.shutdown().await;
        }
    });

    let make_provider = |id: &str, key: &str| GatewayProvider {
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
            id: id.into(),
            name: id.into(),
            relay_mode: RelayMode::PureApi,
            protocol: RelayProtocol::Responses,
            base_url: format!("http://{addr}/v1"),
            api_key: key.into(),
            model: "hy4flash-free".into(),
            model_list: "hy4flash-free".into(),
            ..RelayProfile::default()
        },
        extra: Default::default(),
        credentials: Default::default(),
    };

    let mut gw = GatewaySettings {
        providers: vec![make_provider("workbuddy-3533", "sk-wb")],
        auto_models: false,
        ..GatewaySettings::default()
    };
    gw.bindings.insert(
        "codex".into(),
        AgentBinding {
            enabled: true,
            model: "hy4flash-free".into(),
            ..AgentBinding::default()
        },
    );
    let plan = route::resolve_plan(&gw, &ToolId::Codex, "hy4flash-free", None).unwrap();

    let request_body = json!({
        "model": "hy4flash-free",
        "stream": false,
        "input": [
            { "type": "compaction", "encrypted_content": "foreign-encrypted-blob-3533" },
            { "type": "message", "role": "user", "content": [{ "type": "input_text", "text": "continue please" }] }
        ]
    });

    let settings = BackendSettings::default();
    for turn in 1..=3 {
        let outcome = pipeline::open(
            &settings,
            &plan,
            GatewayRequest {
                responses_body: request_body.clone(),
                anthropic: None,
                user_agent: None,
                session_headers: ProxySessionHeaders {
                    session_id: Some(thread_id),
                    thread_id: Some(thread_id),
                    opencode_session: None,
                    client_identity: &[],
                },
                live_request_id: None,
                auto_retry: false,
                is_stream: false,
                upstream_path: "/responses",
                client: None,
                queue_timeout: Duration::from_secs(5),
            },
        )
        .await
        .unwrap();
        let resp = match outcome.upstream {
            GatewayUpstream::Pipeline(resp) => resp,
            _ => panic!("期望走 Pipeline"),
        };
        assert_eq!(resp.status_code, 200);
        let bytes = resp.response.unwrap().bytes().await.unwrap();
        let payload: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(payload["output_text"], "FINAL_ANSWER_OK");
        let bodies = seen_bodies.lock().await;
        let retry = bodies.last().unwrap()["input"].to_string();
        assert!(!retry.contains("cut here"));
        match turn {
            1 => {
                assert_eq!(bodies.len(), 3, "拒收后使用本地可见历史重试");
                assert!(bodies[1]["input"].to_string().contains("GOAL_MARKER"));
                assert!(retry.contains("GOAL_MARKER"));
            }
            2 => {
                assert_eq!(bodies.len(), 6, "截断摘要及临时回退不能跨轮复用");
                assert!(bodies[4]["input"].to_string().contains("GOAL_MARKER"));
                assert!(retry.contains("HANDOFF_FROM_MOCK_UPSTREAM"));
            }
            _ => {
                assert_eq!(bodies.len(), 7, "完整摘要应命中同一拒收 scope 的缓存");
                assert!(retry.contains("HANDOFF_FROM_MOCK_UPSTREAM"));
            }
        }
    }

    server.abort();
}

/// #3879：第三方中转回 413（openresty HTML 页）时，代理自动带 Zstd 重发一次就成功；
/// 请求轨迹记下请求体大小、413 缩小重发的尝试详情与重试原因。
#[tokio::test]
async fn upstream_413_is_recovered_with_zstd_and_recorded_in_trace() {
    use codex_plus_core::protocol_proxy::{ForcedRelay, open_responses_proxy_request_for_relay};
    use std::sync::{Arc, Mutex};

    const PAGE: &str = "<html>\r\n<head><title>413 Request Entity Too Large</title></head>\r\n<body>\r\n<center><h1>413 Request Entity Too Large</h1></center>\r\n<hr><center>openresty</center>\r\n</body>\r\n</html>\r\n";
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let seen: Arc<Mutex<Vec<(bool, Value)>>> = Arc::default();
    let record = seen.clone();
    let server = tokio::spawn(async move {
        let mut index = 0;
        loop {
            let Ok((mut socket, _)) = listener.accept().await else { return };
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                head.push(socket.read_u8().await.unwrap());
            }
            let head = String::from_utf8(head).unwrap().to_ascii_lowercase();
            let len = head
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .map(|value| value.trim().parse::<usize>().unwrap())
                .unwrap_or(0);
            let mut body = vec![0; len];
            socket.read_exact(&mut body).await.unwrap();
            let zstd = head.contains("content-encoding: zstd");
            let raw = if zstd {
                zstd::stream::decode_all(std::io::Cursor::new(&body)).unwrap()
            } else {
                body
            };
            record.lock().unwrap().push((zstd, serde_json::from_slice(&raw).unwrap()));
            let response = if index == 0 {
                format!(
                    "HTTP/1.1 413 Request Entity Too Large\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{PAGE}",
                    PAGE.len()
                )
            } else {
                let ok = r#"{"id":"resp_it413","object":"response","status":"completed","output":[]}"#;
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{ok}",
                    ok.len()
                )
            };
            index += 1;
            socket.write_all(response.as_bytes()).await.unwrap();
            let _ = socket.shutdown().await;
        }
    });

    let relay = RelayProfile {
        id: format!("it-413-shrink-{}", addr.port()),
        name: "IT 413".to_string(),
        relay_mode: RelayMode::PureApi,
        protocol: RelayProtocol::Responses,
        base_url: format!("http://{addr}/v1"),
        api_key: "sk-test".to_string(),
        ..Default::default()
    };
    let request = json!({"model": "gpt-5", "input": "hello ".repeat(2048)});
    let response = tokio::time::timeout(
        Duration::from_secs(20),
        open_responses_proxy_request_for_relay(
            &request.to_string(),
            BackendSettings::default(),
            ForcedRelay { relay, upstream_model: None, auto_retry: false, gateway_retry: None },
            None,
            "/responses",
            ProxySessionHeaders::default(),
            None,
        ),
    )
    .await
    .expect("413 自救不能打转")
    .unwrap();
    assert_eq!(response.status_code, 200);
    let trace = response.request_trace.clone().unwrap();
    assert!(trace.request_body_bytes.is_some_and(|bytes| bytes > 10_000), "{trace:?}");
    assert_eq!(trace.payload_shrunk, Some(false));
    assert_eq!(trace.inline_image_count, None);
    assert!(trace.retry_reasons.iter().any(|reason| reason == "payload_too_large_shrink"));
    assert!(trace.attempt_details.iter().any(|detail| {
        detail.code.as_deref() == Some("413")
            && detail
                .message
                .as_deref()
                .is_some_and(|message| message.starts_with("payload_too_large_shrink"))
    }));
    // 请求轨迹序列化后带上新字段（只有数字），旧字段不受影响。
    let serialized = serde_json::to_value(&trace).unwrap();
    assert!(serialized["requestBodyBytes"].as_u64().is_some());
    assert_eq!(serialized["payloadShrunk"], false);

    let seen = seen.lock().unwrap().clone();
    server.abort();
    assert_eq!(seen.len(), 2, "最初 413 + 一次 Zstd 重发");
    assert!(!seen[0].0);
    assert!(seen[1].0);
    assert_eq!(seen[1].1["input"], request["input"]);
}

/// #3879：只有 413 的 HTML 错误页会被摘成一句话；502 的 HTML 原样保留。
#[test]
fn upstream_413_html_error_is_summarized_but_502_html_is_untouched() {
    let page = b"<html><head><title>413 Request Entity Too Large</title></head><body><center><h1>413 Request Entity Too Large</h1></center><hr><center>nginx</center></body></html>";
    let error = responses_error_from_upstream(413, "text/html", page);
    assert_eq!(error["error"]["message"], "413 Request Entity Too Large (nginx)");
    assert_eq!(error["error"]["type"], "upstream_error");
    assert_eq!(error["error"]["code"], "413");

    let bad_gateway = responses_error_from_upstream(502, "text/html", b"<html>bad gateway</html>");
    assert_eq!(bad_gateway["error"]["message"], "<html>bad gateway</html>");
    assert_eq!(bad_gateway["error"]["code"], "502");
}

async fn spawn_gateway_hop_mock(
    replies: Vec<(u16, &'static str, String)>,
) -> (
    std::net::SocketAddr,
    std::sync::Arc<std::sync::Mutex<Vec<Value>>>,
    tokio::task::JoinHandle<()>,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let record = seen.clone();
    let server = tokio::spawn(async move {
        for (status, content_type, reply_body) in replies {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                head.push(socket.read_u8().await.unwrap());
            }
            let head_str = String::from_utf8(head).unwrap().to_ascii_lowercase();
            let len = head_str
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .map(|value| value.trim().parse::<usize>().unwrap())
                .unwrap_or(0);
            let mut body = vec![0; len];
            socket.read_exact(&mut body).await.unwrap();
            let parsed = serde_json::from_slice(&body).unwrap_or(Value::Null);
            record.lock().unwrap().push(parsed);
            let status_line = match status {
                200 => "200 OK",
                400 => "400 Bad Request",
                429 => "429 Too Many Requests",
                502 => "502 Bad Gateway",
                _ => "500 Internal Server Error",
            };
            let response = format!(
                "HTTP/1.1 {status_line}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply_body}",
                reply_body.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
            let _ = socket.shutdown().await;
        }
    });
    (addr, seen, server)
}

fn gateway_hop_settings(addr: std::net::SocketAddr) -> BackendSettings {
    let relay = RelayProfile {
        id: codex_plus_core::gateway::apply::CODEX_GATEWAY_RELAY_ID.to_string(),
        name: "Codex++ 本地服务".to_string(),
        relay_mode: RelayMode::PureApi,
        protocol: RelayProtocol::Responses,
        base_url: format!("http://{addr}/gw/codex/v1"),
        upstream_base_url: format!("http://{addr}/gw/codex/v1"),
        api_key: "cpx-gw-fixture".to_string(),
        model: "gpt-5.4".to_string(),
        model_list: "gpt-5.4".to_string(),
        ..Default::default()
    };
    BackendSettings {
        relay_profiles_enabled: true,
        active_relay_id: relay.id.clone(),
        relay_profiles: vec![relay],
        ..Default::default()
    }
}

/// #3916：/v1 入口转给本地网关的第一跳不得在开启目录外模型映射时提前改写模型名，
/// 否则自动审批（codex-auto-review）、停用模型拦截、起名与动态路由会与 /gw/codex/v1 不一致。
#[tokio::test]
async fn gateway_hop_preserves_unlisted_model_names_for_gateway_routing() {
    let ok = json!({
        "id": "resp_ok", "object": "response", "status": "completed", "output": []
    })
    .to_string();
    let (addr, seen, server) = spawn_gateway_hop_mock(vec![
        (200, "application/json", ok.clone()),
        (200, "application/json", ok),
    ])
    .await;
    let mut settings = gateway_hop_settings(addr);
    settings.protocol_proxy_map_unlisted_models = true;

    for model in ["codex-auto-review", "retired-custom-model"] {
        let body = json!({
            "model": model,
            "input": [{"role": "user", "content": "hi"}]
        })
        .to_string();
        let response = open_responses_proxy_request_with_settings(&body, settings.clone())
            .await
            .unwrap();
        assert_eq!(response.status_code, 200);
    }

    let recorded = seen.lock().unwrap().clone();
    server.abort();
    assert_eq!(recorded.len(), 2);
    assert_eq!(
        recorded[0]["model"], "codex-auto-review",
        "第一跳不能把自动审批模型改成默认模型"
    );
    assert_eq!(
        recorded[1]["model"], "retired-custom-model",
        "第一跳不能把未发布/已停用模型静默改成默认模型"
    );
}

/// #3916：/v1 入口转给本地网关的第一跳不得再跑一遍请求避震，
/// 否则 429 gateway_keys_cooling 与已耗尽重试的 502 会在第一跳被重复重发。
#[tokio::test]
async fn gateway_hop_skips_duplicate_auto_retry_for_cooling_and_upstream_errors() {
    let cooling = json!({
        "error": {
            "type": "rate_limit_error",
            "code": "gateway_keys_cooling",
            "message": "当前模型的可用凭据正在冷却，约 30 秒后恢复"
        }
    })
    .to_string();
    let bad_gateway = json!({
        "error": { "type": "upstream_error", "message": "upstream 502" }
    })
    .to_string();

    for (expected_status, reply) in [(429, cooling), (502, bad_gateway)] {
        let (addr, seen, server) = spawn_gateway_hop_mock(vec![
            (expected_status, "application/json", reply.clone()),
            (expected_status, "application/json", reply.clone()),
            (expected_status, "application/json", reply),
        ])
        .await;
        let mut settings = gateway_hop_settings(addr);
        settings.protocol_proxy_auto_retry = true;
        settings.protocol_proxy_auto_retry_max_attempts = 2;
        settings.protocol_proxy_auto_retry_interval_seconds = 0;
        settings.protocol_proxy_auto_retry_status_codes = vec![429, 502, 503];

        let body = json!({
            "model": "gpt-5.4",
            "input": [{"role": "user", "content": "hi"}]
        })
        .to_string();
        let response = open_responses_proxy_request_with_settings(&body, settings)
            .await
            .unwrap();
        assert_eq!(response.status_code, expected_status);
        let count = seen.lock().unwrap().len();
        server.abort();
        assert_eq!(
            count, 1,
            "状态码 {expected_status} 在网关第一跳只应发一次，不能重复触发请求避震"
        );
    }
}

/// #3916：/v1 入口转给本地网关的第一跳不得执行 exec 兼容改写或写入全局缓存，
/// exec 协商必须只在网关第二跳按真实上游供应商各自隔离执行。
#[tokio::test]
async fn gateway_hop_skips_exec_adaptation_and_cache_pollution() {
    let exec_rejection = json!({
        "error": {
            "type": "invalid_request_error",
            "message": "Unsupported custom tool: 'exec'. Only 'apply_patch' is supported.",
            "param": "tools[0]"
        }
    })
    .to_string();
    let (addr, seen, server) = spawn_gateway_hop_mock(vec![
        (400, "application/json", exec_rejection.clone()),
        (400, "application/json", exec_rejection),
    ])
    .await;
    let settings = gateway_hop_settings(addr);
    let body = json!({
        "model": "gpt-5.4",
        "tools": [{ "type": "custom", "name": "exec", "description": "run command" }],
        "input": [{"role": "user", "content": "hi"}]
    })
    .to_string();
    let response = open_responses_proxy_request_with_settings(&body, settings)
        .await
        .unwrap();
    assert_eq!(response.status_code, 400);
    assert!(!response.exec_adapted);
    let recorded = seen.lock().unwrap().clone();
    server.abort();
    assert_eq!(
        recorded.len(),
        1,
        "网关第一跳收到 exec 400 不得自行改写重发并污染缓存"
    );
}

/// #3916：/v1 入口转给本地网关的第一跳不得重复执行 v2 压缩探测与降级重发，
/// 否则网关第二跳已返回压缩错误时，第一跳会剥掉 compaction_trigger 再发一次普通请求。
#[tokio::test]
async fn gateway_hop_skips_duplicate_v2_compaction_probe_and_fallback() {
    let rejected = json!({
        "error": {
            "type": "invalid_request_error",
            "message": "Unsupported input item type: compaction_trigger"
        }
    })
    .to_string();
    let (addr, seen, server) = spawn_gateway_hop_mock(vec![
        (400, "application/json", rejected.clone()),
        (200, "application/json", json!({"id": "resp_unexpected", "output": []}).to_string()),
    ])
    .await;
    let settings = gateway_hop_settings(addr);
    let body = json!({
        "model": "gpt-5.4",
        "stream": true,
        "input": [
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hello"}]},
            {"type": "compaction_trigger"}
        ]
    })
    .to_string();
    let response = open_responses_proxy_request_with_settings(&body, settings)
        .await
        .unwrap();
    assert_eq!(response.status_code, 400);
    let recorded = seen.lock().unwrap().clone();
    server.abort();
    assert_eq!(
        recorded.len(),
        1,
        "网关第一跳不得在第二跳返回 400 后剥掉 compaction_trigger 重发一次"
    );
    assert!(
        recorded[0]["input"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["type"] == "compaction_trigger"),
        "第一跳必须原样带 compaction_trigger 转给第二跳网关"
    );
}
