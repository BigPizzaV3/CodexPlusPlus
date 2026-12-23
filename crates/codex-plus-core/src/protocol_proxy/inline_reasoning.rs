//! 将 DeepSeek / Gemini 等上游在助手文本起始处返回的成对思考段（`<think>` / `<thought>` / `<thinking>`）拆为独立输出项（#3870）。

use super::{THINK_CLOSE_TAG, THINK_OPEN_TAG};
use serde_json::{Value, json};

const TAG_PAIRS: &[(&str, &str)] = &[
    (THINK_OPEN_TAG, THINK_CLOSE_TAG),
    ("<thought>", "</thought>"),
    ("<thinking>", "</thinking>"),
];

// 只识别一条助手消息最前面的连续标签。普通正文、行内代码和围栏一经开始就不再探测。
// 有界保留一个尚未闭合的前缀；不对每个 token 从头搜索结束标签。
const PREFIX_LIMIT: usize = 4 * 1024 * 1024;
const MAX_BLOCKS: usize = 256;

#[derive(Debug, Default)]
pub(super) struct Prefix {
    pub(super) buffer: String,
    pub(super) blocks: Vec<String>,
    scan_from: usize,
    // 空标签可能是示例。在读到非空的真实思考之前不消费它。
    deferred_empty: usize,
    body_start: Option<usize>,
    active_tag: Option<usize>,
    pub(super) plain: bool,
    count: usize,
}

impl Prefix {
    pub(super) fn push(&mut self, delta: &str) {
        self.buffer.push_str(delta);
        if self.plain { return; }
        let mut start = self.deferred_empty;
        let mut consumed = 0;
        loop {
            if self.buffer.len() > PREFIX_LIMIT || self.count >= MAX_BLOCKS {
                self.plain = true;
                break;
            }
            if self.body_start.is_none() {
                let tail = &self.buffer[start..];
                let trimmed = tail.trim_start();
                if trimmed.is_empty() {
                    // 单独的空白不是思考块。避免异常输入导致反复扫描。
                    self.plain = tail.len() > 4096;
                    break;
                }
                let ws = &tail[..tail.len() - trimmed.len()];
                let indent = ws.rsplit(['\n', '\r']).next().unwrap_or("");
                if indent.starts_with("    ") || indent.contains('\t') {
                    self.plain = true;
                    break;
                }
                if let Some((tag_index, (open, _))) = TAG_PAIRS
                    .iter()
                    .enumerate()
                    .find(|(_, (open, _))| trimmed.starts_with(open))
                {
                    let from = start + ws.len() + open.len();
                    self.body_start = Some(from);
                    self.active_tag = Some(tag_index);
                    self.scan_from = from;
                } else {
                    self.plain = !TAG_PAIRS.iter().any(|(open, _)| open.starts_with(trimmed));
                    break;
                }
            }
            let from = self.body_start.unwrap();
            let (open, close) = TAG_PAIRS[self.active_tag.unwrap_or(0)];
            let Some(relative) = self.buffer[self.scan_from..].find(close) else {
                // 结束标签可能跨 chunk，保留匹配所需的最短尾巴并对齐 UTF-8。
                self.scan_from = self.buffer.len().saturating_sub(close.len() - 1).max(from);
                while !self.buffer.is_char_boundary(self.scan_from) { self.scan_from -= 1; }
                break;
            };
            let end = self.scan_from + relative;
            let text = self.buffer[from..end].trim();
            if text.contains(open) {
                self.plain = true;
                break;
            }
            start = end + close.len();
            if !text.is_empty() {
                self.blocks.push(text.to_string());
                self.count += 1;
                consumed = start;
            }
            self.body_start = None;
            self.active_tag = None;
            self.scan_from = 0;
        }
        self.deferred_empty = start - consumed;
        if consumed > 0 {
            self.buffer.drain(..consumed);
            self.body_start = self.body_start.map(|at| at - consumed);
            self.scan_from = self.scan_from.saturating_sub(consumed);
        }
    }

    pub(super) fn remainder(&self) -> &str {
        if self.count > 0 {
            self.buffer.trim_start_matches(['\r', '\n', '\t', ' '])
        } else {
            &self.buffer
        }
    }

    pub(super) fn unclosed(&self) -> bool {
        self.body_start.is_some() && !self.plain
    }
}

pub(super) fn starts_with_open_tag(text: &str) -> bool {
    let trimmed = text.trim_start();
    TAG_PAIRS.iter().any(|(open, _)| trimmed.starts_with(open))
}

pub(super) fn strip_open_tag(text: &str) -> &str {
    let trimmed = text.trim_start();
    for (open, _) in TAG_PAIRS {
        if let Some(rest) = trimmed.strip_prefix(open) {
            return rest;
        }
    }
    text
}

pub(super) fn split(text: &str) -> Option<(Vec<String>, String)> {
    if !starts_with_open_tag(text) { return None; }
    let mut prefix = Prefix::default();
    prefix.push(text);
    if prefix.blocks.is_empty() { return None; }
    let answer = prefix.remainder().to_string();
    Some((prefix.blocks, answer))
}

pub(crate) fn should_normalize_model(model: Option<&Value>) -> bool {
    model.and_then(Value::as_str).is_some_and(|name| {
        let lower = name.to_ascii_lowercase();
        lower.contains("deepseek") || lower.contains("gemini")
    })
}

fn is_text_part(part: &Value) -> bool {
    matches!(part["type"].as_str(), Some("output_text" | "text"))
}

fn assistant(item: &Value) -> bool {
    item["type"] == "message" && item["role"] == "assistant"
}

fn reasoning(id: &str, index: u64, ordinal: usize, text: &str) -> Value {
    let base: String = id.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '_').take(36).collect();
    json!({"id": format!("rs_{base}_{index}_{ordinal}"), "type":"reasoning","status":"completed",
        "reasoning_content":text, "summary":[{"type":"summary_text","text":text}]})
}

/// 只在消息起始的 output_text 中拆分，保留后面的附件、拒答及其他未知字段。
pub(super) fn split_message(item: &Value, index: u64) -> Option<Vec<Value>> {
    if !assistant(item) { return None; }
    let content = item.get("content")?.as_array()?;
    let id = item["id"].as_str().unwrap_or("inline");
    let mut output = Vec::new();
    let mut rest = Vec::new();
    let mut parts = content.iter();
    for part in &mut parts {
        if !is_text_part(part) {
            rest.push(part.clone());
            break;
        }
        let Some((blocks, answer)) = part["text"].as_str().and_then(split) else {
            if output.is_empty() { return None; }
            rest.push(part.clone());
            break;
        };
        for text in blocks {
            output.push(reasoning(id, index, output.len(), &text));
        }
        if !answer.is_empty() {
            let mut part = part.clone();
            part["text"] = json!(answer);
            // 前缀改变后原始 token 的 logprobs 包含思考正文，不能一并公开。
            part.as_object_mut()?.remove("logprobs");
            rest.push(part);
            break;
        }
    }
    if output.is_empty() { return None; }
    rest.extend(parts.cloned());
    if !rest.is_empty() {
        let mut message = item.clone();
        message["content"] = Value::Array(rest);
        output.push(message);
    }
    Some(output)
}

pub(crate) fn normalize(response: &mut Value) -> bool {
    let changed = rewrite_output(response);
    response.get_mut("response").is_some_and(rewrite_output) || changed
}

pub(crate) fn normalize_bytes(body: Vec<u8>) -> Vec<u8> {
    if (body.contains(&b'<') || body.contains(&b'\\'))
        && let Ok(mut response) = serde_json::from_slice::<Value>(&body)
        && normalize(&mut response)
        && let Ok(bytes) = serde_json::to_vec(&response)
    {
        return bytes;
    }
    body
}

fn rewrite_output(response: &mut Value) -> bool {
    let Some(output) = response.get_mut("output").and_then(Value::as_array_mut) else { return false };
    let mut changed = false;
    let mut normalized = Vec::with_capacity(output.len());
    for (index, item) in output.drain(..).enumerate() {
        if let Some(items) = split_message(&item,index as u64) {
            changed = true;
            normalized.extend(items);
        } else {
            normalized.push(item);
        }
    }
    *output = normalized;
    changed
}

/// 只暂存尚不能判定的助手前缀。确定是普通正文就原样释放，后续每个 token 立即转发。
#[derive(Default)]
struct Pending {
    index: u64,
    id: String,
    frames: Vec<(String, Value)>,
    bytes: usize,
    prefix: Prefix,
    leading: Vec<String>,
    published: usize,
    skipped_parts: u64,
}

impl Pending {
    // 一个 message 可以先包含若干纯推理 part，才开始正文。保留消息头，
    // 直到确定要不要发送它，不把后续 delta 挂到已经结束的 reasoning 上。
    fn take_reasoning_part(&mut self) -> bool {
        if self.prefix.blocks.is_empty() || !self.prefix.remainder().is_empty() {
            return false;
        }
        self.leading.append(&mut self.prefix.blocks);
        self.skipped_parts += 1;
        self.prefix = Prefix::default();
        self.frames.retain(|(_, frame)| frame["type"] == "response.output_item.added");
        true
    }
}

struct Change {
    extra: u64,
    pure: bool,
    skipped_parts: u64,
}

#[derive(Default)]
pub(super) struct Stream {
    pending: Option<Pending>,
    decided: Option<u64>,
    // 上游输出项 -> 对应的新增项数、原消息是否全部变成了推理。
    changes: std::collections::BTreeMap<u64, Change>,
    next_sequence: Option<u64>,
    renumber: bool,
}

impl Stream {
    fn shifted(&self, index: u64) -> u64 {
        self.changes.range(..=index).fold(index, |i, (_, change)| i.saturating_add(change.extra))
    }

    fn emit(&mut self, raw: &str, mut event: Value, out: &mut Vec<String>) {
        let mut changed = raw.is_empty();
        if let Some(sequence) = self.next_sequence
            && (raw.is_empty() || event.get("sequence_number").is_some())
        {
            if self.renumber && event["sequence_number"] != sequence {
                event["sequence_number"] = json!(sequence);
                changed = true;
            }
            self.next_sequence = Some(event["sequence_number"].as_u64().unwrap_or(sequence).saturating_add(1));
        }
        if !changed {
            out.push(raw.to_owned());
        } else {
            let kind = event["type"].as_str().unwrap_or_default().to_owned();
            let mut frame = String::new();
            super::push_sse(&mut frame, &kind, event);
            out.push(frame);
        }
    }

    fn emit_reasoning(&mut self, index: u64, item: Value, out: &mut Vec<String>) {
        let id = &item["id"];
        let text = &item["reasoning_content"];
        for event in [
            json!({"type":"response.output_item.added","output_index":index,
                "item":{"id":id,"type":"reasoning","status":"in_progress","reasoning_content":"","summary":[]}}),
            json!({"type":"response.reasoning_summary_part.added","item_id":id,"output_index":index,
                "summary_index":0,"part":{"type":"summary_text","text":""}}),
            json!({"type":"response.reasoning_summary_text.delta","item_id":id,"output_index":index,
                "summary_index":0,"delta":text}),
            json!({"type":"response.reasoning_summary_text.done","item_id":id,"output_index":index,
                "summary_index":0,"text":text}),
            json!({"type":"response.reasoning_summary_part.done","item_id":id,"output_index":index,
                "summary_index":0,"part":item["summary"][0]}),
            json!({"type":"response.output_item.done","output_index":index,"item":item}),
        ] {
            self.emit("", event, out);
        }
    }

    fn forward(&mut self, raw: &str, mut event: Value, out: &mut Vec<String>) {
        let mut changed = false;
        if let Some(index) = event["output_index"].as_u64() {
            if let Some(change) = self.changes.get(&index)
                && change.skipped_parts > 0
                && let Some(part) = event["content_index"].as_u64()
            {
                event["content_index"] = json!(part.saturating_sub(change.skipped_parts));
                changed = true;
            }
            let shifted = self.shifted(index);
            if shifted != index {
                event["output_index"] = json!(shifted);
                changed = true;
            }
        }
        self.emit(if changed { "" } else { raw }, event, out);
    }

    fn open_message(&mut self, index: u64, mut item: Value, out: &mut Vec<String>) {
        let Some(change) = self.changes.get_mut(&index) else { return };
        change.extra += 1;
        change.pure = false;
        item["content"] = json!([]);
        item["status"] = json!("in_progress");
        self.emit("", json!({"type":"response.output_item.added",
            "output_index":self.shifted(index), "item":item}), out);
    }

    // 每个完整块一闭合就发布，不等正文或整轮结束。尚未闭合的标签仍可能是示例。
    fn publish_complete_blocks(&mut self, out: &mut Vec<String>) {
        let Some(pending) = self.pending.as_mut() else { return };
        let count = pending.leading.len() + pending.prefix.blocks.len();
        if count <= pending.published { return; }
        let index = pending.index;
        let items: Vec<_> = pending.leading.iter().chain(&pending.prefix.blocks)
            .enumerate().skip(pending.published)
            .map(|(ordinal, text)| (ordinal, reasoning(&pending.id, index, ordinal, text)))
            .collect();
        pending.published = count;
        self.renumber = true;
        let base = self.shifted(index);
        for (ordinal, item) in items {
            self.emit_reasoning(base.saturating_add(ordinal as u64), item, out);
        }
    }

    fn decide(&mut self, out: &mut Vec<String>) {
        let Some(mut pending) = self.pending.take() else { return };
        let index = pending.index;
        self.decided = Some(self.decided.map_or(index, |last| last.max(index)));
        pending.leading.append(&mut pending.prefix.blocks);
        if pending.leading.is_empty() {
            for (raw, event) in pending.frames {
                self.forward(&raw, event, out);
            }
            return;
        }
        let base = self.shifted(index);
        self.renumber = true;
        for (ordinal, text) in pending.leading.iter().enumerate().skip(pending.published) {
            let item = reasoning(&pending.id, index, ordinal, text);
            self.emit_reasoning(base.saturating_add(ordinal as u64), item, out);
        }
        let answer = pending.prefix.remainder();
        let pure = answer.is_empty();
        self.changes.insert(index, Change {
            extra: pending.leading.len() as u64 - u64::from(pure),
            pure,
            skipped_parts: pending.skipped_parts,
        });
        if pure { return; }
        let mut emitted = false;
        for (raw, mut event) in pending.frames {
            if event["type"] == "response.output_text.delta" {
                if !emitted {
                    event["delta"] = json!(answer);
                    if let Some(map) = event.as_object_mut() { map.remove("logprobs"); }
                    self.forward("", event, out);
                    emitted = true;
                }
            } else {
                self.forward(&raw, event, out);
            }
        }
    }

    /// 终态和事件两路都从相同的原始文本拆分，确保 output_index、消息 ID 和内容一致。
    pub(super) fn handle(&mut self, raw: &str, kind: &str, data: &Value) -> Option<Vec<String>> {
        let mut out = Vec::new();
        if kind == "response.created" {
            // 连续响应可以重新从输出项 0 开始。上一轮拆出的索引和序号只在该轮有效。
            self.decide(&mut out);
            *self = Self::default();
        }
        if self.next_sequence.is_none() {
            self.next_sequence = data["sequence_number"].as_u64();
        }
        let index = data["output_index"].as_u64().unwrap_or(0);
        let assistant_start = kind == "response.output_item.added" && assistant(&data["item"]);
        if self.pending.as_ref().is_some_and(|p| p.index != index || assistant_start) {
            self.decide(&mut out);
        }
        let part = data["content_index"].as_u64().unwrap_or(0);
        if let Some(pending) = self.pending.as_mut()
            && part == pending.skipped_parts + 1
        {
            // 部分中转在开始下一段前省略 output_text.done 和 content_part.done。
            pending.take_reasoning_part();
        }
        let skipped = self.pending.as_ref().map(|p| p.skipped_parts)
            .or_else(|| self.changes.get(&index).map(|change| change.skipped_parts))
            .unwrap_or(0);
        let part_done = matches!(kind, "response.output_text.done" | "response.content_part.done");
        if part_done && part < skipped {
            // output_text.done 和 content_part.done 可能报告同一个已经折叠的 part。
            return Some(out);
        }
        let first = part == skipped;
        let part_start = kind == "response.content_part.added" && is_text_part(&data["part"]) && first;
        let delta = kind == "response.output_text.delta" && first
            && data["delta"].as_str().is_some_and(|text| !text.is_empty() || self.pending.is_some());
        let full = match kind {
            "response.output_text.done" if first => data["text"].as_str(),
            "response.content_part.done" if first && is_text_part(&data["part"]) => data["part"]["text"].as_str(),
            "response.output_item.done" if assistant(&data["item"]) => data["item"]["content"]
                .get(skipped as usize).filter(|p| is_text_part(p))
                .and_then(|p| p["text"].as_str()),
            _ => None,
        };
        if self.decided.is_none_or(|last| index > last)
            && (assistant_start || part_start || delta || full.is_some())
        {
            let pending = self.pending.get_or_insert_with(|| Pending { index, ..Pending::default() });
            if pending.id.is_empty() {
                pending.id = data["item"]["id"].as_str().or_else(|| data["item_id"].as_str())
                    .unwrap_or("inline").to_string();
            }
            if let Some(text) = full {
                // done 可能是唯一携带正文的事件，也可能是分片的权威完整副本。
                // 有的中转先发完整 delta，再用空 done 作分隔。已经发布的思考不能
                // 因这个占位符被忘掉，否则 decide 会原样重放包含标签的缓存帧。
                if !text.trim().is_empty() || pending.prefix.blocks.is_empty() {
                    pending.prefix = Prefix::default();
                    pending.prefix.push(text);
                }
                if part_done && pending.take_reasoning_part() {
                    self.publish_complete_blocks(&mut out);
                    return Some(out);
                }
            } else {
                if delta { pending.prefix.push(data["delta"].as_str().unwrap_or_default()); }
                pending.bytes += raw.len();
                let mut event = data.clone();
                if event.get("type").is_none() { event["type"] = json!(kind); }
                pending.frames.push((raw.to_owned(), event));
                if pending.bytes > PREFIX_LIMIT || pending.frames.len() > 32768 {
                    pending.prefix.plain = true;
                }
                if pending.prefix.plain {
                    self.decide(&mut out);
                } else if delta && !pending.prefix.blocks.is_empty() {
                    self.publish_complete_blocks(&mut out);
                }
                return Some(out);
            }
        }
        if self.pending.is_some() { self.decide(&mut out); }
        // 纯推理 part 之后也可能是拒答、附件等不可拆分的正文。
        if kind == "response.content_part.added"
            && self.changes.get(&index).is_some_and(|change| change.pure)
        {
            self.open_message(index, json!({
                "type":"message","role":"assistant","id":data["item_id"]
            }), &mut out);
        }
        let terminal = matches!(kind, "response.completed" | "response.failed" | "response.incomplete");
        if !terminal && out.is_empty() && !self.renumber && self.changes.is_empty() {
            self.next_sequence = data["sequence_number"].as_u64().map(|n| n.saturating_add(1));
            return None;
        }
        let mut event = data.clone();
        if event.is_object() && event.get("type").is_none() { event["type"] = json!(kind); }
        let mut changed = false;
        if let Some(change) = self.changes.get(&index)
            && (part_done || kind == "response.output_item.done")
        {
            let pure = change.pure;
            // 上游可能在同一消息中附带拒答、附件或后续正文。即使首段全是推理，
            // 也必须保留完整消息中的其他部分。
            if kind == "response.output_item.done"
                && let Some(mut items) = split_message(&event["item"], index)
            {
                let message = if items.last().is_some_and(assistant) { items.pop() } else { None };
                if pure {
                    // done 可能是第一条携带多个 part 的事件，须补齐还没发出的思考项。
                    let emitted = change.extra.saturating_add(1);
                    let extra = items.len().saturating_sub(emitted as usize);
                    let base = self.shifted(index).saturating_add(1);
                    for (offset, item) in items.into_iter().skip(emitted as usize).enumerate() {
                        self.emit_reasoning(base.saturating_add(offset as u64), item, &mut out);
                    }
                    if let Some(change) = self.changes.get_mut(&index) {
                        change.extra += extra as u64;
                    }
                }
                let Some(message) = message else { return Some(out) };
                if pure { self.open_message(index, message.clone(), &mut out); }
                event["item"] = message;
                changed = true;
            } else if pure {
                return Some(out);
            } else if let Some((_, answer)) = full.and_then(split) {
                let part = match kind {
                    "response.output_text.done" => &mut event,
                    "response.content_part.done" => &mut event["part"],
                    _ => &mut event["item"]["content"][0],
                };
                part["text"] = json!(answer);
                if let Some(map) = part.as_object_mut() { map.remove("logprobs"); }
                changed = true;
            }
        }
        if terminal && let Some(response) = event.get_mut("response")
        {
            changed |= rewrite_output(response);
        }
        if out.is_empty() && !changed && !self.renumber && self.changes.is_empty() {
            self.next_sequence = data["sequence_number"].as_u64().map(|n| n.saturating_add(1));
            return None;
        }
        self.forward(if changed { "" } else { raw }, event, &mut out);
        Some(out)
    }

    pub(super) fn flush(&mut self) -> Vec<String> {
        let mut out = Vec::new();
        self.decide(&mut out);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::super::{ResponsesSseTransformer, chat_completion_to_response, chat_sse_to_responses_sse};
    use serde_json::{Value, json};

    fn events(bytes: &[u8]) -> Vec<Value> {
        std::str::from_utf8(bytes).unwrap().lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .filter(|data| *data != "[DONE]")
            .map(|data| serde_json::from_str(data).unwrap())
            .collect()
    }

    fn message(id: &str, text: &str) -> Value {
        json!({"type":"message","role":"assistant","status":"completed","id":id,
            "content":[{"type":"output_text","text":text,"annotations":[]}]})
    }

    fn think(text: &str) -> String { format!("<think>{text}</think>") }

    fn stream(t: &mut ResponsesSseTransformer, frames: Vec<Value>) -> Vec<Value> {
        let mut out = vec![];
        for (seq, mut frame) in frames.into_iter().enumerate() {
            frame["sequence_number"] = json!(seq);
            let encoded = format!("event: {}\r\ndata: {frame}\r\n\r\n", frame["type"].as_str().unwrap());
            for part in encoded.as_bytes().chunks(1) { out.extend(t.push_bytes(part)); }
        }
        out.extend(t.flush_pending());
        events(&out)
    }

    fn native_message(index: usize, id: &str, pieces: &[&str]) -> Vec<Value> {
        let text = pieces.concat();
        let part = json!({"type":"output_text","text":text,"annotations":[]});
        let mut frames = vec![
            json!({"type":"response.output_item.added","output_index":index,
                "item":{"type":"message","id":id,"role":"assistant","content":[],"status":"in_progress"}}),
            json!({"type":"response.content_part.added","item_id":id,"output_index":index,
                "content_index":0,"part":{"type":"output_text","text":"","annotations":[]}}),
        ];
        for piece in pieces {
            frames.push(json!({"type":"response.output_text.delta","item_id":id,
                "output_index":index,"content_index":0,"delta":piece}));
        }
        frames.extend([
            json!({"type":"response.output_text.done","item_id":id,"output_index":index,"content_index":0,"text":text}),
            json!({"type":"response.content_part.done","item_id":id,"output_index":index,"content_index":0,"part":part}),
            json!({"type":"response.output_item.done","output_index":index,"item":message(id,&text)}),
        ]);
        frames
    }

    #[test]
    fn empty_done_snapshot_does_not_replay_published_thinking_as_plain_text() {
        let mut t = ResponsesSseTransformer::for_request(None);
        let marker = think("draft");
        let mut frames = native_message(0, "msg_a", &[&marker]);
        for frame in &mut frames {
            match frame["type"].as_str() {
                Some("response.output_text.done") => frame["text"] = json!(""),
                Some("response.content_part.done") => frame["part"]["text"] = json!(""),
                _ => {}
            }
        }
        let tool = json!({"type":"function_call","id":"fc_1","call_id":"call_1","name":"x","arguments":"{}"});
        frames.push(json!({"type":"response.output_item.done","output_index":1,"item":tool}));
        frames.push(json!({"type":"response.completed","response":{"output":[message("msg_a",&marker),tool]}}));
        let out = stream(&mut t, frames);
        assert!(!out.iter().any(|event| event["type"] == "response.output_text.delta"));
        let done: Vec<_> = out.iter().filter(|event| event["type"] == "response.output_item.done")
            .map(|event| event["item"].clone()).collect();
        assert_eq!(done.len(), 2);
        assert_eq!(done[0]["type"], "reasoning");
        assert_eq!(done[1], tool);
        assert_eq!(json!(done), out.last().unwrap()["response"]["output"]);
    }

    #[test]
    fn created_starts_new_output_indexes_and_sequence_numbers() {
        let mut t = ResponsesSseTransformer::for_request(None);
        for id in ["msg_first", "msg_next"] {
            let mut frames = vec![json!({"type":"response.created","response":{"id":id}})];
            frames.extend(native_message(0, id, &["<think>draft</think>", "reply"]));
            frames.push(json!({"type":"response.completed","response":{
                "output":[message(id,"<think>draft</think>reply")]
            }}));
            let out = stream(&mut t, frames);
            assert_eq!(out[0]["sequence_number"], 0);
            let deltas: Vec<_> = out.iter().filter(|event| event["type"] == "response.output_text.delta")
                .map(|event| (&event["output_index"], &event["delta"])).collect();
            assert_eq!(deltas, vec![(&json!(1), &json!("reply"))]);
            assert_eq!(out.last().unwrap()["response"]["output"][1]["id"], id);
        }
    }

    #[test]
    fn native_stream_splits_utf8_tags_around_tool_and_rewrites_terminal_items() {
        let mut t = ResponsesSseTransformer::for_request(Some(&json!({"model":"p/deepseek-v4.1-flash-1214"})));
        let first = ["<th", "ink>先查", "</th", "ink>"];
        let last = ["<think>核对</think>\n", "<t", "hink>整理</think>", "\n答案", "。"];
        let tool = json!({"type":"function_call","id":"fc_1","call_id":"call_1","name":"x",
            "arguments":"{\"literal\":\"<think>arg</think>\"}"});
        let mut frames = native_message(0,"msg_a",&first);
        frames.push(json!({"type":"response.output_item.added","output_index":1,"item":tool}));
        frames.push(json!({"type":"response.function_call_arguments.delta","item_id":"fc_1","output_index":1,"delta":"{}"}));
        frames.push(json!({"type":"response.output_item.done","output_index":1,"item":tool}));
        frames.extend(native_message(2,"msg_b",&last));
        frames.push(json!({"type":"response.completed","response":{"id":"resp_1","status":"completed",
            "usage":{"input_tokens":4,"output_tokens":9},"output":[message("msg_a",&first.concat()),tool,message("msg_b",&last.concat())]}}));
        let out = stream(&mut t, frames);
        let completed = &out.last().unwrap()["response"];
        assert_eq!(completed["usage"]["output_tokens"], 9);
        let items = completed["output"].as_array().unwrap();
        assert_eq!(items.iter().map(|v| v["type"].as_str().unwrap()).collect::<Vec<_>>(),
            ["reasoning","function_call","reasoning","reasoning","message"]);
        assert_eq!(items[1], tool);
        assert_eq!(items[4], message("msg_b","答案。"));
        assert_eq!(items[0]["summary"][0]["text"],"先查");
        assert_eq!(items[2]["summary"][0]["text"],"核对");
        assert_eq!(items[3]["summary"][0]["text"],"整理");
        for (i, item) in items.iter().enumerate() {
            let matching: Vec<_> = out.iter().filter(|v| v["type"] == "response.output_item.done" && v["output_index"] == i).collect();
            assert_eq!(matching.len(),1);
            assert_eq!(&matching[0]["item"],item);
            assert!(!items[..i].iter().any(|prev| prev["id"] == item["id"]));
        }
        assert!(out.windows(2).all(|p| p[0]["sequence_number"].as_u64() < p[1]["sequence_number"].as_u64()));
        let visible = out.iter().filter(|ev| ev["type"] == "response.output_text.delta")
            .filter_map(|ev| ev["delta"].as_str()).collect::<String>();
        assert_eq!(visible,"答案。");
        assert!(t.has_completed());
    }

    #[test]
    fn chat_sse_resumes_tag_detection_after_a_tool_without_reusing_item_ids() {
        let changes = [
            json!({"content":"<thi"}), json!({"content":"nk>甲</think>\n<think>乙</th"}),
            json!({"content":"ink>"}), json!({"tool_calls":[{"index":0,"id":"c","type":"function","function":{"name":"x","arguments":"{}"}}]}),
            json!({"content":"<think>丙</think>"}), json!({"content":"正文"}),
        ];
        let mut input = String::new();
        for delta in changes {
            let chunk = json!({"model":"deepseek-v4.1-flash","id":"chatcmpl_1","choices":[{"delta":delta}]});
            input.push_str(&format!("data: {chunk}\n\n"));
        }
        input.push_str("data: [DONE]\n\n");
        let converted = chat_sse_to_responses_sse(&input);
        let out = events(converted.as_bytes());
        let items = out.last().unwrap()["response"]["output"].as_array().unwrap();
        assert_eq!(items.iter().map(|v| v["type"].as_str().unwrap()).collect::<Vec<_>>(),
            ["reasoning","reasoning","function_call","reasoning","message"]);
        assert_eq!(items[4]["content"][0]["text"],"正文");
        assert!(!converted.contains("<think>"));
        assert_ne!(items[0]["id"],items[1]["id"]);
        assert_ne!(items[1]["id"],items[3]["id"]);
    }

    #[test]
    fn chat_json_keeps_explicit_reasoning_and_supports_multiple_prefixes_and_parts() {
        let message = json!({"role":"assistant","reasoning_content":"已有",
            "content":[{"type":"text","text":format!("{}{}",think("甲"),think("乙"))},{"type":"text","text":"答复"}]});
        let body = json!({"model":"deepseek-v4.1-flash","choices":[{"message":message,"finish_reason":"stop"}]});
        let result = chat_completion_to_response(body).unwrap();
        let items = result["output"].as_array().unwrap();
        assert_eq!(items.len(), 4);
        assert_eq!(items[0]["reasoning_content"],"已有");
        assert_eq!(items[1]["reasoning_content"],"甲");
        assert_eq!(items[2]["reasoning_content"],"乙");
        assert_eq!(items[3]["content"][0]["text"],"答复");
    }

    #[test]
    fn ordinary_messages_and_code_stay_verbatim_even_with_arbitrary_chunk_boundaries() {
        for text in [
            "用 <think>思考</think> 标记示例。",
            "\u{60}\u{60}\u{60}xml\n<think>保留</think>\n\u{60}\u{60}\u{60}",
            "    <think>缩进代码</think>", "\t<think>缩进代码</think>",
            "\u{60}<think>示例</think>\u{60}", "<think></think> 是一对标签", "函数\n<think>正文</think>",
            "<think>不完整", "<think>外层<think>内层</think></think>",
        ] {
            let mut t = ResponsesSseTransformer::for_request(Some(&json!({"model":"deepseek"})));
            let pieces: Vec<_> = text.char_indices().map(|(i,c)| &text[i..i+c.len_utf8()]).collect();
            let frames = native_message(0, "msg_answer", &pieces);
            let out = stream(&mut t, frames.clone());
            assert_eq!(out.len(), frames.len(), "{text}");
            for (seq,(mut input, actual)) in frames.into_iter().zip(out).enumerate() {
                input["sequence_number"] = json!(seq);
                assert_eq!(input,actual,"{text}");
            }
        }
    }

    #[test]
    fn native_json_handles_model_aliases_and_only_changes_assistant_output_once() {
        let mut user = message("msg_user", &think("user text"));
        user["role"] = json!("user");
        let mut original = json!({"output":[user,message("msg_1","<think>甲</think>\n<think>乙</think>正文")],
            "usage":{"total_tokens":23}});
        let mut wrapped = json!({"response":original});
        assert!(super::normalize(&mut original));
        assert!(super::normalize(&mut wrapped));
        assert_eq!(wrapped["response"], original);
        assert_eq!(original["output"][0], user);
        assert_eq!(original["output"][3], message("msg_1","正文"));
        assert_eq!(original["usage"]["total_tokens"],23);
        assert!(!super::normalize(&mut original));
    }

    #[test]
    fn native_does_not_delay_body_or_fabricate_terminal_on_error() {
        let mut t = ResponsesSseTransformer::for_request(Some(&json!({"model":"deepseek"})));
        for delta in ["<think>推理</think>答", "复"] {
            let event = json!({"type":"response.output_text.delta","item_id":"msg_1","output_index":0,"delta":delta});
            let bytes = t.push_bytes(format!("data: {event}\n\n").as_bytes());
            let out = events(&bytes);
            assert!(out.iter().any(|v| v["type"] == "response.output_text.delta" && (v["delta"] == "答" || v["delta"] == "复")));
            assert!(!String::from_utf8(bytes).unwrap().contains("<think>"));
        }
        let frames = stream(&mut t, vec![json!({"type":"response.failed","response":{"error":{"message":"disconnected"}}})]);
        assert_eq!(frames.last().unwrap()["type"],"response.failed");
        assert!(!t.has_completed());
        assert!(t.has_failed());
    }

    #[test]
    fn native_handles_done_only_messages_and_keeps_shifted_tool_indexes() {
        let mut t = ResponsesSseTransformer::for_request(None);
        let msg = message("msg_1","<think>one</think>\n<think>two</think>\nbody");
        let tool = json!({"type":"function_call","name":"run","id":"fc_2","call_id":"c_2","arguments":"{}"});
        let frames = stream(&mut t, vec![
            json!({"type":"response.created","response":{"model":"DeepSeek-V4.1-Flash"}}),
            json!({"type":"response.output_item.done","output_index":0,"item":msg}),
            json!({"type":"response.output_item.added","output_index":1,"item":tool}),
            json!({"type":"response.function_call_arguments.delta","output_index":1,"item_id":"fc_2","delta":"{}"}),
            json!({"type":"response.output_item.done","output_index":1,"item":tool}),
            json!({"type":"response.completed","response":{"output":[msg,tool]}}),
        ]);
        for v in frames.iter().filter(|v| v["item"]["id"] == "fc_2" || v["item_id"] == "fc_2") {
            assert_eq!(v["output_index"],3);
        }
        assert_eq!(frames.last().unwrap()["response"]["output"][2],message("msg_1","body"));
    }

    #[test]
    fn complete_tag_at_eof_is_emitted_before_done_but_is_not_a_completion() {
        let mut t = ResponsesSseTransformer::for_request(Some(&json!({"model":"deepseek"})));
        let frame = json!({"type":"response.output_text.delta","output_index":0,"item_id":"msg_1","delta":think("draft")});
        let bytes = t.push_bytes(format!("data: {frame}\n\ndata: [DONE]\n\n").as_bytes());
        let text = String::from_utf8(bytes).unwrap();
        assert!(text.ends_with("data: [DONE]\n\n"));
        assert!(text.contains("response.reasoning_summary_text.done"));
        assert!(t.flush_pending().is_empty());
        assert!(t.finish().is_some());
    }

    #[test]
    fn empty_marker_before_real_thinking_is_ignored_but_not_literal_examples() {
        let pieces = ["<thi", "nk> </thi", "nk>\n<", "think>草稿", "</think>", "答复"];
        let mut t = ResponsesSseTransformer::for_request(Some(&json!({"model":"deepseek"})));
        let frames = stream(&mut t, native_message(0, "msg_a", &pieces));
        let items: Vec<_> = frames.iter().filter(|e| e["type"] == "response.output_item.done")
            .map(|e| &e["item"]).collect();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["reasoning_content"], "草稿");
        assert_eq!(items[1], &message("msg_a", "答复"));
        assert_eq!(super::split("<think></think> 是一对标签"), None);
        assert_eq!(super::split(&pieces.concat()), Some((vec!["草稿".into()], "答复".into())));
    }

    fn multipart_message() -> Value {
        let mut item = message("msg_multi", &think("第一段"));
        item["phase"] = json!("commentary");
        item["content"].as_array_mut().unwrap().extend([
            json!({"type":"output_text","text":think("第二段"),"annotations":[]}),
            json!({"type":"output_text","text":format!("{}正文", think("第三段")),"annotations":[]}),
            json!({"type":"output_text","text":"<think>正文里的示例</think>","annotations":[]}),
        ]);
        item
    }

    #[test]
    fn pure_reasoning_parts_never_own_later_text_deltas_or_tool_indexes() {
        let item = multipart_message();
        let mut frames = Vec::new();
        for (part_index, part) in item["content"].as_array().unwrap().iter().enumerate() {
            let mut group = native_message(0, "msg_multi", &[part["text"].as_str().unwrap()]);
            group.pop();
            if part_index > 0 { group.remove(0); }
            for mut event in group {
                if event.get("content_index").is_some() { event["content_index"] = json!(part_index); }
                frames.push(event);
            }
        }
        let tool = json!({"type":"function_call","id":"fc_1","call_id":"call_1","name":"lookup","arguments":"{}"});
        frames.extend([
            json!({"type":"response.output_item.done","output_index":0,"item":item}),
            json!({"type":"response.output_item.added","output_index":1,"item":tool}),
            json!({"type":"response.output_item.done","output_index":1,"item":tool}),
            json!({"type":"response.completed","response":{"output":[item,tool]}}),
        ]);
        let mut t = ResponsesSseTransformer::for_request(Some(&json!({"model":"deepseek"})));
        let out = stream(&mut t, frames);
        let mut deltas = Vec::new();
        let mut opened = false;
        let mut done = Vec::new();
        for (seq, event) in out.iter().enumerate() {
            assert_eq!(event["sequence_number"], seq);
            if event["type"] == "response.output_item.added" && event["item"]["type"] == "message" {
                assert_eq!(event["output_index"], 3);
                opened = true;
            }
            if event.get("content_index").is_some() {
                assert!(opened, "正文不能挂在 reasoning 项上");
                assert_eq!(event["output_index"], 3);
                assert!(event["content_index"].as_u64().unwrap() < 2);
            }
            if event["type"] == "response.output_text.delta" {
                assert_eq!(event["content_index"], deltas.len());
                deltas.push(event["delta"].as_str().unwrap());
            }
            if event["type"] == "response.output_item.done" {
                assert_eq!(event["output_index"], done.len());
                done.push(&event["item"]);
            }
            if event["item"]["id"] == "fc_1" { assert_eq!(event["output_index"], 4); }
        }
        assert_eq!(deltas, ["正文", "<think>正文里的示例</think>"]);
        assert_eq!(done.len(), 5);
        assert_eq!(done[3]["phase"], "commentary");
        assert_eq!(out.last().unwrap()["response"]["output"], json!(done));
    }

    #[test]
    fn done_only_multiple_thinking_parts_match_the_final_response() {
        let item = multipart_message();
        let mut t = ResponsesSseTransformer::for_request(Some(&json!({"model":"deepseek"})));
        let out = stream(&mut t, vec![
            json!({"type":"response.output_item.done","output_index":0,"item":item}),
            json!({"type":"response.completed","response":{"output":[item]}}),
        ]);
        let done: Vec<_> = out.iter().filter(|e| e["type"] == "response.output_item.done")
            .map(|e| &e["item"]).collect();
        assert_eq!(done.len(), 4);
        assert_eq!(out.last().unwrap()["response"]["output"], json!(done));
    }

    #[test]
    fn refusal_after_pure_thinking_is_renumbered_and_visible() {
        let mut frames = native_message(0, "msg_a", &[&think("思考")]);
        let mut done = frames.pop().unwrap();
        let refusal = json!({"type":"refusal","refusal":"拒答"});
        done["item"]["content"].as_array_mut().unwrap().push(refusal.clone());
        frames.extend([
            json!({"type":"response.content_part.added","output_index":0,"item_id":"msg_a",
                "content_index":1,"part":{"type":"refusal","refusal":""}}),
            json!({"type":"response.refusal.delta","output_index":0,"item_id":"msg_a",
                "content_index":1,"delta":"拒答"}),
            json!({"type":"response.content_part.done","output_index":0,"item_id":"msg_a",
                "content_index":1,"part":refusal}),
            done,
        ]);
        let mut t = ResponsesSseTransformer::for_request(Some(&json!({"model":"deepseek"})));
        let out = stream(&mut t, frames);
        let parts: Vec<_> = out.iter().filter(|e| e.get("content_index").is_some()).collect();
        assert_eq!(parts.len(), 3);
        assert!(parts.iter().all(|e| e["output_index"] == 1 && e["content_index"] == 0));
        assert_eq!(out.last().unwrap()["item"]["content"], json!([refusal]));
    }

    #[test]
    fn completed_thinking_is_visible_before_the_next_delta_even_for_aliased_models() {
        let mut t = ResponsesSseTransformer::default();
        let push = |t: &mut ResponsesSseTransformer, delta: &str| {
            let event = json!({"type":"response.output_text.delta","item_id":"msg_1","output_index":0,"delta":delta});
            events(&t.push_bytes(format!("data: {event}\n\n").as_bytes()))
        };
        assert!(push(&mut t, "<think>第一段</thi").is_empty());
        for (i, delta) in ["nk>", "<think>第二段</think>"].iter().enumerate() {
            let out = push(&mut t, delta);
            assert_eq!(out.last().unwrap()["item"]["type"], "reasoning");
            assert_eq!(out.last().unwrap()["output_index"], i);
        }
        let out = push(&mut t, "答案");
        assert_eq!(out.len(), 1);
        assert_eq!(out[0]["delta"], "答案");
        assert_eq!(out[0]["output_index"], 2);
    }

    #[test]
    fn native_done_keeps_other_content_in_a_multimodal_message() {
        let mut msg = message("msg_a",&think("思考"));
        msg["content"].as_array_mut().unwrap().push(json!({"type":"refusal","refusal":"拒答"}));
        let mut t = ResponsesSseTransformer::for_request(Some(&json!({"model":"deepseek"})));
        let out = stream(&mut t, vec![
            json!({"type":"response.output_item.done","output_index":0,"item":msg}),
            json!({"type":"response.completed","response":{"output":[msg]}}),
        ]);
        let message_done = out.iter().find(|e| e["type"]=="response.output_item.done" && e["item"]["type"]=="message").unwrap();
        assert_eq!(message_done["item"],out.last().unwrap()["response"]["output"][1]);
        assert_eq!(message_done["item"]["content"][0]["refusal"], "拒答");
    }

    #[test]
    fn gemini_thought_and_thinking_tags_are_split_into_reasoning() {
        assert!(super::should_normalize_model(Some(&json!("gemini-3.8-flash"))));
        assert!(super::should_normalize_model(Some(&json!("google/gemini-3.8-flash-high"))));

        // `<thought>...</thought>` 跨 chunk 拆分，与正文彻底隔离。
        let mut t = ResponsesSseTransformer::for_request(Some(&json!({"model":"gemini-3.8-flash"})));
        let pieces = ["<tho", "ught>先梳理", "步骤</tho", "ught>\n最终答案"];
        let mut frames = native_message(0, "msg_g38", &pieces);
        frames.push(json!({"type":"response.completed","response":{
            "output":[message("msg_g38", &pieces.concat())]
        }}));
        let out = stream(&mut t, frames);
        let items = out.last().unwrap()["response"]["output"].as_array().unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["type"], "reasoning");
        assert_eq!(items[0]["reasoning_content"], "先梳理步骤");
        assert_eq!(items[1]["type"], "message");
        assert_eq!(items[1]["content"][0]["text"], "最终答案");

        // `<thinking>...</thinking>` 与不匹配闭合标签保护。
        assert_eq!(
            super::split("<thinking>深度分析</thinking>\n结论"),
            Some((vec!["深度分析".to_string()], "结论".to_string()))
        );
        assert_eq!(super::split("<thought>不会误用</think>闭合"), None);

        // Chat JSON / SSE 含数组 content 混排 thought: true 部件时分离到 reasoning。
        let chat_json = json!({
            "model": "gemini-3.8-flash",
            "choices": [{
                "finish_reason": "stop",
                "message": {
                    "role": "assistant",
                    "content": [
                        { "type": "text", "text": "隐藏推理", "thought": true },
                        { "type": "text", "text": "可见回答" }
                    ]
                }
            }]
        });
        let resp = chat_completion_to_response(chat_json).unwrap();
        let output = resp["output"].as_array().unwrap();
        assert_eq!(output.len(), 2);
        assert_eq!(output[0]["type"], "reasoning");
        assert_eq!(output[0]["reasoning_content"], "隐藏推理");
        assert_eq!(output[1]["type"], "message");
        assert_eq!(output[1]["content"][0]["text"], "可见回答");

        // Chat SSE 流式数组 content 混排与交错思考/正文。
        let sse = concat!(
            "data: {\"id\":\"c1\",\"model\":\"gemini-3.8-flash\",\"choices\":[{\"delta\":{\"content\":[{\"type\":\"text\",\"text\":\"思考1\",\"thought\":true},{\"type\":\"text\",\"text\":\"正文1\"}]}}]}\n\n",
            "data: {\"id\":\"c1\",\"model\":\"gemini-3.8-flash\",\"choices\":[{\"delta\":{\"reasoning_content\":\"思考2\"}}]}\n\n",
            "data: {\"id\":\"c1\",\"model\":\"gemini-3.8-flash\",\"choices\":[{\"delta\":{\"content\":\"正文2\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n"
        );
        let converted = chat_sse_to_responses_sse(sse);
        let out = events(converted.as_bytes());
        let final_output = out.last().unwrap()["response"]["output"].as_array().unwrap();
        assert_eq!(
            final_output.iter().map(|i| i["type"].as_str().unwrap()).collect::<Vec<_>>(),
            vec!["reasoning", "message", "reasoning", "message"]
        );
        assert_eq!(final_output[0]["reasoning_content"], "思考1");
        assert_eq!(final_output[1]["content"][0]["text"], "正文1");
        assert_eq!(final_output[2]["reasoning_content"], "思考2");
        assert_eq!(final_output[3]["content"][0]["text"], "正文2");
    }
}
