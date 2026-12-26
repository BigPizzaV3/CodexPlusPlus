//! Responses 响应（JSON / SSE）→ Anthropic Messages 响应。
//!
//! 现有代理已经能把任意上游（Chat / Anthropic / 原生 Responses）统一成 Responses SSE；
//! 这里只做最后一跳，把它翻成 Claude Code 认识的 Anthropic 事件流。
//!
//! Anthropic 的内容块必须一个接一个（start → delta… → stop），不能交错。Responses 里
//! 多个工具调用可能交错输出参数，所以只有「当前打开」的块实时转发，其余先缓冲，
//! 等该项完成时整块补发。
//!
//! 工具块一旦开始实时转发就不能被别的项打断：中途关掉会让参数 JSON 只发出一半，
//! 完成时又得用同一个 id 再开一块，客户端下一轮会因为 tool_use id 重复被拒。所以工具块
//! 打开期间，属于其它项的事件（文字、思考、别的工具）整条暂存，等这个工具块关闭后按原顺序重放。

use std::collections::{HashMap, HashSet, VecDeque};

use serde_json::{Value, json};

use crate::gateway::anthropic_inbound::encode_signature;
use super::chat_outbound::ResponsesSseReader;
use super::responses_output::{
    INVALID_TOOL_INPUT, ItemKeys, OutputText, TextDelta, TextKind, parse_tool_input, tool_arguments,
    tool_unfinished,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BlockKind {
    Text,
    Thinking,
    Tool,
}

#[derive(Debug, Clone)]
struct OpenBlock {
    index: u32,
    kind: BlockKind,
    item_key: usize,
    /// 工具块已经发出去的参数（完成时只补发多出来的后缀）。
    sent_arguments: String,
}

#[derive(Debug, Clone, Default)]
struct PendingTool {
    call_id: String,
    name: String,
    arguments: String,
}

/// Responses SSE → Anthropic SSE 的增量转换器。
pub struct ResponsesSseToAnthropicSse {
    reader: ResponsesSseReader,
    keys: ItemKeys,
    text: OutputText,
    model: String,
    message_id: String,
    input_tokens_estimate: u64,
    started: bool,
    finished: bool,
    failed: bool,
    next_index: u32,
    open: Option<OpenBlock>,
    /// 没能实时转发、等完成时补发的工具调用（键是 Responses item 标识）。
    pending_tools: HashMap<usize, PendingTool>,
    /// 已经整块发出过的项。工具保留解析后的参数，用于核对后续完成快照。
    completed_items: HashMap<usize, Option<Value>>,
    /// 已经开过 tool_use 块的 item，同一个工具调用绝不再开第二块。
    opened_tools: HashSet<usize>,
    /// 工具块实时转发期间暂存的其它项事件，工具块关闭后按原顺序重放。
    deferred: VecDeque<(usize, Value)>,
    emitted_tool_use: bool,
    usage: Option<crate::request_log::RequestUsage>,
    failure: Option<String>,
}

impl ResponsesSseToAnthropicSse {
    /// `model` 是回给客户端的模型名（用客户端请求里的原名，避免 Claude Code 认不出来）。
    pub fn new(model: &str, input_tokens_estimate: u64) -> Self {
        Self {
            reader: ResponsesSseReader::default(),
            keys: ItemKeys::default(),
            text: OutputText::default(),
            model: model.to_string(),
            message_id: format!("msg_{}", uuid::Uuid::new_v4().simple()),
            input_tokens_estimate,
            started: false,
            finished: false,
            failed: false,
            next_index: 0,
            open: None,
            pending_tools: HashMap::new(),
            completed_items: HashMap::new(),
            opened_tools: HashSet::new(),
            deferred: VecDeque::new(),
            emitted_tool_use: false,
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

    pub fn usage(&self) -> Option<crate::request_log::RequestUsage> {
        self.usage.clone()
    }

    pub fn push_bytes(&mut self, bytes: &[u8]) -> Vec<u8> {
        let mut output = String::new();
        for (kind, event) in self.reader.push(bytes) {
            self.dispatch(&kind, event, &mut output);
        }
        output.into_bytes()
    }

    /// 流结束：没见到终止事件就补一个错误事件，客户端才知道这一轮没完成。
    pub fn finish(&mut self) -> Vec<u8> {
        let mut output = String::new();
        for (kind, event) in self.reader.drain() {
            self.dispatch(&kind, event, &mut output);
        }
        if !self.finished {
            self.fail_into(&mut output, "api_error", crate::launcher::STREAM_CUT_MESSAGE);
        }
        output.into_bytes()
    }

    /// 上游读取出错时调用。
    pub fn fail(&mut self, message: &str) -> Vec<u8> {
        let mut output = String::new();
        if !self.finished {
            self.fail_into(&mut output, "api_error", message);
        }
        output.into_bytes()
    }

    fn dispatch(&mut self, kind: &str, event: Value, output: &mut String) {
        if self.finished {
            return;
        }
        self.ensure_started(output);
        let key = self.keys.event(&event);
        if self.open_tool_key().is_some_and(|open| open != key)
            && !matches!(kind, "response.completed" | "response.incomplete" | "response.failed" | "error")
        {
            self.deferred.push_back((key, event));
            return;
        }
        self.handle_event(kind, key, &event, output);
        self.flush_deferred(output);
    }

    fn open_tool_key(&self) -> Option<usize> {
        self.open
            .as_ref()
            .filter(|open| open.kind == BlockKind::Tool)
            .map(|open| open.item_key)
    }

    /// 重放暂存的事件：有工具块打开时只取属于它的事件，直到它关闭；没有时按顺序取队首。
    fn flush_deferred(&mut self, output: &mut String) {
        while !self.finished {
            let next = match self.open_tool_key() {
                Some(key) => {
                    let Some(position) = self.deferred.iter().position(|(other, _)| *other == key)
                    else {
                        break;
                    };
                    self.deferred.remove(position)
                }
                None => self.deferred.pop_front(),
            };
            let Some((key, event)) = next else {
                break;
            };
            self.handle_event(event["type"].as_str().unwrap_or_default(), key, &event, output);
        }
    }

    /// 流已结束：还开着的工具块用终止事件里的完整 output 收尾，再把暂存的事件全部重放。
    fn drain_deferred(&mut self, response: &Value, output: &mut String) {
        while !self.finished {
            if let Some(key) = self.open_tool_key() {
                let item = response
                    .get("output")
                    .and_then(Value::as_array)
                    .and_then(|items| {
                        items
                            .iter()
                            .enumerate()
                            .find(|(index, item)| self.keys.snapshot(item, *index) == key)
                    })
                    .map(|(_, item)| item);
                match item {
                    Some(item) if item["type"] == "function_call" => {
                        self.item_done(key, item, output);
                    }
                    Some(_) => {
                        self.fail_into(output, "api_error", INVALID_TOOL_INPUT);
                        return;
                    }
                    None => {
                        let valid = self
                            .open
                            .as_ref()
                            .is_some_and(|open| parse_tool_input(&open.sent_arguments).is_some());
                        if !valid {
                            self.fail_into(output, "api_error", INVALID_TOOL_INPUT);
                            return;
                        }
                        self.close_open(output);
                    }
                }
            }
            if self.deferred.is_empty() {
                break;
            }
            self.flush_deferred(output);
        }
    }

    fn handle_event(&mut self, kind: &str, key: usize, event: &Value, output: &mut String) {
        match self.text.event(key, kind, event) {
            Ok(Some(delta)) => return self.emit_text(key, delta, output),
            Err(message) => return self.fail_into(output, "api_error", message),
            Ok(None) => {}
        }
        match kind {
            "response.output_item.added" => {
                let item = &event["item"];
                if item["type"] == "function_call" {
                    let tool = PendingTool {
                        call_id: tool_call_id(item),
                        name: item
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        arguments: String::new(),
                    };
                    // 没有其它块在实时转发时立即开始这个工具块；否则先缓冲，完成时补发。
                    if self.opened_tools.contains(&key) {
                        // 重复的 added：这个工具已经开过块了。
                    } else if self.open.is_none() {
                        self.start_tool_block(key, &tool, output);
                    } else {
                        self.pending_tools.insert(key, tool);
                    }
                }
            }
            "response.function_call_arguments.delta" => {
                let delta = event
                    .get("delta")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if delta.is_empty() {
                    return;
                }
                if let Some(open) = self.open.as_mut()
                    && open.kind == BlockKind::Tool
                    && open.item_key == key
                {
                    open.sent_arguments.push_str(delta);
                    let index = open.index;
                    push_event(
                        output,
                        "content_block_delta",
                        json!({
                            "type": "content_block_delta",
                            "index": index,
                            "delta": { "type": "input_json_delta", "partial_json": delta }
                        }),
                    );
                } else if self.opened_tools.contains(&key) {
                    // 这个工具块已经关闭，后到的增量无处可接，丢弃也不能再开第二块。
                } else {
                    self.pending_tools
                        .entry(key)
                        .or_default()
                        .arguments
                        .push_str(delta);
                }
            }
            "response.function_call_arguments.done" => {
                // 有些上游只在参数终帧补齐末尾，不再发送完整的 output_item.done。
                if self.opened_tools.contains(&key)
                    || self
                        .pending_tools
                        .get(&key)
                        .is_some_and(|tool| !tool.name.is_empty())
                {
                    let item = json!({"type":"function_call","arguments":event["arguments"]});
                    self.item_done(key, &item, output);
                }
            }
            "response.output_item.done" => {
                self.item_done(key, &event["item"], output);
            }
            "response.completed" | "response.incomplete" => {
                let response = &event["response"];
                if let Some(message) = super::chat_outbound::response_failure(response) {
                    self.fail_into(output, "api_error", &message);
                    return;
                }
                let incomplete = incomplete_tool_response(response);
                if incomplete && (self.emitted_tool_use || !self.pending_tools.is_empty()) {
                    self.fail_into(output, "api_error", INVALID_TOOL_INPUT);
                    return;
                }
                self.drain_deferred(response, output);
                if self.finished {
                    return;
                }
                // 即使已经发送过增量，也要用完整快照核对前缀并补齐剩余内容。
                if let Some(items) = response.get("output").and_then(Value::as_array) {
                    for (index, item) in items.iter().enumerate() {
                        if item["type"] == "function_call" && incomplete {
                            continue;
                        }
                        let key = self.keys.snapshot(item, index);
                        self.item_done(key, item, output);
                        if self.finished {
                            return;
                        }
                    }
                }
                if !self.pending_tools.is_empty() {
                    self.fail_into(output, "api_error", INVALID_TOOL_INPUT);
                    return;
                }
                self.close_open(output);
                self.finish_message(response, output);
            }
            "response.failed" | "error" => {
                let (message, code) = super::chat_outbound::upstream_failure(event);
                let error_type = if code.contains("overload") || code.contains("capacity") {
                    "overloaded_error"
                } else if code.contains("rate_limit") {
                    "rate_limit_error"
                } else {
                    "api_error"
                };
                self.close_open(output);
                self.fail_into(output, error_type, &message);
            }
            _ => {}
        }
    }

    fn emit_text(&mut self, key: usize, delta: TextDelta, output: &mut String) {
        let (kind, data) = if delta.kind == TextKind::Reasoning {
            (BlockKind::Thinking, json!({"type": "thinking_delta", "thinking": delta.text}))
        } else {
            (BlockKind::Text, json!({"type": "text_delta", "text": delta.text}))
        };
        self.open_block(kind, key, None, output);
        push_event(
            output,
            "content_block_delta",
            json!({
                "type": "content_block_delta",
                "index": self.open.as_ref().map(|block| block.index).unwrap_or(0),
                "delta": data
            }),
        );
    }

    fn item_done(&mut self, key: usize, item: &Value, output: &mut String) {
        if matches!(item["type"].as_str(), Some("message" | "reasoning")) {
            let deltas = match self.text.snapshot(key, item) {
                Ok(deltas) => deltas,
                Err(message) => return self.fail_into(output, "api_error", message),
            };
            for delta in deltas {
                self.emit_text(key, delta, output);
            }
            let encrypted = item["encrypted_content"].as_str().filter(|s| !s.trim().is_empty());
            if item["type"] == "reasoning" && encrypted.is_some() && !self.completed_items.contains_key(&key) {
                self.open_block(BlockKind::Thinking, key, None, output);
            }
            if let Some(open) = self.open.as_ref().filter(|open| open.item_key == key) {
                if open.kind == BlockKind::Thinking {
                    push_event(
                        output,
                        "content_block_delta",
                        json!({
                            "type": "content_block_delta",
                            "index": open.index,
                            "delta": { "type": "signature_delta", "signature": encode_signature(encrypted) }
                        }),
                    );
                }
                self.close_open(output);
            }
            self.completed_items.insert(key, None);
            return;
        }
        if let Some(previous) = self.completed_items.get(&key) {
            // 参数终帧、工具终帧和响应终帧可能都带快照，已发出的参数不能再被后续快照修正。
            if tool_unfinished(item)
                || (item["type"] == "function_call"
                    && item.get("arguments").is_some()
                    && parse_tool_input(&tool_arguments(item)).as_ref() != previous.as_ref())
            {
                self.fail_into(output, "api_error", INVALID_TOOL_INPUT);
            }
            return;
        }
        let mut completed_input = None;
        match item.get("type").and_then(Value::as_str) {
            Some("function_call") => {
                if tool_unfinished(item) {
                    self.fail_into(output, "api_error", INVALID_TOOL_INPUT);
                    return;
                }
                let arguments = tool_arguments(item);
                let is_open = self
                    .open
                    .as_ref()
                    .is_some_and(|open| open.kind == BlockKind::Tool && open.item_key == key);
                if is_open {
                    let open = self.open.as_ref().expect("open block");
                    // 实时转发过的工具只收尾：完整参数比已发出的多出一截时补发后缀。
                    let full = if item.get("arguments").is_none() {
                        &open.sent_arguments
                    } else {
                        &arguments
                    };
                    let Some(input) = parse_tool_input(full) else {
                        self.fail_into(output, "api_error", INVALID_TOOL_INPUT);
                        return;
                    };
                    let remainder = match full.strip_prefix(open.sent_arguments.as_str()) {
                        Some(remainder) => remainder,
                        None if parse_tool_input(&open.sent_arguments).as_ref() == Some(&input) => {
                            ""
                        }
                        None => {
                            self.fail_into(output, "api_error", INVALID_TOOL_INPUT);
                            return;
                        }
                    };
                    completed_input = Some(input);
                    if !remainder.is_empty() {
                        let index = open.index;
                        push_event(
                            output,
                            "content_block_delta",
                            json!({
                                "type": "content_block_delta",
                                "index": index,
                                "delta": { "type": "input_json_delta", "partial_json": remainder }
                            }),
                        );
                    }
                    self.close_open(output);
                } else if self.opened_tools.contains(&key) {
                    // 这个工具已经开过块（并已关闭），不能用同一个 id 再开一块。
                    self.pending_tools.remove(&key);
                } else {
                    let mut tool = self.pending_tools.remove(&key).unwrap_or_default();
                    if tool.call_id.is_empty() {
                        tool.call_id = tool_call_id(item);
                    }
                    if tool.name.is_empty() {
                        tool.name = item
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                    }
                    if item.get("arguments").is_some() {
                        tool.arguments = arguments;
                    }
                    completed_input = parse_tool_input(&tool.arguments);
                    if completed_input.is_none() {
                        self.fail_into(output, "api_error", INVALID_TOOL_INPUT);
                        return;
                    }
                    self.close_open(output);
                    self.start_tool_block(key, &tool, output);
                    if !tool.arguments.is_empty() {
                        let index = self.open.as_ref().map(|block| block.index).unwrap_or(0);
                        push_event(
                            output,
                            "content_block_delta",
                            json!({
                                "type": "content_block_delta",
                                "index": index,
                                "delta": { "type": "input_json_delta", "partial_json": tool.arguments }
                            }),
                        );
                    }
                    self.close_open(output);
                }
            }
            _ => {}
        }
        self.completed_items.insert(key, completed_input);
    }

    fn ensure_started(&mut self, output: &mut String) {
        if self.started {
            return;
        }
        self.started = true;
        push_event(
            output,
            "message_start",
            json!({
                "type": "message_start",
                "message": {
                    "id": self.message_id,
                    "type": "message",
                    "role": "assistant",
                    "model": self.model,
                    "content": [],
                    "stop_reason": null,
                    "stop_sequence": null,
                    "usage": {
                        "input_tokens": self.input_tokens_estimate,
                        "cache_creation_input_tokens": 0,
                        "cache_read_input_tokens": 0,
                        "output_tokens": 1
                    }
                }
            }),
        );
    }

    /// 让 `kind`/`key` 成为当前打开的块：已经是就不动，否则关掉旧块再开新块。
    fn open_block(
        &mut self,
        kind: BlockKind,
        key: usize,
        tool: Option<&PendingTool>,
        output: &mut String,
    ) {
        if self
            .open
            .as_ref()
            .is_some_and(|open| open.kind == kind && open.item_key == key)
        {
            return;
        }
        self.close_open(output);
        let index = self.next_index;
        self.next_index += 1;
        let content_block = match kind {
            BlockKind::Text => json!({ "type": "text", "text": "" }),
            BlockKind::Thinking => json!({ "type": "thinking", "thinking": "", "signature": "" }),
            BlockKind::Tool => {
                let tool = tool.cloned().unwrap_or_default();
                self.emitted_tool_use = true;
                json!({
                    "type": "tool_use",
                    "id": if tool.call_id.is_empty() { format!("toolu_{index}") } else { tool.call_id },
                    "name": tool.name,
                    "input": {}
                })
            }
        };
        push_event(
            output,
            "content_block_start",
            json!({
                "type": "content_block_start",
                "index": index,
                "content_block": content_block
            }),
        );
        self.open = Some(OpenBlock {
            index,
            kind,
            item_key: key,
            sent_arguments: String::new(),
        });
    }

    fn start_tool_block(&mut self, key: usize, tool: &PendingTool, output: &mut String) {
        self.opened_tools.insert(key);
        self.open_block(BlockKind::Tool, key, Some(tool), output);
    }

    fn close_open(&mut self, output: &mut String) {
        if let Some(open) = self.open.take() {
            push_event(
                output,
                "content_block_stop",
                json!({ "type": "content_block_stop", "index": open.index }),
            );
        }
    }

    fn finish_message(&mut self, response: &Value, output: &mut String) {
        self.usage = Some(
            super::chat_outbound::responses_usage(response.get("usage")).request_usage(response),
        );
        let usage = anthropic_usage(response.get("usage"));
        let stop_reason = stop_reason(response, self.emitted_tool_use);
        push_event(
            output,
            "message_delta",
            json!({
                "type": "message_delta",
                "delta": { "stop_reason": stop_reason, "stop_sequence": null },
                "usage": {
                    "input_tokens": usage.input_tokens,
                    "cache_creation_input_tokens": usage.cache_creation_input_tokens,
                    "cache_read_input_tokens": usage.cache_read_input_tokens,
                    "output_tokens": usage.output_tokens
                }
            }),
        );
        push_event(output, "message_stop", json!({ "type": "message_stop" }));
        self.finished = true;
    }

    fn fail_into(&mut self, output: &mut String, error_type: &str, message: &str) {
        self.close_open(output);
        push_event(
            output,
            "error",
            json!({
                "type": "error",
                "error": { "type": error_type, "message": message }
            }),
        );
        self.finished = true;
        self.failed = true;
        self.failure = Some(message.to_string());
    }
}

struct AnthropicUsage {
    input_tokens: u64,
    cache_read_input_tokens: u64,
    cache_creation_input_tokens: u64,
    output_tokens: u64,
}

/// Responses usage → Anthropic usage：Anthropic 的 `input_tokens` 不含缓存命中部分。
fn anthropic_usage(usage: Option<&Value>) -> AnthropicUsage {
    let usage = super::chat_outbound::responses_usage(usage);
    AnthropicUsage {
        input_tokens: usage
            .input_tokens
            .saturating_sub(usage.cached_tokens)
            .saturating_sub(usage.cache_creation_tokens),
        cache_read_input_tokens: usage.cached_tokens,
        cache_creation_input_tokens: usage.cache_creation_tokens,
        output_tokens: usage.output_tokens,
    }
}

fn incomplete_tool_response(response: &Value) -> bool {
    response["status"] == "incomplete"
        || response["output"]
            .as_array()
            .is_some_and(|items| items.iter().any(tool_unfinished))
}

fn stop_reason(response: &Value, has_tool_use: bool) -> &'static str {
    if incomplete_tool_response(response) {
        return "max_tokens";
    }
    if has_tool_use {
        return "tool_use";
    }
    "end_turn"
}

fn tool_call_id(item: &Value) -> String {
    item.get("call_id")
        .or_else(|| item.get("id"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn reasoning_text(item: &Value) -> String {
    let summary = item
        .get("summary")
        .and_then(Value::as_array)
        .map(|parts| {
            parts
                .iter()
                .filter_map(|part| part.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n\n")
        })
        .unwrap_or_default();
    if !summary.is_empty() {
        return summary;
    }
    let content = item
        .get("content")
        .and_then(Value::as_array)
        .map(|parts| {
            parts
                .iter()
                .filter_map(|part| part.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("")
        })
        .unwrap_or_default();
    if !content.is_empty() {
        return content;
    }
    item.get("reasoning_content")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn message_text(item: &Value) -> String {
    item.get("content")
        .and_then(Value::as_array)
        .map(|parts| {
            parts
                .iter()
                .filter(|part| {
                    matches!(
                        part.get("type").and_then(Value::as_str),
                        Some("output_text" | "refusal" | "text")
                    )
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

/// 非流式：Responses JSON → Anthropic message JSON。
pub fn responses_json_to_anthropic(response: &Value, model: &str) -> Value {
    if let Some(message) = super::chat_outbound::response_failure(response) {
        return anthropic_error_body(502, &message);
    }
    let incomplete = incomplete_tool_response(response);
    let mut content = Vec::new();
    let mut has_tool_use = false;
    for item in response
        .get("output")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
    {
        match item.get("type").and_then(Value::as_str) {
            Some("reasoning") => {
                let text = reasoning_text(item);
                let encrypted = item
                    .get("encrypted_content")
                    .and_then(Value::as_str)
                    .filter(|value| !value.trim().is_empty());
                if text.is_empty() && encrypted.is_none() {
                    continue;
                }
                content.push(json!({
                    "type": "thinking",
                    "thinking": text,
                    "signature": encode_signature(encrypted)
                }));
            }
            Some("message") => {
                let text = message_text(item);
                if !text.is_empty() {
                    content.push(json!({ "type": "text", "text": text }));
                }
            }
            Some("function_call") => {
                if incomplete {
                    continue;
                }
                let Some(input) = parse_tool_input(&tool_arguments(item)) else {
                    return anthropic_error_body(502, INVALID_TOOL_INPUT);
                };
                has_tool_use = true;
                content.push(json!({
                    "type": "tool_use",
                    "id": tool_call_id(item),
                    "name": item.get("name").and_then(Value::as_str).unwrap_or_default(),
                    "input": input
                }));
            }
            _ => {}
        }
    }
    let usage = anthropic_usage(response.get("usage"));
    json!({
        "id": format!("msg_{}", uuid::Uuid::new_v4().simple()),
        "type": "message",
        "role": "assistant",
        "model": model,
        "content": content,
        "stop_reason": stop_reason(response, has_tool_use),
        "stop_sequence": null,
        "usage": {
            "input_tokens": usage.input_tokens,
            "cache_creation_input_tokens": usage.cache_creation_input_tokens,
            "cache_read_input_tokens": usage.cache_read_input_tokens,
            "output_tokens": usage.output_tokens
        }
    })
}

/// 客户端要流式、上游却回了整段 JSON 时：把完整的 Anthropic message 拆成事件流。
pub fn anthropic_message_to_sse(message: &Value) -> Vec<u8> {
    let mut output = String::new();
    let mut start = message.clone();
    start["content"] = json!([]);
    start["stop_reason"] = Value::Null;
    start["stop_sequence"] = Value::Null;
    push_event(
        &mut output,
        "message_start",
        json!({ "type": "message_start", "message": start }),
    );
    for (index, block) in message
        .get("content")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .enumerate()
    {
        let mut empty = block.clone();
        let delta = match block.get("type").and_then(Value::as_str) {
            Some("thinking") => {
                empty["thinking"] = json!("");
                empty["signature"] = json!("");
                vec![
                    json!({ "type": "thinking_delta", "thinking": block.get("thinking").cloned().unwrap_or(json!("")) }),
                    json!({ "type": "signature_delta", "signature": block.get("signature").cloned().unwrap_or(json!("")) }),
                ]
            }
            Some("tool_use" | "server_tool_use") => {
                empty["input"] = json!({});
                vec![
                    json!({ "type": "input_json_delta", "partial_json": block.get("input").map(Value::to_string).unwrap_or_else(|| "{}".to_string()) }),
                ]
            }
            _ if block["text"].is_string() => {
                empty["text"] = json!("");
                vec![json!({ "type": "text_delta", "text": block["text"] })]
            }
            // 原生 redacted_thinking、服务端工具结果等完整内容块保持原样。
            _ => Vec::new(),
        };
        push_event(
            &mut output,
            "content_block_start",
            json!({ "type": "content_block_start", "index": index, "content_block": empty }),
        );
        for delta in delta {
            push_event(
                &mut output,
                "content_block_delta",
                json!({ "type": "content_block_delta", "index": index, "delta": delta }),
            );
        }
        push_event(
            &mut output,
            "content_block_stop",
            json!({ "type": "content_block_stop", "index": index }),
        );
    }
    push_event(
        &mut output,
        "message_delta",
        json!({
            "type": "message_delta",
            "delta": { "stop_reason": message.get("stop_reason").cloned().unwrap_or(json!("end_turn")), "stop_sequence": message["stop_sequence"] },
            "usage": message.get("usage").cloned().unwrap_or(json!({}))
        }),
    );
    push_event(
        &mut output,
        "message_stop",
        json!({ "type": "message_stop" }),
    );
    output.into_bytes()
}

/// 原生 Messages 上游忽略 stream:false 时直接聚合内容块，保留原始 ID、签名和用量字段。
pub(super) fn anthropic_message_from_sse(body: &[u8]) -> anyhow::Result<Value> {
    use anyhow::{Context, ensure};

    let mut rest = std::str::from_utf8(body)?;
    let mut message = Value::Null;
    let mut open = None;
    let mut input = String::new();
    let mut stopped = false;
    while !rest.is_empty() {
        let (size, separator) = crate::protocol_proxy::sse_framing::next_sse_boundary(rest)
            .unwrap_or((rest.len(), 0));
        let block = &rest[..size];
        rest = &rest[size + separator..];
        let Some((kind, mut event)) = crate::anthropic_bridge::parse_anthropic_event(block)? else {
            continue;
        };
        let index = event["index"].as_u64();
        match kind.as_str() {
            "message_start" => {
                ensure!(message.is_null(), "上游重复开始 Messages 响应");
                message = event["message"].take();
                ensure!(message.is_object(), "上游缺少 Messages 消息");
                if message["content"].is_null() {
                    message["content"] = json!([]);
                }
            }
            "content_block_start" => {
                let parts = message["content"].as_array_mut().context("上游缺少 message_start")?;
                ensure!(open.is_none() && index == Some(parts.len() as u64), "上游内容块顺序错误");
                ensure!(event["content_block"].is_object(), "上游内容块损坏");
                open = index;
                parts.push(event["content_block"].take());
            }
            "content_block_delta" | "content_block_stop" => {
                ensure!(open.is_some() && open == index, "上游内容块未开始");
                let part = message["content"].as_array_mut().and_then(|parts| parts.last_mut())
                    .context("上游缺少内容块")?;
                if kind == "content_block_stop" {
                    if !input.is_empty() {
                        part["input"] = parse_tool_input(&input).context(INVALID_TOOL_INPUT)?;
                        input.clear();
                    }
                    open = None;
                    continue;
                }
                let delta = &event["delta"];
                let field = match delta["type"].as_str() {
                    Some("text_delta") => "text",
                    Some("thinking_delta") => "thinking",
                    Some("signature_delta") => "signature",
                    Some("input_json_delta") => {
                        input.push_str(delta["partial_json"].as_str().context(INVALID_TOOL_INPUT)?);
                        continue;
                    }
                    Some("citations_delta") => {
                        if part["citations"].is_null() {
                            part["citations"] = json!([]);
                        }
                        part["citations"].as_array_mut().context("上游引用格式错误")?
                            .push(delta["citation"].clone());
                        continue;
                    }
                    _ => anyhow::bail!("上游返回无法聚合的内容增量"),
                };
                if part[field].is_null() {
                    part[field] = json!("");
                }
                let Value::String(text) = &mut part[field] else {
                    anyhow::bail!("上游内容块字段损坏");
                };
                text.push_str(delta[field].as_str().context("上游内容增量格式错误")?);
            }
            "message_delta" => {
                let fields = message.as_object_mut().context("上游缺少 message_start")?;
                if let Some(delta) = event["delta"].as_object() {
                    fields.extend(delta.clone());
                }
                if let Some(usage) = event["usage"].as_object() {
                    if message["usage"].is_null() {
                        message["usage"] = json!({});
                    }
                    message["usage"].as_object_mut().context("上游用量格式错误")?.extend(usage.clone());
                }
            }
            "message_stop" => stopped = true,
            "error" => anyhow::bail!("{}", super::chat_outbound::upstream_failure(&event).0),
            _ => {}
        }
    }
    ensure!(stopped && message.is_object() && open.is_none(), "上游 Messages 响应未完整结束");
    Ok(message)
}

/// HTTP 状态码 → Anthropic 错误类型。
pub fn anthropic_error_type(status: u16) -> &'static str {
    match status {
        400 | 422 => "invalid_request_error",
        401 => "authentication_error",
        402 => "billing_error",
        403 => "permission_error",
        404 => "not_found_error",
        413 => "request_too_large",
        429 => "rate_limit_error",
        503 | 529 => "overloaded_error",
        _ => "api_error",
    }
}

/// Anthropic 格式的错误体。
pub fn anthropic_error_body(status: u16, message: &str) -> Value {
    json!({
        "type": "error",
        "error": { "type": anthropic_error_type(status), "message": message }
    })
}

fn push_event(output: &mut String, event: &str, data: Value) {
    output.push_str("event: ");
    output.push_str(event);
    output.push_str("\ndata: ");
    output.push_str(&data.to_string());
    output.push_str("\n\n");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn responses_to_anthropic_request_usage_preserves_cache_presence() {
        for (details, known) in [
            (json!({}), false),
            (json!({"input_tokens_details": {"cached_tokens": 0}}), true),
        ] {
            let mut converter = ResponsesSseToAnthropicSse::new("test-model", 0);
            converter.finish_message(&json!({"usage":details}), &mut String::new());
            let usage = converter.usage().unwrap();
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

    fn parse(output: &[u8]) -> Vec<Value> {
        String::from_utf8(output.to_vec())
            .unwrap()
            .split("\n\n")
            .filter(|block| !block.trim().is_empty())
            .map(|block| {
                let data = block
                    .lines()
                    .find_map(|line| line.strip_prefix("data: "))
                    .unwrap();
                serde_json::from_str(data).unwrap()
            })
            .collect()
    }

    fn sample_stream() -> String {
        sse(&[
            json!({"type":"response.created","response":{"id":"resp_1"}}),
            json!({"type":"response.output_item.added","output_index":0,"item":{"id":"rs_1","type":"reasoning"}}),
            json!({"type":"response.reasoning_summary_text.delta","item_id":"rs_1","summary_index":0,"delta":"想一想"}),
            json!({"type":"response.reasoning_summary_text.delta","item_id":"rs_1","summary_index":1,"delta":"再想"}),
            json!({"type":"response.output_item.done","output_index":0,"item":{"id":"rs_1","type":"reasoning","encrypted_content":"enc-1","summary":[]}}),
            json!({"type":"response.output_item.added","output_index":1,"item":{"id":"msg_1","type":"message"}}),
            json!({"type":"response.output_text.delta","item_id":"msg_1","delta":"好的，"}),
            json!({"type":"response.output_text.delta","item_id":"msg_1","delta":"我来看看"}),
            json!({"type":"response.output_item.done","output_index":1,"item":{"id":"msg_1","type":"message","content":[{"type":"output_text","text":"好的，我来看看"}]}}),
            json!({"type":"response.output_item.added","output_index":2,"item":{"id":"fc_1","type":"function_call","call_id":"call_1","name":"Bash"}}),
            json!({"type":"response.function_call_arguments.delta","item_id":"fc_1","delta":"{\"command\":"}),
            json!({"type":"response.function_call_arguments.delta","item_id":"fc_1","delta":"\"ls\"}"}),
            json!({"type":"response.output_item.done","output_index":2,"item":{"id":"fc_1","type":"function_call","call_id":"call_1","name":"Bash","arguments":"{\"command\":\"ls\"}"}}),
            json!({"type":"response.completed","response":{"id":"resp_1","status":"completed","usage":{"input_tokens":1000,"input_tokens_details":{"cached_tokens":800},"output_tokens":50}}}),
        ]) + "data: [DONE]\n\n"
    }

    #[test]
    fn invalid_utf8_byte_does_not_stall_the_stream() {
        let mut transformer = ResponsesSseToAnthropicSse::new("m", 0);
        let first = transformer.push_bytes(b"event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"r\"}}\n\n\xff");
        let second = transformer.push_bytes(b"\n\nevent: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"delta\":\"hi\"}\n\n");
        let text = String::from_utf8_lossy(&[first, second].concat()).to_string();
        assert!(text.contains("hi"), "坏字节之后的事件照常输出：{text}");
    }

    #[test]
    fn full_stream_translates_to_ordered_anthropic_events() {
        let mut converter = ResponsesSseToAnthropicSse::new("claude-sonnet-5", 42);
        let mut output = converter.push_bytes(sample_stream().as_bytes());
        output.extend(converter.finish());
        let events = parse(&output);
        let kinds = events
            .iter()
            .map(|event| event["type"].as_str().unwrap().to_string())
            .collect::<Vec<_>>();
        assert_eq!(
            kinds,
            vec![
                "message_start",
                "content_block_start",
                "content_block_delta",
                "content_block_delta",
                "content_block_delta",
                "content_block_stop",
                "content_block_start",
                "content_block_delta",
                "content_block_delta",
                "content_block_stop",
                "content_block_start",
                "content_block_delta",
                "content_block_delta",
                "content_block_stop",
                "message_delta",
                "message_stop"
            ]
        );
        assert_eq!(events[0]["message"]["model"], "claude-sonnet-5");
        assert_eq!(events[0]["message"]["usage"]["input_tokens"], 42);
        assert_eq!(events[1]["content_block"]["type"], "thinking");
        assert_eq!(events[3]["delta"]["thinking"], "\n\n再想");
        let signature = events[4]["delta"]["signature"].as_str().unwrap();
        assert_eq!(
            crate::gateway::anthropic_inbound::decode_signature(signature),
            Some(Some("enc-1".to_string()))
        );
        assert_eq!(events[10]["content_block"]["type"], "tool_use");
        assert_eq!(events[10]["content_block"]["id"], "call_1");
        assert_eq!(events[10]["content_block"]["name"], "Bash");
        assert_eq!(events[10]["index"], 2);
        assert_eq!(events[14]["delta"]["stop_reason"], "tool_use");
        assert_eq!(events[14]["usage"]["input_tokens"], 200);
        assert_eq!(events[14]["usage"]["cache_read_input_tokens"], 800);
        assert_eq!(events[14]["usage"]["output_tokens"], 50);
        assert!(converter.is_finished());
        assert!(!converter.has_failed());
        let usage = converter.usage().unwrap();
        assert_eq!(usage.input_tokens, 1000);
        assert_eq!(usage.cached_tokens, 800);
    }

    #[test]
    fn byte_by_byte_feeding_matches_single_chunk() {
        let stream = sample_stream();
        let mut whole = ResponsesSseToAnthropicSse::new("m", 0);
        let mut expected = whole.push_bytes(stream.as_bytes());
        expected.extend(whole.finish());
        let mut split = ResponsesSseToAnthropicSse::new("m", 0);
        let mut actual = Vec::new();
        for byte in stream.as_bytes().chunks(1) {
            actual.extend(split.push_bytes(byte));
        }
        actual.extend(split.finish());
        let strip_ids = |events: Vec<Value>| {
            events
                .into_iter()
                .map(|mut event| {
                    if let Some(message) = event.get_mut("message") {
                        message["id"] = json!("x");
                    }
                    event
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(strip_ids(parse(&actual)), strip_ids(parse(&expected)));
    }

    #[test]
    fn interleaved_parallel_tool_calls_are_serialized() {
        let stream = sse(&[
            json!({"type":"response.output_item.added","output_index":0,"item":{"id":"fc_a","type":"function_call","call_id":"call_a","name":"Read"}}),
            json!({"type":"response.output_item.added","output_index":1,"item":{"id":"fc_b","type":"function_call","call_id":"call_b","name":"Grep"}}),
            json!({"type":"response.function_call_arguments.delta","item_id":"fc_b","delta":"{\"p\":1}"}),
            json!({"type":"response.function_call_arguments.delta","item_id":"fc_a","delta":"{\"f\":2}"}),
            json!({"type":"response.output_item.done","output_index":0,"item":{"id":"fc_a","type":"function_call","call_id":"call_a","name":"Read","arguments":"{\"f\":2}"}}),
            json!({"type":"response.output_item.done","output_index":1,"item":{"id":"fc_b","type":"function_call","call_id":"call_b","name":"Grep","arguments":"{\"p\":1}"}}),
            json!({"type":"response.completed","response":{"status":"completed"}}),
        ]);
        let mut converter = ResponsesSseToAnthropicSse::new("m", 0);
        let events = parse(&converter.push_bytes(stream.as_bytes()));
        let summary = events
            .iter()
            .filter(|event| event["type"] != "message_start")
            .map(|event| match event["type"].as_str().unwrap() {
                "content_block_start" => {
                    format!("start:{}", event["content_block"]["id"].as_str().unwrap())
                }
                "content_block_delta" => {
                    format!("delta:{}", event["delta"]["partial_json"].as_str().unwrap())
                }
                other => other.to_string(),
            })
            .collect::<Vec<_>>();
        assert_eq!(
            summary,
            vec![
                "start:call_a",
                "delta:{\"f\":2}",
                "content_block_stop",
                "start:call_b",
                "delta:{\"p\":1}",
                "content_block_stop",
                "message_delta",
                "message_stop"
            ]
        );
    }

    /// 校验 Anthropic 事件序列合法（块按顺序 start → delta… → stop、索引递增、互不交错），
    /// 返回每个块的（类型、tool_use id、拼接后的内容）。
    fn collect_blocks(events: &[Value]) -> Vec<(String, String, String)> {
        let mut blocks: Vec<(String, String, String)> = Vec::new();
        let mut open: Option<u64> = None;
        for event in events {
            match event["type"].as_str().unwrap() {
                "content_block_start" => {
                    assert!(open.is_none(), "上一个块还没关就开了新块：{events:?}");
                    let index = event["index"].as_u64().unwrap();
                    assert_eq!(index, blocks.len() as u64, "块索引必须连续递增");
                    let block = &event["content_block"];
                    blocks.push((
                        block["type"].as_str().unwrap().to_string(),
                        block["id"].as_str().unwrap_or_default().to_string(),
                        String::new(),
                    ));
                    open = Some(index);
                }
                "content_block_delta" => {
                    assert_eq!(event["index"].as_u64(), open, "增量必须属于当前打开的块");
                    let delta = &event["delta"];
                    let piece = delta["partial_json"]
                        .as_str()
                        .or_else(|| delta["text"].as_str())
                        .or_else(|| delta["thinking"].as_str())
                        .unwrap_or_default();
                    blocks.last_mut().unwrap().2.push_str(piece);
                }
                "content_block_stop" => {
                    assert_eq!(event["index"].as_u64(), open, "stop 必须对应当前打开的块");
                    open = None;
                }
                _ => {}
            }
        }
        assert!(open.is_none(), "流结束时还有块没关");
        blocks
    }

    fn assert_tool_blocks_valid(blocks: &[(String, String, String)]) {
        let mut ids = HashSet::new();
        for (kind, id, arguments) in blocks.iter().filter(|block| block.0 == "tool_use") {
            assert!(ids.insert(id.clone()), "tool_use id 重复：{id}（{kind}）");
            serde_json::from_str::<Value>(arguments)
                .unwrap_or_else(|error| panic!("{id} 的参数不是完整 JSON：{arguments}（{error}）"));
        }
    }

    #[test]
    fn text_arriving_mid_tool_arguments_does_not_split_the_tool_block() {
        let stream = sse(&[
            json!({"type":"response.output_item.added","output_index":0,"item":{"id":"fc_1","type":"function_call","call_id":"call_1","name":"Bash"}}),
            json!({"type":"response.function_call_arguments.delta","item_id":"fc_1","delta":"{\"command\":"}),
            json!({"type":"response.output_item.added","output_index":1,"item":{"id":"msg_1","type":"message"}}),
            json!({"type":"response.output_text.delta","item_id":"msg_1","delta":"顺便说一句"}),
            json!({"type":"response.function_call_arguments.delta","item_id":"fc_1","delta":"\"ls -la\"}"}),
            json!({"type":"response.output_item.done","output_index":1,"item":{"id":"msg_1","type":"message","content":[{"type":"output_text","text":"顺便说一句"}]}}),
            json!({"type":"response.output_item.done","output_index":0,"item":{"id":"fc_1","type":"function_call","call_id":"call_1","name":"Bash","arguments":"{\"command\":\"ls -la\"}"}}),
            json!({"type":"response.completed","response":{"status":"completed"}}),
        ]);
        let mut converter = ResponsesSseToAnthropicSse::new("m", 0);
        let mut output = converter.push_bytes(stream.as_bytes());
        output.extend(converter.finish());
        let events = parse(&output);
        let blocks = collect_blocks(&events);
        assert_tool_blocks_valid(&blocks);
        assert_eq!(
            blocks,
            vec![
                (
                    "tool_use".to_string(),
                    "call_1".to_string(),
                    "{\"command\":\"ls -la\"}".to_string()
                ),
                ("text".to_string(), String::new(), "顺便说一句".to_string()),
            ]
        );
        assert!(!converter.has_failed());
        assert_eq!(
            events
                .iter()
                .find(|event| event["type"] == "message_delta")
                .unwrap()["delta"]["stop_reason"],
            "tool_use"
        );
    }

    #[test]
    fn interleaved_tool_deltas_with_out_of_order_done_yield_one_block_each() {
        let stream = sse(&[
            json!({"type":"response.output_item.added","output_index":0,"item":{"id":"fc_a","type":"function_call","call_id":"call_a","name":"Read"}}),
            json!({"type":"response.function_call_arguments.delta","item_id":"fc_a","delta":"{\"file\":"}),
            json!({"type":"response.output_item.added","output_index":1,"item":{"id":"fc_b","type":"function_call","call_id":"call_b","name":"Grep"}}),
            json!({"type":"response.function_call_arguments.delta","item_id":"fc_b","delta":"{\"pattern\":"}),
            json!({"type":"response.function_call_arguments.delta","item_id":"fc_a","delta":"\"a.rs\""}),
            json!({"type":"response.function_call_arguments.delta","item_id":"fc_b","delta":"\"foo\"}"}),
            json!({"type":"response.output_item.done","output_index":1,"item":{"id":"fc_b","type":"function_call","call_id":"call_b","name":"Grep","arguments":"{\"pattern\":\"foo\"}"}}),
            json!({"type":"response.function_call_arguments.delta","item_id":"fc_a","delta":"}"}),
            json!({"type":"response.output_item.done","output_index":0,"item":{"id":"fc_a","type":"function_call","call_id":"call_a","name":"Read","arguments":"{\"file\":\"a.rs\"}"}}),
            json!({"type":"response.completed","response":{"status":"completed"}}),
        ]);
        let mut converter = ResponsesSseToAnthropicSse::new("m", 0);
        let mut output = converter.push_bytes(stream.as_bytes());
        output.extend(converter.finish());
        let blocks = collect_blocks(&parse(&output));
        assert_tool_blocks_valid(&blocks);
        assert_eq!(
            blocks,
            vec![
                (
                    "tool_use".to_string(),
                    "call_a".to_string(),
                    "{\"file\":\"a.rs\"}".to_string()
                ),
                (
                    "tool_use".to_string(),
                    "call_b".to_string(),
                    "{\"pattern\":\"foo\"}".to_string()
                ),
            ]
        );
        assert!(!converter.has_failed());
    }

    #[test]
    fn streamed_tool_done_only_sends_missing_argument_suffix() {
        let stream = sse(&[
            json!({"type":"response.output_item.added","output_index":0,"item":{"id":"fc_1","type":"function_call","call_id":"call_1","name":"Bash"}}),
            json!({"type":"response.function_call_arguments.delta","item_id":"fc_1","delta":"{\"command\":"}),
            json!({"type":"response.output_item.done","output_index":0,"item":{"id":"fc_1","type":"function_call","call_id":"call_1","name":"Bash","arguments":"{\"command\":\"pwd\"}"}}),
            json!({"type":"response.completed","response":{"status":"completed"}}),
        ]);
        let mut converter = ResponsesSseToAnthropicSse::new("m", 0);
        let blocks = collect_blocks(&parse(&converter.push_bytes(stream.as_bytes())));
        assert_tool_blocks_valid(&blocks);
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].2, "{\"command\":\"pwd\"}");
    }

    #[test]
    fn completed_without_tool_done_finishes_open_tool_and_replays_deferred() {
        let stream = sse(&[
            json!({"type":"response.output_item.added","output_index":0,"item":{"id":"fc_1","type":"function_call","call_id":"call_1","name":"Bash"}}),
            json!({"type":"response.function_call_arguments.delta","item_id":"fc_1","delta":"{\"command\":"}),
            json!({"type":"response.output_text.delta","item_id":"msg_1","delta":"稍等"}),
            json!({"type":"response.completed","response":{"status":"completed","output":[
                {"id":"fc_1","type":"function_call","call_id":"call_1","name":"Bash","arguments":"{\"command\":\"ls\"}"},
                {"id":"msg_1","type":"message","content":[{"type":"output_text","text":"稍等"}]}
            ]}}),
        ]);
        let mut converter = ResponsesSseToAnthropicSse::new("m", 0);
        let blocks = collect_blocks(&parse(&converter.push_bytes(stream.as_bytes())));
        assert_tool_blocks_valid(&blocks);
        assert_eq!(
            blocks,
            vec![
                (
                    "tool_use".to_string(),
                    "call_1".to_string(),
                    "{\"command\":\"ls\"}".to_string()
                ),
                ("text".to_string(), String::new(), "稍等".to_string()),
            ]
        );
        assert!(converter.is_finished());
    }

    #[test]
    fn failed_and_truncated_streams_emit_error_events() {
        let failed = sse(&[
            json!({"type":"response.output_text.delta","item_id":"m","delta":"半句"}),
            json!({"type":"response.failed","response":{"error":{"code":"server_is_overloaded","message":"busy"}}}),
        ]);
        let mut converter = ResponsesSseToAnthropicSse::new("m", 0);
        let events = parse(&converter.push_bytes(failed.as_bytes()));
        let last = events.last().unwrap();
        assert_eq!(last["type"], "error");
        assert_eq!(last["error"]["type"], "overloaded_error");
        assert_eq!(events[events.len() - 2]["type"], "content_block_stop");
        assert!(converter.has_failed());

        let mut truncated = ResponsesSseToAnthropicSse::new("m", 0);
        truncated.push_bytes(
            sse(&[json!({"type":"response.output_text.delta","item_id":"m","delta":"x"})])
                .as_bytes(),
        );
        let events = parse(&truncated.finish());
        assert_eq!(events.last().unwrap()["type"], "error");
    }

    #[test]
    fn incomplete_or_invalid_tool_input_never_requests_execution() {
        let tool = json!({
            "id":"fc", "type":"function_call", "name":"read", "call_id":"call",
            "status":"completed", "arguments":"{\"file\":"
        });
        for (status, item_status) in [("incomplete", "completed"), ("completed", "incomplete")] {
            let mut response = json!({"status":status, "output":[tool]});
            response["output"][0]["status"] = json!(item_status);
            let message = responses_json_to_anthropic(&response, "m");
            assert_eq!(message["stop_reason"], "max_tokens");
            assert_eq!(message["content"], json!([]));

            let stream = sse(&[json!({"type":"response.completed", "response":response})]);
            let mut converter = ResponsesSseToAnthropicSse::new("m", 0);
            let events = parse(&converter.push_bytes(stream.as_bytes()));
            assert!(
                events
                    .iter()
                    .any(|e| e["delta"]["stop_reason"] == "max_tokens")
            );
            assert!(
                events
                    .iter()
                    .all(|e| e["content_block"]["type"] != "tool_use")
            );
        }

        for arguments in [json!("{\"file\":"), json!("[]"), json!("null"), Value::Null] {
            let mut response = json!({"status":"completed", "output":[tool]});
            response["output"][0]["arguments"] = arguments;
            let message = responses_json_to_anthropic(&response, "m");
            assert_eq!(message["type"], "error");
            let stream = sse(&[json!({"type":"response.completed", "response":response})]);
            let mut converter = ResponsesSseToAnthropicSse::new("m", 0);
            let events = parse(&converter.push_bytes(stream.as_bytes()));
            assert_eq!(events.last().unwrap()["type"], "error");
            assert!(converter.has_failed());
        }
    }

    #[test]
    fn streamed_partial_arguments_require_a_valid_completion() {
        for end in [
            json!({"type":"response.incomplete","response":{}}),
            json!({"type":"response.output_item.done","item":{
                "id":"fc","type":"function_call","status":"incomplete","arguments":"{}"
            }}),
            json!({"type":"response.completed","response":{"status":"completed"}}),
            json!({"type":"response.completed","response":{"output":[
                {"id":"fc","type":"function_call","arguments":"{\"other\":true}"}
            ]}}),
        ] {
            let stream = sse(&[
                json!({"type":"response.output_item.added","item":{
                    "id":"fc","type":"function_call","name":"read","call_id":"call"
                }}),
                json!({"type":"response.function_call_arguments.delta","item_id":"fc","delta":"{\"file\":"}),
                end,
                json!({"type":"response.completed","response":{"status":"completed"}}),
            ]);
            let mut converter = ResponsesSseToAnthropicSse::new("m", 0);
            let events = parse(&converter.push_bytes(stream.as_bytes()));
            assert!(converter.has_failed());
            assert_eq!(events.last().unwrap()["type"], "error");
            assert!(
                events
                    .iter()
                    .all(|e| e["delta"]["stop_reason"] != "tool_use")
            );
        }
        let mut tool = json!({
            "type":"function_call","id":"fc","name":"read","call_id":"c","arguments":"{}"
        });
        let done = json!({"type":"response.output_item.done","item":tool});
        tool["arguments"] = json!("{\"file\":");
        let terminal = json!({"type":"response.completed","response":{"output":[tool]}});
        let mut converter = ResponsesSseToAnthropicSse::new("m", 0);
        let events = parse(&converter.push_bytes(sse(&[done, terminal]).as_bytes()));
        assert_eq!(events.last().unwrap()["type"], "error");
    }

    #[test]
    fn argument_done_completes_the_prefix_and_later_snapshots_must_agree() {
        let added = json!({"type":"response.output_item.added","item":{
            "id":"fc","type":"function_call","name":"read","call_id":"call"
        }});
        let delta = json!({"type":"response.function_call_arguments.delta",
            "item_id":"fc","delta":"{\"file\":"});
        let args_done = json!({"type":"response.function_call_arguments.done",
            "item_id":"fc","arguments":"{\"file\":\"a\"}"});
        for (snapshot, success) in [
            (None, true),
            (Some(json!({"arguments":"{ \"file\": \"a\" }"})), true),
            (Some(json!({"arguments":"{\"file\":\"b\"}"})), false),
            (Some(json!({"status":"incomplete"})), false),
        ] {
            let mut frames = vec![added.clone(), delta.clone(), args_done.clone()];
            if let Some(mut item) = snapshot {
                item["id"] = json!("fc");
                item["type"] = json!("function_call");
                frames.push(json!({"type":"response.output_item.done","item":item}));
            }
            frames.push(json!({"type":"response.completed","response":{"status":"completed"}}));
            let mut converter = ResponsesSseToAnthropicSse::new("m", 0);
            let events = parse(&converter.push_bytes(sse(&frames).as_bytes()));
            assert_eq!(converter.has_failed(), !success);
            let blocks = collect_blocks(&events);
            assert_eq!(blocks.len(), 1);
            assert_eq!(blocks[0].2, "{\"file\":\"a\"}");
            assert_eq!(
                events
                    .iter()
                    .any(|event| event["delta"]["stop_reason"] == "tool_use"),
                success
            );
        }
    }

    #[test]
    fn incomplete_maps_to_max_tokens() {
        let stream = sse(&[
            json!({"type":"response.output_text.delta","item_id":"m","delta":"x"}),
            json!({"type":"response.incomplete","response":{"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"}}}),
        ]);
        let mut converter = ResponsesSseToAnthropicSse::new("m", 0);
        let events = parse(&converter.push_bytes(stream.as_bytes()));
        let delta = events
            .iter()
            .find(|event| event["type"] == "message_delta")
            .unwrap();
        assert_eq!(delta["delta"]["stop_reason"], "max_tokens");
    }

    #[test]
    fn completed_only_output_is_backfilled() {
        let stream = sse(&[json!({"type":"response.completed","response":{
            "status":"completed",
            "output":[{"id":"msg_x","type":"message","content":[{"type":"output_text","text":"整段"}]}]
        }})]);
        let mut converter = ResponsesSseToAnthropicSse::new("m", 0);
        let events = parse(&converter.push_bytes(stream.as_bytes()));
        let text = events
            .iter()
            .find(|event| event["delta"]["type"] == "text_delta")
            .unwrap();
        assert_eq!(text["delta"]["text"], "整段");
        assert_eq!(
            events
                .iter()
                .find(|event| event["type"] == "message_delta")
                .unwrap()["delta"]["stop_reason"],
            "end_turn"
        );
    }

    #[test]
    fn non_stream_json_translation() {
        let response = json!({
            "status": "completed",
            "output": [
                {"type":"reasoning","summary":[{"type":"summary_text","text":"想"}],"encrypted_content":"e"},
                {"type":"message","content":[{"type":"output_text","text":"答"}]},
                {"type":"function_call","call_id":"call_9","name":"Read","arguments":"{\"file\":\"a\"}"}
            ],
            "usage": {"input_tokens": 10, "input_tokens_details": {"cached_tokens": 4}, "output_tokens": 3}
        });
        let message = responses_json_to_anthropic(&response, "claude-x");
        assert_eq!(message["model"], "claude-x");
        assert_eq!(message["content"][0]["type"], "thinking");
        assert_eq!(message["content"][1]["text"], "答");
        assert_eq!(message["content"][2]["input"]["file"], "a");
        assert_eq!(message["stop_reason"], "tool_use");
        assert_eq!(message["usage"]["input_tokens"], 6);
        assert_eq!(message["usage"]["cache_read_input_tokens"], 4);
    }

    #[test]
    fn whole_message_replays_as_event_stream() {
        let message = responses_json_to_anthropic(
            &json!({
                "status": "completed",
                "output": [
                    {"type":"message","content":[{"type":"output_text","text":"hi"}]},
                    {"type":"function_call","call_id":"c1","name":"Read","arguments":"{\"f\":1}"}
                ]
            }),
            "m",
        );
        let stream = anthropic_message_to_sse(&message);
        let events = parse(&stream);
        let kinds = events
            .iter()
            .map(|event| event["type"].as_str().unwrap().to_string())
            .collect::<Vec<_>>();
        assert_eq!(kinds.first().map(String::as_str), Some("message_start"));
        assert_eq!(kinds.last().map(String::as_str), Some("message_stop"));
        assert_eq!(events[2]["delta"]["text"], "hi");
        assert_eq!(events[5]["delta"]["partial_json"], "{\"f\":1}");
        assert_eq!(events[7]["delta"]["stop_reason"], "tool_use");
        assert_eq!(anthropic_message_from_sse(&stream).unwrap(), message);
        let text = std::str::from_utf8(&stream).unwrap();
        let (truncated, _) = text.rsplit_once("event: message_stop").unwrap();
        assert!(anthropic_message_from_sse(truncated.as_bytes()).is_err());
        let broken = text.replacen("data: {", "data: {broken", 1);
        assert!(anthropic_message_from_sse(broken.as_bytes()).is_err());

        let mut signed = message;
        signed["content"] = json!([
            {"type":"thinking","thinking":"思考","signature":"fixture"},
            {"type":"redacted_thinking","data":"fixture"},
            {"type":"text","text":"摘要","citations":[{"type":"fixture"}]}
        ]);
        signed["stop_reason"] = json!("stop_sequence");
        signed["stop_sequence"] = json!("fixture_stop");
        let bytes = anthropic_message_to_sse(&signed);
        assert_eq!(anthropic_message_from_sse(bytes.trim_ascii_end()).unwrap(), signed);
    }

    #[test]
    fn error_type_mapping() {
        assert_eq!(anthropic_error_type(429), "rate_limit_error");
        assert_eq!(anthropic_error_type(529), "overloaded_error");
        assert_eq!(anthropic_error_type(401), "authentication_error");
        assert_eq!(anthropic_error_type(502), "api_error");
        assert_eq!(
            anthropic_error_body(404, "x")["error"]["type"],
            "not_found_error"
        );
    }
}
