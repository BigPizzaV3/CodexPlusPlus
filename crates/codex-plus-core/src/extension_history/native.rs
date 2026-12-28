//! 原生协作与计时的只读投影。检查点只记关联所需的状态，不保留原始条目或工具结果。
use super::{INJECTED_PREFIXES, MAX_TEXT, content_text, output_text, truncate};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Arc;

type Emit<'a> = dyn FnMut(&str, Value) + 'a;

pub(super) fn field<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value[key].as_str().map(str::trim).filter(|s| !s.is_empty())
}

fn object(value: &Value) -> Option<Value> {
    let value = match value {
        Value::String(raw) => serde_json::from_str(raw).ok()?,
        Value::Object(_) if value["type"] == "text" => serde_json::from_str(value["text"].as_str()?).ok()?,
        Value::Object(_) => value.clone(),
        _ => return None,
    };
    value.is_object().then_some(value)
}

fn preview(text: &str) -> String {
    if INJECTED_PREFIXES
        .iter()
        .any(|prefix| text.trim_start().starts_with(prefix))
    {
        return String::new();
    }
    crate::config_doctor::redact_secrets(&truncate(text, 500))
}

pub(super) fn usage(value: &Value) -> Option<Value> {
    let mut counts = serde_json::Map::new();
    for key in [
        "input_tokens",
        "cached_input_tokens",
        "cache_write_input_tokens",
        "output_tokens",
        "reasoning_output_tokens",
        "total_tokens",
    ] {
        if let Some(n) = value[key].as_u64() {
            counts.insert(key.into(), n.into());
        }
    }
    (!counts.is_empty()).then_some(Value::Object(counts))
}

pub(super) fn terminal(turn: &str, payload: &Value) -> (&'static str, Value) {
    let mut data = json!({"turn": field(payload, "turn_id").unwrap_or(turn)});
    for (key, src) in [
        ("durationMs", "duration_ms"),
        ("firstTokenMs", "time_to_first_token_ms"),
        ("startedAt", "started_at"),
        ("completedAt", "completed_at"),
    ] {
        if let Some(n) = payload[src].as_u64() {
            data[key] = n.into();
        }
    }
    if payload["type"] == "turn_aborted" || !payload["error"].is_null() {
        // 不透传上游错误对象（可能含请求或响应正文）。
        data["reason"] = json!(field(payload, "reason").map(preview).unwrap_or_else(|| "error".into()));
        ("turn/aborted", data)
    } else {
        data["lastMessage"] = json!(truncate(
            payload["last_agent_message"].as_str().unwrap_or_default(),
            MAX_TEXT
        ));
        ("turn/complete", data)
    }
}

fn duration_ms(item: &Value) -> Option<u64> {
    if let Some(ms) = item["durationMs"].as_u64().or_else(|| item["duration_ms"].as_u64()) {
        return Some(ms);
    }
    // 裸 duration 没有单位，不能猜测；也不把两个时刻之差当作原生耗时。
    let duration = &item["duration"];
    let secs = duration["secs"].as_u64()?;
    let nanos = duration
        .get("nanos")
        .map_or(Some(0), Value::as_u64)
        .filter(|n| *n < 1_000_000_000)?;
    secs.checked_mul(1000)?.checked_add(nanos / 1_000_000)
}

fn status(value: &Value) -> Option<(&str, Option<&str>)> {
    for key in ["completed", "errored"] {
        if let Some(body) = value.get(key) {
            return Some((key, body.as_str()));
        }
    }
    match value.as_str()? {
        s @ ("pending_init" | "running" | "completed" | "errored" | "interrupted" | "shutdown" | "not_found") => {
            Some((s, None))
        }
        _ => None,
    }
}

#[derive(Clone)]
enum Call {
    Tool,
    Spawn(String),
    Send { target: String, text: String },
    Wait,
    Consumed,
}

#[derive(Default, Clone)]
struct Child {
    label: Option<String>,
    delegated: bool,
    terminal: Option<u64>,
}

#[derive(Default, Clone)]
pub(super) struct State {
    pub turn: String,
    parent: Option<String>,
    user_seen: bool,
    // 调用只在同一轮内关联。跨轮只留协作调用的 id（用来隐藏迟到结果），以及每名子代理的标签和终态指纹。
    calls: HashMap<String, Call>,
    sent: HashSet<(String, String)>,
    children: Arc<HashMap<String, Child>>,
}

impl State {
    fn child(&mut self, id: &str) -> &mut Child {
        Arc::make_mut(&mut self.children).entry(id.into()).or_default()
    }

    pub(super) fn metadata(&mut self, payload: &Value) {
        if !self.user_seen
            && let Some(source) = object(&payload["source"])
        {
            self.parent = field(&source["subagent"]["thread_spawn"], "parent_thread_id").map(str::to_owned);
        }
    }

    pub(super) fn first_user_source(&mut self, id: &str) -> Option<Value> {
        self.user_seen = true;
        let parent = self.parent.take().filter(|p| p != id)?;
        Some(json!({"kind":"agent-message", "senderSessionId":parent, "recipientSessionId":id}))
    }

    pub(super) fn start(&mut self, payload: &Value) -> Option<Value> {
        let id = field(payload, "turn_id").filter(|id| *id != self.turn)?;
        self.turn = id.to_owned();
        self.calls.retain(|_, call| !matches!(call, Call::Tool));
        self.calls.values_mut().for_each(|call| *call = Call::Consumed);
        self.sent.clear();
        let mut start = json!({"turn": id});
        for (key, src) in [("model", "model"), ("reasoningEffort", "effort")] {
            if let Some(text) = field(payload, src) {
                start[key] = json!(text);
            }
        }
        Some(start)
    }

    pub(super) fn call(&mut self, payload: &Value, input: &Value) -> Value {
        let call = field(payload, "call_id").unwrap_or_default();
        let name = field(payload, "name").unwrap_or_default();
        let tool = name.strip_prefix("multi_agent_v1__").unwrap_or(name);
        let pending = if matches!(tool, "spawn_agent" | "send_input") {
            let args = object(input).unwrap_or_default();
            let text = field(&args, "message")
                .or_else(|| field(&args, "prompt"))
                .map(preview)
                .unwrap_or_else(|| preview(&content_text(&args["items"])));
            if tool == "spawn_agent" {
                Call::Spawn(text)
            } else {
                let target = field(&args, "target")
                    .or_else(|| field(&args, "id"))
                    .unwrap_or_default();
                Call::Send {
                    target: target.into(),
                    text,
                }
            }
        } else if tool == "wait_agent" {
            Call::Wait
        } else {
            Call::Tool
        };
        let input = if matches!(pending, Call::Tool) {
            truncate(
                &input.as_str().map(str::to_owned).unwrap_or_else(|| input.to_string()),
                MAX_TEXT,
            )
        } else {
            // 协作消息只在确认结果后通过 agent/* 暴露，不复制指令、上下文等参数。
            "{}".into()
        };
        if !call.is_empty() {
            self.calls.insert(call.into(), pending);
        }
        json!({"turn":self.turn, "name":name, "callId":call, "input":input})
    }

    pub(super) fn result(&mut self, id: &str, payload: &Value, emit: &mut Emit<'_>) {
        let call = field(payload, "call_id").unwrap_or_default();
        let output = &payload["output"];
        let pending = match self.calls.get_mut(call) {
            // 没登记过的是 local_shell_call 或上一轮的普通工具，照常给出正文。
            Some(Call::Tool) | None => {
                let text = truncate(&output_text(output), MAX_TEXT);
                emit("tool/result", json!({"turn":self.turn,"callId":call,"output":text}));
                return;
            }
            Some(agent) => std::mem::replace(agent, Call::Consumed),
        };
        emit("tool/result", json!({"turn":self.turn,"callId":call,"output":""}));
        if matches!(pending, Call::Consumed) {
            return;
        }
        let blocks = output
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_else(|| std::slice::from_ref(output));
        for result in blocks.iter().filter_map(object).filter(|v| v["error"].is_null()) {
            match &pending {
                Call::Spawn(text) => {
                    if let Some(child) = field(&result, "agent_id") {
                        if let Some(label) = field(&result, "nickname") {
                            self.child(child).label = Some(truncate(label, 128));
                        }
                        self.send(id, child, call, "created", text, emit);
                        break;
                    }
                }
                Call::Send { target, text } if field(&result, "submission_id").is_some() => {
                    self.send(id, target, call, "queued", text, emit);
                    break;
                }
                Call::Wait => {
                    if let Some(states) = result["status"].as_object() {
                        for (child, state) in states {
                            self.report(id, child, call, state, emit);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn send(&mut self, id: &str, child: &str, call: &str, state: &str, text: &str, emit: &mut Emit<'_>) {
        if child.trim().is_empty() || child == id {
            return;
        }
        let mut data = json!({"turn":self.turn,"from":id,"to":child,"status":state,"text":text});
        if !call.is_empty() {
            data["callId"] = json!(call);
        }
        if let Some(label) = &self.child(child).label {
            data["label"] = json!(label);
        }
        if state == "queued" {
            if call.is_empty() || self.sent.insert((call.into(), child.into())) {
                self.child(child).terminal = None;
                emit("agent/message", data);
            }
        } else if !self.child(child).delegated {
            self.child(child).delegated = true;
            data["mode"] = json!("unknown");
            emit("agent/delegation", data);
        }
    }

    fn report(&mut self, id: &str, child: &str, call: &str, state: &Value, emit: &mut Emit<'_>) {
        let Some((name, body)) = status(state) else { return };
        if child.trim().is_empty() || child == id {
            return;
        }
        let agent = self.child(child);
        if matches!(name, "pending_init" | "running") {
            agent.terminal = None;
        } else {
            // wait、工具结果和系统通知可能重复报告同一次终态。
            let mut fingerprint = DefaultHasher::new();
            (name, body).hash(&mut fingerprint);
            let key = fingerprint.finish();
            if agent.terminal.replace(key) == Some(key) {
                return;
            }
        }
        let label = agent.label.as_deref().map(Value::from);
        let mut data = json!({"turn":self.turn,"from":child,"to":id,"status":name});
        if !call.is_empty() {
            data["callId"] = json!(call);
        }
        if let Some(label) = label {
            data["label"] = label;
        }
        if let Some(text) = body {
            data["text"] = json!(preview(text));
        }
        emit("agent/status", data);
    }

    pub(super) fn notification(&mut self, id: &str, payload: &Value, emit: &mut Emit<'_>) -> bool {
        let kinds = &payload["internal_chat_message_metadata_passthrough"]["content_item_kinds"];
        if !kinds
            .as_array()
            .is_some_and(|k| k.iter().any(|v| v == "multi_agent.subagent_notification"))
        {
            return false;
        }
        if let Some(text) = payload["content"][0]["text"].as_str()
            && let Some(body) = text
                .trim()
                .strip_prefix("<subagent_notification>")
                .and_then(|s| s.strip_suffix("</subagent_notification>"))
            && let Ok(note) = serde_json::from_str::<Value>(body)
            && let Some(child) = field(&note, "agent_path")
        {
            self.report(id, child, "", &note["status"], emit);
        }
        true
    }

    fn collaboration(&mut self, id: &str, item: &Value, call: &str, emit: &mut Emit<'_>) {
        if item["sender_thread_id"] != id || item["status"] != "completed" {
            return;
        }
        let tool = item["tool"].as_str().unwrap_or_default();
        for agent in item["receiver_agents"].as_array().into_iter().flatten() {
            if let (Some(child), Some(name)) = (field(agent, "thread_id"), field(agent, "agent_nickname")) {
                self.child(child).label = Some(truncate(name, 128));
            }
        }
        let states = &item["agents_states"];
        if matches!(tool, "wait" | "wait_agent") {
            if let Some(states) = states.as_object() {
                for (child, state) in states {
                    self.report(id, child, call, state, emit);
                }
            }
            return;
        }
        let text = preview(item["prompt"].as_str().unwrap_or_default());
        for child in item["receiver_thread_ids"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            let state = match tool {
                "spawn_agent" => status(&states[child]).map(|s| s.0).unwrap_or("unknown"),
                "send_input" => "queued",
                _ => return,
            };
            self.send(id, child, call, state, &text, emit);
            self.report(id, child, call, &states[child], emit);
        }
    }

    pub(super) fn item(&mut self, id: &str, payload: &Value, emit: &mut Emit<'_>) {
        let item = &payload["item"];
        let kind = item["type"].as_str().unwrap_or_default();
        let item_id = field(item, "id").unwrap_or_default();
        match kind {
            "CollabAgentToolCall" => self.collaboration(id, item, item_id, emit),
            "CommandExecution" | "McpToolCall" | "Extension" | "WebSearch" | "FileChange" | "ImageView" => {}
            _ => return,
        }
        let mut data = json!({"turn":field(payload, "turn_id").unwrap_or(&self.turn),"itemType":kind});
        if !item_id.is_empty() {
            data["itemId"] = json!(item_id);
        }
        if self.calls.contains_key(item_id) {
            data["callId"] = json!(item_id);
        }
        if let Some(ms) = duration_ms(item) {
            data["durationMs"] = ms.into();
        }
        if kind != "CollabAgentToolCall" {
            let mut tool = data.clone();
            for key in ["status", "server", "tool", "kind"] {
                if let Some(value) = field(item, key) {
                    tool[key] = json!(value);
                }
            }
            if let Some(code) = item["exit_code"].as_i64() {
                tool["exitCode"] = code.into();
            }
            emit("tool/item", tool);
        }
        if let (Some(start), Some(end)) = (payload["started_at_ms"].as_u64(), payload["completed_at_ms"].as_u64())
            && end >= start
        {
            data["startedAtMs"] = start.into();
            data["completedAtMs"] = end.into();
            emit("item/timing", data);
        }
    }
}
