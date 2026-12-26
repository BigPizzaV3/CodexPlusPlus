//! 上游实际返回的编码可能和请求的 stream 不一致。先按原协议解码和校验，再按客户端的
//! 编码交付。流到流的正常路径仍逐块转发，只有需要整段响应时才走这里。

use serde_json::{Value, json};

use super::{
    ChatSseToResponsesConverter, ChatToolScope, UpstreamProxyResponse, UpstreamWireApi, push_sse,
};
use crate::request_log::RequestUsage;

impl UpstreamProxyResponse {
    pub(crate) fn decoded_response(
        &self,
        body: &[u8],
        request: Option<&Value>,
        scope: Option<ChatToolScope>,
    ) -> anyhow::Result<(Value, Option<RequestUsage>)> {
        let adapted;
        let body = if self.exec_adapted && self.wire_api == UpstreamWireApi::Responses {
            let adaptation = self.tool_adaptation();
            adapted = if self.is_stream {
                let mut converter =
                    crate::responses_exec_sse::ExecSseAdapter::for_adaptation(adaptation);
                let mut frames = converter
                    .push_bytes(body)
                    .unwrap_or_else(|_| converter.fail());
                frames.extend(converter.finish()?);
                frames
            } else {
                crate::responses_exec_transport::adapted_json(body, &adaptation).0
            };
            adapted.as_slice()
        } else {
            body
        };
        if !self.is_stream {
            return crate::launcher::non_stream_body_to_responses_scoped(
                self.wire_api,
                body,
                request,
                scope,
            );
        }
        collect_sse(self.wire_api, body, request.unwrap_or(&Value::Null), scope)
    }
}

fn collect_sse(
    wire: UpstreamWireApi,
    body: &[u8],
    request: &Value,
    scope: Option<ChatToolScope>,
) -> anyhow::Result<(Value, Option<RequestUsage>)> {
    let (frames, usage) = match wire {
        UpstreamWireApi::Responses => (None, None),
        UpstreamWireApi::ChatCompletions => {
            let mut converter = ChatSseToResponsesConverter::with_request(request);
            converter.set_chat_tool_scope(scope);
            let mut frames = converter.push_bytes(body);
            frames.extend(converter.finish());
            (Some(frames), converter.request_usage())
        }
        UpstreamWireApi::AnthropicMessages => {
            let mut converter =
                crate::anthropic_bridge::AnthropicSseToResponsesConverter::with_request(request);
            let mut frames = converter.push_bytes(body);
            frames.extend(converter.finish());
            (Some(frames), converter.request_usage())
        }
        UpstreamWireApi::Gemini => {
            let mut converter =
                crate::gemini_bridge::GeminiSseToResponsesConverter::with_request(request);
            let mut frames = converter.push_bytes(body);
            frames.extend(converter.finish());
            (Some(frames), converter.request_usage())
        }
        _ => anyhow::bail!("该上游协议无法聚合为 Responses 响应"),
    };
    let mut response =
        crate::gateway::chatgpt_backend::responses_json_from_sse(frames.as_deref().unwrap_or(body))
            .ok_or_else(|| anyhow::anyhow!(crate::launcher::STREAM_CUT_MESSAGE))?;
    super::inline_reasoning::normalize(&mut response);
    let usage = usage.or_else(|| crate::request_log::usage_from_body_json(&response));
    Ok((response, usage))
}

/// 需要流式交付时，重放完整项目事件。部分客户端只展示 delta，另一些只持久化 done。
pub(crate) fn replay_response(response: &Value) -> Vec<u8> {
    let mut output = String::new();
    let mut sequence = 0;
    let mut emit = |kind: &str, mut fields: Value| {
        fields["type"] = json!(kind);
        fields["sequence_number"] = json!(sequence);
        sequence += 1;
        push_sse(&mut output, kind, fields);
    };
    let failure = crate::gateway::chat_outbound::response_failure(response);
    let incomplete = response["status"] == "incomplete";
    if !response.is_object() || failure.is_some() {
        let mut failed = if response.is_object() {
            response.clone()
        } else {
            json!({})
        };
        failed["status"] = json!("failed");
        if failed["error"].is_null() {
            failed["error"] =
                json!({"message": failure.as_deref().unwrap_or("上游返回无效的 Responses 对象")});
        }
        emit("response.failed", json!({"response": failed}));
    } else {
        let mut created = response.clone();
        created["status"] = json!("in_progress");
        created["output"] = json!([]);
        created["usage"] = Value::Null;
        emit("response.created", json!({"response": created}));
        for (index, item) in response["output"]
            .as_array()
            .into_iter()
            .flatten()
            .enumerate()
        {
            if !item.is_object() {
                continue;
            }
            let item_type = item["type"].as_str().unwrap_or_default();
            let tool = matches!(item_type, "function_call" | "custom_tool_call");
            if tool && (incomplete || item.get("status").is_some_and(|s| s != "completed")) {
                continue;
            }
            let mut added = item.clone();
            match item_type {
                "message" => added["content"] = json!([]),
                "function_call" => added["arguments"] = json!(""),
                "custom_tool_call" => added["input"] = json!(""),
                _ => {}
            }
            if added.get("status").is_some() {
                added["status"] = json!("in_progress");
            }
            emit(
                "response.output_item.added",
                json!({"output_index":index,"item":added}),
            );
            if item_type == "message" {
                for (part_index, part) in
                    item["content"].as_array().into_iter().flatten().enumerate()
                {
                    let (field, event) = match part["type"].as_str() {
                        Some("output_text" | "text") => ("text", "output_text"),
                        Some("refusal") => ("refusal", "refusal"),
                        _ => continue,
                    };
                    if !part[field].is_string() {
                        continue;
                    }
                    let fields = |key: &str, value: &Value| {
                        json!({
                            "item_id": item["id"], "output_index": index,
                            "content_index": part_index, (key): value
                        })
                    };
                    let mut empty = part.clone();
                    empty[field] = json!("");
                    emit("response.content_part.added", fields("part", &empty));
                    emit(
                        &format!("response.{event}.delta"),
                        fields("delta", &part[field]),
                    );
                    emit(
                        &format!("response.{event}.done"),
                        fields(field, &part[field]),
                    );
                    emit("response.content_part.done", fields("part", part));
                }
            } else if tool {
                let (field, event) = if item_type == "function_call" {
                    ("arguments", "function_call_arguments")
                } else {
                    ("input", "custom_tool_call_input")
                };
                if let Some(text) = item[field].as_str() {
                    emit(
                        &format!("response.{event}.delta"),
                        json!({
                            "item_id":item["id"],"output_index":index,"delta":text
                        }),
                    );
                    emit(
                        &format!("response.{event}.done"),
                        json!({
                            "item_id":item["id"],"output_index":index,(field):text
                        }),
                    );
                }
            }
            emit(
                "response.output_item.done",
                json!({"output_index":index,"item":item}),
            );
        }
        let terminal = if incomplete {
            "response.incomplete"
        } else {
            "response.completed"
        };
        emit(terminal, json!({"response":response}));
    }
    output.push_str("data: [DONE]\n\n");
    output.into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gateway::{
        chat_outbound::ResponsesSseReader, chatgpt_backend::responses_json_from_sse,
    };
    use crate::protocol_proxy::{
        ResponsesSseTransformer, non_stream_compaction_outcome, upstream_is_stream,
    };

    #[test]
    fn upstream_mime_and_client_stream_preference_are_independent() {
        assert!(!upstream_is_stream("Application/JSON; charset=utf-8", true));
        assert!(!upstream_is_stream("application/vnd.fixture+json", true));
        assert!(upstream_is_stream(
            "Text/Event-Stream; charset=UTF-8",
            false
        ));
        assert!(upstream_is_stream("", true));
        assert!(!upstream_is_stream("", false));

        let message = json!({"id":"m","role":"assistant","type":"message",
            "content":[{"type":"output_text","text":"Hello"}]});
        let response = json!({"status":"completed","id":"resp_1","output":[message]});
        let chat = json!({"id":"chat_1","model":"fixture","choices":[{"index":0,
            "message":{"role":"assistant","content":"Hello"},"finish_reason":"stop"}]});
        let anthropic = json!({"type":"message","id":"msg_1","model":"fixture","role":"assistant",
            "content":[{"type":"text","text":"Hello"}],"stop_reason":"end_turn"});
        let gemini = json!({"candidates":[{"content":{"role":"model","parts":[{"text":"Hello"}]},
            "finishReason":"STOP"}]});
        for (wire, original, stream) in [
            (
                UpstreamWireApi::Responses,
                response.clone(),
                replay_response(&response),
            ),
            (
                UpstreamWireApi::ChatCompletions,
                chat.clone(),
                crate::gateway::chat_outbound::chat_completion_to_sse(&chat),
            ),
            (
                UpstreamWireApi::AnthropicMessages,
                anthropic.clone(),
                crate::gateway::anthropic_outbound::anthropic_message_to_sse(&anthropic),
            ),
            (
                UpstreamWireApi::Gemini,
                gemini.clone(),
                crate::gateway::gemini_outbound::gemini_response_to_sse(&gemini),
            ),
        ] {
            let request = json!({"model":"fixture","stream":false});
            let (aggregated, _) = collect_sse(wire, &stream, &request, None).unwrap();
            assert_eq!(aggregated["status"], "completed", "{wire:?} {aggregated}");
            assert_eq!(
                aggregated["output"][0]["content"][0]["text"], "Hello",
                "{wire:?}"
            );
            let (translated, _) = crate::launcher::non_stream_body_to_responses(
                wire,
                original.to_string().as_bytes(),
                Some(&json!({"model":"fixture","stream":true})),
            )
            .unwrap();
            let replay = replay_response(&translated);
            let mut reader = ResponsesSseReader::default();
            let events = reader.push(&replay);
            assert_eq!(events.first().unwrap().0, "response.created");
            assert_eq!(events.last().unwrap().0, "response.completed");
            assert_eq!(
                events
                    .iter()
                    .filter(|(kind, _)| kind == "response.output_text.delta")
                    .map(|(_, event)| event["delta"].as_str().unwrap())
                    .collect::<String>(),
                "Hello"
            );
            assert_eq!(responses_json_from_sse(&replay).unwrap(), translated);
        }
    }

    #[test]
    fn failed_or_incomplete_replies_never_replay_a_completed_terminal() {
        let tool =
            json!({"type":"function_call","name":"read","arguments":"{}","status":"incomplete"});
        for (response, expected) in [
            (
                json!({"status":"incomplete","output":[tool]}),
                "response.incomplete",
            ),
            (
                json!({"error":{"message":"fixture error"}}),
                "response.failed",
            ),
        ] {
            let mut reader = ResponsesSseReader::default();
            let events = reader.push(&replay_response(&response));
            assert_eq!(events.last().unwrap().0, expected);
            assert!(events.iter().all(|(kind, _)| !matches!(
                kind.as_str(),
                "response.completed" | "response.output_item.done"
            )));
        }
        let broken = b"data: {\"type\":\n\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n\n";
        assert_eq!(responses_json_from_sse(broken).unwrap()["status"], "failed");
        assert!(
            collect_sse(
                UpstreamWireApi::Responses,
                b"data: [DONE]\n\n",
                &json!({}),
                None
            )
            .is_err()
        );
    }

    #[test]
    fn native_completion_alias_and_incomplete_signals_agree_with_accounting() {
        for (kind, status, expected) in [
            ("response.done", Some("completed"), "response.completed"),
            ("response.done", Some("incomplete"), "response.incomplete"),
            (
                "response.completed",
                Some("incomplete"),
                "response.incomplete",
            ),
            ("response.incomplete", None, "response.incomplete"),
        ] {
            let mut response = json!({"id":"resp_fixture","output":[],
                "usage":{"input_tokens":7,"output_tokens":2}});
            if let Some(status) = status {
                response["status"] = json!(status);
            }
            let frame = json!({"type":kind,"response":response});
            let input = format!("event: {kind}\nid: 42\ndata: {frame}\n\n");
            let mut transformer = ResponsesSseTransformer::default();
            let output = transformer.push_bytes(input.as_bytes());
            let raw = std::str::from_utf8(&output).unwrap();
            assert!(raw.lines().any(|line| line == "id: 42"));
            assert_eq!(
                raw.lines().next(),
                Some(format!("event: {expected}").as_str())
            );
            let mut reader = ResponsesSseReader::default();
            let parsed = reader.push(&output);
            assert_eq!(parsed.len(), 1);
            assert_eq!(parsed[0].0, expected);
            assert_eq!(
                parsed[0].1["response"]["status"],
                expected.trim_start_matches("response.")
            );
            assert_eq!(transformer.take_usage().unwrap().input_tokens, 7);
            assert_eq!(
                transformer.finish().is_some(),
                expected == "response.incomplete"
            );
        }
    }

    #[test]
    fn compaction_outcome_matches_terminal_for_all_json_upstreams() {
        for (wire, complete, limited) in [
            (UpstreamWireApi::ChatCompletions, "stop", "length"),
            (UpstreamWireApi::AnthropicMessages, "end_turn", "max_tokens"),
            (UpstreamWireApi::Gemini, "STOP", "MAX_TOKENS"),
        ] {
            for (text, reason, error, success) in [
                ("summary", complete, false, true),
                ("partial", limited, false, false),
                ("", complete, false, false),
                ("summary", complete, true, false),
            ] {
                let mut body = match wire {
                    UpstreamWireApi::ChatCompletions => json!({
                        "choices":[{"finish_reason":reason,"message":{"role":"assistant","content":text}}]}),
                    UpstreamWireApi::AnthropicMessages => {
                        json!({"type":"message","stop_reason":reason,
                        "content":[{"type":"text","text":text}]})
                    }
                    UpstreamWireApi::Gemini => json!({"candidates":[{
                        "finishReason":reason,"content":{"parts":[{"text":text}]}}]}),
                    _ => unreachable!(),
                };
                if error {
                    body["error"] = json!({"message":"fixture error"});
                }
                let outcome =
                    non_stream_compaction_outcome(wire, body.to_string().as_bytes(), "fixture");
                let response = responses_json_from_sse(&outcome.payload).unwrap();
                assert_eq!(outcome.succeeded, success, "{wire:?} {response}");
                assert_eq!(
                    response["status"],
                    if success { "completed" } else { "failed" }
                );
            }
        }
    }
}
