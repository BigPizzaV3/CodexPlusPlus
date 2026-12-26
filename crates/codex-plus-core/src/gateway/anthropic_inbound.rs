//! Anthropic Messages 请求 → Responses 请求（网关的中间格式）。
//!
//! Claude Code 说 Anthropic Messages；网关把它转成 Responses 后交给现有代理链路，
//! 由那边再转成 Chat / Anthropic / 原生 Responses 发往上游。
//!
//! 思考块的签名：上游是 OpenAI 系时，Anthropic 的 `signature` 没有意义，
//! 网关把 reasoning 的 `encrypted_content` 编码进签名（`cpxgw1.` 前缀），下一轮
//! Claude Code 原样带回来时再解出来，推理上下文就能跨轮保留。

use base64::Engine;
use serde_json::{Map, Value, json};

/// 网关签发的思考块签名前缀。
pub const SIGNATURE_PREFIX: &str = "cpxgw1.";

/// Claude Code 在 system 里放的计费标记行，每次请求都变，会打散上游的 prompt cache。
const BILLING_HEADER_PREFIX: &str = "x-anthropic-billing-header:";

/// 把 reasoning 的不透明内容编码成思考块签名。
pub fn encode_signature(encrypted_content: Option<&str>) -> String {
    let payload = json!({ "e": encrypted_content.unwrap_or_default() });
    format!(
        "{SIGNATURE_PREFIX}{}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(payload.to_string())
    )
}

/// 解出网关签发的签名；不是网关签的（真 Anthropic 签名）返回 `None`。
pub fn decode_signature(signature: &str) -> Option<Option<String>> {
    let encoded = signature.strip_prefix(SIGNATURE_PREFIX)?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(encoded)
        .ok()?;
    let payload: Value = serde_json::from_slice(&bytes).ok()?;
    let encrypted = payload
        .get("e")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    Some(encrypted)
}

pub fn is_gateway_signature(signature: &str) -> bool {
    signature.starts_with(SIGNATURE_PREFIX)
}

/// 请求是否开启了思考（`thinking.type` 为 enabled / adaptive）。
pub fn thinking_enabled(request: &Value) -> bool {
    matches!(
        request.pointer("/thinking/type").and_then(Value::as_str),
        Some("enabled" | "adaptive")
    )
}

/// 推理强度：优先 `output_config.effort`，其次按 `thinking.budget_tokens` 估算。
///
/// `xhigh` / `max` 原样保留，发给哪家时再由 [`fit_reasoning_effort`] 套到那个模型实有的档位。
fn reasoning_effort(request: &Value) -> Option<&'static str> {
    if let Some(effort) = request
        .pointer("/output_config/effort")
        .and_then(Value::as_str)
    {
        return Some(match effort.trim() {
            "low" => "low",
            "medium" => "medium",
            "high" => "high",
            "xhigh" => "xhigh",
            "max" => "max",
            _ => "medium",
        });
    }
    if !thinking_enabled(request) {
        return None;
    }
    let budget = request
        .pointer("/thinking/budget_tokens")
        .and_then(Value::as_u64);
    Some(match budget {
        Some(budget) if budget < 4_096 => "low",
        Some(budget) if budget < 16_384 => "medium",
        Some(_) => "high",
        None => "medium",
    })
}

/// 把 Claude 系客户端的档位套到上游模型实有的档位：取排序上最近的一档，平局取高的。
///
/// Claude Desktop / Claude Code 只发 low…max 五档，而 GPT 系常见 `minimal`、到 `xhigh` 为止；
/// 原样透传会被上游拒绝。`none` 只在请求本身就是它时才选（不替用户关掉思考），
/// `ultra` 不是 API 档位（Codex 的 Ultra 按 max 发）。
///
/// 没有档位资料时沿用旧做法：`xhigh` / `max` 归到 `high`（大多数上游都认）；认不出的档位原样。
pub fn fit_reasoning_effort(wanted: &str, levels: &[String]) -> String {
    const ORDER: [&str; 7] = ["none", "minimal", "low", "medium", "high", "xhigh", "max"];
    let rank = |level: &str| ORDER.iter().position(|known| *known == level);
    let wanted = if matches!(wanted, "ultra" | "persistent") {
        "max"
    } else {
        wanted
    };
    let Some(at) = rank(wanted) else {
        return wanted.to_string();
    };
    if levels.is_empty() {
        return match wanted {
            "xhigh" | "max" => "high".to_string(),
            other => other.to_string(),
        };
    }
    if levels.iter().any(|level| level == wanted) {
        return wanted.to_string();
    }
    levels
        .iter()
        .filter(|level| level.as_str() != "none")
        .filter_map(|level| rank(level).map(|position| (position as i64, level)))
        .min_by_key(|(position, _)| ((position - at as i64).abs(), -position))
        .map(|(_, level)| level.clone())
        .unwrap_or_else(|| wanted.to_string())
}

fn system_text(system: &Value) -> String {
    match system {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|block| block.get("text").and_then(Value::as_str))
            .filter(|text| !text.trim_start().starts_with(BILLING_HEADER_PREFIX))
            .collect::<Vec<_>>()
            .join("\n\n"),
        _ => String::new(),
    }
}

fn image_url(source: &Value) -> Option<String> {
    match source.get("type").and_then(Value::as_str) {
        Some("base64") => {
            let media = source
                .get("media_type")
                .and_then(Value::as_str)
                .unwrap_or("image/png");
            let data = source.get("data").and_then(Value::as_str)?;
            Some(format!("data:{media};base64,{data}"))
        }
        Some("url") => source
            .get("url")
            .and_then(Value::as_str)
            .map(str::to_string),
        _ => None,
    }
}

/// user 侧的普通内容块 → Responses 的 input 内容部件。
fn user_part(block: &Value) -> Option<Value> {
    match block.get("type").and_then(Value::as_str) {
        Some("text") => Some(json!({
            "type": "input_text",
            "text": block.get("text").and_then(Value::as_str).unwrap_or_default()
        })),
        Some("image") => {
            let source = block.get("source")?;
            if source["type"] == "file" {
                let file_id = source["file_id"]
                    .as_str()
                    .filter(|id| !id.trim().is_empty())?;
                return Some(json!({ "type": "input_image", "file_id": file_id }));
            }
            let url = image_url(source).filter(|url| !url.trim().is_empty())?;
            Some(json!({ "type": "input_image", "image_url": url }))
        }
        Some("document") => {
            let source = block.get("source")?;
            match source.get("type").and_then(Value::as_str) {
                Some("base64") => {
                    let media = source
                        .get("media_type")
                        .and_then(Value::as_str)
                        .unwrap_or("application/pdf");
                    let data = source.get("data").and_then(Value::as_str)?;
                    Some(json!({
                        "type": "input_file",
                        "filename": block.get("title").and_then(Value::as_str).unwrap_or("document.pdf"),
                        "file_data": format!("data:{media};base64,{data}")
                    }))
                }
                Some("text") => Some(json!({
                    "type": "input_text",
                    "text": source.get("data")?.as_str()?
                })),
                Some("url") => Some(json!({
                    "type": "input_file",
                    "file_url": source.get("url")?.as_str().filter(|url| !url.trim().is_empty())?
                })),
                Some("file") => Some(json!({
                    "type": "input_file",
                    "file_id": source["file_id"].as_str().filter(|id| !id.trim().is_empty())?
                })),
                Some("content") => Some(json!({
                    "type": "input_text",
                    "text": source.get("content")?.as_str()?
                })),
                _ => None,
            }
        }
        _ => None,
    }
}

/// Responses 没有内嵌内容文档，按原顺序展开文字和图片，交给实际候选的图片策略处理。
fn append_user_parts(block: &Value, parts: &mut Vec<Value>) -> anyhow::Result<()> {
    if block["type"] == "document"
        && block["source"]["type"] == "content"
        && let Some(content) = block["source"]["content"].as_array()
    {
        for child in content {
            if !matches!(child["type"].as_str(), Some("text" | "image" | "document")) {
                anyhow::bail!("无法转换 Anthropic 文档中的内容");
            }
            append_user_parts(child, parts)?;
        }
    } else if let Some(part) = user_part(block) {
        parts.push(part);
    } else if matches!(block["type"].as_str(), Some("document" | "image")) {
        anyhow::bail!("无法转换 Anthropic 文档或图片，请检查 source 类型及内容");
    }
    Ok(())
}

/// tool_result 的内容 → function_call_output 的 output（纯文本时给字符串，带图时给部件数组）。
fn tool_result_output(block: &Value) -> anyhow::Result<Value> {
    let is_error = block.get("is_error").and_then(Value::as_bool) == Some(true);
    let prefix = |text: String| {
        if is_error && !text.trim_start().to_ascii_lowercase().starts_with("error") {
            format!("Error: {text}")
        } else {
            text
        }
    };
    Ok(match block.get("content") {
        Some(Value::String(text)) => Value::String(prefix(text.clone())),
        Some(Value::Array(parts)) => {
            let mut converted = Vec::new();
            for part in parts {
                append_user_parts(part, &mut converted)?;
            }
            if converted
                .iter()
                .all(|part| part.get("type").and_then(Value::as_str) == Some("input_text"))
            {
                let text = converted
                    .iter()
                    .filter_map(|part| part.get("text").and_then(Value::as_str))
                    .collect::<Vec<_>>()
                    .join("\n");
                Value::String(prefix(text))
            } else {
                if is_error {
                    if let Some(Value::String(text)) =
                        converted.first_mut().and_then(|part| part.get_mut("text"))
                    {
                        *text = prefix(std::mem::take(text));
                    } else {
                        converted.insert(0, json!({"type":"input_text","text":"Error:"}));
                    }
                }
                Value::Array(converted)
            }
        }
        _ => Value::String(prefix(String::new())),
    })
}

fn convert_user_message(content: &Value, input: &mut Vec<Value>) -> anyhow::Result<()> {
    let blocks = match content {
        Value::String(text) => {
            input.push(json!({
                "type": "message",
                "role": "user",
                "content": [{ "type": "input_text", "text": text }]
            }));
            return Ok(());
        }
        Value::Array(blocks) => blocks,
        _ => return Ok(()),
    };
    // tool_result 是对上一轮工具调用的回答，必须紧跟在调用之后，排在本轮其它内容前面。
    let mut parts = Vec::new();
    for block in blocks {
        if block.get("type").and_then(Value::as_str) == Some("tool_result") {
            input.push(json!({
                "type": "function_call_output",
                "call_id": block.get("tool_use_id").and_then(Value::as_str).unwrap_or_default(),
                "output": tool_result_output(block)?
            }));
        } else {
            append_user_parts(block, &mut parts)?;
        }
    }
    if !parts.is_empty() {
        input.push(json!({ "type": "message", "role": "user", "content": parts }));
    }
    Ok(())
}

fn flush_assistant_text(parts: &mut Vec<Value>, input: &mut Vec<Value>) {
    if parts.is_empty() {
        return;
    }
    input.push(json!({
        "type": "message",
        "role": "assistant",
        "content": std::mem::take(parts)
    }));
}

fn convert_assistant_message(content: &Value, input: &mut Vec<Value>) {
    let blocks = match content {
        Value::String(text) => {
            input.push(json!({
                "type": "message",
                "role": "assistant",
                "content": [{ "type": "output_text", "text": text }]
            }));
            return;
        }
        Value::Array(blocks) => blocks,
        _ => return,
    };
    let mut parts = Vec::new();
    for block in blocks {
        match block.get("type").and_then(Value::as_str) {
            Some("text") => {
                let text = block
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if !text.is_empty() {
                    parts.push(json!({ "type": "output_text", "text": text }));
                }
            }
            Some("thinking") => {
                flush_assistant_text(&mut parts, input);
                let thinking = block
                    .get("thinking")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let signature = block
                    .get("signature")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let encrypted = decode_signature(signature).flatten();
                if thinking.trim().is_empty() && encrypted.is_none() {
                    continue;
                }
                let mut item = json!({
                    "type": "reasoning",
                    "summary": if thinking.is_empty() {
                        json!([])
                    } else {
                        json!([{ "type": "summary_text", "text": thinking }])
                    }
                });
                if let Some(encrypted) = encrypted {
                    item["encrypted_content"] = json!(encrypted);
                }
                input.push(item);
            }
            Some("tool_use") => {
                flush_assistant_text(&mut parts, input);
                let arguments = block
                    .get("input")
                    .filter(|value| !value.is_null())
                    .map(Value::to_string)
                    .unwrap_or_else(|| "{}".to_string());
                input.push(json!({
                    "type": "function_call",
                    "call_id": block.get("id").and_then(Value::as_str).unwrap_or_default(),
                    "name": block.get("name").and_then(Value::as_str).unwrap_or_default(),
                    "arguments": arguments
                }));
            }
            // redacted_thinking、服务端工具结果等没有对应物，丢弃。
            _ => {}
        }
    }
    flush_assistant_text(&mut parts, input);
}

fn convert_tools(tools: &[Value]) -> Vec<Value> {
    tools
        .iter()
        .filter_map(|tool| {
            let kind = tool.get("type").and_then(Value::as_str).unwrap_or("custom");
            if kind.starts_with("web_search") {
                // 服务端搜索：映射成 Responses 原生 web_search；Chat 上游会在代理里被剔除。
                return Some(json!({ "type": "web_search" }));
            }
            let name = tool
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())?;
            if kind != "custom" && tool.get("input_schema").is_none() {
                // 其它 Anthropic 服务端工具（bash_*/text_editor_* 等）没有 schema，上游无法执行。
                return None;
            }
            let mut converted = json!({
                "type": "function",
                "name": name,
                "parameters": tool
                    .get("input_schema")
                    .filter(|value| !value.is_null())
                    .cloned()
                    .unwrap_or_else(|| json!({ "type": "object", "properties": {} })),
                "strict": false
            });
            if let Some(description) = tool.get("description").and_then(Value::as_str) {
                converted["description"] = json!(description);
            }
            Some(converted)
        })
        .collect()
}

fn convert_tool_choice(choice: &Value, declarations: &[Value]) -> Option<Value> {
    match choice.get("type").and_then(Value::as_str)? {
        "auto" => Some(json!("auto")),
        "any" => Some(json!("required")),
        "none" => Some(json!("none")),
        "tool" => {
            let name = choice
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if declarations.iter().any(|tool| {
                tool["type"]
                    .as_str()
                    .is_some_and(|kind| kind.starts_with("web_search"))
                    && tool["name"].as_str().unwrap_or("web_search") == name
            }) {
                Some(json!({"type":"web_search"}))
            } else {
                Some(json!({"type":"function", "name":name}))
            }
        }
        _ => None,
    }
}

/// Anthropic Messages 请求体 → Responses 请求体。
pub fn anthropic_to_responses(request: &Value) -> anyhow::Result<Value> {
    let object = request
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("请求体不是 JSON 对象"))?;
    let mut body = Map::new();
    body.insert(
        "model".to_string(),
        object.get("model").cloned().unwrap_or(json!("")),
    );
    if let Some(system) = object.get("system") {
        let text = system_text(system);
        if !text.trim().is_empty() {
            body.insert("instructions".to_string(), json!(text));
        }
    }
    let mut input = Vec::new();
    for message in object
        .get("messages")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
    {
        let content = message.get("content").unwrap_or(&Value::Null);
        match message.get("role").and_then(Value::as_str) {
            Some("assistant") => convert_assistant_message(content, &mut input),
            _ => convert_user_message(content, &mut input)?,
        }
    }
    body.insert("input".to_string(), Value::Array(input));

    if request["tool_choice"]["type"] == "none" {
        body.insert("tool_choice".to_string(), json!("none"));
    } else if let Some(declarations) = object.get("tools").and_then(Value::as_array) {
        let tools = convert_tools(declarations);
        if !tools.is_empty() {
            body.insert("tools".to_string(), Value::Array(tools));
            if let Some(choice) = object.get("tool_choice").and_then(|choice| convert_tool_choice(choice, declarations)) {
                body.insert("tool_choice".to_string(), choice);
            }
            if object
                .get("tool_choice")
                .and_then(|choice| choice.get("disable_parallel_tool_use"))
                .and_then(Value::as_bool)
                == Some(true)
            {
                body.insert("parallel_tool_calls".to_string(), json!(false));
            }
        }
    }
    if let Some(max_tokens) = object.get("max_tokens").and_then(Value::as_u64) {
        body.insert(
            "max_output_tokens".to_string(),
            json!(super::responses_max_output_tokens(max_tokens)),
        );
    }
    let effort = reasoning_effort(request);
    if let Some(effort) = effort {
        body.insert(
            "reasoning".to_string(),
            json!({ "effort": effort, "summary": "auto" }),
        );
        body.insert(
            "include".to_string(),
            json!(["reasoning.encrypted_content"]),
        );
    } else {
        // 推理模型会拒绝 temperature/top_p；只在没开思考时透传。
        for key in ["temperature", "top_p"] {
            if let Some(value) = object.get(key) {
                body.insert(key.to_string(), value.clone());
            }
        }
    }
    body.insert("store".to_string(), json!(false));
    body.insert(
        "stream".to_string(),
        json!(
            object
                .get("stream")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        ),
    );
    Ok(Value::Object(body))
}

/// 发往 Responses 上游前：没有不透明推理内容的 reasoning 项会被原生上游拒绝（缺 id），去掉它。
/// Chat 上游需要保留摘要文本（DeepSeek 等要回传 reasoning_content）。
pub fn strip_unreplayable_reasoning(body: &mut Value) {
    if let Some(items) = body.get_mut("input").and_then(Value::as_array_mut) {
        items.retain(|item| {
            item.get("type").and_then(Value::as_str) != Some("reasoning")
                || item
                    .get("encrypted_content")
                    .and_then(Value::as_str)
                    .is_some_and(|value| !value.trim().is_empty())
        });
    }
}

/// 原样转发给 Anthropic 上游前：去掉网关签发的思考块（真 Anthropic 不认这个签名）。
///
/// 最后一条 assistant 消息里的思考块被去掉时，Anthropic 会要求工具调用前必须有思考块，
/// 这时把本轮的 `thinking` 参数一并关掉。
pub fn sanitize_for_native_anthropic(request: &mut Value) {
    let Some(messages) = request.get_mut("messages").and_then(Value::as_array_mut) else {
        return;
    };
    let last_assistant = messages
        .iter()
        .rposition(|message| message.get("role").and_then(Value::as_str) == Some("assistant"));
    let mut stripped_in_last = false;
    for (index, message) in messages.iter_mut().enumerate() {
        let Some(blocks) = message.get_mut("content").and_then(Value::as_array_mut) else {
            continue;
        };
        let before = blocks.len();
        blocks.retain(|block| {
            block.get("type").and_then(Value::as_str) != Some("thinking")
                || !block
                    .get("signature")
                    .and_then(Value::as_str)
                    .is_some_and(is_gateway_signature)
        });
        if blocks.len() != before && Some(index) == last_assistant {
            stripped_in_last = true;
        }
    }
    if stripped_in_last && let Some(object) = request.as_object_mut() {
        object.remove("thinking");
    }
}

/// count_tokens 的本地估算（上游不是 Anthropic 时用）。
pub fn estimate_input_tokens(request: &Value) -> u64 {
    let mut chars = 0_usize;
    if let Some(system) = request.get("system") {
        chars += system_text(system).chars().count();
    }
    for key in ["messages", "tools"] {
        if let Some(value) = request.get(key) {
            chars += value.to_string().chars().count();
        }
    }
    crate::protocol_proxy::estimated_tokens_from_chars(chars)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_blocks_join_and_drop_billing_header() {
        let request = json!({
            "model": "claude-sonnet-5",
            "system": [
                { "type": "text", "text": "x-anthropic-billing-header: cc_version=2.1; cch=abc;" },
                { "type": "text", "text": "You are Claude Code." },
                { "type": "text", "text": "Be concise.", "cache_control": { "type": "ephemeral" } }
            ],
            "messages": [{ "role": "user", "content": "hi" }]
        });
        let body = anthropic_to_responses(&request).unwrap();
        assert_eq!(body["instructions"], "You are Claude Code.\n\nBe concise.");
        assert_eq!(body["input"][0]["content"][0]["text"], "hi");
        assert_eq!(body["store"], false);
    }

    #[test]
    fn tool_round_trip_keeps_order_and_pairing() {
        let request = json!({
            "model": "m",
            "max_tokens": 32000,
            "messages": [
                { "role": "user", "content": [{ "type": "text", "text": "列一下目录" }] },
                { "role": "assistant", "content": [
                    { "type": "text", "text": "好的" },
                    { "type": "tool_use", "id": "toolu_1", "name": "Bash", "input": { "command": "ls" } }
                ]},
                { "role": "user", "content": [
                    { "type": "tool_result", "tool_use_id": "toolu_1", "content": [{ "type": "text", "text": "a.txt" }] },
                    { "type": "text", "text": "继续" }
                ]}
            ],
            "tools": [{ "name": "Bash", "description": "run", "input_schema": { "type": "object", "properties": { "command": { "type": "string" } } } }],
            "tool_choice": { "type": "auto", "disable_parallel_tool_use": true }
        });
        let body = anthropic_to_responses(&request).unwrap();
        let input = body["input"].as_array().unwrap();
        let kinds = input
            .iter()
            .map(|item| {
                format!(
                    "{}:{}",
                    item["type"].as_str().unwrap(),
                    item.get("role").and_then(Value::as_str).unwrap_or("")
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            kinds,
            vec![
                "message:user",
                "message:assistant",
                "function_call:",
                "function_call_output:",
                "message:user"
            ]
        );
        assert_eq!(input[2]["call_id"], "toolu_1");
        assert_eq!(input[2]["arguments"], "{\"command\":\"ls\"}");
        assert_eq!(input[3]["output"], "a.txt");
        assert_eq!(body["tools"][0]["name"], "Bash");
        assert_eq!(body["tools"][0]["strict"], false);
        assert_eq!(body["tool_choice"], "auto");
        assert_eq!(body["parallel_tool_calls"], false);
        assert_eq!(body["max_output_tokens"], 32000);
    }

    #[test]
    fn probe_max_tokens_one_is_raised_to_responses_minimum() {
        // Claude Code 切换模型时的探活请求带 max_tokens: 1，Copilot 等 /responses 上游要求 >= 16
        let body = anthropic_to_responses(&json!({
            "model": "copilot/gpt",
            "max_tokens": 1,
            "messages": [{"role": "user", "content": "ping"}]
        }))
        .unwrap();
        assert_eq!(body["max_output_tokens"], 16);
    }

    #[test]
    fn tool_choice_variants() {
        for (choice, expected) in [
            (json!({ "type": "any" }), json!("required")),
            (json!({ "type": "none" }), json!("none")),
            (
                json!({ "type": "tool", "name": "Read" }),
                json!({ "type": "function", "name": "Read" }),
            ),
        ] {
            let request = json!({
                "model": "m",
                "messages": [],
                "tools": [{ "name": "Read", "input_schema": { "type": "object" } }],
                "tool_choice": choice
            });
            let converted = anthropic_to_responses(&request).unwrap();
            assert_eq!(converted["tool_choice"], expected);
            if expected == "none" {
                assert!(converted.get("tools").is_none());
            }
        }
    }

    #[test]
    fn document_urls_and_inline_text_survive_user_and_tool_content() {
        let docs = json!([
            {"type":"document","source":{"type":"url","url":"https://example.test/report.pdf"}},
            {"type":"document","source":{"type":"content","content":"inline"}},
            {"type":"text","text":"read both"}
        ]);
        let request = json!({"messages":[{"role":"user","content":docs},
            {"role":"user","content":[{"type":"tool_result","tool_use_id":"t","content":docs}]}]});
        let body = anthropic_to_responses(&request).unwrap();
        let parts = &body["input"][0]["content"];
        assert_eq!(
            parts[0],
            json!({"type":"input_file","file_url":"https://example.test/report.pdf"})
        );
        assert_eq!(parts[1], json!({"type":"input_text","text":"inline"}));
        assert_eq!(parts[2]["text"], "read both");
        assert_eq!(body["input"][1]["output"], *parts);
        let invalid = json!({"messages":[{"role":"user","content":[
            {"type":"document","source":{"type":"url"}}
        ]}]});
        assert!(anthropic_to_responses(&invalid).is_err());
        let unknown = json!({"messages":[{"role":"user","content":[
            {"type":"document","source":{"type":"content","content":[{"type":"unknown"}]}}
        ]}]});
        assert!(anthropic_to_responses(&unknown).is_err());
    }

    #[test]
    fn error_tool_results_and_images() {
        let request = json!({
            "model": "m",
            "messages": [{ "role": "user", "content": [
                { "type": "tool_result", "tool_use_id": "t1", "is_error": true, "content": "file not found" },
                { "type": "tool_result", "tool_use_id": "t2", "content": [
                    { "type": "text", "text": "截图" },
                    { "type": "image", "source": { "type": "base64", "media_type": "image/png", "data": "AAAA" } }
                ]},
                { "type": "image", "source": { "type": "url", "url": "https://example.test/a.png" } }
            ]}]
        });
        let body = anthropic_to_responses(&request).unwrap();
        let input = body["input"].as_array().unwrap();
        assert_eq!(input[0]["output"], "Error: file not found");
        assert_eq!(input[1]["output"][1]["type"], "input_image");
        assert_eq!(
            input[1]["output"][1]["image_url"],
            "data:image/png;base64,AAAA"
        );
        assert_eq!(
            input[2]["content"][0]["image_url"],
            "https://example.test/a.png"
        );
    }

    #[test]
    fn failed_multimodal_tool_results_keep_error_and_image() {
        let image =
            json!({"type":"image","source":{"type":"url","url":"https://example.invalid/a.png"}});
        for content in [
            json!([image]),
            json!([{"type":"text","text":"missing"},image]),
        ] {
            let output = tool_result_output(&json!({"is_error":true,"content":content})).unwrap();
            assert!(output[0]["text"].as_str().unwrap().starts_with("Error:"));
            assert_eq!(output[1]["type"], "input_image");
        }
    }

    #[test]
    fn forced_server_search_is_distinct_from_a_client_function() {
        let mut request = json!({
            "messages":[], "tools":[{"type":"web_search_20250305","name":"web_search"},{"name":"read"}],
            "tool_choice":{"type":"tool","name":"web_search"}
        });
        let body = anthropic_to_responses(&request).unwrap();
        assert_eq!(body["tool_choice"], json!({"type":"web_search"}));
        let error = crate::protocol_proxy::responses_to_chat_completions(body).unwrap_err();
        assert!(error.is::<crate::protocol_proxy::UnsupportedNativeWebSearch>());
        request["tools"][0] = json!({"name":"web_search","input_schema":{"type":"object"}});
        let body = anthropic_to_responses(&request).unwrap();
        assert_eq!(
            body["tool_choice"],
            json!({"type":"function","name":"web_search"})
        );
    }

    #[test]
    fn thinking_maps_to_reasoning_and_signature_tunnel_round_trips() {
        let signature = encode_signature(Some("gAAAA-opaque"));
        assert!(is_gateway_signature(&signature));
        assert_eq!(
            decode_signature(&signature),
            Some(Some("gAAAA-opaque".to_string()))
        );
        assert_eq!(decode_signature("EqQBCkgIBxABGAIi-real-anthropic"), None);

        let request = json!({
            "model": "m",
            "thinking": { "type": "enabled", "budget_tokens": 10000 },
            "temperature": 1,
            "messages": [
                { "role": "user", "content": "q" },
                { "role": "assistant", "content": [
                    { "type": "thinking", "thinking": "先想想", "signature": signature },
                    { "type": "thinking", "thinking": "真签名", "signature": "EqQBreal" },
                    { "type": "redacted_thinking", "data": "xxx" },
                    { "type": "text", "text": "答" }
                ]}
            ]
        });
        let body = anthropic_to_responses(&request).unwrap();
        assert_eq!(body["reasoning"]["effort"], "medium");
        assert_eq!(body["include"][0], "reasoning.encrypted_content");
        assert!(body.get("temperature").is_none());
        let input = body["input"].as_array().unwrap();
        assert_eq!(input[1]["type"], "reasoning");
        assert_eq!(input[1]["encrypted_content"], "gAAAA-opaque");
        assert_eq!(input[1]["summary"][0]["text"], "先想想");
        assert_eq!(input[2]["type"], "reasoning");
        assert!(input[2].get("encrypted_content").is_none());
        assert_eq!(input[3]["role"], "assistant");

        let mut stripped = body.clone();
        strip_unreplayable_reasoning(&mut stripped);
        let kinds = stripped["input"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["type"].as_str().unwrap().to_string())
            .collect::<Vec<_>>();
        assert_eq!(kinds, vec!["message", "reasoning", "message"]);
    }

    #[test]
    fn effort_mapping() {
        for (request, expected) in [
            (
                json!({ "thinking": { "type": "enabled", "budget_tokens": 1024 } }),
                Some("low"),
            ),
            (
                json!({ "thinking": { "type": "enabled", "budget_tokens": 31999 } }),
                Some("high"),
            ),
            (
                json!({ "thinking": { "type": "adaptive" } }),
                Some("medium"),
            ),
            // xhigh / max 原样保留，不再压成 high；到哪家再按它的档位套。
            (
                json!({ "output_config": { "effort": "max" } }),
                Some("max"),
            ),
            (
                json!({ "output_config": { "effort": "xhigh" } }),
                Some("xhigh"),
            ),
            (json!({ "thinking": { "type": "disabled" } }), None),
            (json!({}), None),
        ] {
            assert_eq!(reasoning_effort(&request), expected, "{request}");
        }
    }

    #[test]
    fn fit_reasoning_effort_picks_nearest_level_tie_goes_up() {
        let levels = |items: &[&str]| items.iter().map(|item| item.to_string()).collect::<Vec<_>>();
        let gpt = levels(&["minimal", "low", "medium", "high", "xhigh"]);
        assert_eq!(fit_reasoning_effort("max", &gpt), "xhigh");
        assert_eq!(fit_reasoning_effort("xhigh", &gpt), "xhigh");
        assert_eq!(fit_reasoning_effort("low", &gpt), "low");
        // 只到 high 的模型：Extra / Max 都落在 high。
        let to_high = levels(&["low", "medium", "high"]);
        assert_eq!(fit_reasoning_effort("xhigh", &to_high), "high");
        assert_eq!(fit_reasoning_effort("max", &to_high), "high");
        // 平局取高的：medium 在 low 与 high 中间。
        assert_eq!(fit_reasoning_effort("medium", &levels(&["low", "high"])), "high");
        // none 不会被自动选上。
        assert_eq!(fit_reasoning_effort("low", &levels(&["none", "high"])), "high");
        // ultra 按 max 套。
        assert_eq!(fit_reasoning_effort("ultra", &gpt), "xhigh");
        // 没有档位资料：沿用旧做法，xhigh / max 归 high，其余原样。
        assert_eq!(fit_reasoning_effort("max", &[]), "high");
        assert_eq!(fit_reasoning_effort("xhigh", &[]), "high");
        assert_eq!(fit_reasoning_effort("low", &[]), "low");
        // 认不出的档位：原样。
        assert_eq!(fit_reasoning_effort("turbo", &gpt), "turbo");
    }

    #[test]
    fn web_search_server_tool_maps_and_schemaless_server_tools_drop() {
        let request = json!({
            "model": "m",
            "messages": [],
            "tools": [
                { "type": "web_search_20250305", "name": "web_search", "max_uses": 5 },
                { "type": "bash_20250124", "name": "bash" },
                { "name": "Read", "input_schema": { "type": "object" } }
            ]
        });
        let body = anthropic_to_responses(&request).unwrap();
        let tools = body["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 2);
        assert_eq!(tools[0]["type"], "web_search");
        assert_eq!(tools[1]["name"], "Read");
    }

    #[test]
    fn native_sanitize_drops_gateway_thinking_and_disables_thinking_for_last_turn() {
        let mut request = json!({
            "thinking": { "type": "enabled", "budget_tokens": 2048 },
            "messages": [
                { "role": "user", "content": "q" },
                { "role": "assistant", "content": [
                    { "type": "thinking", "thinking": "x", "signature": encode_signature(None) },
                    { "type": "tool_use", "id": "t", "name": "Read", "input": {} }
                ]},
                { "role": "user", "content": [{ "type": "tool_result", "tool_use_id": "t", "content": "ok" }] }
            ]
        });
        sanitize_for_native_anthropic(&mut request);
        assert_eq!(
            request["messages"][1]["content"].as_array().unwrap().len(),
            1
        );
        assert!(request.get("thinking").is_none());

        let mut untouched = json!({
            "thinking": { "type": "enabled", "budget_tokens": 2048 },
            "messages": [{ "role": "assistant", "content": [
                { "type": "thinking", "thinking": "x", "signature": "EqQBreal" }
            ]}]
        });
        sanitize_for_native_anthropic(&mut untouched);
        assert!(untouched.get("thinking").is_some());
    }
}
