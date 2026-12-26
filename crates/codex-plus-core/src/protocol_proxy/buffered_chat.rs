//! 整段缓冲时先核验 Chat 的整批客户端工具调用。重发、换候选和记账由外层代理统一处理。

use std::collections::BTreeSet;

use futures_util::StreamExt;
use serde_json::{Value, json};

use super::{
    BUFFERED_STREAM_MAX_BYTES, BUFFERED_STREAM_MAX_WAIT, ChatSseState, ChatSseToResponsesConverter,
    CodexCustomToolKind, sse_block_json,
};
use crate::launcher::UpstreamWait;
use crate::request_log::BufferedChatUsage;

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(crate) struct Aborted(#[source] pub(super) anyhow::Error);

pub(super) struct CheckedResponse {
    pub body: Vec<u8>,
    pub usage: Box<BufferedChatUsage>,
    pub first_output_at_ms: Option<u64>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Failure {
    Empty,
    Incomplete,
    MalformedTool,
    Overloaded,
    TooLarge,
}

impl Failure {
    pub(super) fn code(&self) -> &'static str {
        match self {
            Self::Empty => "empty_response",
            Self::Incomplete => "stream_incomplete",
            Self::MalformedTool => "malformed_tool_call",
            Self::Overloaded => "server_overloaded",
            Self::TooLarge => "response_too_large",
        }
    }

    pub(super) fn switch_to_nonstream(&self) -> bool {
        matches!(self, Self::Empty | Self::Incomplete | Self::MalformedTool)
    }

    pub(super) fn retry_reason(&self) -> Option<String> {
        match self {
            Self::TooLarge => None,
            Self::Overloaded => Some(format!("upstream_stream_failed:{}", self.code())),
            _ => Some(format!("chat_tool_nonstream_retry:{}", self.code())),
        }
    }

    pub(super) fn response(&self) -> anyhow::Result<reqwest::Response> {
        let body = serde_json::to_vec(&json!({
            "error": {
                "code": "invalid_upstream_response",
                "type": "server_error",
                "message": format!("Chat 上游未返回有效的完整响应（{}），未执行工具调用。", self.code())
            }
        }))?;
        let response = http::Response::builder()
            .status(http::StatusCode::BAD_GATEWAY)
            .header(http::header::CONTENT_TYPE, "application/json")
            .body(reqwest::Body::from(body))?;
        Ok(reqwest::Response::from(response))
    }
}

pub(super) fn nonstream_body(mut request: Value) -> Value {
    request["stream"] = json!(false);
    if let Some(fields) = request.as_object_mut() {
        fields.remove("stream_options");
    }
    request
}

/// 非流式重发也可能只收到错误响应头。保留状态码和 Retry-After，正文沿用代理错误体上限。
pub(super) async fn read_error_response(
    mut response: reqwest::Response,
    wait: UpstreamWait<'_>,
) -> anyhow::Result<reqwest::Response> {
    let read = super::read_truncated_upstream_body(
        &mut response,
        super::UPSTREAM_ERROR_BODY_READ_LIMIT,
        Some(wait),
    );
    let body = tokio::time::timeout(BUFFERED_STREAM_MAX_WAIT, read)
        .await
        .map_err(|_| Aborted(anyhow::anyhow!("整段缓冲 Chat 错误响应超过等待上限")))??;
    let mut rebuilt = http::Response::new(reqwest::Body::from(body));
    *rebuilt.status_mut() = response.status();
    *rebuilt.version_mut() = response.version();
    *rebuilt.headers_mut() = std::mem::take(response.headers_mut());
    rebuilt.headers_mut().remove(http::header::CONTENT_LENGTH);
    rebuilt
        .headers_mut()
        .remove(http::header::TRANSFER_ENCODING);
    Ok(reqwest::Response::from(rebuilt))
}

pub(super) async fn read_and_check(
    response: &mut reqwest::Response,
    request: &Value,
    original: &Value,
    wait: UpstreamWait<'_>,
    live_request_id: Option<&str>,
) -> anyhow::Result<Result<CheckedResponse, Failure>> {
    if response
        .content_length()
        .is_some_and(|length| length > BUFFERED_STREAM_MAX_BYTES as u64)
    {
        return Ok(Err(Failure::TooLarge));
    }
    let check_end = crate::launcher::needs_chat_body_end(response);
    let scope = response.extensions().get::<super::ChatToolScope>().copied();
    let mut chunks = std::pin::pin!(futures_util::stream::try_unfold(
        response,
        |response| async move {
            Ok::<_, reqwest::Error>(response.chunk().await?.map(|bytes| (bytes, response)))
        }
    ));
    let read = async {
        let mut buffer = ChatBuffer::new(original);
        buffer.converter.set_chat_tool_scope(scope);
        while let Some(chunk) = wait.run(chunks.next()).await.map_err(Aborted)? {
            let Ok(bytes) = chunk else {
                return Ok(Err(Failure::Incomplete));
            };
            if buffer.first_output_at_ms.is_none() && !bytes.is_empty() {
                buffer.first_output_at_ms = Some(super::current_epoch_ms());
                if let Some(id) = live_request_id {
                    crate::request_log::update_running_first_token(id);
                }
            }
            if let Err(failure) = buffer.push(&bytes) {
                return Ok(Err(failure));
            }
            if buffer.converter.has_failed() {
                break;
            }
            if buffer.converter.saw_done() {
                // [DONE] 是协议终态。短暂核验传输尾部只影响用量回执，不再等待 HTTP EOF。
                if check_end && !crate::launcher::chat_body_end_verified(&mut chunks).await {
                    buffer.converter.trailing_after_done = true;
                }
                break;
            }
        }
        Ok(buffer.finish(request))
    };
    tokio::time::timeout(BUFFERED_STREAM_MAX_WAIT, read)
        .await
        .map_err(|_| Aborted(anyhow::anyhow!("整段缓冲 Chat 响应超过等待上限")))?
}

struct ChatBuffer {
    converter: ChatSseToResponsesConverter,
    output: Vec<u8>,
    json: Option<Vec<u8>>,
    received: usize,
    first_output_at_ms: Option<u64>,
}

impl ChatBuffer {
    fn new(original: &Value) -> Self {
        let mut converter = ChatSseToResponsesConverter::with_request(original);
        converter.defer_completion = true;
        converter.state.hold_tools = true;
        Self {
            converter,
            output: Vec::new(),
            json: None,
            received: 0,
            first_output_at_ms: None,
        }
    }

    fn push(&mut self, bytes: &[u8]) -> Result<(), Failure> {
        self.received = self.received.saturating_add(bytes.len());
        if self.received > BUFFERED_STREAM_MAX_BYTES {
            return Err(Failure::TooLarge);
        }
        if self.json.is_none()
            && !self.converter.state.response_started
            && self.converter.buffer.trim().is_empty()
            && bytes.trim_ascii_start().starts_with(b"{")
        {
            self.json = Some(Vec::new());
        }
        if let Some(json) = &mut self.json {
            json.extend_from_slice(bytes);
        } else {
            self.output.extend(self.converter.push_bytes(bytes));
            if self.output.len() > BUFFERED_STREAM_MAX_BYTES {
                return Err(Failure::TooLarge);
            }
        }
        Ok(())
    }

    fn finish(mut self, request: &Value) -> Result<CheckedResponse, Failure> {
        if let Some(bytes) = self.json.take() {
            self.output.extend(push_json(&mut self.converter, &bytes)?);
        }
        self.output.extend(self.converter.flush_eof());
        if !self.converter.saw_done() && !self.converter.has_terminal_event() {
            return Err(Failure::Incomplete);
        }
        let state = &mut self.converter.state;
        // 有的 Chat 上游用 stop 配合 refusal 表示拒答，不应以空响应为由补发。
        if state
            .refusal
            .as_deref()
            .is_some_and(|text| !text.trim().is_empty())
        {
            state.finish_reason = Some("content_filter".into());
        }
        if matches!(
            state.finish_reason.as_deref(),
            Some("length" | "content_filter")
        ) {
            // 截断时只保留已产生的正文或拒绝说明，由原有转换器确定 incomplete / failed。
            state.tools.clear();
        } else {
            prepare_tools(state, request)?;
        }
        self.output.extend(self.converter.finish());
        if self.output.len() > BUFFERED_STREAM_MAX_BYTES {
            return Err(Failure::TooLarge);
        }
        if self.converter.has_failed() {
            check_stream_error(&self.output)?;
        } else if !matches!(
            self.converter.state.finish_reason.as_deref(),
            Some("length" | "content_filter")
        ) && !self
            .converter
            .state
            .output_items
            .iter()
            .any(|(_, item)| item["type"] != "reasoning")
        {
            return Err(Failure::Empty);
        }
        Ok(CheckedResponse {
            body: self.output,
            first_output_at_ms: self.first_output_at_ms,
            usage: Box::new(BufferedChatUsage {
                request: self.converter.request_usage(),
                terminal: self.converter.final_response_usage(),
                model: self.converter.model().to_owned(),
                context: self.converter.latest_usage().cloned(),
            }),
        })
    }
}

fn push_json(
    converter: &mut ChatSseToResponsesConverter,
    bytes: &[u8],
) -> Result<Vec<u8>, Failure> {
    let mut value: Value = serde_json::from_slice(bytes).map_err(|_| Failure::Incomplete)?;
    if value.get("error").is_none_or(Value::is_null) {
        let choice = value.pointer_mut("/choices/0").ok_or(Failure::Incomplete)?;
        let mut message = choice.get_mut("message").ok_or(Failure::Incomplete)?.take();
        if let Some(calls) = message.get_mut("tool_calls").and_then(Value::as_array_mut) {
            for (index, call) in calls.iter_mut().enumerate() {
                let call = call.as_object_mut().ok_or(Failure::MalformedTool)?;
                call.insert("index".into(), json!(index));
            }
        }
        choice["delta"] = message;
    }
    Ok(converter.push_bytes(format!("data: {value}\n\ndata: [DONE]\n\n").as_bytes()))
}

fn tool_choice_allows(choice: &Value, name: &str) -> bool {
    let matches = |tool: &Value| {
        super::chat_function_name(tool).is_some_and(|selected| {
            super::flatten_namespace_tool_name(super::chat_function_namespace(tool), selected)
                == name
        })
    };
    if choice == "none" {
        return false;
    }
    match choice["type"].as_str() {
        Some("function" | "custom") => matches(choice),
        Some("allowed_tools") => choice
            .get("tools")
            .or_else(|| choice.pointer("/allowed_tools/tools"))
            .and_then(Value::as_array)
            .is_some_and(|tools| tools.iter().any(matches)),
        _ => true,
    }
}

fn prepare_tools(state: &mut ChatSseState, request: &Value) -> Result<(), Failure> {
    if state.conflicting_tool_fragments {
        return Err(Failure::MalformedTool);
    }
    if state.tools.is_empty() {
        return Ok(());
    }
    let mut ids = BTreeSet::new();
    if let Some(messages) = request["messages"].as_array() {
        for message in messages {
            if let Some(id) = message["tool_call_id"].as_str() {
                ids.insert(id.to_string());
            }
            if let Some(calls) = message["tool_calls"].as_array() {
                ids.extend(
                    calls
                        .iter()
                        .filter_map(|call| call["id"].as_str().map(str::to_owned)),
                );
            }
        }
    }
    // 先预留所有真实 ID。缺失 ID 的上游每一轮都可能从 index 0 开始。
    for call in state.tools.values() {
        if state.tool_context.is_builtin_web_search_proxy(&call.name)
            || !tool_choice_allows(&request["tool_choice"], &call.name)
            || (!call.call_id.is_empty() && !ids.insert(call.call_id.clone()))
        {
            return Err(Failure::MalformedTool);
        }
    }
    let declared = request["tools"].as_array().ok_or(Failure::MalformedTool)?;
    for (index, call) in &mut state.tools {
        if call.call_id.is_empty() {
            call.call_id = super::next_chat_call_id(*index, &mut ids);
        }
        let tool = declared
            .iter()
            .find(|tool| tool["function"]["name"].as_str() == Some(&call.name))
            .ok_or(Failure::MalformedTool)?;
        if let Some(spec) = state.tool_context.custom_tools.get(&call.name)
            && spec.kind != CodexCustomToolKind::ToolSearch
        {
            // 自由文本可以直接使用，已开始的 input 包装必须是完整 JSON。
            if let Some(object) = call.arguments.trim_start().strip_prefix('{')
                && object.trim_start().starts_with("\"input\"")
                && serde_json::from_str::<Value>(&call.arguments).is_err()
            {
                return Err(Failure::MalformedTool);
            }
            let input = super::reconstruct_custom_tool_call_input_with_context(
                &state.tool_context,
                &call.name,
                &call.arguments,
            );
            if input.trim().is_empty() {
                return Err(Failure::MalformedTool);
            }
            if spec.kind == CodexCustomToolKind::ApplyPatch {
                let patch = input.trim();
                if patch.starts_with(['{', '"'])
                    || (patch.contains("*** Begin Patch") && !patch.ends_with("*** End Patch"))
                    || (patch.contains("*** begin_patch") && !patch.ends_with("*** end_patch"))
                {
                    return Err(Failure::MalformedTool);
                }
            }
            continue;
        }
        if call.arguments.trim().is_empty() {
            call.arguments = "{}".to_string();
        }
        let args: Value =
            serde_json::from_str(&call.arguments).map_err(|_| Failure::MalformedTool)?;
        let required = tool
            .pointer("/function/parameters/required")
            .and_then(Value::as_array);
        if !args.is_object()
            || required.is_some_and(|keys| {
                keys.iter()
                    .filter_map(Value::as_str)
                    .any(|key| args.get(key).is_none())
            })
        {
            return Err(Failure::MalformedTool);
        }
    }
    Ok(())
}

fn check_stream_error(output: &[u8]) -> Result<(), Failure> {
    let events = std::str::from_utf8(output).map_err(|_| Failure::Incomplete)?;
    let failed = events
        .rsplit("\n\n")
        .find_map(sse_block_json)
        .ok_or(Failure::Incomplete)?;
    let error = &failed["response"]["error"];
    let code = error["code"].as_str().or_else(|| error["type"].as_str());
    let message = error["message"].as_str();
    if super::failure_is_quota_or_auth(code, message) {
        return Ok(());
    }
    if super::stream_failure_is_overload(code, message) {
        return Err(Failure::Overloaded);
    }
    let message = message.unwrap_or_default().to_ascii_lowercase();
    match code {
        Some("empty_response") => Err(Failure::Empty),
        Some("stream_incomplete" | "stream_error") => Err(Failure::Incomplete),
        _ if message.contains("malformed") && message.contains("tool call") => {
            Err(Failure::MalformedTool)
        }
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol_proxy::{
        ForcedRelay, GatewayRetryScope, ProxySessionHeaders, UpstreamWireApi,
    };
    use crate::settings::{BackendSettings, RelayMode, RelayProfile, RelayProtocol};
    use std::time::Duration;
    use wiremock::matchers::{body_partial_json, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn validate(bytes: &[u8], request: &Value, original: &Value) -> Result<Vec<u8>, Failure> {
        let mut buffer = ChatBuffer::new(original);
        buffer.push(bytes)?;
        buffer.finish(request).map(|checked| checked.body)
    }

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
    fn normalizes_no_arg_calls_before_emitting_done_events() {
        let request = json!({"tools":[{"type":"function","function":{"name":"ping"}}]});
        for function in [
            json!({"name":"ping"}),
            json!({"name":"ping","arguments":"  "}),
        ] {
            let body = chunk(
                json!({"tool_calls":[{"index":0,"function":function}]}),
                "tool_calls",
            );
            let output = validate(body.as_bytes(), &request, &json!({})).unwrap();
            let events: Vec<_> = std::str::from_utf8(&output)
                .unwrap()
                .split("\n\n")
                .filter_map(sse_block_json)
                .collect();
            let args = events
                .iter()
                .find(|event| event["type"] == "response.function_call_arguments.done")
                .unwrap();
            assert_eq!(args["arguments"], "{}");
            let item = &events
                .iter()
                .find(|event| event["type"] == "response.output_item.done")
                .unwrap()["item"];
            assert_eq!(item["call_id"], "call_0");
            assert_eq!(item["arguments"], "{}");
        }
        let required = json!({"tools":[{"type":"function","function":function()}]});
        let body = chunk(
            json!({"tool_calls":[tool(0, "a", "lookup", "")]}),
            "tool_calls",
        );
        assert_eq!(
            validate(body.as_bytes(), &required, &json!({})),
            Err(Failure::MalformedTool)
        );
    }

    #[test]
    fn preserves_object_arguments_in_nonstream_tool_replies() {
        let request = json!({"tools":[{"type":"function","function":function()}]});
        let function = json!({"name":"lookup","arguments":{"key":"fixture"}});
        for message in [
            json!({"tool_calls":[{"id":"call_a","function":function}]}),
            json!({"function_call":function}),
        ] {
            let response = json!({"choices":[{"finish_reason":"tool_calls","message":message}]});
            let output = validate(response.to_string().as_bytes(), &request, &json!({})).unwrap();
            let item = std::str::from_utf8(&output)
                .unwrap()
                .split("\n\n")
                .filter_map(sse_block_json)
                .find(|event| event["type"] == "response.output_item.done")
                .unwrap();
            assert_eq!(item["item"]["arguments"], r#"{"key":"fixture"}"#);
        }
    }

    #[test]
    fn missing_ids_and_indices_do_not_merge_calls_or_collide_with_history() {
        let request = json!({"tools":[{"type":"function","function":function()}],
            "messages":[{"role":"assistant","tool_calls":[{"id":"call_0"}]}]});
        let function = json!({"name":"lookup","arguments":{"key":"fixture"}});
        let body = chunk(
            json!({"tool_calls":[
                {"function":function}, {"id":"call_0_1","function":function}
            ]}),
            "tool_calls",
        );
        let output = validate(body.as_bytes(), &request, &json!({})).unwrap();
        let ids: Vec<_> = std::str::from_utf8(&output)
            .unwrap()
            .split("\n\n")
            .filter_map(sse_block_json)
            .filter(|event| event["type"] == "response.output_item.done")
            .map(|event| event["item"]["call_id"].clone())
            .collect();
        assert_eq!(ids, vec!["call_0_2", "call_0_1"]);
    }

    #[test]
    fn ambiguous_fragments_and_truncated_patch_wrappers_never_release_tools() {
        let original = json!({"tools":["apply_patch"]});
        let request = json!({"tools":[{"type":"function","function":{"name":"apply_patch"}}]});
        for input in [
            r#"{"input":"*** Begin Patch\n*** Add File: a\n+x"#,
            "*** begin_patch\n+x",
        ] {
            let body = chunk(
                json!({"tool_calls":[tool(0, "a", "apply_patch", input)]}),
                "tool_calls",
            );
            assert_eq!(
                validate(body.as_bytes(), &request, &original),
                Err(Failure::MalformedTool)
            );
        }
        let body = chunk(
            json!({"tool_calls":[
                tool(0, "a", "apply_patch", "*** Begin Patch\n"),
                tool(0, "b", "apply_patch", "*** End Patch")
            ]}),
            "tool_calls",
        );
        assert_eq!(
            validate(body.as_bytes(), &request, &original),
            Err(Failure::MalformedTool)
        );
    }

    #[test]
    fn permanent_upstream_error_preserves_text_and_discards_pending_calls() {
        let fragment = json!({"choices":[{"delta":{"content":"visible answer","tool_calls":[
            tool(0, "secret_call", "lookup", "{")
        ]}}]});
        let error = json!({"error":{"code":"insufficient_quota","message":"at capacity"}});
        let body = format!("data: {fragment}\n\ndata: {error}\n\n");
        let output =
            String::from_utf8(validate(body.as_bytes(), &json!({}), &json!({})).unwrap()).unwrap();
        assert!(output.contains("visible answer"));
        assert!(output.contains("insufficient_quota"));
        assert!(output.contains("event: response.failed"));
        assert!(!output.contains("secret_call"));
        assert!(!output.contains("function_call"));
    }

    #[test]
    fn rejects_incomplete_input_wrappers_and_calls_excluded_by_tool_choice() {
        let original = json!({"tools":[{"type":"custom","name":"exec"}]});
        let mut request = json!({"tools":[
            {"type":"function","function":{"name":"exec"}},
            {"type":"function","function":function()}
        ]});
        let command = |input| {
            chunk(
                json!({"tool_calls":[tool(0, "a", "exec", input)]}),
                "tool_calls",
            )
        };
        assert_eq!(
            validate(command(r#"{"input":"pwd"#).as_bytes(), &request, &original),
            Err(Failure::MalformedTool)
        );
        let raw = command("pwd");
        assert!(validate(raw.as_bytes(), &request, &original).is_ok());
        for choice in [
            json!("none"),
            json!({"type":"function","function":{"name":"lookup"}}),
            json!({"type":"allowed_tools","tools":[{"type":"function","name":"lookup"}]}),
        ] {
            request["tool_choice"] = choice;
            assert_eq!(
                validate(raw.as_bytes(), &request, &original),
                Err(Failure::MalformedTool)
            );
        }
    }

    #[test]
    fn refusal_is_a_terminal_response_even_when_labeled_stop() {
        let body = chunk(json!({"refusal":"Request has been declined"}), "stop");
        let output = validate(body.as_bytes(), &json!({}), &json!({})).unwrap();
        let output = std::str::from_utf8(&output).unwrap();
        assert!(output.contains("event: response.failed"));
        assert!(output.contains("Request has been declined"));
        assert!(output.contains("invalid_prompt"));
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
                Err(Failure::MalformedTool)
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
            Err(Failure::MalformedTool)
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
        assert!(!output.contains("response.function_call_arguments.done"));
        assert!(
            !completed["response"]["output"]
                .to_string()
                .contains("call_a")
        );
        let buffered = validate(partial.as_bytes(), &json!({}), &json!({})).unwrap();
        let buffered = std::str::from_utf8(&buffered).unwrap();
        assert!(buffered.contains("partial answer"));
        assert!(buffered.contains("\"status\":\"incomplete\""));
        assert!(!buffered.contains("call_a"));
        assert!(!buffered.contains("function_call"));
    }

    fn buffered_settings() -> BackendSettings {
        BackendSettings {
            protocol_proxy_auto_retry: true,
            protocol_proxy_auto_retry_mode: "buffered".to_string(),
            protocol_proxy_auto_retry_interval_seconds: 0,
            protocol_proxy_auto_retry_max_attempts: 1,
            ..BackendSettings::default()
        }
    }

    async fn open_chat(
        server: &MockServer,
        settings: BackendSettings,
        has_more_candidates: bool,
    ) -> super::super::UpstreamProxyResponse {
        let relay = RelayProfile {
            id: format!("mock-chat-{}", server.address().port()),
            relay_mode: RelayMode::PureApi,
            protocol: RelayProtocol::ChatCompletions,
            base_url: format!("{}/v1", server.uri()),
            api_key: "fixture".to_string(),
            ..RelayProfile::default()
        };
        let key = crate::gateway::key_pool::expand_keys(&relay).remove(0).key;
        let mut definition = function();
        definition["type"] = json!("function");
        let request = json!({"model":"fixture","input":"hello","stream":true,"tools":[definition]});
        super::super::open_responses_proxy_request_for_relay(
            &request.to_string(),
            settings,
            ForcedRelay {
                relay,
                upstream_model: None,
                auto_retry: true,
                gateway_retry: Some(GatewayRetryScope {
                    key,
                    has_more_candidates,
                }),
            },
            None,
            "/v1/responses",
            ProxySessionHeaders::default(),
            None,
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn chat_metadata_is_bound_to_provider_session_and_complete_call() {
        for streaming in [false, true] {
            let server = MockServer::start().await;
            let relay = RelayProfile {
                id: format!("private-tools-{}", server.address().port()),
                relay_mode: RelayMode::PureApi,
                protocol: RelayProtocol::ChatCompletions,
                base_url: format!("{}/v1", server.uri()),
                api_key: "fixture".into(),
                ..Default::default()
            };
            let request = json!({"model":"fixture","stream":streaming,"input":"hello",
                "tools":[{"type":"function","name":"read"}],"prompt_cache_key":"shared"});
            let headers = |thread| ProxySessionHeaders {
                session_id: Some("session"),
                thread_id: Some(thread),
                ..Default::default()
            };
            let mut replay = request.clone();
            for (thread, marker) in [("A", Some("first")), ("B", Some("second")), ("C", None)] {
                let mut call = tool(0, "call_0", "read", r#"{"path":"same"}"#);
                if let Some(marker) = marker {
                    call["extra_content"] = json!({"google":{"thought_signature":marker}});
                }
                let message = json!({"role":"assistant","tool_calls":[call]});
                let reply = if streaming {
                    ResponseTemplate::new(200)
                        .set_body_raw(chunk(message, "tool_calls"), "text/event-stream")
                } else {
                    ResponseTemplate::new(200).set_body_json(json!({"choices":[{
                        "message":message,"finish_reason":"tool_calls"
                    }]}))
                };
                Mock::given(method("POST"))
                    .and(path("/v1/chat/completions"))
                    .respond_with(reply)
                    .up_to_n_times(1)
                    .mount(&server)
                    .await;
                let mut response = super::super::open_responses_proxy_request_for_relay(
                    &request.to_string(),
                    BackendSettings::default(),
                    ForcedRelay {
                        relay: relay.clone(),
                        upstream_model: None,
                        auto_retry: false,
                        gateway_retry: None,
                    },
                    None,
                    "/v1/responses",
                    headers(thread),
                    None,
                )
                .await
                .unwrap();
                let scope = response.chat_tool_scope().expect("provider-bound response");
                let bytes = response.read_body().await.unwrap();
                let item = if streaming {
                    let mut converter = ChatSseToResponsesConverter::with_request(&request);
                    converter.set_chat_tool_scope(Some(scope));
                    let mut output = converter.push_bytes(&bytes);
                    output.extend(converter.finish());
                    let terminal = std::str::from_utf8(&output)
                        .unwrap()
                        .split("\n\n")
                        .filter_map(sse_block_json)
                        .last()
                        .unwrap();
                    terminal["response"]["output"][0].clone()
                } else {
                    let (converted, _) = crate::launcher::non_stream_body_to_responses_scoped(
                        response.wire_api,
                        &bytes,
                        Some(&request),
                        Some(scope),
                    )
                    .unwrap();
                    converted["output"][0].clone()
                };
                assert_eq!(item["call_id"], "call_0");
                replay["input"] =
                    json!([item, {"type":"function_call_output","call_id":"call_0","output":"ok"}]);
            }
            let metadata = |body: &Value, upstream: &RelayProfile, thread| {
                let chat = super::super::responses_to_chat_for_session(
                    body.clone(),
                    upstream,
                    false,
                    headers(thread),
                )
                .unwrap();
                chat["messages"][0]["tool_calls"][0]["extra_content"]["google"]["thought_signature"]
                    .clone()
            };
            assert_eq!(metadata(&replay, &relay, "A"), "first");
            assert_eq!(metadata(&replay, &relay, "B"), "second");
            assert!(metadata(&replay, &relay, "C").is_null());
            let mut other = relay.clone();
            other.id = "other".into();
            assert!(metadata(&replay, &other, "A").is_null());
            replay["input"][0]["arguments"] = json!(r#"{"path":"different"}"#);
            assert!(metadata(&replay, &relay, "A").is_null());
        }
    }

    #[tokio::test]
    async fn gateway_entry_retries_truncated_tool_call_only_in_buffered_mode() {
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
                protocol_proxy_auto_retry_mode: mode.to_string(),
                ..buffered_settings()
            };
            let mut response = open_chat(&server, settings, false).await;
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
    async fn buffered_chat_respects_http_retry_selection_and_retry_after() {
        for (codes, retry_after) in [(vec![], "1"), (vec![502], "120")] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .respond_with(
                    ResponseTemplate::new(502)
                        .insert_header("Retry-After", retry_after)
                        .set_body_json(json!({"error":{"code":"empty_response"}})),
                )
                .expect(1)
                .mount(&server)
                .await;
            let mut settings = buffered_settings();
            settings.protocol_proxy_auto_retry_status_codes = codes;
            let mut response = open_chat(&server, settings, false).await;
            assert_eq!(response.status_code, 502);
            assert_eq!(
                response.response.as_ref().unwrap().headers()["retry-after"],
                retry_after
            );
            let body: Value = serde_json::from_slice(&response.read_body().await.unwrap()).unwrap();
            assert_eq!(body["error"]["code"], "empty_response");
        }
    }

    #[tokio::test]
    async fn selected_empty_response_retries_once_and_keeps_the_final_http_error() {
        let server = MockServer::start().await;
        Mock::given(body_partial_json(json!({"stream":true})))
            .respond_with(
                ResponseTemplate::new(502)
                    .set_body_json(json!({"error":{"code":"empty_response"}})),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(body_partial_json(json!({"stream":false})))
            .respond_with(
                ResponseTemplate::new(429)
                    .insert_header("Retry-After", "19")
                    .set_body_json(json!({"error":{"code":"rate_limit_exceeded"}})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let mut settings = buffered_settings();
        settings.protocol_proxy_auto_retry_status_codes = vec![502, 429];
        settings.protocol_proxy_auto_retry_max_attempts = 3;
        let mut response = open_chat(&server, settings, false).await;
        assert_eq!(response.status_code, 429);
        assert_eq!(
            response.response.as_ref().unwrap().headers()["retry-after"],
            "19"
        );
        let trace = response.request_trace.as_ref().unwrap();
        assert_eq!(trace.attempts, 2);
        assert_eq!(trace.auto_retries, 1);
        let body: Value = serde_json::from_slice(&response.read_body().await.unwrap()).unwrap();
        assert_eq!(body["error"]["code"], "rate_limit_exceeded");
    }

    #[tokio::test]
    async fn delivery_logs_original_chat_usage_including_cached_tokens() {
        use crate::launcher::{ProxyRequestLog, SseSink, forward_upstream_stream};
        struct Sink(Vec<u8>);
        impl SseSink for Sink {
            async fn send(&mut self, bytes: &[u8]) -> std::io::Result<()> {
                self.0.extend_from_slice(bytes);
                Ok(())
            }
        }
        for cached in [0, 100] {
            let server = MockServer::start().await;
            let chat = json!({"id":"chatcmpl-usage","model":"fixture",
                "choices":[{"delta":{"content":"hi"},"finish_reason":"stop"}],
                "usage":{"prompt_tokens":120,"completion_tokens":3,"prompt_tokens_details":{"cached_tokens":cached}}});
            let body = format!("data: {chat}\n\ndata: [DONE]\n\n");
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(200).set_body_raw(body, "text/event-stream"))
                .expect(1)
                .mount(&server)
                .await;
            let mut response = open_chat(&server, buffered_settings(), false).await;
            let trace = serde_json::to_value(response.request_trace.as_ref().unwrap()).unwrap();
            assert!(trace.get("bufferedChatUsage").is_none());
            let mut log = ProxyRequestLog::begin_with("POST", "/responses", None, None, true);
            log.record_upstream(&response);
            let mut terminal = None;
            let mut sink = Sink(Vec::new());
            let thread = format!("buffered-usage-{cached}");
            crate::context_usage::remember_request_boundary(Some(&thread), "fixture", &[]);
            let (failure, _) = forward_upstream_stream(
                &mut sink,
                &mut response,
                None,
                ProxySessionHeaders::default(),
                Some(&thread),
                false,
                &mut terminal,
                &mut log,
            )
            .await
            .unwrap();
            assert_eq!(failure, None);
            let usage = log.entry.usage.as_ref().unwrap();
            assert_eq!(usage.input_tokens, 120);
            assert_eq!(usage.output_tokens, 3);
            assert!(usage.cached_tokens_known);
            assert_eq!(usage.cached_tokens, cached);
            assert_eq!(&terminal.unwrap().usage, usage);
            assert!(crate::context_usage::anchor_for(Some(&thread), "fixture").is_some());
            let completed = std::str::from_utf8(&sink.0)
                .unwrap()
                .split("\n\n")
                .filter_map(sse_block_json)
                .find(|event| event["type"] == "response.completed")
                .unwrap();
            assert_eq!(completed["response"]["usage"]["input_tokens"], 120 - cached);
        }
    }

    #[tokio::test]
    async fn overload_retries_stream_and_validates_last_attempt() {
        let server = MockServer::start().await;
        let overloaded =
            "data: {\"error\":{\"code\":\"server_overloaded\",\"message\":\"at capacity\"}}\n\n";
        Mock::given(body_partial_json(json!({"stream":true})))
            .respond_with(ResponseTemplate::new(200).set_body_raw(overloaded, "text/event-stream"))
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
        let partial = chunk(
            json!({"tool_calls":[tool(0,"call_partial","lookup","{")]}),
            "tool_calls",
        );
        Mock::given(body_partial_json(json!({"stream":true})))
            .respond_with(ResponseTemplate::new(200).set_body_raw(partial, "text/event-stream"))
            .expect(1)
            .mount(&server)
            .await;
        let mut response = open_chat(&server, buffered_settings(), false).await;
        assert_eq!(response.status_code, 502);
        let trace = response.request_trace.as_ref().unwrap();
        assert_eq!(trace.attempts, 2);
        assert_eq!(trace.auto_retries, 1);
        let body = String::from_utf8(response.read_body().await.unwrap()).unwrap();
        assert!(!body.contains("call_partial"));
    }

    #[tokio::test]
    async fn interrupted_stream_yields_to_next_gateway_candidate() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_raw("data: {\"choices\":[]}\n\n", "text/event-stream"),
            )
            .expect(1)
            .mount(&server)
            .await;
        let response = open_chat(&server, buffered_settings(), true).await;
        assert_eq!(response.status_code, 502);
        assert_eq!(response.request_trace.unwrap().auto_retries, 0);
    }

    fn hanging_response(prefix: String) -> reqwest::Response {
        let chunks = futures_util::stream::iter([Ok::<_, std::io::Error>(prefix)])
            .chain(futures_util::stream::pending());
        let response = http::Response::builder()
            .header("Transfer-Encoding", "chunked")
            .body(reqwest::Body::wrap_stream(chunks))
            .unwrap();
        reqwest::Response::from(response)
    }

    #[tokio::test]
    async fn done_finishes_without_eof_but_does_not_certify_a_hanging_body() {
        let chat = json!({"id":"chatcmpl-finish","choices":[{"delta":{"content":"answer"},"finish_reason":"stop"}],
            "usage":{"prompt_tokens":10,"completion_tokens":3}});
        let mut response = hanging_response(format!("data: {chat}\n\ndata: [DONE]\n\n"));
        let checked = tokio::time::timeout(
            Duration::from_secs(2),
            read_and_check(
                &mut response,
                &json!({}),
                &json!({}),
                UpstreamWait::with_test_idle(Duration::from_secs(5)),
                None,
            ),
        )
        .await
        .unwrap()
        .unwrap()
        .unwrap();
        assert!(
            std::str::from_utf8(&checked.body)
                .unwrap()
                .contains("event: response.completed")
        );
        assert_eq!(checked.usage.request.unwrap().input_tokens, 10);
        assert!(checked.usage.terminal.is_none());
    }

    #[tokio::test]
    async fn idle_timeout_aborts_before_a_retry() {
        let mut response = hanging_response("data: ".to_string());
        let result = read_and_check(
            &mut response,
            &json!({}),
            &json!({}),
            UpstreamWait::with_test_idle(Duration::from_millis(20)),
            None,
        )
        .await;
        assert!(matches!(result, Err(error) if error.is::<Aborted>()));
        let error = read_error_response(
            hanging_response(String::new()),
            UpstreamWait::with_test_idle(Duration::from_millis(20)),
        )
        .await
        .unwrap_err();
        assert!(error.is::<Aborted>());
        // 413 缩小请求与压缩兼容性探测会在常规 HTTP 处理之前预读错误体。
        let error = super::super::buffer_upstream_error_response(
            hanging_response("partial".to_string()),
            super::super::ZSTD_400_PROBE_LIMIT + 1,
            Some(UpstreamWait::with_test_idle(Duration::from_millis(20))),
        )
        .await
        .unwrap_err();
        assert!(error.is::<Aborted>());
    }

    #[tokio::test]
    async fn manual_cancellation_aborts_before_validating_or_replaying() {
        let _guard = crate::request_log::request_log_test_guard();
        let log = crate::launcher::ProxyRequestLog::begin("POST", "/responses", None, None);
        let id = Some(log.entry.id.as_str());
        assert!(crate::request_log::cancel_live_request(&log.entry.id));
        let mut response = hanging_response("data: [DONE]\n\n".to_string());
        let result = read_and_check(
            &mut response,
            &json!({}),
            &json!({}),
            UpstreamWait::new(id, &buffered_settings()),
            id,
        )
        .await;
        assert!(matches!(result, Err(error) if error.is::<Aborted>()));
    }

    #[tokio::test]
    async fn disconnect_cancels_buffering_for_tools_discovered_in_history() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::{TcpListener, TcpStream};

        let _guard = crate::paths::settings_path_test_guard();
        let _log = crate::request_log::request_log_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("settings.json");
        struct Restore(Option<std::path::PathBuf>);
        impl Drop for Restore {
            fn drop(&mut self) {
                crate::paths::set_settings_path_for_tests(self.0.take());
            }
        }
        let _restore = Restore(crate::paths::set_settings_path_for_tests(Some(
            path.clone(),
        )));
        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}/v1", upstream.local_addr().unwrap());
        std::fs::write(
            path,
            json!({
                "protocolProxyAutoRetry":true, "protocolProxyAutoRetryMode":"buffered",
                "relayProfilesEnabled":true, "activeRelayId":"chat",
                "relayProfiles":[{"id":"chat","name":"fixture","baseUrl":base_url,
                    "apiKey":"fixture","protocol":"chatCompletions","relayMode":"pureApi"}]
            })
            .to_string(),
        )
        .unwrap();
        let downstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = TcpStream::connect(downstream.local_addr().unwrap())
            .await
            .unwrap();
        let (mut server, _) = downstream.accept().await.unwrap();
        let request = json!({"model":"fixture","stream":true,"tools":[],"input":[
            {"type":"tool_search_output","call_id":"prior","tools":[
                {"type":"namespace","name":"demo","tools":[{"type":"function","name":"lookup","parameters":{"type":"object"}}]}
            ]},
            {"role":"user","content":"hello"}
        ]}).to_string();
        let handle = crate::launcher::handle_protocol_proxy_connection(
            &mut server,
            &request,
            None,
            None,
            ProxySessionHeaders::default(),
            "POST",
            "/v1/responses",
            None,
            crate::launcher::ProxyOpener::Legacy,
        );
        let peers = async move {
            let (mut socket, _) = upstream.accept().await.unwrap();
            let mut request = [0; 8192];
            assert!(socket.read(&mut request).await.unwrap() > 0);
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\ndata: ")
                .await
                .unwrap();
            drop(client);
            // 取消等待中的上游连接可能是正常 EOF，也可能由操作系统发 RST。
            if let Err(error) = socket.read_to_end(&mut Vec::new()).await {
                assert!(crate::launcher::is_benign_shutdown_error(&error), "{error}");
            }
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            let (result, ()) = tokio::join!(handle, peers);
            result.unwrap();
        })
        .await
        .expect("客户端断开后没有释放上游连接");
    }
}
