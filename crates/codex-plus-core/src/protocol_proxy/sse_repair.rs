//! #3716 / #3625：有的中转把最后几条独立 JSON 只用一个换行连接。
//! 只修复能逐行验证且含明确终态的事件，不能靠 EOF、[DONE] 或部分 JSON 推断成功。
use super::{explicit_responses_terminal, next_sse_boundary, strip_sse_field};
use serde_json::Value;

/// 只有多个 data 行各自是独立完整事件、最后一条有终态证据时才拆。
// 规范允许在一个事件内用多行 data 拼成一份 JSON，这种输入应由原解析器处理。
pub(super) fn joined(block: &str, responses: bool) -> Option<Vec<&str>> {
    if block.len() >= super::RESPONSES_SSE_MAX_EVENT_BYTES
        || !block.split_once("data:")?.1.contains("\ndata:")
    {
        return None;
    }
    let raw = block.trim_end_matches(['\n','\r']);
    let mut frames = Vec::new();
    let mut start = 0;
    let mut offset = 0;
    let mut event_name = None;
    let mut terminal = false;
    let mut done = false;
    for line in raw.split_inclusive('\n') {
        offset += line.len();
        if done || frames.len() >= 64 { return None; }
        let line = line.trim_end_matches(['\r','\n']);
        if let Some(event) = strip_sse_field(line, "event") {
            if event_name.replace(event.trim()).is_some() { return None; }
            continue;
        }
        let data = strip_sse_field(line,"data")?.trim();
        if data == "[DONE]" {
            if !terminal || event_name.is_some() { return None; }
            done = true;
        } else {
            let value = serde_json::from_str::<Value>(data).ok()?;
            if responses {
                if terminal { return None; }
                let kind = value["type"].as_str()?;
                if !(kind.starts_with("response.") || kind == "error")
                    || event_name.take().is_some_and(|name| !matches!(name, "message" | "") && name != kind)
                {
                    return None;
                }
                terminal = explicit_responses_terminal(&value);
                if matches!(kind, "response.completed" | "response.done") && !terminal { return None; }
            } else {
                if event_name.take().is_some_and(|name| !matches!(name,"message" | "" | "error")) {
                    return None;
                }
                let usage_only = value["usage"].is_object()
                    && value.get("choices").is_none_or(|choices| choices.as_array().is_some_and(Vec::is_empty));
                if !usage_only {
                    if terminal { return None; }
                    if value["error"].is_object() {
                        terminal = true;
                    } else {
                        let choice = value["choices"].as_array()?.first()?;
                        terminal = choice["finish_reason"].as_str().is_some_and(|s| !s.trim().is_empty());
                        if !terminal && !choice["delta"].is_object() { return None; }
                    }
                }
            }
        }
        frames.push(raw[start..offset].trim_end_matches(['\r','\n']));
        start = offset;
    }
    // 单个事件 + [DONE] 由已有 split_joined_done 处理。
    (start == raw.len() && terminal && frames.len() >= 2 + usize::from(done)).then_some(frames)
}

/// 预读和整段缓冲也必须先分帧，否则会把完整响应误判成断流并再请求一次。
pub(super) fn next_boundary(buf: &mut Vec<u8>, start: usize, resume: &mut usize) -> Option<usize> {
    let end = next_sse_boundary(buf, start.max(std::mem::take(resume)))?;
    if let Ok(block) = std::str::from_utf8(&buf[start..end])
        && let Some(frames) = joined(block,true)
    {
        let mut normalized = frames.join("\n\n");
        normalized.push_str("\n\n");
        let first = start + frames[0].len() + 2;
        buf.splice(start..end,normalized.bytes());
        return Some(first);
    }
    Some(end)
}

/// 部分站只写 SSE event 字段。必须有同名状态印证，不能仅凭一个事件头补成功。
pub(super) fn terminal_name<'a>(block: &'a str, data: &Value) -> Option<&'a str> {
    if data.get("type").is_some() { return None; }
    let mut names = block.lines().filter_map(|line| strip_sse_field(line,"event")).map(str::trim);
    let name = names.next()?;
    if names.next().is_some() { return None; }
    let status = data.pointer("/response/status")?.as_str()?;
    match (name, status) {
        ("response.completed" | "response.done","completed")
            if data.pointer("/response/error").is_none_or(Value::is_null)
            && data.get("error").is_none_or(Value::is_null) => Some(name),
        ("response.failed","failed") | ("response.incomplete" | "response.done" | "response.completed","incomplete") => Some(name),
        _ => None,
    }
}
