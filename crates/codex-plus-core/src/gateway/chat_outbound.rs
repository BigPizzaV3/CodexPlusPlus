//! Responses 响应（JSON / SSE）→ OpenAI Chat Completions 响应。
//!
//! 与 [`super::anthropic_outbound`] 同一套思路：代理已经把上游统一成 Responses SSE，这里只做
//! 最后一跳，翻成 `chat.completion.chunk` 流。
//!
//! 正文、推理与拒答按内容段实时发送，终态快照只补齐后缀。
//! 函数调用按出现顺序编号，参数和响应终态都通过校验后才交给客户端。

use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value, json};

use crate::protocol_proxy::sse_framing::{next_sse_boundary_bytes, responses_event_type, strip_sse_field};
use crate::request_log::RequestUsage;

use super::responses_output::{FunctionCall, Part, ResponseOutput, TextKind};

/// Responses SSE → Chat Completions SSE 的增量转换器。
pub struct ResponsesSseToChatSse {
    reader: ResponsesSseReader,
    model: String,
    id: String,
    created: u64,
    include_usage: bool,
    started: bool,
    finished: bool,
    failed: bool,
    output: ResponseOutput,
    usage: Option<RequestUsage>,
    failure: Option<String>,
}

impl ResponsesSseToChatSse {
    /// `model` 是回给客户端的模型名；`include_usage` 对应请求里的 `stream_options.include_usage`。
    pub fn new(model: &str, include_usage: bool) -> Self {
        Self {
            reader: ResponsesSseReader::default(),
            model: model.to_string(),
            id: new_completion_id(),
            created: unix_now(),
            include_usage,
            started: false,
            finished: false,
            failed: false,
            output: ResponseOutput::default(),
            usage: None,
            failure: None,
        }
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

    /// 流结束：没见到终止事件就补一个错误块，客户端才知道这一轮没完成。
    pub fn finish(&mut self) -> Vec<u8> {
        let mut output = String::new();
        for (kind, event) in self.reader.drain() {
            self.handle_event(&kind, &event, &mut output);
        }
        if !self.finished {
            self.fail_into(
                &mut output,
                "server_error",
                Some("stream_incomplete"),
                crate::launcher::STREAM_CUT_MESSAGE,
            );
        }
        output.into_bytes()
    }

    /// 上游读取出错时调用。
    pub fn fail(&mut self, message: &str) -> Vec<u8> {
        let mut output = String::new();
        if !self.finished {
            self.fail_into(&mut output, "server_error", None, message);
        }
        output.into_bytes()
    }

    fn handle_event(&mut self, kind: &str, event: &Value, output: &mut String) {
        if self.finished {
            return;
        }
        if matches!(kind, "response.failed" | "error") {
            let (message, code) = upstream_failure(event);
            let error_type = if code.contains("rate_limit") {
                "rate_limit_error"
            } else if code.contains("invalid") && code != "invalid_upstream_tool_call" {
                // 模型这次吐坏了工具调用，不是客户端请求有误：重发通常就好，不能标成不可重试（#4027）。
                "invalid_request_error"
            } else {
                "server_error"
            };
            let code = (!code.is_empty()).then_some(code.as_str());
            self.fail_into(output, error_type, code, &message);
            return;
        }
        let response = &event["response"];
        let terminal = matches!(kind, "response.completed" | "response.incomplete");
        if terminal && let Some(message) = response_failure(response) {
            self.fail_into(output, "server_error", None, &message);
            return;
        }
        let parts = match self.output.observe(kind, event) {
            Ok(parts) => parts,
            Err(message) => return self.fail_into(output, "server_error", None, message),
        };
        for part in parts {
            if let Part::Text(delta) = part {
                let field = match delta.kind {
                    TextKind::Content => "content",
                    TextKind::Refusal => "refusal",
                    TextKind::Reasoning => "reasoning_content",
                };
                self.push_delta(output, json!({ (field): delta.text }));
            }
        }
        if !terminal {
            return;
        }
        let calls = if incomplete_reason(response).is_some() {
            Vec::new()
        } else {
            match self.output.take_calls(false) {
                Ok(calls) => calls,
                Err(message) => return self.fail_into(output, "server_error", None, message),
            }
        };
        let has_calls = !calls.is_empty();
        for (index, call) in calls.into_iter().enumerate() {
            let mut tool = chat_tool_call(call);
            tool["index"] = json!(index);
            self.push_delta(output, json!({ "tool_calls": [tool] }));
        }
        self.finish_message(response, has_calls, output);
    }

    fn ensure_started(&mut self, output: &mut String) {
        if self.started {
            return;
        }
        self.started = true;
        let chunk = self.chunk(json!({ "role": "assistant", "content": "" }), None);
        push_data(output, &chunk);
    }

    fn push_delta(&mut self, output: &mut String, delta: Value) {
        self.ensure_started(output);
        let chunk = self.chunk(delta, None);
        push_data(output, &chunk);
    }

    fn chunk(&self, delta: Value, finish_reason: Option<&str>) -> Value {
        json!({
            "id": self.id,
            "object": "chat.completion.chunk",
            "created": self.created,
            "model": self.model,
            "choices": [{
                "index": 0,
                "delta": delta,
                "logprobs": null,
                "finish_reason": finish_reason
            }]
        })
    }

    fn finish_message(&mut self, response: &Value, has_calls: bool, output: &mut String) {
        let usage = responses_usage(response.get("usage"));
        self.usage = Some(usage.request_usage(response));
        let reason = finish_reason(response, has_calls);
        self.ensure_started(output);
        let chunk = self.chunk(json!({}), Some(reason));
        push_data(output, &chunk);
        if self.include_usage {
            push_data(
                output,
                &json!({
                    "id": self.id,
                    "object": "chat.completion.chunk",
                    "created": self.created,
                    "model": self.model,
                    "choices": [],
                    "usage": usage.chat_usage()
                }),
            );
        }
        output.push_str("data: [DONE]\n\n");
        self.finished = true;
    }

    fn fail_into(
        &mut self,
        output: &mut String,
        error_type: &str,
        code: Option<&str>,
        message: &str,
    ) {
        push_data(
            output,
            &json!({ "error": { "message": message, "type": error_type, "param": null, "code": code } }),
        );
        output.push_str("data: [DONE]\n\n");
        self.finished = true;
        self.failed = true;
        self.failure = Some(message.to_string());
    }
}

/// Responses 的 status / incomplete_details → Chat 的 finish_reason。
fn finish_reason(response: &Value, has_tool_calls: bool) -> &'static str {
    match incomplete_reason(response) {
        Some("content_filter") => "content_filter",
        Some(_) => "length",
        None if has_tool_calls => "tool_calls",
        None => "stop",
    }
}

fn chat_tool_call(call: FunctionCall) -> Value {
    let id = if call.call_id.is_empty() {
        format!("call_{}", uuid::Uuid::new_v4().simple())
    } else {
        call.call_id
    };
    json!({
        "id": id,
        "type": "function",
        "function": { "name": call.name, "arguments": call.arguments }
    })
}

/// 非流式：Responses JSON → Chat Completions。
pub fn responses_json_to_chat(response: &Value, model: &str) -> Value {
    if let Some(message) = response_failure(response) {
        return chat_error_body(502, &message);
    }
    let mut text = String::new();
    let mut refusal = String::new();
    let mut reasoning = Vec::new();
    let mut tool_calls = Vec::new();
    for item in response
        .get("output")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
    {
        match item.get("type").and_then(Value::as_str) {
            Some("reasoning") => {
                let piece = reasoning_text(item);
                if !piece.is_empty() {
                    reasoning.push(piece);
                }
            }
            Some("message") => {
                text.push_str(&message_text_of(item, &["output_text", "text"]));
                refusal.push_str(&message_text_of(item, &["refusal"]));
            }
            Some("function_call") if incomplete_reason(response).is_none() => {
                match FunctionCall::from_item(item) {
                    Ok(call) => tool_calls.push(chat_tool_call(call)),
                    Err(message) => return chat_error_body(502, message),
                }
            }
            _ => {}
        }
    }
    let mut message = Map::new();
    message.insert("role".to_string(), json!("assistant"));
    // 只有工具调用、没有文字时按 OpenAI 的习惯给 null。
    message.insert(
        "content".to_string(),
        if text.is_empty() && !tool_calls.is_empty() {
            Value::Null
        } else {
            json!(text)
        },
    );
    message.insert(
        "refusal".to_string(),
        if refusal.is_empty() {
            Value::Null
        } else {
            json!(refusal)
        },
    );
    if !reasoning.is_empty() {
        message.insert(
            "reasoning_content".to_string(),
            json!(reasoning.join("\n\n")),
        );
    }
    let has_tool_calls = !tool_calls.is_empty();
    if has_tool_calls {
        message.insert("tool_calls".to_string(), Value::Array(tool_calls));
    }
    json!({
        "id": new_completion_id(),
        "object": "chat.completion",
        "created": response.get("created_at").and_then(Value::as_u64).unwrap_or_else(unix_now),
        "model": model,
        "choices": [{
            "index": 0,
            "message": Value::Object(message),
            "logprobs": null,
            "finish_reason": finish_reason(response, has_tool_calls)
        }],
        "usage": responses_usage(response.get("usage")).chat_usage()
    })
}

/// 客户端要流式、上游却回了整段 JSON 时：把完整的 `chat.completion` 拆成 chunk 流。
///
/// 拿不到客户端的 `stream_options`，usage 挂在带 finish_reason 的最后一块上
/// （OpenAI SDK 从任意块读 usage；不要 usage 的客户端会忽略它），不另发 `choices: []` 的块，
/// 免得只认 `choices[0]` 的客户端出错。
pub fn chat_completion_to_sse(completion: &Value) -> Vec<u8> {
    let mut output = String::new();
    let id = completion
        .get("id")
        .cloned()
        .unwrap_or_else(|| json!(new_completion_id()));
    let created = completion
        .get("created")
        .cloned()
        .unwrap_or_else(|| json!(unix_now()));
    let model = completion.get("model").cloned().unwrap_or(json!(""));
    let chunk = |index: u64, delta: Value, finish_reason: Value| {
        json!({
            "id": id,
            "object": "chat.completion.chunk",
            "created": created,
            "model": model,
            "choices": [{
                "index": index,
                "delta": delta,
                "logprobs": null,
                "finish_reason": finish_reason
            }]
        })
    };
    let choices = completion
        .get("choices")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    for (position, choice) in choices.iter().enumerate() {
        let index = choice
            .get("index")
            .and_then(Value::as_u64)
            .unwrap_or(position as u64);
        let message = choice.get("message").cloned().unwrap_or(Value::Null);
        push_data(
            &mut output,
            &chunk(
                index,
                json!({ "role": "assistant", "content": "" }),
                Value::Null,
            ),
        );
        for field in ["reasoning_content", "content", "refusal"] {
            if let Some(text) = message.get(field).and_then(Value::as_str)
                && !text.is_empty()
            {
                push_data(
                    &mut output,
                    &chunk(index, json!({ field: text }), Value::Null),
                );
            }
        }
        if let Some(calls) = message.get("tool_calls").and_then(Value::as_array)
            && !calls.is_empty()
        {
            let calls = calls
                .iter()
                .enumerate()
                .map(|(call_index, call)| {
                    let mut call = call.clone();
                    call["index"] = json!(call_index);
                    call
                })
                .collect::<Vec<_>>();
            push_data(
                &mut output,
                &chunk(index, json!({ "tool_calls": calls }), Value::Null),
            );
        }
        let mut last = chunk(
            index,
            json!({}),
            choice
                .get("finish_reason")
                .cloned()
                .unwrap_or(json!("stop")),
        );
        if position + 1 == choices.len()
            && let Some(usage) = completion.get("usage")
        {
            last["usage"] = usage.clone();
        }
        push_data(&mut output, &last);
    }
    output.push_str("data: [DONE]\n\n");
    output.into_bytes()
}

/// HTTP 状态码 → OpenAI 错误的（type, code）。
fn chat_error_kind(status: u16) -> (&'static str, Option<&'static str>) {
    match status {
        400 | 413 | 422 => ("invalid_request_error", None),
        401 => ("authentication_error", Some("invalid_api_key")),
        402 => ("insufficient_quota", Some("insufficient_quota")),
        403 => ("permission_error", None),
        404 => ("not_found_error", Some("model_not_found")),
        429 => ("rate_limit_error", Some("rate_limit_exceeded")),
        503 | 529 => ("server_error", Some("server_overloaded")),
        _ => ("server_error", None),
    }
}

/// OpenAI 风格的错误体。
pub fn chat_error_body(status: u16, message: &str) -> Value {
    let (error_type, code) = chat_error_kind(status);
    json!({
        "error": { "message": message, "type": error_type, "param": null, "code": code }
    })
}

fn push_data(output: &mut String, data: &Value) {
    output.push_str("data: ");
    output.push_str(&data.to_string());
    output.push_str("\n\n");
}

fn new_completion_id() -> String {
    format!("chatcmpl-{}", uuid::Uuid::new_v4().simple())
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or_default()
}

/// Responses SSE 的增量读取：处理 UTF-8 多字节字符被切开、事件被切成多段，产出（类型，事件）。
#[derive(Debug, Default)]
pub(crate) struct ResponsesSseReader {
    buffer: Vec<u8>,
    scanned: usize,
}

impl ResponsesSseReader {
    pub(crate) fn push(&mut self, bytes: &[u8]) -> Vec<(String, Value)> {
        self.buffer.extend_from_slice(bytes);
        let mut events = Vec::new();
        let mut start = 0;
        let mut from = self.scanned;
        while let Some(end) = next_sse_boundary_bytes(&self.buffer, from) {
            events.extend(parse_sse_block(&self.buffer[start..end]));
            start = end;
            from = end;
        }
        if start > 0 {
            self.buffer.drain(..start);
        }
        // 保留可能跨块的 LF / CRLF 组合。多字节字符在完整分帧后再校验。
        self.scanned = self.buffer.len().saturating_sub(2);
        events
    }

    /// 流结束：没有结尾空行的最后一块也解析掉。
    pub(crate) fn drain(&mut self) -> Vec<(String, Value)> {
        self.scanned = 0;
        let rest = std::mem::take(&mut self.buffer);
        parse_sse_block(&rest).into_iter().collect()
    }
}

pub(super) fn parse_sse_block(block: &[u8]) -> Option<(String, Value)> {
    let invalid_event = || (
        "error".to_string(),
        json!({"type":"error", "error":{
            "code":"stream_error", "message":"Responses 上游返回无法解析的 SSE 数据事件"
        }}),
    );
    let Ok(block) = std::str::from_utf8(block) else {
        return block.split(|byte| *byte == b'\n')
            .any(|line| line.starts_with(b"data:"))
            .then(invalid_event);
    };
    let block = crate::protocol_proxy::split_joined_done(block, true)
        .map_or(block, |(event, _)| event);
    let mut event_name = None;
    let mut data_lines = Vec::new();
    for line in block.lines() {
        if let Some(value) = strip_sse_field(line, "event") {
            event_name = Some(value.trim());
        } else if let Some(value) = strip_sse_field(line, "data") {
            data_lines.push(value);
        }
    }
    let data = data_lines.join("\n");
    if data.trim().is_empty() || data.trim() == "[DONE]" {
        return None;
    }
    let mut event = match serde_json::from_str::<Value>(&data) {
        Ok(value) if value.is_object() => value,
        _ if matches!(event_name, Some("ping" | "heartbeat" | "keepalive")) => {
            return None;
        }
        _ => return Some(invalid_event()),
    };
    let raw_kind = event["type"].as_str().or(event_name).unwrap_or_default();
    let kind = if matches!(raw_kind, "" | "message") && !event["error"].is_null() {
        "error"
    } else {
        responses_event_type(raw_kind, event_name, event["response"]["status"].as_str())
    }.to_string();
    if kind == "response.incomplete"
        && (event["response"].is_object() || event["response"].is_null())
        && response_failure(&event["response"]).is_none()
    {
        event["response"]["status"] = json!("incomplete");
    }
    if event["type"] != kind {
        event["type"] = json!(kind);
    }
    Some((kind, event))
}

/// reasoning 项的可读文本：优先摘要，其次原始推理文本。
pub(crate) fn reasoning_text(item: &Value) -> String {
    let join = |key: &str, separator: &str| {
        item.get(key)
            .and_then(Value::as_array)
            .map(|parts| {
                parts
                    .iter()
                    .filter_map(|part| part.get("text").and_then(Value::as_str))
                    .collect::<Vec<_>>()
                    .join(separator)
            })
            .unwrap_or_default()
    };
    let summary = join("summary", "\n\n");
    if !summary.is_empty() {
        return summary;
    }
    let content = join("content", "");
    if !content.is_empty() {
        return content;
    }
    item.get("reasoning_content")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

/// message 项的全部文字（拒答也算进去）。
pub(crate) fn message_text(item: &Value) -> String {
    message_text_of(item, &["output_text", "refusal", "text"])
}

fn message_text_of(item: &Value, kinds: &[&str]) -> String {
    item.get("content")
        .and_then(Value::as_array)
        .map(|parts| {
            parts
                .iter()
                .filter(|part| {
                    part.get("type")
                        .and_then(Value::as_str)
                        .is_some_and(|kind| kinds.contains(&kind))
                })
                .filter_map(|part| {
                    part.get("text")
                        .or_else(|| part.get("refusal"))
                        .and_then(Value::as_str)
                })
                .collect::<Vec<_>>()
                .join("")
        })
        .unwrap_or_default()
}

/// 未完成时的原因：`status` 为 incomplete 时给 `incomplete_details.reason`（缺省按输出上限算）。
pub(crate) fn incomplete_reason(response: &Value) -> Option<&str> {
    if response.get("status").and_then(Value::as_str) != Some("incomplete") {
        return None;
    }
    Some(
        response
            .pointer("/incomplete_details/reason")
            .and_then(Value::as_str)
            .unwrap_or("max_output_tokens"),
    )
}

/// HTTP 200 和 response.completed 都可能携带失败对象，先检查业务终态再构造客户端答复。
pub(crate) fn response_failure(response: &Value) -> Option<String> {
    if !matches!(
        response["status"].as_str(),
        Some("failed" | "cancelled" | "canceled")
    ) && !matches!(response["type"].as_str(), Some("response.failed" | "error"))
        && response["error"].is_null()
    {
        return None;
    }
    let (message, code) = upstream_failure(response);
    Some(if code.is_empty() {
        message
    } else {
        format!("{code}: {message}")
    })
}

/// 失败事件的（消息，小写错误码）。
pub(crate) fn upstream_failure(event: &Value) -> (String, String) {
    let message = event
        .pointer("/response/error/message")
        .or_else(|| event.pointer("/error/message"))
        .or_else(|| event.get("message"))
        .and_then(Value::as_str)
        .or_else(|| event.pointer("/response/error").and_then(Value::as_str))
        .or_else(|| event.get("error").and_then(Value::as_str))
        .unwrap_or("上游返回失败")
        .to_string();
    let code = event
        .pointer("/response/error/code")
        .or_else(|| event.pointer("/response/error/type"))
        .or_else(|| event.pointer("/error/code"))
        .or_else(|| event.pointer("/error/type"))
        .or_else(|| event.get("code"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    (message, code)
}

/// Responses 的 usage（`input_tokens` 含缓存命中，`output_tokens` 含推理）。
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct ResponsesUsage {
    pub(crate) input_tokens: u64,
    pub(crate) cached_tokens: u64,
    pub(crate) cache_creation_tokens: u64,
    pub(crate) cached_tokens_known: bool,
    pub(crate) output_tokens: u64,
    pub(crate) reasoning_tokens: u64,
    pub(crate) total_tokens: u64,
}

pub(crate) fn responses_usage(usage: Option<&Value>) -> ResponsesUsage {
    let number = |pointer: &str| {
        usage
            .and_then(|usage| usage.pointer(pointer))
            .and_then(Value::as_u64)
    };
    let raw_input = number("/input_tokens").unwrap_or(0);
    let output_tokens = number("/output_tokens").unwrap_or(0);
    let cache_read = number("/cache_read_input_tokens");
    let cached = cache_read.or_else(|| number("/input_tokens_details/cached_tokens"));
    let cached_tokens = cached.unwrap_or(0);
    let cache_creation_tokens = usage
        .and_then(crate::request_log::cache_creation_tokens)
        .unwrap_or(0);
    let total = number("/total_tokens");
    // Anthropic 的 input_tokens 只含普通输入，读、写分别计入总输入一次。
    let input_tokens = raw_input
        .saturating_add(cache_read.unwrap_or(0))
        .saturating_add(cache_creation_tokens);
    // Chat → Responses 的中间格式把缓存单列；只有总量精确对得上时才补回，原生 Responses 已含缓存。
    let input_tokens = if cache_read.is_none()
        && cached_tokens > 0
        && total.is_some()
        && input_tokens
            .checked_add(cached_tokens)
            .and_then(|n| n.checked_add(output_tokens))
            == total
    {
        input_tokens + cached_tokens
    } else {
        input_tokens
    };
    ResponsesUsage {
        input_tokens,
        cached_tokens,
        cache_creation_tokens,
        cached_tokens_known: cached.is_some(),
        output_tokens,
        reasoning_tokens: number("/output_tokens_details/reasoning_tokens").unwrap_or(0),
        total_tokens: total.unwrap_or_else(|| input_tokens.saturating_add(output_tokens)),
    }
}

impl ResponsesUsage {
    /// 请求日志用的 usage：与 Anthropic 那边一致，input 含缓存命中。
    pub(crate) fn request_usage(&self, response: &Value) -> RequestUsage {
        RequestUsage {
            input_tokens: self.input_tokens,
            output_tokens: self.output_tokens,
            cached_tokens: self.cached_tokens,
            cached_tokens_known: self.cached_tokens_known,
            cache_write_tokens: 0,
            cache_write_tokens_known: false,
            reasoning_tokens: self.reasoning_tokens,
            service_tier: crate::request_log::response_service_tier(response).map(str::to_string),
        }
    }

    /// Chat 的 usage：`prompt_tokens` 同样含缓存命中，`completion_tokens` 含推理。
    fn chat_usage(&self) -> Value {
        json!({
            "prompt_tokens": self.input_tokens,
            "completion_tokens": self.output_tokens,
            "total_tokens": self.total_tokens,
            "prompt_tokens_details": { "cached_tokens": self.cached_tokens },
            "completion_tokens_details": { "reasoning_tokens": self.reasoning_tokens }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn responses_request_usage_preserves_cache_presence() {
        for (details, known) in [
            (json!({}), false),
            (json!({"input_tokens_details": {"cached_tokens": 0}}), true),
        ] {
            let usage = responses_usage(Some(&details)).request_usage(&Value::Null);
            assert_eq!(usage.cached_tokens, 0);
            assert_eq!(usage.cached_tokens_known, known);
        }
    }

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

    /// 解析输出：返回所有 JSON 块，以及是否以 `[DONE]` 结尾。
    fn parse(output: &[u8]) -> (Vec<Value>, bool) {
        let text = String::from_utf8(output.to_vec()).unwrap();
        let mut done = false;
        let mut chunks = Vec::new();
        for block in text.split("\n\n").filter(|block| !block.trim().is_empty()) {
            assert!(!done, "[DONE] 之后不应再有内容：{text}");
            let data = block.strip_prefix("data: ").expect("每块都是 data 行");
            if data == "[DONE]" {
                done = true;
            } else {
                chunks.push(serde_json::from_str(data).unwrap());
            }
        }
        (chunks, done)
    }

    fn deltas(chunks: &[Value]) -> Vec<&Value> {
        chunks
            .iter()
            .filter_map(|chunk| chunk.pointer("/choices/0/delta"))
            .collect()
    }

    fn joined(chunks: &[Value], field: &str) -> String {
        deltas(chunks)
            .iter()
            .filter_map(|delta| delta.get(field).and_then(Value::as_str))
            .collect()
    }

    /// 按 index 拼出每个工具调用的（id，name，arguments）。
    fn tool_calls(chunks: &[Value]) -> Vec<(String, String, String)> {
        let mut calls: Vec<(String, String, String)> = Vec::new();
        for delta in deltas(chunks) {
            for call in delta
                .get("tool_calls")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                let index = call["index"].as_u64().unwrap() as usize;
                if index == calls.len() {
                    assert!(call.get("id").is_some(), "首个分片必须带 id：{call}");
                    calls.push((
                        call["id"].as_str().unwrap().to_string(),
                        call["function"]["name"].as_str().unwrap().to_string(),
                        String::new(),
                    ));
                } else {
                    assert!(index < calls.len(), "index 必须按出现顺序递增：{call}");
                    assert!(
                        call.get("id").is_none(),
                        "同一个工具调用不能重复发头：{call}"
                    );
                }
                if let Some(arguments) = call["function"]["arguments"].as_str() {
                    calls[index].2.push_str(arguments);
                }
            }
        }
        calls
    }

    fn sample_stream() -> String {
        sse(&[
            json!({"type":"response.created","response":{"id":"resp_1"}}),
            json!({"type":"response.output_item.added","output_index":0,"item":{"id":"rs_1","type":"reasoning"}}),
            json!({"type":"response.reasoning_summary_text.delta","item_id":"rs_1","summary_index":0,"delta":"想一想"}),
            json!({"type":"response.reasoning_summary_text.delta","item_id":"rs_1","summary_index":1,"delta":"再想"}),
            json!({"type":"response.output_item.done","output_index":0,"item":{"id":"rs_1","type":"reasoning","summary":[{"type":"summary_text","text":"想一想"},{"type":"summary_text","text":"再想"}]}}),
            json!({"type":"response.output_item.added","output_index":1,"item":{"id":"msg_1","type":"message"}}),
            json!({"type":"response.output_text.delta","item_id":"msg_1","delta":"好的，"}),
            json!({"type":"response.output_text.delta","item_id":"msg_1","delta":"我来看看"}),
            json!({"type":"response.output_item.done","output_index":1,"item":{"id":"msg_1","type":"message","content":[{"type":"output_text","text":"好的，我来看看"}]}}),
            json!({"type":"response.output_item.added","output_index":2,"item":{"id":"fc_1","type":"function_call","call_id":"call_1","name":"Bash"}}),
            json!({"type":"response.function_call_arguments.delta","item_id":"fc_1","delta":"{\"command\":"}),
            json!({"type":"response.function_call_arguments.delta","item_id":"fc_1","delta":"\"ls\"}"}),
            json!({"type":"response.output_item.done","output_index":2,"item":{"id":"fc_1","type":"function_call","call_id":"call_1","name":"Bash","arguments":"{\"command\":\"ls\"}"}}),
            json!({"type":"response.completed","response":{"id":"resp_1","status":"completed","usage":{"input_tokens":1000,"input_tokens_details":{"cached_tokens":800},"output_tokens":50,"output_tokens_details":{"reasoning_tokens":20},"total_tokens":1050}}}),
        ]) + "data: [DONE]\n\n"
    }

    #[test]
    fn full_stream_translates_to_chat_chunks() {
        let mut converter = ResponsesSseToChatSse::new("gpt-x", true);
        let mut output = converter.push_bytes(sample_stream().as_bytes());
        output.extend(converter.finish());
        let (chunks, done) = parse(&output);
        assert!(done);
        assert_eq!(chunks[0]["object"], "chat.completion.chunk");
        assert_eq!(chunks[0]["model"], "gpt-x");
        assert_eq!(chunks[0]["choices"][0]["delta"]["role"], "assistant");
        assert!(chunks.iter().all(|chunk| chunk["id"] == chunks[0]["id"]));
        assert_eq!(joined(&chunks, "reasoning_content"), "想一想\n\n再想");
        assert_eq!(joined(&chunks, "content"), "好的，我来看看");
        assert_eq!(
            tool_calls(&chunks),
            vec![(
                "call_1".to_string(),
                "Bash".to_string(),
                "{\"command\":\"ls\"}".to_string()
            )]
        );
        let finish = &chunks[chunks.len() - 2];
        assert_eq!(finish["choices"][0]["finish_reason"], "tool_calls");
        let usage_chunk = chunks.last().unwrap();
        assert_eq!(usage_chunk["choices"], json!([]));
        assert_eq!(usage_chunk["usage"]["prompt_tokens"], 1000);
        assert_eq!(usage_chunk["usage"]["completion_tokens"], 50);
        assert_eq!(usage_chunk["usage"]["total_tokens"], 1050);
        assert_eq!(
            usage_chunk["usage"]["prompt_tokens_details"]["cached_tokens"],
            800
        );
        assert_eq!(
            usage_chunk["usage"]["completion_tokens_details"]["reasoning_tokens"],
            20
        );
        assert!(converter.is_finished());
        assert!(!converter.has_failed());
        let usage = converter.usage().unwrap();
        assert_eq!(usage.input_tokens, 1000);
        assert_eq!(usage.cached_tokens, 800);
        assert_eq!(usage.reasoning_tokens, 20);
    }

    #[test]
    fn usage_chunk_only_when_requested() {
        let mut converter = ResponsesSseToChatSse::new("m", false);
        let (chunks, done) = parse(&converter.push_bytes(sample_stream().as_bytes()));
        assert!(done);
        assert!(
            chunks
                .iter()
                .all(|chunk| chunk["choices"].as_array().is_some_and(|c| !c.is_empty()))
        );
        assert_eq!(
            chunks.last().unwrap()["choices"][0]["finish_reason"],
            "tool_calls"
        );
        // 不发 usage 块，但请求日志照样拿得到用量。
        assert_eq!(converter.usage().unwrap().output_tokens, 50);
    }

    #[test]
    fn byte_by_byte_feeding_matches_single_chunk() {
        let stream = sample_stream();
        let mut whole = ResponsesSseToChatSse::new("m", true);
        let mut expected = whole.push_bytes(stream.as_bytes());
        expected.extend(whole.finish());
        let mut split = ResponsesSseToChatSse::new("m", true);
        let mut actual = Vec::new();
        for byte in stream.as_bytes().chunks(1) {
            actual.extend(split.push_bytes(byte));
        }
        actual.extend(split.finish());
        let normalize = |chunks: Vec<Value>| {
            chunks
                .into_iter()
                .map(|mut chunk| {
                    chunk["id"] = json!("x");
                    chunk["created"] = json!(0);
                    chunk
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(normalize(parse(&actual).0), normalize(parse(&expected).0));
    }

    #[test]
    fn multibyte_character_split_across_chunks() {
        let stream = sse(&[
            json!({"type":"response.output_text.delta","item_id":"m","delta":"你好世界"}),
            json!({"type":"response.completed","response":{"status":"completed"}}),
        ]);
        let bytes = stream.as_bytes();
        // 切在「你」的三个字节中间。
        let cut = stream.find("你").unwrap() + 1;
        let mut converter = ResponsesSseToChatSse::new("m", false);
        let mut output = converter.push_bytes(&bytes[..cut]);
        output.extend(converter.push_bytes(&bytes[cut..]));
        let (chunks, done) = parse(&output);
        assert!(done);
        assert_eq!(joined(&chunks, "content"), "你好世界");
    }

    #[test]
    fn invalid_utf8_byte_does_not_stall_the_stream() {
        let mut converter = ResponsesSseToChatSse::new("m", false);
        let first = converter.push_bytes(b"event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"r\"}}\n\n\xff");
        let second = converter.push_bytes(b"\n\nevent: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"delta\":\"hi\"}\n\n");
        let text = String::from_utf8_lossy(&[first, second].concat()).to_string();
        assert!(text.contains("hi"), "坏字节之后的事件照常输出：{text}");
    }

    #[test]
    fn termination_output_replay_does_not_reissue_completed_items() {
        // 上游流式事件缺 item_id（回落 `#output_index`），而终止 output 数组里的项带 `id`：
        // 两种 key 不同，已完成的工具调用与推理曾被当成新条目重发并分配新 index（issue #3388）。
        let stream = sse(&[
            json!({"type":"response.output_item.added","output_index":0,"item":{"id":"fc_1","type":"function_call","call_id":"call_1","name":"pwsh"}}),
            json!({"type":"response.function_call_arguments.delta","item_id":"fc_1","delta":"{\"command\":\"a\"}"}),
            json!({"type":"response.reasoning_text.delta","item_id":"rs_1","delta":"想一想"}),
            json!({"type":"response.completed","response":{"status":"completed","output":[
                {"id":"rs_1","type":"reasoning","content":[{"type":"reasoning_text","text":"想一想"}]},
                {"id":"fc_1","type":"function_call","call_id":"call_1","name":"pwsh","arguments":"{\"command\":\"a\"}"}
            ]}}),
        ]);
        let mut converter = ResponsesSseToChatSse::new("m", false);
        let (chunks, _) = parse(&converter.push_bytes(stream.as_bytes()));
        // 同一工具调用只占一个 index、参数不被拼接两遍。
        assert_eq!(
            tool_calls(&chunks),
            vec![(
                "call_1".to_string(),
                "pwsh".to_string(),
                "{\"command\":\"a\"}".to_string()
            )]
        );
        assert_eq!(joined(&chunks, "reasoning_content"), "想一想");
    }

    #[test]
    fn interleaved_parallel_tool_calls_keep_separate_indexes() {
        let stream = sse(&[
            json!({"type":"response.output_item.added","output_index":0,"item":{"id":"fc_a","type":"function_call","call_id":"call_a","name":"Read"}}),
            json!({"type":"response.output_item.added","output_index":1,"item":{"id":"fc_b","type":"function_call","call_id":"call_b","name":"Grep"}}),
            json!({"type":"response.function_call_arguments.delta","item_id":"fc_b","delta":"{\"p\":"}),
            json!({"type":"response.function_call_arguments.delta","item_id":"fc_a","delta":"{\"f\":2}"}),
            json!({"type":"response.function_call_arguments.delta","item_id":"fc_b","delta":"1}"}),
            json!({"type":"response.output_item.done","output_index":1,"item":{"id":"fc_b","type":"function_call","call_id":"call_b","name":"Grep","arguments":"{\"p\":1}"}}),
            json!({"type":"response.output_item.done","output_index":0,"item":{"id":"fc_a","type":"function_call","call_id":"call_a","name":"Read","arguments":"{\"f\":2}"}}),
            // 重复的完成事件不能再发一遍参数。
            json!({"type":"response.output_item.done","output_index":0,"item":{"id":"fc_a","type":"function_call","call_id":"call_a","name":"Read","arguments":"{\"f\":2}"}}),
            json!({"type":"response.completed","response":{"status":"completed","output":[
                {"id":"fc_a","type":"function_call","call_id":"call_a","name":"Read","arguments":"{\"f\":2}"},
                {"id":"fc_b","type":"function_call","call_id":"call_b","name":"Grep","arguments":"{\"p\":1}"}
            ]}}),
        ]);
        let mut converter = ResponsesSseToChatSse::new("m", false);
        let (chunks, _) = parse(&converter.push_bytes(stream.as_bytes()));
        assert_eq!(
            tool_calls(&chunks),
            vec![
                (
                    "call_a".to_string(),
                    "Read".to_string(),
                    "{\"f\":2}".to_string()
                ),
                (
                    "call_b".to_string(),
                    "Grep".to_string(),
                    "{\"p\":1}".to_string()
                ),
            ]
        );
    }

    #[test]
    fn streamed_tool_done_only_sends_missing_suffix_and_late_header_buffers() {
        let stream = sse(&[
            json!({"type":"response.output_item.added","output_index":0,"item":{"id":"fc_1","type":"function_call","call_id":"call_1","name":"Bash"}}),
            json!({"type":"response.function_call_arguments.delta","item_id":"fc_1","delta":"{\"command\":"}),
            json!({"type":"response.output_item.done","output_index":0,"item":{"id":"fc_1","type":"function_call","call_id":"call_1","name":"Bash","arguments":"{\"command\":\"pwd\"}"}}),
            // 没有 added、先来参数增量的工具：缓冲到完成事件再整段发出。
            json!({"type":"response.function_call_arguments.delta","item_id":"fc_2","delta":"{\"x\":"}),
            json!({"type":"response.output_item.done","output_index":1,"item":{"id":"fc_2","type":"function_call","call_id":"call_2","name":"Read","arguments":"{\"x\":1}"}}),
            json!({"type":"response.completed","response":{"status":"completed"}}),
        ]);
        let mut converter = ResponsesSseToChatSse::new("m", false);
        let (chunks, _) = parse(&converter.push_bytes(stream.as_bytes()));
        assert_eq!(
            tool_calls(&chunks),
            vec![
                (
                    "call_1".to_string(),
                    "Bash".to_string(),
                    "{\"command\":\"pwd\"}".to_string()
                ),
                (
                    "call_2".to_string(),
                    "Read".to_string(),
                    "{\"x\":1}".to_string()
                ),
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
                    {"id":"msg_2","type":"message","content":[{"type":"output_text","text":"整段"}]}
                ]
            }}),
        ]);
        let mut converter = ResponsesSseToChatSse::new("m", false);
        let (chunks, _) = parse(&converter.push_bytes(stream.as_bytes()));
        assert_eq!(joined(&chunks, "content"), "流式整段");
        assert_eq!(joined(&chunks, "reasoning_content"), "补发推理");
        assert_eq!(
            chunks.last().unwrap()["choices"][0]["finish_reason"],
            "stop"
        );
    }

    #[test]
    fn incomplete_maps_to_length() {
        let stream = sse(&[
            json!({"type":"response.output_text.delta","item_id":"m","delta":"x"}),
            json!({"type":"response.incomplete","response":{"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"}}}),
        ]);
        let mut converter = ResponsesSseToChatSse::new("m", false);
        let (chunks, done) = parse(&converter.push_bytes(stream.as_bytes()));
        assert!(done);
        assert_eq!(
            chunks.last().unwrap()["choices"][0]["finish_reason"],
            "length"
        );
    }

    #[test]
    fn failed_and_truncated_streams_emit_error_then_done() {
        let failed = sse(&[
            json!({"type":"response.output_text.delta","item_id":"m","delta":"半句"}),
            json!({"type":"response.failed","response":{"error":{"code":"rate_limit_exceeded","message":"slow down"}}}),
            json!({"type":"response.output_text.delta","item_id":"m","delta":"不该出现"}),
        ]);
        let mut converter = ResponsesSseToChatSse::new("m", false);
        let (chunks, done) = parse(&converter.push_bytes(failed.as_bytes()));
        assert!(done);
        let error = &chunks.last().unwrap()["error"];
        assert_eq!(error["message"], "slow down");
        assert_eq!(error["type"], "rate_limit_error");
        assert_eq!(error["code"], "rate_limit_exceeded");
        assert_eq!(joined(&chunks, "content"), "半句");
        assert!(converter.has_failed());
        assert_eq!(converter.failure(), Some("slow down"));
        assert!(converter.finish().is_empty(), "已结束的流不再追加内容");

        let mut truncated = ResponsesSseToChatSse::new("m", false);
        truncated.push_bytes(
            sse(&[json!({"type":"response.output_text.delta","item_id":"m","delta":"x"})])
                .as_bytes(),
        );
        let (chunks, done) = parse(&truncated.finish());
        assert!(done);
        assert!(chunks.last().unwrap().get("error").is_some());
        assert!(truncated.has_failed());

        let mut broken = ResponsesSseToChatSse::new("m", false);
        let (chunks, done) = parse(&broken.fail("连接断开"));
        assert!(done);
        assert_eq!(chunks[0]["error"]["message"], "连接断开");
    }

    #[test]
    fn final_block_without_trailing_blank_line_is_parsed_on_finish() {
        let stream =
            sse(&[json!({"type":"response.output_text.delta","item_id":"m","delta":"hi"})])
                + "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}";
        let mut converter = ResponsesSseToChatSse::new("m", false);
        let mut output = converter.push_bytes(stream.as_bytes());
        output.extend(converter.finish());
        let (chunks, done) = parse(&output);
        assert!(done);
        assert!(!converter.has_failed());
        assert_eq!(
            chunks.last().unwrap()["choices"][0]["finish_reason"],
            "stop"
        );
    }

    #[test]
    fn non_stream_json_translation() {
        let response = json!({
            "status": "completed",
            "output": [
                {"type":"reasoning","summary":[{"type":"summary_text","text":"想"}]},
                {"type":"message","content":[{"type":"output_text","text":"答"}]},
                {"type":"function_call","call_id":"call_9","name":"Read","arguments":"{\"file\":\"a\"}"}
            ],
            "usage": {"input_tokens": 10, "input_tokens_details": {"cached_tokens": 4}, "output_tokens": 3}
        });
        let completion = responses_json_to_chat(&response, "gpt-x");
        assert_eq!(completion["object"], "chat.completion");
        assert_eq!(completion["model"], "gpt-x");
        let message = &completion["choices"][0]["message"];
        assert_eq!(message["role"], "assistant");
        assert_eq!(message["content"], "答");
        assert_eq!(message["reasoning_content"], "想");
        assert_eq!(message["tool_calls"][0]["id"], "call_9");
        assert_eq!(message["tool_calls"][0]["type"], "function");
        assert_eq!(message["tool_calls"][0]["function"]["name"], "Read");
        assert_eq!(
            message["tool_calls"][0]["function"]["arguments"],
            "{\"file\":\"a\"}"
        );
        assert_eq!(completion["choices"][0]["finish_reason"], "tool_calls");
        assert_eq!(completion["usage"]["prompt_tokens"], 10);
        assert_eq!(completion["usage"]["completion_tokens"], 3);
        assert_eq!(completion["usage"]["total_tokens"], 13);
        assert_eq!(
            completion["usage"]["prompt_tokens_details"]["cached_tokens"],
            4
        );

        let tool_only = responses_json_to_chat(
            &json!({"status":"completed","output":[{"type":"function_call","call_id":"c","name":"n","arguments":"{}"}]}),
            "m",
        );
        assert!(tool_only["choices"][0]["message"]["content"].is_null());
        let truncated = responses_json_to_chat(
            &json!({"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},"output":[]}),
            "m",
        );
        assert_eq!(truncated["choices"][0]["finish_reason"], "length");
        assert_eq!(truncated["choices"][0]["message"]["content"], "");
    }

    #[test]
    fn whole_completion_replays_as_chunk_stream() {
        let completion = responses_json_to_chat(
            &json!({
                "status": "completed",
                "output": [
                    {"type":"reasoning","summary":[{"type":"summary_text","text":"想"}]},
                    {"type":"message","content":[{"type":"output_text","text":"hi"}]},
                    {"type":"function_call","call_id":"c1","name":"Read","arguments":"{\"f\":1}"}
                ],
                "usage": {"input_tokens": 5, "output_tokens": 2}
            }),
            "m",
        );
        let (chunks, done) = parse(&chat_completion_to_sse(&completion));
        assert!(done);
        assert!(chunks.iter().all(|chunk| chunk["id"] == completion["id"]));
        assert_eq!(chunks[0]["choices"][0]["delta"]["role"], "assistant");
        assert_eq!(joined(&chunks, "reasoning_content"), "想");
        assert_eq!(joined(&chunks, "content"), "hi");
        assert_eq!(
            tool_calls(&chunks),
            vec![(
                "c1".to_string(),
                "Read".to_string(),
                "{\"f\":1}".to_string()
            )]
        );
        let last = chunks.last().unwrap();
        assert_eq!(last["choices"][0]["finish_reason"], "tool_calls");
        assert_eq!(last["usage"]["prompt_tokens"], 5);
    }

    /// #4027：模型吐坏工具调用不是客户端请求有误，不能标成 invalid_request_error 让客户端停手。
    #[test]
    fn broken_upstream_tool_call_is_reported_as_server_error() {
        let mut converter = ResponsesSseToChatSse::new("m", false);
        let event = json!({"type":"response.failed","response":{"error":{
            "type":"invalid_upstream_tool_call","message":"工具「read」的参数没有输出完"}}});
        let output = converter.push_bytes(format!("event: response.failed\ndata: {event}\n\n").as_bytes());
        let output = String::from_utf8(output).unwrap();
        assert!(output.contains("\"type\":\"server_error\""), "{output}");
        assert!(output.contains("invalid_upstream_tool_call"), "{output}");
        assert!(output.contains("没有输出完"), "{output}");
    }

    #[test]
    fn error_body_shape() {
        let body = chat_error_body(429, "too many");
        assert_eq!(body["error"]["message"], "too many");
        assert_eq!(body["error"]["type"], "rate_limit_error");
        assert_eq!(body["error"]["code"], "rate_limit_exceeded");
        assert_eq!(
            chat_error_body(400, "bad")["error"]["type"],
            "invalid_request_error"
        );
        assert!(chat_error_body(502, "x")["error"]["code"].is_null());
        assert_eq!(
            chat_error_body(401, "x")["error"]["code"],
            "invalid_api_key"
        );
    }
}
