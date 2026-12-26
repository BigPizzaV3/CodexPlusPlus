//! Responses 响应（JSON / SSE）→ Gemini GenerateContentResponse。
//!
//! 流式按 `alt=sse` 的格式输出：每个事件一行 `data: {GenerateContentResponse}`，以 `\r\n\r\n` 结尾
//! （与 Gemini 官方一致，Gemini CLI 按这个切分）。
//!
//! - 文字增量 → `parts: [{"text": …}]`；推理增量 → `parts: [{"text": …, "thought": true}]`；
//! - 函数调用的参数要整段解析成对象才能放进 `functionCall.args`，所以参数先缓冲，
//!   整个响应成功且参数完整时才发；
//! - `functionCall` 总是带 `id`（Responses 的 call_id），客户端带回 `functionResponse.id` 后
//!   [`super::gemini_inbound`] 能原样配对；
//! - 最后一块带 `finishReason` 与 `usageMetadata`。

use std::collections::HashSet;

use serde_json::{Map, Value, json};

use super::chat_outbound::{
    ResponsesSseReader, ResponsesUsage, incomplete_reason, message_text, reasoning_text,
    response_failure, responses_usage, upstream_failure,
};
use super::responses_output::{FunctionCall, Part, ResponseOutput, TextKind};
use crate::request_log::RequestUsage;

/// Responses SSE → Gemini SSE 的增量转换器。
pub struct ResponsesSseToGeminiSse {
    reader: ResponsesSseReader,
    model: String,
    response_id: String,
    finished: bool,
    failed: bool,
    output: ResponseOutput,
    delivered_images: HashSet<usize>,
    include_thoughts: bool,
    usage: Option<RequestUsage>,
    failure: Option<String>,
}

impl ResponsesSseToGeminiSse {
    /// `model` 是回给客户端的模型名（填进 `modelVersion`）。
    pub fn new(model: &str) -> Self {
        Self {
            reader: ResponsesSseReader::default(),
            model: model.to_string(),
            response_id: new_response_id(),
            finished: false,
            failed: false,
            output: ResponseOutput::default(),
            delivered_images: HashSet::new(),
            include_thoughts: true,
            usage: None,
            failure: None,
        }
    }

    /// 设置是否向客户端输出思考部件（`thought: true`）；客户端未开 `includeThoughts` 时置为 `false`。
    pub fn with_include_thoughts(mut self, include_thoughts: bool) -> Self {
        self.include_thoughts = include_thoughts;
        self
    }

    pub fn is_finished(&self) -> bool {
        self.finished
    }

    pub fn has_failed(&self) -> bool {
        self.failed
    }

    pub fn failure(&self) -> Option<&str> {
        self.failure.as_deref()
    }

    pub fn usage(&self) -> Option<RequestUsage> {
        self.usage.clone()
    }

    pub fn push_bytes(&mut self, bytes: &[u8]) -> Vec<u8> {
        let mut output = String::new();
        for (kind, event) in self.reader.push(bytes) {
            self.handle_event(&kind, &event, &mut output);
        }
        output.into_bytes()
    }

    /// 流结束：没见到终止事件就补一个错误事件，客户端才知道这一轮没完成。
    pub fn finish(&mut self) -> Vec<u8> {
        let mut output = String::new();
        for (kind, event) in self.reader.drain() {
            self.handle_event(&kind, &event, &mut output);
        }
        if !self.finished {
            self.fail_into(&mut output, 500, crate::launcher::STREAM_CUT_MESSAGE);
        }
        output.into_bytes()
    }

    /// 上游读取出错时调用。
    pub fn fail(&mut self, message: &str) -> Vec<u8> {
        let mut output = String::new();
        if !self.finished {
            self.fail_into(&mut output, 500, message);
        }
        output.into_bytes()
    }

    fn handle_event(&mut self, kind: &str, event: &Value, output: &mut String) {
        if self.finished {
            return;
        }
        if matches!(kind, "response.failed" | "error") {
            let (message, code) = upstream_failure(event);
            let status = if code.contains("overload") || code.contains("capacity") {
                503
            } else if code.contains("rate_limit") || code.contains("quota") {
                429
            } else if code.contains("invalid") {
                400
            } else {
                500
            };
            self.fail_into(output, status, &message);
            return;
        }
        let response = &event["response"];
        let terminal = matches!(kind, "response.completed" | "response.incomplete");
        if terminal && let Some(message) = response_failure(response) {
            self.fail_into(output, 502, &message);
            return;
        }
        let parts = match self.output.observe(kind, event) {
            Ok(parts) => parts,
            Err(message) => return self.fail_into(output, 502, message),
        };
        for part in parts {
            match part {
                Part::Text(delta) if delta.kind == TextKind::Reasoning => {
                    if self.include_thoughts {
                        self.push_parts(output, vec![json!({ "text": delta.text, "thought": true })]);
                    }
                }
                Part::Text(delta) => self.push_parts(output, vec![json!({ "text": delta.text })]),
                Part::Image(key, item) => {
                    if !self.delivered_images.contains(&key)
                        && let Some(part) = image_generation_part(item)
                    {
                        self.delivered_images.insert(key);
                        self.push_parts(output, vec![part]);
                    }
                }
            }
        }
        if !terminal {
            return;
        }
        if incomplete_reason(response).is_none() {
            let calls = match self.output.take_calls(true) {
                Ok(calls) => calls,
                Err(message) => return self.fail_into(output, 502, message),
            };
            for call in calls {
                self.push_parts(output, vec![function_call_part(call)]);
            }
        }
        self.finish_message(response, output);
    }

    fn push_parts(&self, output: &mut String, parts: Vec<Value>) {
        let chunk = json!({
            "candidates": [{
                "content": { "role": "model", "parts": parts },
                "index": 0
            }],
            "modelVersion": self.model,
            "responseId": self.response_id
        });
        push_data(output, &chunk);
    }

    fn finish_message(&mut self, response: &Value, output: &mut String) {
        let usage = responses_usage(response.get("usage"));
        self.usage = Some(usage.request_usage(response));
        // 最后一块不放内容（空 parts 的块 Gemini CLI 只读 finishReason 与 usage，不会当成内容）。
        let chunk = json!({
            "candidates": [{
                "content": { "role": "model", "parts": [] },
                "finishReason": finish_reason(response),
                "index": 0
            }],
            "usageMetadata": usage_metadata(&usage),
            "modelVersion": self.model,
            "responseId": self.response_id
        });
        push_data(output, &chunk);
        self.finished = true;
    }

    fn fail_into(&mut self, output: &mut String, status: u16, message: &str) {
        push_data(output, &gemini_error_body(status, message));
        self.finished = true;
        self.failed = true;
        self.failure = Some(message.to_string());
    }
}

fn function_call_part(call: FunctionCall) -> Value {
    let mut function_call = Map::new();
    if !call.call_id.is_empty() {
        function_call.insert("id".to_string(), json!(call.call_id));
    }
    function_call.insert("name".to_string(), json!(call.name));
    function_call.insert("args".to_string(), call.input);
    json!({ "functionCall": Value::Object(function_call) })
}

fn image_generation_part(item: &Value) -> Option<Value> {
    if item["type"] != "image_generation_call" {
        return None;
    }
    let data = item.get("result")?.as_str()?.trim();
    if data.is_empty()
        || item
            .get("status")
            .is_some_and(|status| status != "completed")
    {
        return None;
    }
    let format = item
        .get("output_format")
        .and_then(Value::as_str)
        .unwrap_or("png");
    let format = if format == "jpg" { "jpeg" } else { format };
    Some(json!({ "inlineData": { "mimeType": format!("image/{format}"), "data": data } }))
}

fn finish_reason(response: &Value) -> &'static str {
    match incomplete_reason(response) {
        Some("content_filter") => "SAFETY",
        Some(_) => "MAX_TOKENS",
        None => "STOP",
    }
}

/// Responses usage → Gemini usageMetadata：`candidatesTokenCount` 不含思考，思考单列在 `thoughtsTokenCount`。
fn usage_metadata(usage: &ResponsesUsage) -> Value {
    json!({
        "promptTokenCount": usage.input_tokens,
        "candidatesTokenCount": usage.output_tokens.saturating_sub(usage.reasoning_tokens),
        "totalTokenCount": usage.total_tokens,
        "cachedContentTokenCount": usage.cached_tokens,
        "thoughtsTokenCount": usage.reasoning_tokens
    })
}

/// 非流式：Responses JSON → Gemini GenerateContentResponse。
pub fn responses_json_to_gemini(response: &Value, model: &str) -> Value {
    responses_json_to_gemini_with_options(response, model, true)
}

/// 非流式：Responses JSON → Gemini GenerateContentResponse，可按请求 `includeThoughts` 控制是否输出思考部件。
pub fn responses_json_to_gemini_with_options(
    response: &Value,
    model: &str,
    include_thoughts: bool,
) -> Value {
    if let Some(message) = super::chat_outbound::response_failure(response) {
        return gemini_error_body(502, &message);
    }
    let mut parts = Vec::new();
    for item in response
        .get("output")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
    {
        match item.get("type").and_then(Value::as_str) {
            Some("reasoning") => {
                if include_thoughts {
                    let text = reasoning_text(item);
                    if !text.is_empty() {
                        parts.push(json!({ "text": text, "thought": true }));
                    }
                }
            }
            Some("message") => {
                let text = message_text(item);
                if !text.is_empty() {
                    parts.push(json!({ "text": text }));
                }
            }
            Some("image_generation_call") => parts.extend(image_generation_part(item)),
            Some("function_call") if incomplete_reason(response).is_none() => {
                match FunctionCall::from_item(item) {
                    Ok(call) => parts.push(function_call_part(call)),
                    Err(message) => return gemini_error_body(502, message),
                }
            }
            _ => {}
        }
    }
    let usage = responses_usage(response.get("usage"));
    json!({
        "candidates": [{
            "content": { "role": "model", "parts": parts },
            "finishReason": finish_reason(response),
            "index": 0
        }],
        "usageMetadata": usage_metadata(&usage),
        "modelVersion": model,
        "responseId": response
            .get("id")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(new_response_id)
    })
}

/// 客户端要流式、上游却回了整段 JSON 时：整段响应作为一个 SSE 事件发出（Gemini 允许一块带完整内容与结束原因）。
pub fn gemini_response_to_sse(response: &Value) -> Vec<u8> {
    let mut output = String::new();
    push_data(&mut output, response);
    output.into_bytes()
}

/// HTTP 状态码 → Google RPC 状态名。
fn gemini_status(status: u16) -> &'static str {
    match status {
        400 | 413 | 422 => "INVALID_ARGUMENT",
        401 => "UNAUTHENTICATED",
        403 => "PERMISSION_DENIED",
        404 => "NOT_FOUND",
        409 => "ABORTED",
        429 => "RESOURCE_EXHAUSTED",
        499 => "CANCELLED",
        501 => "UNIMPLEMENTED",
        503 | 529 => "UNAVAILABLE",
        504 => "DEADLINE_EXCEEDED",
        400..=499 => "FAILED_PRECONDITION",
        500..=599 => "INTERNAL",
        _ => "UNKNOWN",
    }
}

/// Google 风格的错误体。
pub fn gemini_error_body(status: u16, message: &str) -> Value {
    json!({
        "error": { "code": status, "message": message, "status": gemini_status(status) }
    })
}

fn push_data(output: &mut String, data: &Value) {
    output.push_str("data: ");
    output.push_str(&data.to_string());
    output.push_str("\r\n\r\n");
}

fn new_response_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sse(events: &[Value]) -> String {
        events
            .iter()
            .map(|event| {
                format!(
                    "event: {}\ndata: {}\n\n",
                    event["type"].as_str().unwrap(),
                    event
                )
            })
            .collect()
    }

    fn parse(output: &[u8]) -> Vec<Value> {
        let text = String::from_utf8(output.to_vec()).unwrap();
        assert!(
            text.is_empty() || text.ends_with("\r\n\r\n"),
            "每个事件以 \\r\\n\\r\\n 结尾：{text:?}"
        );
        text.split("\r\n\r\n")
            .filter(|block| !block.trim().is_empty())
            .map(|block| {
                let data = block.strip_prefix("data: ").expect("每块都是 data 行");
                serde_json::from_str(data).unwrap()
            })
            .collect()
    }

    fn all_parts(chunks: &[Value]) -> Vec<Value> {
        chunks
            .iter()
            .filter_map(|chunk| chunk.pointer("/candidates/0/content/parts"))
            .filter_map(Value::as_array)
            .flatten()
            .cloned()
            .collect()
    }

    fn joined_text(chunks: &[Value], thought: bool) -> String {
        all_parts(chunks)
            .iter()
            .filter(|part| (part.get("thought").and_then(Value::as_bool) == Some(true)) == thought)
            .filter_map(|part| part.get("text").and_then(Value::as_str))
            .collect()
    }

    fn function_calls(chunks: &[Value]) -> Vec<Value> {
        all_parts(chunks)
            .into_iter()
            .filter_map(|part| part.get("functionCall").cloned())
            .collect()
    }

    fn sample_stream() -> String {
        sse(&[
            json!({"type":"response.created","response":{"id":"resp_1"}}),
            json!({"type":"response.output_item.added","output_index":0,"item":{"id":"rs_1","type":"reasoning"}}),
            json!({"type":"response.reasoning_summary_text.delta","item_id":"rs_1","summary_index":0,"delta":"想一想"}),
            json!({"type":"response.reasoning_summary_text.delta","item_id":"rs_1","summary_index":1,"delta":"再想"}),
            json!({"type":"response.output_item.done","output_index":0,"item":{"id":"rs_1","type":"reasoning","summary":[]}}),
            json!({"type":"response.output_item.added","output_index":1,"item":{"id":"msg_1","type":"message"}}),
            json!({"type":"response.output_text.delta","item_id":"msg_1","delta":"好的，"}),
            json!({"type":"response.output_text.delta","item_id":"msg_1","delta":"我来看看"}),
            json!({"type":"response.output_item.done","output_index":1,"item":{"id":"msg_1","type":"message","content":[{"type":"output_text","text":"好的，我来看看"}]}}),
            json!({"type":"response.output_item.added","output_index":2,"item":{"id":"fc_1","type":"function_call","call_id":"call_1","name":"run_shell_command"}}),
            json!({"type":"response.function_call_arguments.delta","item_id":"fc_1","delta":"{\"command\":"}),
            json!({"type":"response.function_call_arguments.delta","item_id":"fc_1","delta":"\"ls\"}"}),
            json!({"type":"response.output_item.done","output_index":2,"item":{"id":"fc_1","type":"function_call","call_id":"call_1","name":"run_shell_command","arguments":"{\"command\":\"ls\"}"}}),
            json!({"type":"response.completed","response":{"id":"resp_1","status":"completed","usage":{"input_tokens":1000,"input_tokens_details":{"cached_tokens":800},"output_tokens":50,"output_tokens_details":{"reasoning_tokens":20}}}}),
        ]) + "data: [DONE]\n\n"
    }

    #[test]
    fn full_stream_translates_to_gemini_chunks() {
        let mut converter = ResponsesSseToGeminiSse::new("gemini-2.5-pro");
        let mut output = converter.push_bytes(sample_stream().as_bytes());
        output.extend(converter.finish());
        let chunks = parse(&output);
        assert!(
            chunks
                .iter()
                .all(|chunk| chunk["modelVersion"] == "gemini-2.5-pro")
        );
        assert!(
            chunks
                .iter()
                .all(|chunk| chunk["responseId"] == chunks[0]["responseId"])
        );
        assert_eq!(chunks[0]["candidates"][0]["content"]["role"], "model");
        assert_eq!(joined_text(&chunks, true), "想一想\n\n再想");
        assert_eq!(joined_text(&chunks, false), "好的，我来看看");
        // 函数调用只在完成时整段发一次，参数是完整对象。
        assert_eq!(
            function_calls(&chunks),
            vec![json!({"id":"call_1","name":"run_shell_command","args":{"command":"ls"}})]
        );
        let last = chunks.last().unwrap();
        assert_eq!(last["candidates"][0]["finishReason"], "STOP");
        assert_eq!(last["candidates"][0]["content"]["parts"], json!([]));
        assert_eq!(
            last["usageMetadata"],
            json!({
                "promptTokenCount": 1000,
                "candidatesTokenCount": 30,
                "totalTokenCount": 1050,
                "cachedContentTokenCount": 800,
                "thoughtsTokenCount": 20
            })
        );
        assert!(
            chunks[..chunks.len() - 1]
                .iter()
                .all(|chunk| chunk["candidates"][0].get("finishReason").is_none())
        );
        assert!(converter.is_finished());
        assert!(!converter.has_failed());
        let usage = converter.usage().unwrap();
        assert_eq!(usage.input_tokens, 1000);
        assert_eq!(usage.cached_tokens, 800);
        assert_eq!(usage.reasoning_tokens, 20);
    }

    #[test]
    fn byte_by_byte_feeding_matches_single_chunk() {
        let stream = sample_stream();
        let mut whole = ResponsesSseToGeminiSse::new("m");
        let mut expected = whole.push_bytes(stream.as_bytes());
        expected.extend(whole.finish());
        let mut split = ResponsesSseToGeminiSse::new("m");
        let mut actual = Vec::new();
        for byte in stream.as_bytes().chunks(1) {
            actual.extend(split.push_bytes(byte));
        }
        actual.extend(split.finish());
        let normalize = |chunks: Vec<Value>| {
            chunks
                .into_iter()
                .map(|mut chunk| {
                    chunk["responseId"] = json!("x");
                    chunk
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(normalize(parse(&actual)), normalize(parse(&expected)));
    }

    #[test]
    fn multibyte_character_split_across_chunks() {
        let stream = sse(&[
            json!({"type":"response.output_text.delta","item_id":"m","delta":"你好世界"}),
            json!({"type":"response.completed","response":{"status":"completed"}}),
        ]);
        let bytes = stream.as_bytes();
        let cut = stream.find("世").unwrap() + 2;
        let mut converter = ResponsesSseToGeminiSse::new("m");
        let mut output = converter.push_bytes(&bytes[..cut]);
        output.extend(converter.push_bytes(&bytes[cut..]));
        assert_eq!(joined_text(&parse(&output), false), "你好世界");
    }

    #[test]
    fn parallel_calls_wait_for_complete_arguments() {
        let stream = sse(&[
            json!({"type":"response.output_item.added","output_index":0,"item":{"id":"fc_a","type":"function_call","call_id":"call_a","name":"read_file"}}),
            json!({"type":"response.output_item.added","output_index":1,"item":{"id":"fc_b","type":"function_call","call_id":"call_b","name":"glob"}}),
            json!({"type":"response.function_call_arguments.delta","item_id":"fc_a","delta":"{\"path\":"}),
            json!({"type":"response.function_call_arguments.delta","item_id":"fc_b","delta":"{\"pattern\":\"*.rs\"}"}),
        ]);
        let mut converter = ResponsesSseToGeminiSse::new("m");
        // 参数还没完整：一个 functionCall 都不能发。
        assert!(function_calls(&parse(&converter.push_bytes(stream.as_bytes()))).is_empty());
        let rest = sse(&[
            json!({"type":"response.output_item.done","output_index":1,"item":{"id":"fc_b","type":"function_call","call_id":"call_b","name":"glob","arguments":"{\"pattern\":\"*.rs\"}"}}),
            json!({"type":"response.function_call_arguments.delta","item_id":"fc_a","delta":"\"a.rs\"}"}),
            // fc_a 没有完成事件：终止时用缓冲的参数收尾。
            json!({"type":"response.completed","response":{"status":"completed"}}),
            // 已结束后的重复事件被忽略。
            json!({"type":"response.output_item.done","output_index":1,"item":{"id":"fc_b","type":"function_call","call_id":"call_b","name":"glob","arguments":"{\"pattern\":\"*.rs\"}"}}),
        ]);
        let chunks = parse(&converter.push_bytes(rest.as_bytes()));
        assert_eq!(
            function_calls(&chunks),
            vec![
                json!({"id":"call_b","name":"glob","args":{"pattern":"*.rs"}}),
                json!({"id":"call_a","name":"read_file","args":{"path":"a.rs"}}),
            ]
        );
    }

    #[test]
    fn completed_only_output_is_backfilled_without_duplicates() {
        let stream = sse(&[
            json!({"type":"response.output_text.delta","item_id":"msg_1","delta":"流式"}),
            json!({"type":"response.completed","response":{
                "status":"completed",
                "output":[
                    {"id":"rs_x","type":"reasoning","summary":[{"type":"summary_text","text":"补发推理"}]},
                    {"id":"msg_1","type":"message","content":[{"type":"output_text","text":"流式"}]},
                    {"id":"msg_2","type":"message","content":[{"type":"output_text","text":"整段"}]},
                    {"id":"fc_9","type":"function_call","call_id":"call_9","name":"ls","arguments":"{}"}
                ]
            }}),
        ]);
        let mut converter = ResponsesSseToGeminiSse::new("m");
        let chunks = parse(&converter.push_bytes(stream.as_bytes()));
        assert_eq!(joined_text(&chunks, false), "流式整段");
        assert_eq!(joined_text(&chunks, true), "补发推理");
        assert_eq!(
            function_calls(&chunks),
            vec![json!({"id":"call_9","name":"ls","args":{}})]
        );
    }

    #[test]
    fn incomplete_maps_to_max_tokens() {
        let stream = sse(&[
            json!({"type":"response.output_text.delta","item_id":"m","delta":"x"}),
            json!({"type":"response.incomplete","response":{"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"}}}),
        ]);
        let mut converter = ResponsesSseToGeminiSse::new("m");
        let chunks = parse(&converter.push_bytes(stream.as_bytes()));
        assert_eq!(
            chunks.last().unwrap()["candidates"][0]["finishReason"],
            "MAX_TOKENS"
        );
    }

    #[test]
    fn failed_and_truncated_streams_emit_error_events() {
        let failed = sse(&[
            json!({"type":"response.output_text.delta","item_id":"m","delta":"半句"}),
            json!({"type":"response.failed","response":{"error":{"code":"server_is_overloaded","message":"busy"}}}),
        ]);
        let mut converter = ResponsesSseToGeminiSse::new("m");
        let chunks = parse(&converter.push_bytes(failed.as_bytes()));
        let error = &chunks.last().unwrap()["error"];
        assert_eq!(error["code"], 503);
        assert_eq!(error["status"], "UNAVAILABLE");
        assert_eq!(error["message"], "busy");
        assert!(converter.has_failed());
        assert_eq!(converter.failure(), Some("busy"));
        assert!(converter.finish().is_empty());

        let mut truncated = ResponsesSseToGeminiSse::new("m");
        truncated.push_bytes(
            sse(&[json!({"type":"response.output_text.delta","item_id":"m","delta":"x"})])
                .as_bytes(),
        );
        let chunks = parse(&truncated.finish());
        assert_eq!(chunks.last().unwrap()["error"]["code"], 500);
        assert!(truncated.has_failed());

        let mut broken = ResponsesSseToGeminiSse::new("m");
        let chunks = parse(&broken.fail("连接断开"));
        assert_eq!(chunks[0]["error"]["message"], "连接断开");
    }

    #[test]
    fn non_stream_json_translation() {
        let response = json!({
            "id": "resp_7",
            "status": "completed",
            "output": [
                {"type":"reasoning","summary":[{"type":"summary_text","text":"想"}]},
                {"type":"message","content":[{"type":"output_text","text":"答"}]},
                {"type":"function_call","call_id":"call_9","name":"read_file","arguments":"{\"path\":\"a\"}"}
            ],
            "usage": {"input_tokens": 10, "input_tokens_details": {"cached_tokens": 4}, "output_tokens": 3}
        });
        let converted = responses_json_to_gemini(&response, "gemini-x");
        assert_eq!(converted["modelVersion"], "gemini-x");
        assert_eq!(converted["responseId"], "resp_7");
        let candidate = &converted["candidates"][0];
        assert_eq!(candidate["finishReason"], "STOP");
        assert_eq!(
            candidate["content"]["parts"],
            json!([
                {"text":"想","thought":true},
                {"text":"答"},
                {"functionCall":{"id":"call_9","name":"read_file","args":{"path":"a"}}}
            ])
        );
        assert_eq!(converted["usageMetadata"]["promptTokenCount"], 10);
        assert_eq!(converted["usageMetadata"]["candidatesTokenCount"], 3);
        assert_eq!(converted["usageMetadata"]["totalTokenCount"], 13);
        assert_eq!(converted["usageMetadata"]["cachedContentTokenCount"], 4);

        // 截断时保留结束原因，不能把残缺参数改成可执行的空对象。
        let truncated = responses_json_to_gemini(
            &json!({"status":"incomplete","output":[{"type":"function_call","call_id":"c","name":"n","arguments":"{\"pa"}]}),
            "m",
        );
        assert_eq!(truncated["candidates"][0]["finishReason"], "MAX_TOKENS");
        assert_eq!(truncated["candidates"][0]["content"]["parts"], json!([]));
    }

    #[test]
    fn gemini_image_modes_and_order_survive_the_whole_bridge() {
        use crate::gemini_bridge::{
            gemini_response_to_chat_completion, gemini_sse_to_responses_sse,
            responses_to_gemini_request,
        };
        for config in [
            json!({"generationConfig":{"responseModalities":["IMAGE"]}}),
            json!({"generationConfig":{"responseModalities":["IMAGE","TEXT"]}}),
            json!({"generation_config":{"response_modalities":["IMAGE","TEXT"]}}),
        ] {
            let mut request = config;
            request["contents"] = json!([{"role":"user","parts":[{"text":"draw"}]}]);
            let middle =
                crate::gateway::gemini_inbound::gemini_to_responses("m", &request, true).unwrap();
            let upstream = responses_to_gemini_request(middle.clone()).unwrap();
            let expected = request.pointer("/generationConfig/responseModalities")
                .or_else(|| request.pointer("/generation_config/response_modalities"))
                .unwrap();
            assert_eq!(&upstream["generationConfig"]["responseModalities"], expected);
            let image = json!({"inlineData":{"mimeType":"image/png","data":"aW1hZ2U="}});
            for parts in [
                vec![image.clone()],
                vec![
                    json!({"text":"before"}),
                    image.clone(),
                    json!({"text":"after"}),
                ],
            ] {
                let response =
                    json!({"candidates":[{"finishReason":"STOP","content":{"parts":parts}}]});
                let chat = gemini_response_to_chat_completion(response.clone()).unwrap();
                let responses =
                    crate::protocol_proxy::chat_completion_to_response_with_request(chat, &middle)
                        .unwrap();
                let out = responses_json_to_gemini(&responses, "m");
                assert_eq!(out["candidates"][0]["content"]["parts"], json!(parts));
                let sse = gemini_sse_to_responses_sse(&format!("data: {response}\n\n"), &middle);
                let mut converter = ResponsesSseToGeminiSse::new("m");
                let mut out = converter.push_bytes(&sse);
                out.extend(converter.finish());
                assert_eq!(all_parts(&parse(&out)), parts);
            }
        }
    }

    #[test]
    fn generated_image_round_trips_once_in_json_and_sse() {
        assert!(
            image_generation_part(&json!({"type":"code_interpreter_call","result":"AQID"}))
                .is_none()
        );
        let image = json!({
            "type":"image_generation_call", "id":"ig_1", "status":"completed",
            "output_format":"jpeg", "result":"AQID"
        });
        let response = json!({"status":"completed", "output":[image]});
        let part = json!({"inlineData":{"mimeType":"image/jpeg", "data":"AQID"}});
        let body = responses_json_to_gemini(&response, "m");
        assert_eq!(body["candidates"][0]["content"]["parts"], json!([part]));
        for snapshot in [
            image.clone(),
            json!({"type":"image_generation_call","id":"ig_1","status":"in_progress"}),
        ] {
            let events = sse(&[
                json!({"type":"response.output_item.done","output_index":0,"item":snapshot}),
                json!({"type":"response.completed","response":response}),
            ]);
            let mut converter = ResponsesSseToGeminiSse::new("m");
            let chunks = parse(&converter.push_bytes(events.as_bytes()));
            assert_eq!(all_parts(&chunks), vec![part.clone()]);
        }
    }

    #[test]
    fn whole_response_replays_as_single_event() {
        let response = responses_json_to_gemini(
            &json!({"status":"completed","output":[{"type":"message","content":[{"type":"output_text","text":"hi"}]}]}),
            "m",
        );
        let chunks = parse(&gemini_response_to_sse(&response));
        assert_eq!(chunks, vec![response]);
    }

    #[test]
    fn error_body_shape() {
        assert_eq!(
            gemini_error_body(429, "slow down"),
            json!({"error":{"code":429,"message":"slow down","status":"RESOURCE_EXHAUSTED"}})
        );
        assert_eq!(
            gemini_error_body(400, "x")["error"]["status"],
            "INVALID_ARGUMENT"
        );
        assert_eq!(gemini_error_body(404, "x")["error"]["status"], "NOT_FOUND");
        assert_eq!(gemini_error_body(502, "x")["error"]["status"], "INTERNAL");
        assert_eq!(
            gemini_error_body(418, "x")["error"]["status"],
            "FAILED_PRECONDITION"
        );
    }

    #[test]
    fn suppresses_thought_parts_when_include_thoughts_is_false() {
        let mut converter = ResponsesSseToGeminiSse::new("gemini-3.8-flash")
            .with_include_thoughts(false);
        let mut output = converter.push_bytes(sample_stream().as_bytes());
        output.extend(converter.finish());
        let chunks = parse(&output);
        assert_eq!(joined_text(&chunks, true), "");
        assert_eq!(joined_text(&chunks, false), "好的，我来看看");
        assert_eq!(
            function_calls(&chunks),
            vec![json!({"id":"call_1","name":"run_shell_command","args":{"command":"ls"}})]
        );
        // 用量统计仍如实保留 thoughtsTokenCount。
        assert_eq!(chunks.last().unwrap()["usageMetadata"]["thoughtsTokenCount"], 20);

        let non_stream = responses_json_to_gemini_with_options(
            &json!({
                "id": "resp_8",
                "status": "completed",
                "output": [
                    {"type":"reasoning","summary":[{"type":"summary_text","text":"不该返回"}]},
                    {"type":"message","content":[{"type":"output_text","text":"可见正文"}]}
                ],
                "usage": {"input_tokens": 10, "output_tokens": 15, "output_tokens_details": {"reasoning_tokens": 9}}
            }),
            "gemini-3.8-flash",
            false,
        );
        assert_eq!(
            non_stream["candidates"][0]["content"]["parts"],
            json!([{ "text": "可见正文" }])
        );
        assert_eq!(non_stream["usageMetadata"]["thoughtsTokenCount"], 9);
    }

    #[test]
    fn completed_output_with_different_id_does_not_duplicate_streamed_text() {
        let stream = sse(&[
            json!({"type":"response.output_text.delta","output_index":0,"delta":"不重复"}),
            json!({"type":"response.completed","response":{
                "status":"completed",
                "output":[
                    {"id":"msg_real_id","type":"message","content":[{"type":"output_text","text":"不重复"}]}
                ]
            }}),
        ]);
        let mut converter = ResponsesSseToGeminiSse::new("gemini-3.8-flash");
        let chunks = parse(&converter.push_bytes(stream.as_bytes()));
        assert_eq!(joined_text(&chunks, false), "不重复");
    }
}
