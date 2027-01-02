//! Responses 出站的项目身份、分段文本和函数参数。上游可能在增量之后才提供稳定 ID，
//! 同一项目又可能同时出现在参数终帧、项目终帧和响应快照中。

use std::collections::{BTreeMap, HashMap};

use serde_json::{Value, json};

pub(super) const INVALID_TOOL_INPUT: &str = "上游工具调用未完成或参数不是完整的 JSON 对象";
const CONFLICTING_TEXT: &str = "上游 Responses 完成快照与已发送的文本不一致";

#[derive(Default)]
struct Identity {
    id: Option<String>,
    call_id: Option<String>,
    index: Option<u64>,
}

#[derive(Default)]
pub(super) struct ItemKeys {
    items: Vec<Identity>,
    by_id: HashMap<String, usize>,
    by_call: HashMap<String, usize>,
    by_index: HashMap<u64, usize>,
}

impl ItemKeys {
    pub(super) fn event(&mut self, event: &Value) -> usize {
        let id = event["item_id"]
            .as_str()
            .or_else(|| event["item"]["id"].as_str());
        let call_id = event["call_id"]
            .as_str()
            .or_else(|| event["item"]["call_id"].as_str());
        let index = event["output_index"].as_u64();
        // 有的上游在 added 只给 call_id，在下一条参数事件只给新 item_id。
        // 多个工具尚待补齐身份时不能按出现顺序猜测参数归属。
        if index.is_none()
            && call_id.is_none()
            && matches!(
                event["type"].as_str(),
                Some(
                    "response.function_call_arguments.delta"
                        | "response.function_call_arguments.done"
                )
            )
            && !id.is_some_and(|id| self.by_id.contains_key(id))
        {
            let mut candidates = self
                .by_call
                .values()
                .copied()
                .filter(|key| id.is_none() || self.items[*key].id.is_none());
            if let Some(key) = candidates.next()
                && candidates.next().is_none()
            {
                if let Some(id) = id.filter(|s| !s.is_empty()) {
                    self.items[key].id = Some(id.to_string());
                    self.by_id.insert(id.to_string(), key);
                }
                return key;
            }
        }
        self.resolve(id, call_id, index)
    }

    pub(super) fn snapshot(&mut self, item: &Value, index: usize) -> usize {
        self.resolve(
            item["id"].as_str(),
            item["call_id"].as_str(),
            Some(index as u64),
        )
    }

    fn resolve(&mut self, id: Option<&str>, call_id: Option<&str>, index: Option<u64>) -> usize {
        let id = id.filter(|s| !s.is_empty());
        let call_id = call_id.filter(|s| !s.is_empty());
        let index = index.or_else(|| (id.is_none() && call_id.is_none()).then_some(0));
        // 终态数组可能省略或重排项目。显式 ID 优先，索引只为尚未补全的身份兜底。
        let key = id
            .and_then(|s| self.by_id.get(s))
            .or_else(|| call_id.and_then(|s| self.by_call.get(s)))
            .or_else(|| {
                let key = self.by_index.get(&index?)?;
                let known = &self.items[*key];
                if known.id.as_deref().zip(id).is_some_and(|(a, b)| a != b)
                    || known
                        .call_id
                        .as_deref()
                        .zip(call_id)
                        .is_some_and(|(a, b)| a != b)
                {
                    return None;
                }
                Some(key)
            })
            .copied()
            .unwrap_or_else(|| {
                self.items.push(Identity::default());
                self.items.len() - 1
            });
        let known = &mut self.items[key];
        if let Some(id) = id
            && known.id.is_none()
        {
            known.id = Some(id.to_string());
            self.by_id.insert(id.to_string(), key);
        }
        if let Some(call) = call_id
            && known.call_id.is_none()
        {
            known.call_id = Some(call.to_string());
            self.by_call.insert(call.to_string(), key);
        }
        if let Some(index) = index {
            known.index.get_or_insert(index);
            self.by_index.insert(index, key);
        }
        key
    }
}

#[derive(Clone, Copy, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub(super) enum TextKind {
    Content,
    Refusal,
    Reasoning,
}

pub(super) struct TextDelta {
    pub kind: TextKind,
    pub text: String,
}

#[derive(Default)]
struct TextPart {
    sent: String,
    done: bool,
}

#[derive(Default)]
pub(super) struct OutputText {
    parts: HashMap<(usize, TextKind, u64), TextPart>,
    last_summary: HashMap<usize, u64>,
    /// 某些 Responses 上游会把同一段推理同时放进 reasoning_text 和
    /// reasoning_summary_text。分别累计后发现两路内容相同，就只保留先到的一路。
    reasoning_streams: HashMap<(usize, u64, bool), String>,
}

impl OutputText {
    pub(super) fn event(
        &mut self,
        key: usize,
        kind: &str,
        event: &Value,
    ) -> Result<Option<TextDelta>, &'static str> {
        let part = &event["part"];
        let field = match kind {
            "response.output_text.delta" | "response.output_text.done" => TextKind::Content,
            "response.refusal.delta" | "response.refusal.done" => TextKind::Refusal,
            "response.reasoning_summary_text.delta"
            | "response.reasoning_summary_text.done"
            | "response.reasoning_text.delta"
            | "response.reasoning_text.done"
            | "response.reasoning_summary_part.done" => TextKind::Reasoning,
            "response.content_part.done" => match part["type"].as_str() {
                Some("output_text" | "text") => TextKind::Content,
                Some("refusal") => TextKind::Refusal,
                _ => return Ok(None),
            },
            _ => return Ok(None),
        };
        let done = kind.ends_with(".done");
        let data = if part.is_object() { part } else { event };
        let value = if !done {
            data["delta"].as_str()
        } else if field == TextKind::Refusal {
            data["refusal"].as_str().or_else(|| data["text"].as_str())
        } else {
            data["text"].as_str()
        };
        let Some(value) = value else { return Ok(None) };
        let summary = kind.starts_with("response.reasoning_summary");
        let index = event[if summary {
            "summary_index"
        } else {
            "content_index"
        }]
        .as_u64()
        .unwrap_or(0);
        self.append(key, field, index, value, done, summary)
    }

    pub(super) fn snapshot(
        &mut self,
        key: usize,
        item: &Value,
    ) -> Result<Vec<TextDelta>, &'static str> {
        let reasoning = item["type"] == "reasoning";
        let summary = reasoning
            && item["summary"].as_array().is_some_and(|parts| {
                parts
                    .iter()
                    .any(|p| p["text"].as_str().is_some_and(|s| !s.is_empty()))
            });
        let mut output = Vec::new();
        let parts = &item[if summary { "summary" } else { "content" }];
        if let Some(parts) = parts.as_array() {
            for (index, part) in parts.iter().enumerate() {
                let field = match part["type"].as_str() {
                    _ if reasoning => TextKind::Reasoning,
                    Some("output_text" | "text") => TextKind::Content,
                    Some("refusal") => TextKind::Refusal,
                    _ => continue,
                };
                if let Some(text) = part["refusal"].as_str().or_else(|| part["text"].as_str()) {
                    output.extend(self.append(key, field, index as u64, text, true, summary)?);
                }
            }
        }
        if reasoning
            && parts.as_array().is_none_or(Vec::is_empty)
            && let Some(text) = item["reasoning_content"].as_str()
        {
            output.extend(self.append(key, TextKind::Reasoning, 0, text, true, false)?);
        }
        Ok(output)
    }

    fn append(
        &mut self,
        key: usize,
        kind: TextKind,
        index: u64,
        text: &str,
        done: bool,
        summary: bool,
    ) -> Result<Option<TextDelta>, &'static str> {
        if kind == TextKind::Reasoning && !done {
            let current = {
                let stream = self
                    .reasoning_streams
                    .entry((key, index, summary))
                    .or_default();
                stream.push_str(text);
                stream.clone()
            };
            if self.reasoning_streams.iter().any(|((stream_key, stream_index, stream_summary), stream)| {
                *stream_key == key
                    && *stream_index == index
                    && *stream_summary != summary
                    && stream == &current
            }) {
                return Ok(None);
            }
        }
        let part = self.parts.entry((key, kind, index)).or_default();
        let suffix = if done {
            part.done = true;
            text.strip_prefix(&part.sent).ok_or(CONFLICTING_TEXT)?
        } else if part.done {
            return Ok(None);
        } else {
            text
        };
        if suffix.is_empty() {
            return Ok(None);
        }
        part.sent.push_str(suffix);
        let text = if summary
            && self
                .last_summary
                .insert(key, index)
                .is_some_and(|last| last != index)
        {
            format!("\n\n{suffix}")
        } else {
            suffix.to_string()
        };
        Ok(Some(TextDelta { kind, text }))
    }
}

pub(super) fn tool_unfinished(item: &Value) -> bool {
    item["type"] == "function_call" && item.get("status").is_some_and(|s| s != "completed")
}

pub(super) fn parse_tool_input(arguments: &str) -> Option<Value> {
    serde_json::from_str::<Value>(arguments)
        .ok()
        .filter(Value::is_object)
}

pub(super) fn tool_arguments(item: &Value) -> String {
    match &item["arguments"] {
        Value::String(text) => text.clone(),
        value @ Value::Object(_) => value.to_string(),
        _ => String::new(),
    }
}

#[derive(Default)]
struct PendingCall {
    id: String,
    call_id: String,
    name: String,
    arguments: String,
    awaiting_completion: bool,
    completed_at: Option<usize>,
}

impl PendingCall {
    fn observe(&mut self, item: &Value, added: bool) -> Result<(), &'static str> {
        if !added && tool_unfinished(item) {
            return Err(INVALID_TOOL_INPUT);
        }
        self.awaiting_completion = added && tool_unfinished(item);
        for (field, target) in [("call_id", &mut self.call_id), ("name", &mut self.name)] {
            if let Some(value) = item[field].as_str().filter(|s| !s.is_empty()) {
                if !target.is_empty() && target != value {
                    return Err(INVALID_TOOL_INPUT);
                }
                if target.is_empty() {
                    target.push_str(value);
                }
            }
        }
        if self.id.is_empty()
            && let Some(id) = item["id"].as_str()
        {
            self.id.push_str(id);
        }
        if item.get("arguments").is_none() {
            return Ok(());
        }
        let full = tool_arguments(item);
        if added && full.is_empty() {
            return Ok(());
        }
        if full.is_empty() {
            return Err(INVALID_TOOL_INPUT);
        }
        if full.starts_with(&self.arguments) {
            self.arguments = full;
        } else if parse_tool_input(&full)
            .is_none_or(|args| parse_tool_input(&self.arguments) != Some(args))
        {
            return Err(INVALID_TOOL_INPUT);
        }
        Ok(())
    }

    fn finish(self) -> Result<FunctionCall, &'static str> {
        if self.awaiting_completion || self.name.trim().is_empty() {
            return Err(INVALID_TOOL_INPUT);
        }
        Ok(FunctionCall {
            call_id: if self.call_id.is_empty() {
                self.id
            } else {
                self.call_id
            },
            name: self.name,
            input: parse_tool_input(&self.arguments).ok_or(INVALID_TOOL_INPUT)?,
            arguments: self.arguments,
        })
    }
}

pub(super) struct FunctionCall {
    pub call_id: String,
    pub name: String,
    pub arguments: String,
    pub input: Value,
}

impl FunctionCall {
    pub(super) fn from_item(item: &Value) -> Result<Self, &'static str> {
        let mut call = PendingCall::default();
        call.observe(item, false)?;
        call.finish()
    }
}

pub(super) enum Part<'a> {
    Text(TextDelta),
    Image(usize, &'a Value),
}

/// Chat 和 Gemini 都能用一个完整分片交付函数。等响应终态确认后再发，避免客户端
/// 把随后被截断的增量、空对象或不一致的快照当作可执行参数。
#[derive(Default)]
pub(super) struct ResponseOutput {
    keys: ItemKeys,
    text: OutputText,
    calls: Vec<PendingCall>,
    call_by_key: HashMap<usize, usize>,
    completed_calls: usize,
}

impl ResponseOutput {
    /// 少数上游的最终响应不带 output。仅在非流式聚合遇到这种终态时回读事件，
    /// 优先保留完整项目（含签名、图片等原始字段），其余用与出站流相同的分段和参数校验补齐。
    pub(super) fn recover_items(
        events: impl Iterator<Item = (String, Value)>,
        incomplete: bool,
    ) -> Result<Vec<Value>, &'static str> {
        let mut partial = Self::default();
        let mut items = HashMap::new();
        for (kind, mut event) in events {
            match kind.as_str() {
                "response.completed" | "response.incomplete" => break,
                "response.output_item.done" if event["item"].is_object() => {
                    let key = partial.keys.event(&event);
                    items.insert(key, event["item"].take());
                }
                _ => {
                    partial.observe(&kind, &event)?;
                }
            }
        }
        // 输出索引和段索引来自上游，按稀疏键排序，避免按外部给出的下标扩容。
        let mut parts = HashMap::<usize, BTreeMap<(u64, TextKind), Value>>::new();
        for ((key, kind, index), part) in partial.text.parts {
            if items.contains_key(&key) || part.sent.is_empty() {
                continue;
            }
            let value = match kind {
                TextKind::Content => {
                    json!({"type":"output_text","text":part.sent,"annotations":[]})
                }
                TextKind::Refusal => json!({"type":"refusal","refusal":part.sent}),
                TextKind::Reasoning => json!({"type":"summary_text","text":part.sent}),
            };
            parts.entry(key).or_default().insert((index, kind), value);
        }
        for (key, parts) in parts {
            let reasoning = parts.keys().any(|(_, kind)| *kind == TextKind::Reasoning);
            let content = Value::Array(parts.into_values().collect());
            let item = if reasoning {
                json!({"type":"reasoning","summary":content})
            } else {
                let status = if incomplete {
                    "incomplete"
                } else {
                    "completed"
                };
                json!({"type":"message","role":"assistant","status":status,"content":content})
            };
            items.insert(key, item);
        }
        if !incomplete {
            for (key, index) in partial.call_by_key {
                if !items.contains_key(&key) {
                    let call = std::mem::take(&mut partial.calls[index]).finish()?;
                    items.insert(
                        key,
                        json!({"type":"function_call","status":"completed",
                        "name":call.name,"call_id":call.call_id,"arguments":call.arguments}),
                    );
                }
            }
        }
        let mut ordered = BTreeMap::new();
        for (key, mut item) in items {
            let identity = &partial.keys.items[key];
            if item["id"].is_null()
                && let Some(id) = &identity.id
            {
                item["id"] = json!(id);
            }
            ordered.insert((identity.index.unwrap_or(key as u64), key), item);
        }
        Ok(ordered.into_values().collect())
    }

    pub(super) fn observe<'a>(
        &mut self,
        kind: &str,
        event: &'a Value,
    ) -> Result<Vec<Part<'a>>, &'static str> {
        let mut output = Vec::new();
        if matches!(kind, "response.completed" | "response.incomplete") {
            let response = &event["response"];
            for (index, item) in response["output"]
                .as_array()
                .into_iter()
                .flatten()
                .enumerate()
            {
                if item["type"] == "function_call" && response["status"] == "incomplete" {
                    continue;
                }
                let key = self.keys.snapshot(item, index);
                self.snapshot(key, item, &mut output)?;
            }
            return Ok(output);
        }
        let key = self.keys.event(event);
        match kind {
            "response.output_item.added" if event["item"]["type"] == "function_call" => {
                self.call(key).observe(&event["item"], true)?;
            }
            "response.function_call_arguments.delta" => {
                let call = self.call(key);
                if call.completed_at.is_none() {
                    call.arguments
                        .push_str(event["delta"].as_str().ok_or(INVALID_TOOL_INPUT)?);
                }
            }
            "response.function_call_arguments.done" => {
                self.call(key).observe(event, false)?;
            }
            "response.output_item.done" => self.snapshot(key, &event["item"], &mut output)?,
            _ => output.extend(self.text.event(key, kind, event)?.map(Part::Text)),
        }
        Ok(output)
    }

    fn call(&mut self, key: usize) -> &mut PendingCall {
        let index = *self.call_by_key.entry(key).or_insert_with(|| {
            self.calls.push(PendingCall::default());
            self.calls.len() - 1
        });
        &mut self.calls[index]
    }

    fn snapshot<'a>(
        &mut self,
        key: usize,
        item: &'a Value,
        output: &mut Vec<Part<'a>>,
    ) -> Result<(), &'static str> {
        match item["type"].as_str() {
            Some("message" | "reasoning") => {
                output.extend(self.text.snapshot(key, item)?.into_iter().map(Part::Text));
            }
            Some("image_generation_call") => output.push(Part::Image(key, item)),
            Some("function_call") => {
                let order = self.completed_calls;
                let call = self.call(key);
                call.observe(item, false)?;
                if call.completed_at.is_none() {
                    call.completed_at = Some(order);
                    self.completed_calls += 1;
                }
            }
            _ => {}
        }
        Ok(())
    }

    pub(super) fn take_calls(
        &mut self,
        completion_order: bool,
    ) -> Result<Vec<FunctionCall>, &'static str> {
        let mut calls = std::mem::take(&mut self.calls);
        if completion_order {
            calls.sort_by_key(|call| call.completed_at.unwrap_or(usize::MAX));
        }
        calls.into_iter().map(PendingCall::finish).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gateway::{
        anthropic_outbound::ResponsesSseToAnthropicSse,
        chat_outbound::{ResponsesSseToChatSse, responses_json_to_chat},
        gemini_outbound::{ResponsesSseToGeminiSse, responses_json_to_gemini},
    };

    fn frames(events: &[Value]) -> String {
        events
            .iter()
            .map(|event| format!("data: {event}\n\r\n"))
            .collect()
    }

    fn data(bytes: Vec<u8>) -> Vec<Value> {
        std::str::from_utf8(&bytes)
            .unwrap()
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .filter(|line| *line != "[DONE]")
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn translate(sse: &str) -> [Vec<Value>; 3] {
        let mut chat = ResponsesSseToChatSse::new("fixture", false);
        let mut gemini = ResponsesSseToGeminiSse::new("fixture");
        let mut anthropic = ResponsesSseToAnthropicSse::new("fixture", 0);
        let mut outputs = [Vec::new(), Vec::new(), Vec::new()];
        for bytes in sse.as_bytes().chunks(3) {
            outputs[0].extend(chat.push_bytes(bytes));
            outputs[1].extend(gemini.push_bytes(bytes));
            outputs[2].extend(anthropic.push_bytes(bytes));
        }
        outputs[0].extend(chat.finish());
        outputs[1].extend(gemini.finish());
        outputs[2].extend(anthropic.finish());
        outputs.map(data)
    }

    fn joined(chunks: &[Value], pointer: &str) -> String {
        chunks
            .iter()
            .filter_map(|chunk| chunk.pointer(pointer)?.as_str())
            .collect()
    }

    #[test]
    fn empty_terminal_output_recovers_distinct_items_and_validated_arguments() {
        use crate::gateway::chatgpt_backend::responses_json_from_sse;

        let stream = frames(&[
            json!({"type":"response.output_item.added","output_index":7,"item":{
                "type":"function_call","name":"read","call_id":"c","status":"in_progress"}}),
            json!({"type":"response.function_call_arguments.done","item_id":"fc_1",
                "arguments":"{\"path\":\"ok\"}"}),
            json!({"type":"response.output_text.delta","output_index":1,"item_id":"m","delta":"A"}),
            json!({"type":"response.output_text.done","output_index":1,"item_id":"m","text":"ABC"}),
            json!({"type":"response.content_part.done","item_id":"m","content_index":u64::MAX,
                "part":{"type":"refusal","refusal":"declined"}}),
            json!({"type":"response.output_item.done","output_index":0,
                "item":{"type":"reasoning","encrypted_content":"opaque"}}),
            json!({"type":"response.done","response":{"status":"completed","output":[]}}),
        ]);
        let response = responses_json_from_sse(stream.as_bytes()).unwrap();
        let items = response["output"].as_array().unwrap();
        assert_eq!(items.len(), 3);
        assert_eq!(items[0]["encrypted_content"], "opaque");
        assert_eq!(items[1]["id"], "m");
        assert_eq!(items[1]["content"][0]["text"], "ABC");
        assert_eq!(items[1]["content"][1]["refusal"], "declined");
        assert_eq!(items[2]["id"], "fc_1");
        assert_eq!(items[2]["call_id"], "c");
        assert_eq!(items[2]["arguments"], r#"{"path":"ok"}"#);
        let corrupted = stream.replace("ABC", "BCD");
        assert_eq!(
            responses_json_from_sse(corrupted.as_bytes()).unwrap()["status"],
            "failed"
        );
    }

    #[test]
    fn late_item_id_and_argument_done_only_each_deliver_one_call() {
        let added = json!({"type":"response.output_item.added","output_index":0,
            "item":{"type":"function_call","call_id":"c","name":"read","status":"in_progress"}});
        let delta = json!({"type":"response.function_call_arguments.delta","output_index":0,
            "delta":"{\"path\":"});
        let done = json!({"type":"response.function_call_arguments.done","output_index":0,
            "arguments":"{\"path\":\"ok\"}"});
        let item = json!({"id":"fc_1","call_id":"c","type":"function_call","status":"completed",
            "name":"read","arguments":"{\"path\":\"ok\"}"});
        for events in [
            vec![
                added.clone(),
                delta,
                json!({"type":"response.output_item.done","output_index":0,"item":item}),
                json!({"type":"response.completed","response":{"output":[item]}}),
            ],
            vec![
                added.clone(),
                json!({"type":"response.function_call_arguments.delta","item_id":"fc_1","delta":"{\"path\":"}),
                json!({"type":"response.output_item.done","output_index":0,"item":item}),
                json!({"type":"response.completed","response":{"output":[item]}}),
            ],
            vec![
                added,
                done,
                json!({"type":"response.done","response":{"status":"completed","output":[]}}),
            ],
        ] {
            let [chat, gemini, anthropic] = translate(&frames(&events));
            assert_eq!(joined(&chat, "/choices/0/delta/tool_calls/0/id"), "c");
            assert_eq!(
                joined(&chat, "/choices/0/delta/tool_calls/0/function/arguments"),
                r#"{"path":"ok"}"#
            );
            assert_eq!(
                joined(&gemini, "/candidates/0/content/parts/0/functionCall/id"),
                "c"
            );
            assert_eq!(
                joined(
                    &gemini,
                    "/candidates/0/content/parts/0/functionCall/args/path"
                ),
                "ok"
            );
            assert_eq!(joined(&anthropic, "/content_block/id"), "c");
            assert_eq!(
                joined(&anthropic, "/delta/partial_json"),
                r#"{"path":"ok"}"#
            );
            assert_eq!(joined(&anthropic, "/delta/stop_reason"), "tool_use");
        }
    }

    #[test]
    fn chat_and_gemini_never_dispatch_unfinished_or_invalid_tools() {
        for (status, args) in [
            ("in_progress", r#"{"path":"ok"}"#),
            ("incomplete", r#"{"path":"ok"}"#),
            ("completed", "{\"path\":"),
            ("completed", "[]"),
            ("completed", "null"),
        ] {
            let item = json!({"id":"fc","call_id":"c","type":"function_call","name":"read",
                "status":status,"arguments":args});
            let response = json!({"status":"completed","output":[item]});
            assert!(responses_json_to_chat(&response, "fixture")["error"].is_object());
            assert!(responses_json_to_gemini(&response, "fixture")["error"].is_object());
            let [chat, gemini, _] = translate(&frames(&[
                json!({"type":"response.output_item.added","item":{
                    "id":"fc","call_id":"c","type":"function_call","name":"read"}}),
                json!({"type":"response.output_item.done","item":item}),
                json!({"type":"response.completed","response":response}),
            ]));
            assert!(
                chat.iter()
                    .all(|part| part["choices"][0]["delta"]["tool_calls"].is_null())
            );
            assert!(gemini.iter().all(|part| {
                part["candidates"][0]["content"]["parts"][0]["functionCall"].is_null()
            }));
            assert!(chat.last().unwrap()["error"].is_object());
            assert!(gemini.last().unwrap()["error"].is_object());
        }
        let [chat, gemini, _] = translate(&frames(&[
            json!({"type":"response.output_item.done","item":{
                "id":"fc","call_id":"c","type":"function_call","name":"read","arguments":"{}"}}),
            json!({"type":"response.completed","response":{"status":"incomplete"}}),
        ]));
        assert_eq!(joined(&chat, "/choices/0/finish_reason"), "length");
        assert_eq!(joined(&gemini, "/candidates/0/finishReason"), "MAX_TOKENS");
        assert_eq!(joined(&chat, "/choices/0/delta/tool_calls/0/id"), "");
        assert_eq!(
            joined(&gemini, "/candidates/0/content/parts/0/functionCall/id"),
            ""
        );
    }

    #[test]
    fn snapshots_complete_only_the_matching_item_and_part() {
        let item = json!({"type":"message","id":"m","content":[
            {"type":"output_text","text":"ABC"},{"type":"output_text","text":"42"},
            {"type":"refusal","refusal":"declined"}]});
        let [chat, gemini, anthropic] = translate(&frames(&[
            json!({"type":"response.reasoning_summary_text.delta","item_id":"r","delta":"42"}),
            json!({"type":"response.output_text.delta","item_id":"m","content_index":0,"delta":"A"}),
            json!({"type":"response.output_item.done","item":item}),
            json!({"type":"response.done","response":{"status":"completed","output":[
                {"type":"reasoning","id":"r","summary":[{"type":"summary_text","text":"42"}]},
                item,{"type":"message","id":"another","content":[{"type":"output_text","text":"ABC"}]}
            ]}}),
        ]));
        assert_eq!(joined(&chat, "/choices/0/delta/content"), "ABC42ABC");
        assert_eq!(joined(&chat, "/choices/0/delta/reasoning_content"), "42");
        assert_eq!(joined(&chat, "/choices/0/delta/refusal"), "declined");
        assert_eq!(
            joined(&gemini, "/candidates/0/content/parts/0/text"),
            "42ABC42declinedABC"
        );
        assert_eq!(joined(&anthropic, "/delta/text"), "ABC42declinedABC");
        assert_eq!(joined(&anthropic, "/delta/thinking"), "42");
        assert_eq!(joined(&chat, "/choices/0/finish_reason"), "stop");
        assert_eq!(joined(&gemini, "/candidates/0/finishReason"), "STOP");
        assert_eq!(joined(&anthropic, "/delta/stop_reason"), "end_turn");
    }

    #[test]
    fn duplicate_reasoning_and_summary_deltas_are_emitted_once() {
        let [chat, gemini, anthropic] = translate(&frames(&[
            json!({"type":"response.reasoning_text.delta","item_id":"r","content_index":0,"delta":"We need "}),
            json!({"type":"response.reasoning_summary_text.delta","item_id":"r","summary_index":0,"delta":"We need "}),
            json!({"type":"response.reasoning_text.delta","item_id":"r","content_index":0,"delta":"answer."}),
            json!({"type":"response.reasoning_summary_text.delta","item_id":"r","summary_index":0,"delta":"answer."}),
            json!({"type":"response.completed","response":{"status":"completed","output":[
                {"id":"r","type":"reasoning","summary":[{"type":"summary_text","text":"We need answer."}]}
            ]}}),
        ]));
        assert_eq!(joined(&chat, "/choices/0/delta/reasoning_content"), "We need answer.");
        assert_eq!(joined(&gemini, "/candidates/0/content/parts/0/text"), "We need answer.");
        assert_eq!(joined(&anthropic, "/delta/thinking"), "We need answer.");
        for chunks in [&chat, &gemini, &anthropic] {
            assert!(chunks.iter().all(|chunk| chunk["error"].is_null()), "{chunks:?}");
        }
    }

    #[test]
    fn done_only_truncation_signals_and_corruption_reach_all_dialects() {
        for terminal in [
            json!({"type":"response.incomplete","response":{"output":[]}}),
            json!({"type":"response.completed","response":{"status":"incomplete"}}),
            json!({"type":"response.done","response":{"status":"incomplete"}}),
        ] {
            let stream = frames(&[
                json!({"type":"response.output_text.done","output_index":0,"text":"答复"}),
                terminal,
            ]);
            let [chat, gemini, anthropic] = translate(stream.trim_end());
            assert_eq!(joined(&chat, "/choices/0/delta/content"), "答复");
            assert_eq!(
                joined(&gemini, "/candidates/0/content/parts/0/text"),
                "答复"
            );
            assert_eq!(joined(&anthropic, "/delta/text"), "答复");
            assert_eq!(joined(&chat, "/choices/0/finish_reason"), "length");
            assert_eq!(joined(&gemini, "/candidates/0/finishReason"), "MAX_TOKENS");
            assert_eq!(joined(&anthropic, "/delta/stop_reason"), "max_tokens");
        }
        for corruption in ["data: {\"type\":\n\n", ""] {
            let mut stream =
                frames(&[json!({"type":"response.output_text.delta","item_id":"m","delta":"A"})]);
            stream.push_str(corruption);
            stream.push_str(&frames(&[
                json!({"type":"response.output_text.done","item_id":"m","text":"BC"}),
                json!({"type":"response.completed","response":{"status":"completed"}}),
            ]));
            for chunks in translate(&stream) {
                assert!(chunks.last().unwrap()["error"].is_object(), "{chunks:?}");
            }
        }
    }
}
