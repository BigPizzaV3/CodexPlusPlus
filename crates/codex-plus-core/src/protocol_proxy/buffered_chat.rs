//! Buffered 模式下，先验证客户端工具调用，失败时至多改用一次非流式请求。

use std::collections::BTreeSet;
use std::time::Duration;

use serde_json::{Value, json};

use super::{
    BUFFERED_STREAM_MAX_BYTES, BUFFERED_STREAM_MAX_WAIT, ChatSseToResponsesConverter,
    CodexCustomToolKind, PROXY_AUTO_RETRY_ERROR_BODY_LIMIT, buffer_upstream_error_response,
    read_limited_body_with_wait, send_upstream_request_with_header_timeout, sse_block_json,
};
use crate::launcher::UpstreamWait;

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(crate) struct Aborted(#[source] anyhow::Error);

pub(super) struct CheckedResponse {
    pub response: reqwest::Response,
    pub body: Option<Vec<u8>>,
    pub retry_reason: Option<&'static str>,
    pub validation_failed: bool,
}

pub(super) async fn recover(
    mut response: reqwest::Response,
    request: &Value,
    original: &Value,
    wait: UpstreamWait<'_>,
    header_timeout: Option<Duration>,
    build_retry: impl FnOnce(&Value) -> anyhow::Result<reqwest::RequestBuilder>,
) -> anyhow::Result<CheckedResponse> {
    let reason = if response.status().is_success() {
        match read_and_check(&mut response, request, original, wait).await? {
            Ok(body) => {
                return Ok(CheckedResponse {
                    response,
                    body: Some(body),
                    retry_reason: None,
                    validation_failed: false,
                });
            }
            Err(reason) => reason,
        }
    } else {
        let (body, rebuilt) = wait
            .run(buffer_upstream_error_response(
                response,
                PROXY_AUTO_RETRY_ERROR_BODY_LIMIT,
            ))
            .await
            .map_err(Aborted)?;
        response = rebuilt;
        if response.status() != reqwest::StatusCode::BAD_GATEWAY
            || !serde_json::from_slice::<Value>(&body)
                .is_ok_and(|value| value["error"]["code"] == "empty_response")
        {
            return Ok(CheckedResponse {
                response,
                body: None,
                retry_reason: None,
                validation_failed: false,
            });
        }
        "empty_response"
    };

    if !matches!(
        reason,
        "empty_response" | "malformed_tool_call" | "stream_incomplete"
    ) {
        return invalid_response(reason, None);
    }

    // 尚未下发事件，也没有执行客户端工具。仅改变传输方式，保留模型和会话历史。
    drop(response);
    let mut retry_body = request.clone();
    retry_body["stream"] = json!(false);
    if let Some(fields) = retry_body.as_object_mut() {
        fields.remove("stream_options");
    }
    let builder = build_retry(&retry_body)?;
    let Ok(mut response) = wait
        .run(send_upstream_request_with_header_timeout(
            builder,
            header_timeout,
        ))
        .await
        .map_err(Aborted)?
    else {
        return invalid_response("retry_headers_unavailable", Some(reason));
    };
    if !response.status().is_success() {
        return Ok(CheckedResponse {
            response,
            body: None,
            retry_reason: Some(reason),
            validation_failed: false,
        });
    }
    match read_and_check(&mut response, request, original, wait).await? {
        Ok(body) => Ok(CheckedResponse {
            response,
            body: Some(body),
            retry_reason: Some(reason),
            validation_failed: false,
        }),
        Err(failure) => invalid_response(failure, Some(reason)),
    }
}

async fn read_and_check(
    response: &mut reqwest::Response,
    request: &Value,
    original: &Value,
    wait: UpstreamWait<'_>,
) -> anyhow::Result<Result<Vec<u8>, &'static str>> {
    let read = read_limited_body_with_wait(response, BUFFERED_STREAM_MAX_BYTES, Some(wait));
    let bytes = match tokio::time::timeout(BUFFERED_STREAM_MAX_WAIT, read)
        .await
        .map_err(|_| {
            Aborted(anyhow::anyhow!(
                "Buffered Chat response exceeded the wait limit"
            ))
        })?
        .map_err(Aborted)?
    {
        Ok(bytes) => bytes,
        Err(error) if error.is::<reqwest::Error>() => return Ok(Err("stream_incomplete")),
        Err(_) => return Ok(Err("response_too_large")),
    };
    Ok(validate(&bytes, request, original))
}

fn validate(bytes: &[u8], request: &Value, original: &Value) -> Result<Vec<u8>, &'static str> {
    let text = std::str::from_utf8(bytes).map_err(|_| "stream_incomplete")?;
    let mut converter = ChatSseToResponsesConverter::with_request(original);
    let mut output = if text.trim_start().starts_with('{') {
        let mut parsed = crate::web_search::parse_chat_response(bytes, "application/json")
            .map_err(|_| "stream_incomplete")?;
        if let Some(calls) = parsed
            .message
            .get_mut("tool_calls")
            .and_then(Value::as_array_mut)
        {
            for (index, call) in calls.iter_mut().enumerate() {
                let call = call.as_object_mut().ok_or("malformed_tool_call")?;
                call.insert("index".into(), json!(index));
            }
        }
        converter.push_parsed_chat_response(&parsed)
    } else {
        converter.push_bytes(bytes)
    };
    output.extend(converter.finish());

    let context = &converter.state.tool_context;
    let mut ids = BTreeSet::new();
    if let Some(messages) = request["messages"].as_array() {
        for message in messages {
            if let Some(calls) = message["tool_calls"].as_array() {
                ids.extend(calls.iter().filter_map(|call| call["id"].as_str()));
            }
        }
    }
    if !converter.state.tools.is_empty()
        && matches!(
            converter.state.finish_reason.as_deref(),
            Some("length" | "content_filter")
        )
    {
        return Err("incomplete_tool_batch");
    }
    for call in converter.state.tools.values() {
        let declared = request["tools"]
            .as_array()
            .and_then(|tools| {
                tools
                    .iter()
                    .find(|tool| tool["function"]["name"].as_str() == Some(call.name.as_str()))
            })
            .ok_or("malformed_tool_call")?;
        if call.call_id.trim().is_empty() || !ids.insert(&call.call_id) {
            return Err("malformed_tool_call");
        }
        if context.is_custom_tool_proxy(&call.name) && !context.is_tool_search_proxy(&call.name) {
            let input = super::reconstruct_custom_tool_call_input_with_context(
                context,
                &call.name,
                &call.arguments,
            );
            if input.trim().is_empty() {
                return Err("malformed_tool_call");
            }
            if context.custom_tools[&call.name].kind == CodexCustomToolKind::ApplyPatch
                && input.lines().any(|line| line.trim() == "*** Begin Patch")
                && !input.lines().any(|line| line.trim() == "*** End Patch")
            {
                return Err("malformed_tool_call");
            }
            continue;
        }
        let args: Value =
            serde_json::from_str(&call.arguments).map_err(|_| "malformed_tool_call")?;
        let required = declared
            .pointer("/function/parameters/required")
            .and_then(Value::as_array);
        if !args.is_object()
            || required.is_some_and(|keys| {
                keys.iter()
                    .any(|key| key.as_str().is_some_and(|key| args.get(key).is_none()))
            })
        {
            return Err("malformed_tool_call");
        }
    }

    let events = std::str::from_utf8(&output).map_err(|_| "stream_incomplete")?;
    for event in events.split("\n\n").filter_map(sse_block_json) {
        if event["type"] == "response.failed" {
            let error = &event["response"]["error"];
            let message = error["message"]
                .as_str()
                .unwrap_or_default()
                .to_ascii_lowercase();
            return Err(match error["code"].as_str() {
                Some("empty_response") => "empty_response",
                Some("stream_incomplete" | "stream_error") => "stream_incomplete",
                _ if message.contains("malformed") && message.contains("tool call") => {
                    "malformed_tool_call"
                }
                _ if converter.state.tools.is_empty() => return Ok(output),
                _ => "upstream_stream_error",
            });
        }
        if event["type"] == "response.completed" {
            if event["response"]["output"]
                .as_array()
                .is_some_and(|items| items.iter().any(|item| item["type"] != "reasoning"))
            {
                return Ok(output);
            }
            return Err("empty_response");
        }
    }
    Err("stream_incomplete")
}

fn invalid_response(
    failure: &'static str,
    retry_reason: Option<&'static str>,
) -> anyhow::Result<CheckedResponse> {
    let body = serde_json::to_vec(&json!({
        "error": {
            "code": "invalid_upstream_response",
            "type": "server_error",
            "message": format!("The Chat provider did not complete a valid response ({failure}). No tools were dispatched. Retry the turn or choose another provider.")
        }
    }))?;
    let response = http::Response::builder()
        .status(http::StatusCode::BAD_GATEWAY)
        .header(http::header::CONTENT_TYPE, "application/json")
        .body(reqwest::Body::from(body))?;
    Ok(CheckedResponse {
        response: reqwest::Response::from(response),
        body: None,
        retry_reason,
        validation_failed: true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol_proxy::{ForcedRelay, ProxySessionHeaders, UpstreamWireApi};
    use crate::settings::{BackendSettings, RelayMode, RelayProfile, RelayProtocol};

    fn function() -> Value {
        json!({"name":"lookup","parameters":{"type":"object","required":["key"]}})
    }

    fn chunk(delta: Value, reason: &str) -> String {
        let body =
            json!({"id":"chatcmpl-fixture","choices":[{"delta":delta,"finish_reason":reason}]});
        format!("data: {body}\n\ndata: [DONE]\n\n")
    }

    fn tool(index: usize, id: &str, name: &str, arguments: &str) -> Value {
        json!({"index":index,"id":id,"type":"function","function":{"name":name,"arguments":arguments}})
    }

    #[test]
    fn permits_equal_arguments_with_distinct_ids_and_rejects_replayed_ids() {
        let args = r#"{"key":"fixture"}"#;
        let first = tool(0, "call_a", "lookup", args);
        let body = |second_id| {
            chunk(
                json!({"tool_calls":[
                    first, tool(1, second_id, "lookup", args)
                ]}),
                "tool_calls",
            )
        };
        let request = json!({"tools":[{"type":"function","function":function()}],
            "messages":[{"role":"assistant","tool_calls":[{"id":"prior"}]}]});
        let result = validate(body("call_b").as_bytes(), &request, &json!({})).unwrap();
        let done = std::str::from_utf8(&result)
            .unwrap()
            .matches("event: response.output_item.done")
            .count();
        assert_eq!(done, 2);
        for duplicate in ["prior", "call_a"] {
            assert_eq!(
                validate(body(duplicate).as_bytes(), &request, &json!({})),
                Err("malformed_tool_call")
            );
        }
    }

    #[test]
    fn accepts_raw_tools_and_patch_wrappers() {
        let original = json!({"tools":[{"type":"custom","name":"raw_input"},{"type":"custom","name":"apply_patch"}]});
        let request = json!({"tools":[{"type":"function","function":{"name":"raw_input"}},
            {"type":"function","function":{"name":"apply_patch"}}]});
        let patch = "*** Begin Patch\n*** Add File: example.txt\n+example\n*** End Patch";
        let fenced = format!("```diff\n{patch}\n```");
        let quoted = json!(patch).to_string();
        for (name, input, expected) in [
            (
                "raw_input",
                "free text without JSON",
                "free text without JSON",
            ),
            ("apply_patch", patch, patch),
            ("apply_patch", &fenced, patch),
            ("apply_patch", &quoted, patch),
        ] {
            let body = chunk(
                json!({"tool_calls":[tool(0,"call_a",name,input)]}),
                "tool_calls",
            );
            let output = validate(body.as_bytes(), &request, &original).unwrap();
            let result = std::str::from_utf8(&output)
                .unwrap()
                .split("\n\n")
                .filter_map(sse_block_json)
                .find(|event| event["type"] == "response.output_item.done")
                .unwrap();
            assert_eq!(result["item"]["input"], expected);
        }
        let incomplete = patch.strip_suffix("\n*** End Patch").unwrap();
        let body = chunk(
            json!({"tool_calls":[tool(0,"call_a","apply_patch",incomplete)]}),
            "tool_calls",
        );
        assert_eq!(
            validate(body.as_bytes(), &request, &original),
            Err("malformed_tool_call")
        );
    }

    #[test]
    fn keeps_ordinary_chat_partial_text_and_accepts_mislabeled_text() {
        let text = chunk(json!({"content":"visible answer"}), "tool_calls");
        assert!(validate(text.as_bytes(), &json!({}), &json!({})).is_ok());
        let partial = chunk(
            json!({"content":"partial answer","tool_calls":[tool(0,"call_a","lookup","{")]}),
            "length",
        );
        let output = super::super::chat_sse_to_responses_sse(&partial);
        let completed = output
            .split("\n\n")
            .filter_map(sse_block_json)
            .find(|event| event["type"] == "response.completed")
            .unwrap();
        assert_eq!(completed["response"]["status"], "incomplete");
        assert!(output.contains("partial answer"));
        assert_eq!(
            validate(partial.as_bytes(), &json!({}), &json!({})),
            Err("incomplete_tool_batch")
        );
    }

    #[tokio::test]
    async fn gateway_entry_retries_truncated_tool_call_only_in_buffered_mode() {
        use wiremock::matchers::{body_partial_json, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        for mode in ["streaming", "buffered"] {
            let server = MockServer::start().await;
            let first = chunk(
                json!({"tool_calls":[tool(0,"call_partial","lookup","{")]}),
                "tool_calls",
            );
            Mock::given(method("POST"))
                .and(path("/v1/chat/completions"))
                .and(body_partial_json(json!({"stream":true})))
                .respond_with(ResponseTemplate::new(200).set_body_raw(first, "text/event-stream"))
                .expect(1)
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .and(path("/v1/chat/completions"))
                .and(body_partial_json(json!({"stream":false})))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "id":"chatcmpl-retry",
                    "choices":[{"finish_reason":"tool_calls","message":{"tool_calls":[
                        tool(0,"call_valid","lookup",r#"{"key":"fixture"}"#)
                    ]}}]
                })))
                .expect(u64::from(mode == "buffered"))
                .mount(&server)
                .await;
            let settings = BackendSettings {
                protocol_proxy_auto_retry: true,
                protocol_proxy_auto_retry_mode: mode.to_string(),
                ..BackendSettings::default()
            };
            let relay = RelayProfile {
                id: format!("mock-chat-{mode}"),
                relay_mode: RelayMode::PureApi,
                protocol: RelayProtocol::ChatCompletions,
                base_url: format!("{}/v1", server.uri()),
                api_key: "fixture".to_string(),
                ..RelayProfile::default()
            };
            let mut definition = function();
            definition["type"] = json!("function");
            let request =
                json!({"model":"fixture","input":"hello","stream":true,"tools":[definition]});
            let mut response = super::super::open_responses_proxy_request_for_relay(
                &request.to_string(),
                settings,
                ForcedRelay {
                    relay,
                    upstream_model: None,
                    auto_retry: true,
                    gateway_retry: None,
                },
                None,
                "/v1/responses",
                ProxySessionHeaders::default(),
                None,
            )
            .await
            .unwrap();
            if mode == "buffered" {
                assert_eq!(response.wire_api, UpstreamWireApi::Responses);
                let output = String::from_utf8(response.read_body().await.unwrap()).unwrap();
                assert_eq!(
                    output.matches("event: response.output_item.done").count(),
                    1
                );
                assert!(output.contains("call_valid"));
                assert!(!output.contains("call_partial"));
            } else {
                assert_eq!(response.wire_api, UpstreamWireApi::ChatCompletions);
                assert!(response.buffered_body.is_none());
            }
        }
    }

    #[tokio::test]
    async fn idle_timeout_aborts_before_a_retry() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let peer = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0; 4096];
            assert!(socket.read(&mut request).await.unwrap() > 0);
            socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 10\r\n\r\n").await.unwrap();
            std::future::pending::<()>().await;
        });
        let response = reqwest::get(format!("http://{address}")).await.unwrap();
        let result = recover(
            response,
            &json!({}),
            &json!({}),
            UpstreamWait::with_test_idle(Duration::from_millis(20)),
            None,
            |_| panic!("idle response must not be retried"),
        )
        .await;
        assert!(matches!(result, Err(error) if error.is::<Aborted>()));
        peer.abort();
    }
}
