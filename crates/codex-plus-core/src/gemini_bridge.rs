//! Codex Responses ↔ Google Gemini (`generateContent` / `streamGenerateContent`) 协议桥。
//!
//! 形态设计（参考 `anthropic_bridge`）：
//! - 请求方向：`Responses → Gemini generateContent`（直转以保留多模态、思考等级、工具与
//!   `thoughtSignature` 签名回放）；
//! - 响应方向：`Gemini → Chat Completions → Responses`（非流式 JSON 与 SSE 同构，复用
//!   `protocol_proxy` 既有测试覆盖的 `ChatSseToResponsesConverter` 与用量统计逻辑）。
//!
//! 关键兼容细节：
//! - Gemini 3+ 的工具调用要求下一轮原样回放 `thoughtSignature`；通过内存签名表 + 短标记
//!   附在 `call_id` 中穿越各类客户端，并在发回 Gemini 前解包回 `part.thoughtSignature`；
//!   无签名历史自动补 Google 官方文档指定的 `skip_thought_signature_validator`。
//! - `functionResponse` 单独成 user turn（不与普通用户文本混在同一个 turn），且首尾不以
//!   model turn 开始/结束，避免 Gemini / Vertex 400 拒绝。
//! - Gemini 3+ 与 Gemini Helium 使用 `thinkingLevel`；GenerateContent 的档位值大写。
//!   Helium / Neon / Hydrogen 支持 `xhigh`，Helium 另外支持 `minimal`；Carbon / Argon
//!   只支持到 `high`。Gemini 2.5 等发送 `thinkingBudget`。

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{LazyLock, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value, json};

use crate::protocol_proxy::{ChatSseToResponsesConverter, UnsupportedToolChoice};
use crate::protocol_proxy::sse_framing::{append_utf8_safe, take_sse_block};

/// Google 官方文档指定的占位签名：用于非 Gemini 产生的工具调用或签名丢失的历史。
pub const SKIP_THOUGHT_SIGNATURE: &str = "skip_thought_signature_validator";

/// Gemini API Key 请求头。
pub const GEMINI_API_KEY_HEADER: &str = "x-goog-api-key";

/// 附在 `call_id` 里的签名引用前缀，长度固定极短，避免破坏客户端对 call_id 的长度限制。
const SIG_MARK: &str = "__gts";
const SIG_END: &str = "__";
const MAX_SIG_ENTRIES: usize = 4096;

#[derive(Default)]
struct SigStore {
    order: VecDeque<String>,
    by_id: HashMap<String, String>,
}

fn random_call_reference() -> String {
    use base64::Engine;

    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(uuid::Uuid::new_v4().as_bytes())
}

impl SigStore {
    fn insert(&mut self, id: &str, sig: &str) -> String {
        // 每次调用都生成独立引用，避免重启后重用旧序号或按相同签名串联不同会话。
        let key = random_call_reference();
        let signed = format!("{id}{SIG_MARK}{}{SIG_END}{key}", key.len());
        if self.order.len() >= MAX_SIG_ENTRIES
            && let Some(old_id) = self.order.pop_front()
        {
            self.by_id.remove(&old_id);
        }
        self.order.push_back(signed.clone());
        self.by_id.insert(signed.clone(), sig.to_string());
        signed
    }
}

static SIG_STORE: LazyLock<Mutex<SigStore>> = LazyLock::new(|| Mutex::new(SigStore::default()));

/// 把 `thoughtSignature` 存入内存表，并返回带短引用的 `call_id`。
pub fn sign_call_id(id: &str, signature: &str) -> String {
    let sig = signature.trim();
    if sig.is_empty() {
        return id.to_string();
    }
    SIG_STORE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(id, sig)
}

/// 从 `call_id` 中剥离签名引用，还原原始 `call_id` 与签名。
pub fn unsign_call_id(id: &str) -> (String, Option<String>) {
    let Some(pos) = id.rfind(SIG_MARK) else {
        return (id.to_string(), None);
    };
    let rest = &id[pos + SIG_MARK.len()..];
    let Some((len_str, key)) = rest.split_once(SIG_END) else {
        return (id.to_string(), None);
    };
    let Ok(expected_len) = len_str.parse::<usize>() else {
        return (id.to_string(), None);
    };
    if key.len() != expected_len || key.is_empty() {
        return (id.to_string(), None);
    }
    let sig = SIG_STORE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .by_id
        .get(id)
        .cloned();
    (id[..pos].to_string(), sig)
}

/// 整理 Gemini 基础路径：
/// - 末尾带 `#` 时原样使用（去掉 `#`）；
/// - 剥掉误粘上的 `/models/...:generateContent` 等具体方法路径；
/// - 仅有域名（无路径）时补 `/v1beta`；带 `/v1` 或 `/v1beta` 等版本路径则保留。
pub fn normalize_gemini_base_url(base_url: &str) -> String {
    let trimmed = base_url.trim();
    if let Some(exact) = trimmed.strip_suffix('#') {
        return exact.trim_end_matches('/').to_string();
    }
    let mut base = trimmed.trim_end_matches('/').to_string();
    if let Some(idx) = base.find("/models/") {
        base.truncate(idx);
    } else if let Some(stripped) = base.strip_suffix("/models") {
        base = stripped.to_string();
    }
    let base = base.trim_end_matches('/');
    if base.is_empty() {
        return String::new();
    }
    let origin_only = base
        .split_once("://")
        .map_or(!base.contains('/'), |(_, rest)| !rest.contains('/'));
    if origin_only {
        format!("{base}/v1beta")
    } else {
        base.to_string()
    }
}

/// 构造 Gemini 上游生成端点：
/// - 流式：`{base}/models/{model}:streamGenerateContent?alt=sse`
/// - 非流式：`{base}/models/{model}:generateContent`
/// 若 `base_url` 末尾带 `#`，按原样地址发送（不做拼接）。
pub fn gemini_generate_url(base_url: &str, model: &str, is_stream: bool) -> String {
    let trimmed = base_url.trim();
    if let Some(exact) = trimmed.strip_suffix('#') {
        return exact.to_string();
    }
    let base = normalize_gemini_base_url(trimmed);
    let model = model.trim().trim_start_matches("models/");
    let action = if is_stream {
        "streamGenerateContent?alt=sse"
    } else {
        "generateContent"
    };
    format!("{base}/models/{model}:{action}")
}

/// 构造 Gemini 模型列表端点：`{base}/models?pageSize=1000`。
pub fn gemini_models_url(base_url: &str) -> String {
    let trimmed = base_url.trim();
    if let Some(exact) = trimmed.strip_suffix('#') {
        let exact = exact.trim_end_matches('/');
        return if exact.contains('?') {
            exact.to_string()
        } else {
            format!("{exact}?pageSize=1000")
        };
    }
    let base = normalize_gemini_base_url(trimmed);
    if base.is_empty() {
        return String::new();
    }
    format!("{base}/models?pageSize=1000")
}

/// 从模型名解析 Gemini 主版本号（如 `gemini-3.8-flash` → 3，`gemini-4-pro` → 4，`gemini-2.5-pro` → 2）。
pub fn gemini_generation(model: &str) -> u32 {
    let lower = model.to_ascii_lowercase();
    let slug = lower.rsplit('/').next().unwrap_or(&lower);
    let Some(rest) = slug.strip_prefix("gemini-") else {
        return 0;
    };
    let digits: String = rest.chars().take_while(|ch| ch.is_ascii_digit()).collect();
    digits.parse::<u32>().unwrap_or(0)
}

fn is_thought_part(part: &Value) -> bool {
    match part.get("thought") {
        Some(Value::Bool(flag)) => *flag,
        Some(Value::String(text)) => text.eq_ignore_ascii_case("true"),
        _ => false,
    }
}

fn summary_disabled(summary: Option<&str>) -> bool {
    summary.is_some_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "none" | "off" | "disabled"
        )
    })
}

fn is_gemini_helium(model: &str) -> bool {
    let slug = model.to_ascii_lowercase();
    let slug = slug.rsplit('/').next().unwrap_or(&slug);
    matches!(slug, "gemini-helium" | "gemini-helium-cyber-permissive")
}

fn gemini_supports_xhigh(model: &str) -> bool {
    let slug = model.to_ascii_lowercase();
    let slug = slug.rsplit('/').next().unwrap_or(&slug);
    matches!(
        slug,
        "gemini-helium"
            | "gemini-helium-cyber-permissive"
            | "gemini-4-neon"
            | "gemini-4-neon-cyber-permissive"
            | "gemini-4-hydrogen"
    )
}

/// 返回 Gemini 4 / Helium 单次 GenerateContent 请求的输出上限。
/// Long decode 需要 Google SDK continuation 或自行处理 continuation token，本桥尚未实现。
fn gemini_single_request_output_limit(model: &str, is_stream: bool) -> Option<u64> {
    let slug = model.to_ascii_lowercase();
    let slug = slug.rsplit('/').next().unwrap_or(&slug);
    let is_carbon_or_argon = matches!(
        slug,
        "gemini-4-carbon"
            | "gemini-4-carbon-cyber-permissive"
            | "gemini-4-argon"
            | "gemini-4-argon-cyber-permissive"
    );
    let is_supported_model = is_gemini_helium(slug)
        || matches!(
            slug,
            "gemini-4-neon"
                | "gemini-4-neon-cyber-permissive"
                | "gemini-4-hydrogen"
                | "gemini-4-carbon"
                | "gemini-4-carbon-cyber-permissive"
                | "gemini-4-argon"
                | "gemini-4-argon-cyber-permissive"
        );
    if !is_supported_model {
        return None;
    }
    Some(if !is_stream && is_carbon_or_argon {
        32_768
    } else {
        65_536
    })
}

/// 判断 Gemini 请求体里的 `thinkingConfig`：
/// - Gemini 3+ 与 Gemini Helium 使用 `thinkingLevel`；Helium / Neon / Hydrogen 支持 `xhigh`，
///   Helium 也支持 `minimal`，Carbon / Argon 最高到 `high`；
/// - Gemini 2.5 等使用 `thinkingBudget`；
/// - 当 `reasoning.effort` 为 `none`/`off`/`disabled` 或 `reasoning.summary` 显式关闭时，`includeThoughts` 置为 `false`。
fn build_thinking_config(model: &str, effort: Option<&str>, summary: Option<&str>) -> Option<Value> {
    let effort = effort.map(str::trim).filter(|value| !value.is_empty())?;
    let lower_effort = effort.to_ascii_lowercase();
    let lower_model = model.to_ascii_lowercase();
    let generation = gemini_generation(&lower_model);
    let is_helium = is_gemini_helium(&lower_model);
    let supports_xhigh = gemini_supports_xhigh(&lower_model);
    let effort_disabled = matches!(lower_effort.as_str(), "none" | "off" | "disabled");
    let include_thoughts = !effort_disabled && !summary_disabled(summary);

    if generation >= 3 || is_helium || lower_model.contains("gemini-pro-agent") {
        let level = match lower_effort.as_str() {
            "none" | "off" | "disabled" => {
                if lower_model.contains("flash") {
                    "minimal"
                } else {
                    "low"
                }
            }
            "minimal" if is_helium => "minimal",
            "minimal" => {
                if lower_model.contains("flash") {
                    "minimal"
                } else {
                    "low"
                }
            }
            "low" => "low",
            "medium" => {
                if lower_model.contains("flash") || generation >= 4 || is_helium {
                    "medium"
                } else {
                    "high"
                }
            }
            "xhigh" | "max" | "ultra" | "persistent" if supports_xhigh => "xhigh",
            _ => "high",
        };
        return Some(json!({
            "includeThoughts": include_thoughts,
            "thinkingLevel": level.to_ascii_uppercase(),
        }));
    }

    let budget: i64 = match lower_effort.as_str() {
        "none" | "off" | "disabled" => {
            if lower_model.contains("flash") {
                0
            } else {
                128
            }
        }
        "minimal" => 1024,
        "low" => 4096,
        "medium" => 8192,
        "high" | "xhigh" | "max" | "ultra" | "persistent" => 16384,
        _ => 8192,
    };
    if budget == 0 {
        return Some(json!({ "thinkingBudget": 0, "includeThoughts": false }));
    }
    Some(json!({
        "includeThoughts": include_thoughts,
        "thinkingBudget": budget,
    }))
}

/// 拆分 `data:<mime>;base64,<data>` URL。
fn parse_data_url(url: &str) -> Option<(String, String)> {
    let rest = url.strip_prefix("data:")?;
    let (meta, data) = rest.split_once(',')?;
    let mime = meta.split(';').next().unwrap_or("application/octet-stream").trim();
    if !meta.to_ascii_lowercase().contains(";base64") {
        return None;
    }
    Some((mime.to_string(), data.trim().to_string()))
}

fn responses_content_part_to_gemini(part: &Value) -> Option<Value> {
    let kind = part.get("type").and_then(Value::as_str).unwrap_or("");
    let mime = part
        .get("mime_type")
        .or_else(|| part.get("media_type"))
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty());
    match kind {
        "input_text" | "output_text" | "text" => {
            let text = part.get("text").and_then(Value::as_str).unwrap_or("");
            if text.is_empty() {
                None
            } else {
                Some(json!({ "text": text }))
            }
        }
        "input_image" | "image_url" => {
            let url = part
                .get("image_url")
                .or_else(|| part.get("url"))
                .and_then(|value| {
                    value
                        .as_str()
                        .or_else(|| value.get("url").and_then(Value::as_str))
                })
                .unwrap_or("")
                .trim();
            if url.is_empty() {
                return None;
            }
            if let Some((mime, data)) = parse_data_url(url) {
                Some(json!({ "inlineData": { "mimeType": mime, "data": data } }))
            } else {
                Some(
                    json!({ "fileData": { "mimeType": mime.unwrap_or("image/jpeg"), "fileUri": url } }),
                )
            }
        }
        "input_file" => {
            if let Some(file_data) = part
                .get("file_data")
                .and_then(Value::as_str)
                .filter(|value| !value.trim().is_empty())
            {
                if let Some((mime, data)) = parse_data_url(file_data) {
                    return Some(json!({ "inlineData": { "mimeType": mime, "data": data } }));
                }
                return Some(json!({
                    "inlineData": { "mimeType": mime.unwrap_or("application/pdf"), "data": file_data.trim() }
                }));
            }
            if let Some(file_url) = part.get("file_url").and_then(Value::as_str) {
                return Some(json!({
                    "fileData": { "mimeType": mime.unwrap_or("application/pdf"), "fileUri": file_url.trim() }
                }));
            }
            None
        }
        _ => None,
    }
}

fn push_gemini_turn(contents: &mut Vec<Value>, role: &str, parts: Vec<Value>) {
    if parts.is_empty() {
        return;
    }
    let has_fn_resp = parts.iter().any(|part| part.get("functionResponse").is_some());
    if let Some(last) = contents.last_mut() {
        let same_role = last.get("role").and_then(Value::as_str) == Some(role);
        let last_has_fn_resp = last
            .get("parts")
            .and_then(Value::as_array)
            .is_some_and(|arr| arr.iter().any(|part| part.get("functionResponse").is_some()));
        // Gemini 不允许把 functionResponse 与普通 user 文本混在同一个 turn 里，
        // 同类型（都是 functionResponse 或都不是）才合并。
        if same_role && (role != "user" || last_has_fn_resp == has_fn_resp) {
            if let Some(arr) = last.get_mut("parts").and_then(Value::as_array_mut) {
                arr.extend(parts);
                return;
            }
        }
    }
    contents.push(json!({
        "role": role,
        "parts": parts,
    }));
}

fn parse_tool_arguments(raw: Option<&Value>) -> Value {
    match raw {
        Some(Value::Object(map)) => Value::Object(map.clone()),
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                json!({})
            } else {
                serde_json::from_str::<Value>(trimmed)
                    .ok()
                    .filter(Value::is_object)
                    .unwrap_or_else(|| json!({ "raw": text }))
            }
        }
        _ => json!({}),
    }
}

fn extract_tool_output(output: Option<&Value>) -> (String, Vec<Value>) {
    let mut texts = Vec::new();
    let mut media_parts = Vec::new();
    match output {
        Some(Value::String(text)) => texts.push(text.clone()),
        Some(Value::Array(items)) => {
            for item in items {
                if let Some(text) = item.as_str() {
                    texts.push(text.to_string());
                    continue;
                }
                let kind = item.get("type").and_then(Value::as_str).unwrap_or("");
                if matches!(kind, "input_text" | "output_text" | "text") {
                    if let Some(text) = item.get("text").and_then(Value::as_str) {
                        texts.push(text.to_string());
                    }
                } else if let Some(part) = responses_content_part_to_gemini(item) {
                    media_parts.push(part);
                } else {
                    texts.push(item.to_string());
                }
            }
        }
        Some(part @ Value::Object(_))
            if matches!(
                part["type"].as_str(),
                Some("input_image" | "image_url" | "input_file")
            ) =>
        {
            if let Some(media) = responses_content_part_to_gemini(part) {
                media_parts.push(media);
            }
        }
        Some(other) if !other.is_null() => texts.push(other.to_string()),
        _ => {}
    }
    (texts.join("\n"), media_parts)
}

/// 补齐历史中被中断（没有对应 `functionResponse`）的 `functionCall`，避免 Gemini 返回 400。
fn pair_function_turns(contents: Vec<Value>) -> Vec<Value> {
    let mut out = Vec::with_capacity(contents.len());
    let mut index = 0;
    while index < contents.len() {
        let content = contents[index].clone();
        let is_model = content.get("role").and_then(Value::as_str) == Some("model");
        let mut missing = Vec::new();
        if is_model {
            // 旧历史可能跨轮复用裸 ID，只用紧随这轮的工具结果判断是否需要补齐。
            let replies = contents
                .get(index + 1)
                .and_then(|turn| turn["parts"].as_array())
                .map(Vec::as_slice)
                .unwrap_or_default();
            if let Some(parts) = content.get("parts").and_then(Value::as_array) {
                for part in parts {
                    let Some(fc) = part.get("functionCall") else {
                        continue;
                    };
                    let id = fc.get("id").and_then(Value::as_str).unwrap_or("");
                    let name = fc.get("name").and_then(Value::as_str).unwrap_or("tool");
                    let answered = replies
                        .iter()
                        .filter_map(|part| part.get("functionResponse"))
                        .any(|fr| {
                            if id.is_empty() {
                                fr["name"] == name
                            } else {
                                fr["id"] == id
                            }
                        });
                    if !answered {
                        let mut fr = json!({
                            "name": name,
                            "response": { "output": "[Tool execution interrupted]" },
                        });
                        if !id.is_empty() {
                            fr["id"] = json!(id);
                        }
                        missing.push(json!({ "functionResponse": fr }));
                    }
                }
            }
        }
        out.push(content);
        if !missing.is_empty() {
            // 若紧随其后就是一个 functionResponse turn，合并到前面；否则插入独立 user turn。
            let next_is_fn_resp = contents.get(index + 1).is_some_and(|next| {
                next.get("role").and_then(Value::as_str) == Some("user")
                    && next
                        .get("parts")
                        .and_then(Value::as_array)
                        .is_some_and(|arr| arr.iter().any(|p| p.get("functionResponse").is_some()))
            });
            if next_is_fn_resp {
                let mut next = contents[index + 1].clone();
                if let Some(parts) = next.get_mut("parts").and_then(Value::as_array_mut) {
                    missing.append(parts);
                    *parts = missing;
                }
                out.push(next);
                index += 2;
                continue;
            }
            out.push(json!({ "role": "user", "parts": missing }));
        }
        index += 1;
    }
    out
}

/// 清理 JSON Schema 中 Gemini 不接受的布尔 schema 与 `x-` 扩展字段。
fn sanitize_gemini_schema(value: &Value) -> Value {
    match value {
        Value::Bool(true) => json!({}),
        Value::Bool(false) => json!({ "type": "string" }),
        Value::Array(items) => Value::Array(items.iter().map(sanitize_gemini_schema).collect()),
        Value::Object(map) => {
            let mut out = Map::new();
            for (key, val) in map {
                if key.starts_with("x-") {
                    continue;
                }
                if key == "additionalProperties" {
                    // additionalProperties: false 是标准 JSON Schema 写法，保留给 parametersJsonSchema；
                    // 若是子 schema 对象则递归清理。
                    if val.is_boolean() {
                        out.insert(key.clone(), val.clone());
                    } else {
                        out.insert(key.clone(), sanitize_gemini_schema(val));
                    }
                    continue;
                }
                if matches!(
                    key.as_str(),
                    "properties"
                        | "patternProperties"
                        | "definitions"
                        | "$defs"
                        | "dependentSchemas"
                ) {
                    if let Some(props) = val.as_object() {
                        let mut clean_props = Map::new();
                        for (prop_name, prop_schema) in props {
                            if key == "properties" && prop_schema.as_bool() == Some(false) {
                                continue;
                            }
                            clean_props.insert(prop_name.clone(), sanitize_gemini_schema(prop_schema));
                        }
                        out.insert(key.clone(), Value::Object(clean_props));
                        continue;
                    }
                }
                // default / const / enum / examples 都是实例值，包括其中嵌套的布尔值。
                let child = match key.as_str() {
                    "items"
                    | "additionalItems"
                    | "prefixItems"
                    | "contains"
                    | "propertyNames"
                    | "unevaluatedItems"
                    | "unevaluatedProperties"
                    | "contentSchema"
                    | "not"
                    | "allOf"
                    | "anyOf"
                    | "oneOf"
                    | "if"
                    | "then"
                    | "else" => sanitize_gemini_schema(val),
                    _ => val.clone(),
                };
                out.insert(key.clone(), child);
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

/// 将 Codex Responses API 请求体转换为 Google Gemini `generateContent` 请求体。
pub fn responses_to_gemini_request(request_json: Value) -> anyhow::Result<Value> {
    responses_to_gemini_request_with_streaming(request_json, true)
}

/// Responses 转 Gemini 请求体，同时按调用路径是否流式应用 Google 的同步输出上限。
pub fn responses_to_gemini_request_with_streaming(
    mut request_json: Value,
    is_stream: bool,
) -> anyhow::Result<Value> {
    crate::protocol_proxy::validate_converted_attachments(
        &request_json,
        crate::settings::RelayProtocol::Gemini,
    )?;
    crate::protocol_proxy::project_computer_screenshots(&mut request_json)?;
    let model = request_json
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let generation = gemini_generation(&model);

    let mut system_parts = Vec::new();
    if let Some(instructions) = request_json
        .get("instructions")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        system_parts.push(instructions.to_string());
    }

    let mut contents: Vec<Value> = Vec::new();
    let mut call_names: HashMap<String, String> = HashMap::new();
    let mut seen_responses: HashSet<String> = HashSet::new();

    let input_items: Vec<Value> = match request_json.get("input") {
        Some(Value::String(text)) => vec![json!({
            "type": "message",
            "role": "user",
            "content": [{ "type": "input_text", "text": text }]
        })],
        Some(Value::Array(items)) => items.clone(),
        Some(item @ Value::Object(_)) => vec![item.clone()],
        _ => Vec::new(),
    };

    for item in &input_items {
        let item_type = item.get("type").and_then(Value::as_str).unwrap_or("message");
        match item_type {
            "input_file" | "input_image" | "image_url" => {
                if let Some(part) = responses_content_part_to_gemini(item) {
                    push_gemini_turn(&mut contents, "user", vec![part]);
                }
            }
            "message" => {
                let role = item.get("role").and_then(Value::as_str).unwrap_or("user");
                if matches!(role, "system" | "developer") {
                    let text = match item.get("content") {
                        Some(Value::String(text)) => text.trim().to_string(),
                        Some(Value::Array(arr)) => arr
                            .iter()
                            .filter_map(|part| part.get("text").and_then(Value::as_str))
                            .filter(|text| !text.trim().is_empty())
                            .collect::<Vec<_>>()
                            .join("\n\n"),
                        _ => String::new(),
                    };
                    if !text.is_empty() {
                        system_parts.push(text);
                    }
                    continue;
                }
                let gemini_role = if role == "assistant" { "model" } else { "user" };
                let mut parts = Vec::new();
                match item.get("content") {
                    Some(Value::String(text)) if !text.is_empty() => {
                        parts.push(json!({ "text": text }));
                    }
                    Some(Value::Array(arr)) => {
                        for part in arr {
                            if part.get("type").and_then(Value::as_str) == Some("encrypted_content")
                            {
                                return Err(
                                    crate::protocol_proxy::UnsupportedEncryptedAgentContent.into(),
                                );
                            }
                            if let Some(converted) = responses_content_part_to_gemini(part) {
                                parts.push(converted);
                            }
                        }
                    }
                    Some(part @ Value::Object(_)) => {
                        if part["type"] == "encrypted_content" {
                            return Err(
                                crate::protocol_proxy::UnsupportedEncryptedAgentContent.into()
                            );
                        }
                        if let Some(converted) = responses_content_part_to_gemini(part) {
                            parts.push(converted);
                        }
                    }
                    _ => {}
                }
                push_gemini_turn(&mut contents, gemini_role, parts);
            }
            "agent_message" => {
                // Multi-Agent v2 子代理消息（#3510）：与 Chat / xAI 路径保持同一安全边界——
                // 已确认明文形态转成 user 消息保留任务内容，顶层密文或 opaque 载荷 fail-closed。
                if item.get("encrypted_content").is_some() {
                    return Err(crate::protocol_proxy::UnsupportedEncryptedAgentContent.into());
                }
                let mut parts = Vec::new();
                if let Some(content) = item.get("content") {
                    match content {
                        Value::String(text) if !text.is_empty() => {
                            parts.push(json!({ "text": text }));
                        }
                        Value::Object(obj)
                            if obj.get("type").and_then(Value::as_str)
                                == Some("encrypted_content") =>
                        {
                            return Err(
                                crate::protocol_proxy::UnsupportedEncryptedAgentContent.into(),
                            );
                        }
                        Value::Array(arr) => {
                            let allow_plaintext_encrypted =
                                crate::protocol_proxy::agent_message_has_confirmed_plaintext_shape(
                                    content,
                                );
                            for part in arr {
                                if part.get("type").and_then(Value::as_str)
                                    == Some("encrypted_content")
                                {
                                    if !allow_plaintext_encrypted {
                                        return Err(
                                            crate::protocol_proxy::UnsupportedEncryptedAgentContent
                                                .into(),
                                        );
                                    }
                                    let value = part
                                        .get("encrypted_content")
                                        .or_else(|| part.get("text"))
                                        .and_then(Value::as_str)
                                        .unwrap_or("");
                                    if value.is_empty()
                                        || crate::protocol_proxy::encrypted_content_value_is_opaque(
                                            value,
                                        )
                                    {
                                        return Err(
                                            crate::protocol_proxy::UnsupportedEncryptedAgentContent
                                                .into(),
                                        );
                                    }
                                    parts.push(json!({ "text": value }));
                                } else if let Some(converted) =
                                    responses_content_part_to_gemini(part)
                                {
                                    parts.push(converted);
                                }
                            }
                        }
                        _ => {}
                    }
                }
                if !parts.is_empty() {
                    let from = item
                        .get("author")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let to = item
                        .get("recipient")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let header = match (from.is_empty(), to.is_empty()) {
                        (false, false) => format!("From {from} to {to}"),
                        (false, true) => format!("From {from}"),
                        (true, false) => format!("To {to}"),
                        (true, true) => String::new(),
                    };
                    if !header.is_empty() {
                        parts.insert(0, json!({ "text": format!("{header}\n\n") }));
                    }
                    push_gemini_turn(&mut contents, "user", parts);
                }
            }
            "encrypted_content" => {
                return Err(crate::protocol_proxy::UnsupportedEncryptedAgentContent.into());
            }
            "function_call" | "custom_tool_call" | "tool_search_call" => {
                let raw_id = item
                    .get("call_id")
                    .or_else(|| item.get("id"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let (clean_id, sig) = unsign_call_id(raw_id);
                let (name, args) = match item_type {
                    "custom_tool_call" => {
                        let (name, args) = crate::protocol_proxy::build_custom_tool_call_history(
                            item["name"].as_str().unwrap_or_default(), &item["input"],
                        );
                        (name, serde_json::from_str::<Value>(&args)?)
                    }
                    "tool_search_call" => ("tool_search".into(), parse_tool_arguments(item.get("arguments"))),
                    _ => (crate::protocol_proxy::responses_history_function_name(item),
                          parse_tool_arguments(item.get("arguments"))),
                };
                if name.is_empty() {
                    return Err(UnsupportedToolChoice("Gemini 历史工具调用缺少函数名").into());
                }
                // 按完整标识、按历史顺序配对。旧客户端复用同一 ID 时从新调用重新计数。
                if !raw_id.is_empty() {
                    call_names.insert(raw_id.to_string(), name.to_string());
                    seen_responses.remove(raw_id);
                }
                let mut fc = json!({
                    "name": name,
                    "args": args,
                });
                if !clean_id.is_empty() {
                    fc["id"] = json!(clean_id);
                }
                let mut part = json!({ "functionCall": fc });
                if let Some(signature) = sig {
                    part["thoughtSignature"] = json!(signature);
                } else {
                    // 同一 model turn 已有带签名的 call 时不再覆盖，否则补官方 skip 占位签名，
                    // 避免 Gemini 3 报 "Function call is missing a thought_signature"。
                    let turn_already_signed = contents
                        .last()
                        .filter(|turn| turn.get("role").and_then(Value::as_str) == Some("model"))
                        .and_then(|turn| turn.get("parts").and_then(Value::as_array))
                        .is_some_and(|parts| {
                            parts.iter().any(|existing| {
                                existing.get("functionCall").is_some()
                                    && existing
                                        .get("thoughtSignature")
                                        .and_then(Value::as_str)
                                        .is_some_and(|s| !s.is_empty() && s != SKIP_THOUGHT_SIGNATURE)
                            })
                        });
                    if !turn_already_signed {
                        part["thoughtSignature"] = json!(SKIP_THOUGHT_SIGNATURE);
                    }
                }
                push_gemini_turn(&mut contents, "model", vec![part]);
            }
            "function_call_output" | "custom_tool_call_output" | "tool_search_output" => {
                let raw_id = item.get("call_id").and_then(Value::as_str).unwrap_or("");
                let (clean_id, _) = unsign_call_id(raw_id);
                if !raw_id.is_empty() && !seen_responses.insert(raw_id.to_string()) {
                    // 同一个 call_id 的工具结果只保留第一份，重复的不再发给 Gemini。
                    continue;
                }
                let name = call_names.get(raw_id).cloned()
                    .or_else(|| item["name"].as_str().filter(|s| !s.is_empty()).map(str::to_string))
                    .unwrap_or_else(|| "tool".to_string());
                let (text, media_parts) = if item_type == "tool_search_output" {
                    (item["tools"].to_string(), Vec::new())
                } else {
                    extract_tool_output(item.get("output"))
                };
                let mut fr = json!({
                    "name": name,
                    "response": { "output": text },
                });
                if !clean_id.is_empty() {
                    fr["id"] = json!(clean_id);
                }
                if !media_parts.is_empty() {
                    fr["parts"] = Value::Array(media_parts);
                }
                push_gemini_turn(
                    &mut contents,
                    "user",
                    vec![json!({ "functionResponse": fr })],
                );
            }
            // reasoning 项不原样回发（签名已随 functionCall 回放），避免发未知签名被拒。
            "reasoning" | "compaction" | "web_search_call" => {}
            _ => {}
        }
    }

    let mut contents = pair_function_turns(contents);
    if contents
        .first()
        .is_some_and(|turn| turn.get("role").and_then(Value::as_str) == Some("model"))
    {
        contents.insert(
            0,
            json!({
                "role": "user",
                "parts": [{ "text": "[Continuing from previous AI thoughts...]" }]
            }),
        );
    }
    if contents
        .last()
        .is_some_and(|turn| turn.get("role").and_then(Value::as_str) == Some("model"))
    {
        contents.push(json!({
            "role": "user",
            "parts": [{ "text": "Continue." }]
        }));
    }
    if contents.is_empty() {
        contents.push(json!({
            "role": "user",
            "parts": [{ "text": "hi" }]
        }));
    }

    let mut body = Map::new();
    body.insert("contents".to_string(), Value::Array(contents));

    if !system_parts.is_empty() {
        body.insert(
            "systemInstruction".to_string(),
            json!({
                "parts": [{ "text": system_parts.join("\n\n") }]
            }),
        );
    }

    // 工具与 tool_choice
    let tool_choice = &request_json["tool_choice"];
    let choice_none = tool_choice == "none";
    let (required, allowed) =
        if let Some((mode, selectors)) = crate::protocol_proxy::allowed_tool_selectors(tool_choice)? {
            (mode == "required", selectors)
        } else if matches!(tool_choice["type"].as_str(), Some("function" | "custom")) {
            (true, std::slice::from_ref(tool_choice))
        } else if tool_choice.is_null()
            || matches!(tool_choice.as_str(), Some("none" | "required" | "auto"))
        {
            (tool_choice == "required", &[][..])
        } else {
            return Err(UnsupportedToolChoice("Gemini 无法表达指定的工具约束").into());
        };
    for selector in allowed {
        if !matches!(selector["type"].as_str(), Some("function" | "custom"))
            || crate::protocol_proxy::chat_function_name(selector).is_none_or(|s| s.trim().is_empty())
        {
            return Err(UnsupportedToolChoice("Gemini 只能选择具名函数或自定义工具").into());
        }
    }
    let mut function_decls = Vec::new();
    let wants_google_search = request_json
        .as_object()
        .into_iter()
        .flat_map(crate::protocol_proxy::response_tool_declarations)
        .any(|tool| matches!(tool["type"].as_str(),
            Some("web_search" | "web_search_preview" | "web_search_preview_2025_03_11")));
    for tool in crate::protocol_proxy::gemini_function_tools(&request_json)? {
        let name = tool["name"].as_str().unwrap_or_default();
        let namespace = crate::protocol_proxy::chat_function_namespace(&tool);
        if !allowed.is_empty() && !allowed.iter().any(|selector| {
            selector["type"] == tool["type"]
                && crate::protocol_proxy::chat_function_name(selector) == Some(name)
                && crate::protocol_proxy::chat_function_namespace(selector) == namespace
        }) {
            continue;
        }
        let name = crate::protocol_proxy::flatten_namespace_tool_name(namespace, name);
        let mut decl = Map::new();
        decl.insert("name".to_string(), json!(name));
        if let Some(desc) = tool["description"].as_str().filter(|s| !s.is_empty()) {
            decl.insert("description".to_string(), json!(desc));
        }
        let schema = tool.get("parameters")
            .filter(|value| value.is_object())
            .map(sanitize_gemini_schema)
            .unwrap_or_else(|| json!({ "type": "object", "properties": {} }));
        decl.insert("parametersJsonSchema".to_string(), schema);
        function_decls.push(Value::Object(decl));
    }

    if (required || !allowed.is_empty()) && function_decls.is_empty() {
        return Err(UnsupportedToolChoice("Gemini 缺少符合 tool_choice 的函数声明").into());
    }
    if !function_decls.is_empty() && !choice_none {
        if request_json["parallel_tool_calls"] == false {
            return Err(UnsupportedToolChoice("Gemini 无法保证 parallel_tool_calls=false").into());
        }
        let mut fc = json!({"mode":if required { "ANY" } else { "AUTO" }});
        if required && !allowed.is_empty() {
            fc["allowedFunctionNames"] = Value::Array(
                function_decls
                    .iter()
                    .map(|decl| decl["name"].clone())
                    .collect(),
            );
        }
        body.insert(
            "tools".to_string(),
            json!([{ "functionDeclarations": function_decls }]),
        );
        body.insert(
            "toolConfig".to_string(),
            json!({ "functionCallingConfig": fc }),
        );
    } else if choice_none && !function_decls.is_empty() {
        body.insert(
            "toolConfig".to_string(),
            json!({ "functionCallingConfig": { "mode": "NONE" } }),
        );
    } else if wants_google_search && !choice_none {
        body.insert("tools".to_string(), json!([{ "googleSearch": {} }]));
    }

    // generationConfig
    let mut gen_config = Map::new();
    if let Some(modes) = request_json["modalities"].as_array() {
        let mut modalities = Vec::with_capacity(modes.len());
        for mode in modes {
            match mode.as_str() {
                Some("image") => modalities.push("IMAGE"),
                Some("text") => modalities.push("TEXT"),
                _ => anyhow::bail!("Gemini 仅支持图片和文本响应模式"),
            }
        }
        gen_config.insert("responseModalities".into(), json!(modalities));
    }
    if let Some(max_tokens) = request_json
        .get("max_output_tokens")
        .or_else(|| request_json.get("max_tokens"))
        .and_then(Value::as_u64)
        .filter(|&value| value > 0)
    {
        let max_tokens = gemini_single_request_output_limit(&model, is_stream)
            .map_or(max_tokens, |limit| max_tokens.min(limit));
        gen_config.insert("maxOutputTokens".to_string(), json!(max_tokens));
    }
    // Gemini 4 / Helium 固定采样参数；Google 会忽略 temperature / topP。
    if generation < 4 && !is_gemini_helium(&model) {
        if let Some(temp) = request_json.get("temperature").and_then(Value::as_f64) {
            gen_config.insert("temperature".to_string(), json!(temp));
        }
        if let Some(top_p) = request_json.get("top_p").and_then(Value::as_f64) {
            gen_config.insert("topP".to_string(), json!(top_p));
        }
    }
    if let Some(format) = request_json.pointer("/text/format") {
        let format_type = format.get("type").and_then(Value::as_str).unwrap_or("");
        if format_type == "json_object" {
            gen_config.insert("responseMimeType".to_string(), json!("application/json"));
        } else if format_type == "json_schema" {
            gen_config.insert("responseMimeType".to_string(), json!("application/json"));
            if let Some(schema) = format.get("schema").filter(|value| value.is_object()) {
                gen_config.insert("responseJsonSchema".to_string(), sanitize_gemini_schema(schema));
            }
        }
    }
    let effort = request_json
        .pointer("/reasoning/effort")
        .and_then(Value::as_str);
    let summary = request_json
        .pointer("/reasoning/summary")
        .and_then(Value::as_str);
    if let Some(thinking) = build_thinking_config(&model, effort, summary) {
        gen_config.insert("thinkingConfig".to_string(), thinking);
    }
    if !gen_config.is_empty() {
        body.insert("generationConfig".to_string(), Value::Object(gen_config));
    }

    Ok(Value::Object(body))
}

fn unwrap_gemini_envelope(payload: &Value) -> &Value {
    payload
        .get("response")
        .filter(|value| value.is_object())
        .unwrap_or(payload)
}

fn gemini_failure(body: &Value) -> Option<String> {
    if let Some(error) = body.get("error").filter(|value| !value.is_null()) {
        return Some(
            error["message"]
                .as_str()
                .or_else(|| error.as_str())
                .unwrap_or("Gemini upstream returned an error")
                .to_string(),
        );
    }
    let feedback = &body["promptFeedback"];
    if let Some(reason) = feedback["blockReason"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
    {
        let detail = feedback["blockReasonMessage"].as_str().unwrap_or_default();
        return Some(format!("Gemini {reason} {detail}").trim_end().to_string());
    }
    for candidate in body["candidates"].as_array().into_iter().flatten() {
        let reason = candidate["finishReason"]
            .as_str()
            .unwrap_or_default()
            .trim();
        if !matches!(reason, "" | "STOP" | "MAX_TOKENS") {
            let detail = candidate["finishMessage"].as_str().unwrap_or_default();
            return Some(format!("Gemini {reason} {detail}").trim_end().to_string());
        }
    }
    None
}

fn gemini_finish_reason_to_chat(reason: Option<&str>, has_tool_calls: bool) -> &'static str {
    match reason.map(str::trim) {
        Some("MAX_TOKENS") => "length",
        _ if has_tool_calls => "tool_calls",
        _ => "stop",
    }
}

fn gemini_call_id(call: &Value, part: &Value) -> String {
    let id = call["id"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("call_gem_{}", random_call_reference()));
    sign_call_id(&id, part["thoughtSignature"].as_str().unwrap_or_default())
}

fn gemini_usage_to_chat(usage: Option<&Value>) -> Option<Value> {
    let usage = usage?;
    let prompt = usage
        .get("promptTokenCount")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let candidates = usage
        .get("candidatesTokenCount")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let thoughts = usage
        .get("thoughtsTokenCount")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cached = usage
        .get("cachedContentTokenCount")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let completion = candidates.saturating_add(thoughts);
    let total = usage
        .get("totalTokenCount")
        .and_then(Value::as_u64)
        .unwrap_or_else(|| prompt.saturating_add(completion));
    let mut out = json!({
        "prompt_tokens": prompt,
        "completion_tokens": completion,
        "total_tokens": total,
    });
    if usage
        .get("cachedContentTokenCount")
        .is_some_and(Value::is_u64)
    {
        out["prompt_tokens_details"] = json!({ "cached_tokens": cached });
    }
    if thoughts > 0 {
        out["completion_tokens_details"] = json!({ "reasoning_tokens": thoughts });
    }
    Some(out)
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

fn inline_image_to_chat(inline: &Value) -> anyhow::Result<Value> {
    let mime = inline["mimeType"]
        .as_str()
        .or_else(|| inline["mime_type"].as_str())
        .map(str::trim)
        .filter(|mime| mime.starts_with("image/") && mime.len() > 6)
        .ok_or_else(|| anyhow::anyhow!("Gemini 返回了不支持的内联媒体格式"))?;
    let data = inline["data"]
        .as_str()
        .map(str::trim)
        .filter(|data| !data.is_empty())
        .ok_or_else(|| anyhow::anyhow!("Gemini 返回的内联图片为空"))?;
    Ok(json!({"type":"image_url","image_url":{"url":format!("data:{mime};base64,{data}")}}))
}

/// 将非流式 Gemini `generateContent` JSON 响应转为 OpenAI Chat Completions JSON，
/// 再由外层复用既有 `chat_completion_to_response`。
pub fn gemini_response_to_chat_completion(response: Value) -> anyhow::Result<Value> {
    let body = unwrap_gemini_envelope(&response);
    if let Some(message) = gemini_failure(body) {
        anyhow::bail!("{message}");
    }
    let id = body
        .get("responseId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("chatcmpl-gemini-{}", now_unix_secs()));
    let model = body
        .get("modelVersion")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    let candidate = body
        .get("candidates")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .filter(|candidate| candidate.is_object())
        .ok_or_else(|| anyhow::anyhow!("Gemini 响应缺少候选内容"))?;

    let mut content = String::new();
    let mut content_parts = Vec::new();
    let mut reasoning = String::new();
    let mut tool_calls = Vec::new();

    if let Some(parts) = candidate
        .pointer("/content/parts")
        .and_then(Value::as_array)
    {
        for part in parts {
            if let Some(fc) = part.get("functionCall") {
                let signed = gemini_call_id(fc, part);
                let name = fc.get("name").and_then(Value::as_str).unwrap_or("tool");
                let args = fc
                    .get("args")
                    .map(|value| value.to_string())
                    .unwrap_or_else(|| "{}".to_string());
                tool_calls.push(json!({
                    "id": signed,
                    "type": "function",
                    "function": {
                        "name": name,
                        "arguments": args,
                    }
                }));
            } else if is_thought_part(part) {
                if let Some(text) = part.get("text").and_then(Value::as_str) {
                    reasoning.push_str(text);
                }
            } else if let Some(inline) = part.get("inlineData").or_else(|| part.get("inline_data")) {
                if !content.is_empty() {
                    content_parts.push(json!({"type":"text","text":std::mem::take(&mut content)}));
                }
                content_parts.push(inline_image_to_chat(inline)?);
            } else if let Some(text) = part.get("text").and_then(Value::as_str) {
                content.push_str(text);
            }
        }
    }

    let mut message = Map::new();
    message.insert("role".to_string(), json!("assistant"));
    message.insert(
        "content".to_string(),
        if !content_parts.is_empty() {
            if !content.is_empty() {
                content_parts.push(json!({"type":"text","text":content}));
            }
            Value::Array(content_parts)
        } else if content.is_empty() && !tool_calls.is_empty() {
            Value::Null
        } else {
            json!(content)
        },
    );
    if !reasoning.is_empty() {
        message.insert("reasoning_content".to_string(), json!(reasoning));
    }
    if !tool_calls.is_empty() {
        message.insert("tool_calls".to_string(), Value::Array(tool_calls.clone()));
    }

    let finish_reason = gemini_finish_reason_to_chat(
        candidate.get("finishReason").and_then(Value::as_str),
        !tool_calls.is_empty(),
    );

    let mut chat = json!({
        "id": id,
        "object": "chat.completion",
        "created": now_unix_secs(),
        "model": model,
        "choices": [{
            "index": 0,
            "message": Value::Object(message),
            "finish_reason": finish_reason,
        }],
    });
    if let Some(usage) = gemini_usage_to_chat(body.get("usageMetadata")) {
        chat["usage"] = usage;
    }
    Ok(chat)
}

/// 流式 Gemini SSE → Chat Completions SSE 增量转换器。
#[derive(Default)]
pub struct GeminiSseToChatSse {
    buffer: String,
    utf8_remainder: Vec<u8>,
    response_id: String,
    model: String,
    sent_role: bool,
    saw_tool_calls: bool,
    tool_index: usize,
    saw_finish: bool,
    finish_reason: Option<String>,
    last_usage: Option<Value>,
    stream_error: Option<String>,
}

impl GeminiSseToChatSse {
    pub fn push_bytes(&mut self, bytes: &[u8]) -> Vec<u8> {
        append_utf8_safe(&mut self.buffer, &mut self.utf8_remainder, bytes);
        let mut output = String::new();
        while let Some(block) = take_sse_block(&mut self.buffer) {
            self.process_block(&block, &mut output);
        }
        output.into_bytes()
    }

    pub fn finish(&mut self) -> Vec<u8> {
        let mut output = String::new();
        if !self.utf8_remainder.is_empty() {
            let tail = String::from_utf8_lossy(&self.utf8_remainder).to_string();
            self.utf8_remainder.clear();
            self.buffer.push_str(&tail);
        }
        if !self.buffer.trim().is_empty() {
            let remaining = std::mem::take(&mut self.buffer);
            self.process_block(&remaining, &mut output);
        }
        if self.stream_error.is_none() {
            if let Some(usage) = self.last_usage.take() {
                let chunk = self.chunk_envelope(json!([]), Some(usage));
                emit_chat_chunk(&mut output, &chunk);
            }
            if self.saw_finish {
                output.push_str("data: [DONE]\n\n");
            }
        }
        output.into_bytes()
    }

    pub fn has_terminal_event(&self) -> bool {
        self.saw_finish
    }

    pub fn has_failed(&self) -> bool {
        self.stream_error.is_some()
    }

    pub fn stream_error(&self) -> Option<&str> {
        self.stream_error.as_deref()
    }

    pub fn has_successful_compaction_completion(&self) -> bool {
        self.stream_error.is_none()
            && matches!(self.finish_reason.as_deref(), Some("STOP"))
    }

    fn chunk_envelope(&mut self, choices: Value, usage: Option<Value>) -> Value {
        if self.response_id.is_empty() {
            self.response_id = format!("chatcmpl-gemini-{}", now_unix_secs());
        }
        let mut obj = json!({
            "id": self.response_id,
            "object": "chat.completion.chunk",
            "created": now_unix_secs(),
            "model": self.model,
            "choices": choices,
        });
        if let Some(usage) = usage {
            obj["usage"] = usage;
        }
        obj
    }

    fn emit_delta(&mut self, output: &mut String, mut delta: Map<String, Value>, finish_reason: Option<&str>) {
        if !self.sent_role {
            delta.insert("role".to_string(), json!("assistant"));
            self.sent_role = true;
        }
        let chunk = self.chunk_envelope(
            json!([{
                "index": 0,
                "delta": Value::Object(delta),
                "finish_reason": finish_reason,
            }]),
            None,
        );
        emit_chat_chunk(output, &chunk);
    }

    fn process_block(&mut self, block: &str, output: &mut String) {
        if self.stream_error.is_some() {
            return;
        }
        let mut data_lines = Vec::new();
        for line in block.lines() {
            let line = line.trim_end_matches('\r');
            if let Some(data) = line.strip_prefix("data:") {
                data_lines.push(data.trim_start());
            }
        }
        let data = data_lines.join("\n");
        let data = data.trim();
        if data.is_empty() || data == "[DONE]" {
            return;
        }
        let Ok(payload) = serde_json::from_str::<Value>(data) else {
            self.stream_error = Some("Gemini 流包含不完整或无效的 JSON 事件".to_string());
            return;
        };
        let body = unwrap_gemini_envelope(&payload);
        if let Some(message) = gemini_failure(body) {
            self.stream_error = Some(message);
            return;
        }
        if let Some(id) = body.get("responseId").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            self.response_id = id.to_string();
        }
        if let Some(model) = body.get("modelVersion").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            self.model = model.to_string();
        }
        if let Some(usage) = gemini_usage_to_chat(body.get("usageMetadata")) {
            self.last_usage = Some(usage);
        }

        let Some(candidates) = body.get("candidates").and_then(Value::as_array) else {
            return;
        };
        for cand in candidates {
            if let Some(parts) = cand.pointer("/content/parts").and_then(Value::as_array) {
                for part in parts {
                    if let Some(fc) = part.get("functionCall") {
                        self.saw_tool_calls = true;
                        let index = self.tool_index;
                        self.tool_index += 1;
                        let signed = gemini_call_id(fc, part);
                        let name = fc.get("name").and_then(Value::as_str).unwrap_or("tool");
                        let args = fc
                            .get("args")
                            .map(|value| value.to_string())
                            .unwrap_or_else(|| "{}".to_string());
                        let mut delta = Map::new();
                        delta.insert(
                            "tool_calls".to_string(),
                            json!([{
                                "index": index,
                                "id": signed,
                                "type": "function",
                                "function": {
                                    "name": name,
                                    "arguments": args,
                                }
                            }]),
                        );
                        self.emit_delta(output, delta, None);
                    } else if is_thought_part(part) {
                        if let Some(text) = part.get("text").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                            let mut delta = Map::new();
                            delta.insert("reasoning_content".to_string(), json!(text));
                            self.emit_delta(output, delta, None);
                        }
                    } else if let Some(inline) = part.get("inlineData").or_else(|| part.get("inline_data")) {
                        match inline_image_to_chat(inline) {
                            Ok(image) => {
                                let mut delta = Map::new();
                                delta.insert("content".into(), Value::Array(vec![image]));
                                self.emit_delta(output, delta, None);
                            }
                            Err(error) => {
                                self.stream_error = Some(error.to_string());
                                return;
                            }
                        }
                    } else if let Some(text) = part.get("text").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                        let mut delta = Map::new();
                        delta.insert("content".to_string(), json!(text));
                        self.emit_delta(output, delta, None);
                    }
                }
            }
            if let Some(reason) = cand.get("finishReason").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                self.saw_finish = true;
                self.finish_reason = Some(reason.to_string());
                let chat_reason = gemini_finish_reason_to_chat(Some(reason), self.saw_tool_calls);
                self.emit_delta(output, Map::new(), Some(chat_reason));
            }
        }
    }
}

/// 流式 Gemini SSE → Responses SSE 增量转换器（供 launcher 与 protocol_proxy 使用）。
#[derive(Default)]
pub struct GeminiSseToResponsesConverter {
    bridge: GeminiSseToChatSse,
    inner: ChatSseToResponsesConverter,
}

impl GeminiSseToResponsesConverter {
    pub fn with_request(request: &Value) -> Self {
        Self {
            bridge: GeminiSseToChatSse::default(),
            inner: ChatSseToResponsesConverter::with_request(request),
        }
    }

    pub fn push_bytes(&mut self, bytes: &[u8]) -> Vec<u8> {
        if self.inner.has_failed() {
            return Vec::new();
        }
        let chat_bytes = self.bridge.push_bytes(bytes);
        if let Some(error) = self.bridge.stream_error().map(str::to_string) {
            return self.inner.fail(error, Some("upstream_stream_error".to_string()));
        }
        if chat_bytes.is_empty() {
            return Vec::new();
        }
        self.inner.push_bytes(&chat_bytes)
    }

    pub fn finish(&mut self) -> Vec<u8> {
        if self.inner.has_failed() {
            return Vec::new();
        }
        let mut output = Vec::new();
        let chat_tail = self.bridge.finish();
        if let Some(error) = self.bridge.stream_error().map(str::to_string) {
            return self.inner.fail(error, Some("upstream_stream_error".to_string()));
        }
        if !chat_tail.is_empty() {
            output.extend(self.inner.push_bytes(&chat_tail));
        }
        output.extend(self.inner.finish());
        output
    }

    pub fn fail(&mut self, message: String, code: Option<String>) -> Vec<u8> {
        self.inner.fail(message, code)
    }

    pub fn has_terminal_event(&self) -> bool {
        self.bridge.has_terminal_event()
    }

    pub fn has_failed(&self) -> bool {
        self.bridge.has_failed() || self.inner.has_failed()
    }

    pub fn stream_error(&self) -> Option<&str> {
        self.bridge.stream_error()
    }

    pub fn request_usage(&self) -> Option<crate::request_log::RequestUsage> {
        self.inner.request_usage()
    }
}

/// 一次性把整段 Gemini SSE 转成 Responses SSE（非 launcher 路径使用）。
pub fn gemini_sse_to_responses_sse(input: &str, request: &Value) -> Vec<u8> {
    let mut converter = GeminiSseToResponsesConverter::with_request(request);
    let mut output = converter.push_bytes(input.as_bytes());
    output.extend(converter.finish());
    output
}

/// 一次性把整段 Gemini SSE 转成 Chat SSE（压缩聚合器与测试使用）。
pub fn gemini_sse_to_chat_sse(input: &str) -> String {
    let mut converter = GeminiSseToChatSse::default();
    let mut output = converter.push_bytes(input.as_bytes());
    output.extend(converter.finish());
    let mut text = String::from_utf8_lossy(&output).to_string();
    if let Some(error) = converter.stream_error() {
        emit_chat_chunk(
            &mut text,
            &json!({"error":{"message":error, "type":"upstream_stream_error"}}),
        );
    }
    text
}

fn emit_chat_chunk(output: &mut String, chunk: &Value) {
    output.push_str("data: ");
    output.push_str(&chunk.to_string());
    output.push_str("\n\n");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gemini_urls_follow_v1beta_and_exact_hash_rules() {
        assert_eq!(
            gemini_generate_url("https://generativelanguage.googleapis.com", "gemini-2.5-pro", true),
            "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-pro:streamGenerateContent?alt=sse"
        );
        assert_eq!(
            gemini_generate_url("https://generativelanguage.googleapis.com/v1beta/", "models/gemini-2.5-flash", false),
            "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-flash:generateContent"
        );
        assert_eq!(
            gemini_generate_url("https://relay.example.com/custom/endpoint#", "gemini-2.5-pro", true),
            "https://relay.example.com/custom/endpoint"
        );
        assert_eq!(
            gemini_models_url("https://generativelanguage.googleapis.com"),
            "https://generativelanguage.googleapis.com/v1beta/models?pageSize=1000"
        );
        assert_eq!(
            gemini_models_url("https://relay.example.com/google/v1beta/models/gemini-2.5-pro:generateContent"),
            "https://relay.example.com/google/v1beta/models?pageSize=1000"
        );
    }

    #[test]
    fn thought_signature_handles_expire_across_stores_and_bind_the_original_id() {
        let generated = gemini_call_id(&json!({}), &json!({"thoughtSignature":"synthetic"}));
        assert!(generated.len() <= 64);
        assert_eq!(unsign_call_id(&generated).1.as_deref(), Some("synthetic"));
        let old = SigStore::default().insert("call_A", "old");
        let signed = sign_call_id("call_A", "current");
        assert_ne!(old, signed);
        assert_eq!(unsign_call_id(&old), ("call_A".into(), None));
        assert_eq!(unsign_call_id("call_A__gts1__1"), ("call_A".into(), None));
        let forged = signed.replacen("call_A", "call_B", 1);
        assert_eq!(unsign_call_id(&forged), ("call_B".into(), None));
        assert_eq!(
            unsign_call_id(&signed),
            ("call_A".into(), Some("current".into()))
        );
        assert_ne!(sign_call_id("call_A", "current"), signed);
    }

    #[test]
    fn responses_to_gemini_maps_system_tools_thinking_and_signatures() {
        let signed = sign_call_id("call_1", "sig_abc_123");
        let req = json!({
            "model": "gemini-3.5-pro",
            "instructions": "Be concise.",
            "reasoning": { "effort": "medium" },
            "max_output_tokens": 1024,
            "tools": [{
                "type": "function",
                "name": "read_file",
                "description": "Read a file",
                "parameters": {
                    "type": "object",
                    "x-vendor": "drop-me",
                    "properties": {
                        "path": { "type": "string" }
                    },
                    "required": ["path"]
                }
            }],
            "input": [
                { "type": "message", "role": "user", "content": [{ "type": "input_text", "text": "hello" }] },
                { "type": "function_call", "call_id": signed, "name": "read_file", "arguments": "{\"path\":\"a.txt\"}" },
                { "type": "function_call_output", "call_id": signed, "output": "file body" },
                { "type": "message", "role": "user", "content": [{ "type": "input_text", "text": "summarize" }] }
            ]
        });
        let out = responses_to_gemini_request(req).unwrap();
        assert_eq!(out["systemInstruction"]["parts"][0]["text"], "Be concise.");
        // Gemini 3 Pro 没有 medium，提升为 high。
        assert_eq!(out["generationConfig"]["thinkingConfig"]["thinkingLevel"], "HIGH");
        assert_eq!(out["generationConfig"]["thinkingConfig"]["includeThoughts"], true);
        assert_eq!(out["generationConfig"]["maxOutputTokens"], 1024);
        // x-vendor 已清理。
        assert!(out["tools"][0]["functionDeclarations"][0]["parametersJsonSchema"].get("x-vendor").is_none());
        // 4 个独立 turn：user("hello") -> model(functionCall + signature) -> user(functionResponse) -> user("summarize")
        let contents = out["contents"].as_array().unwrap();
        assert_eq!(contents.len(), 4);
        assert_eq!(contents[1]["parts"][0]["functionCall"]["id"], "call_1");
        assert_eq!(contents[1]["parts"][0]["thoughtSignature"], "sig_abc_123");
        assert_eq!(contents[2]["parts"][0]["functionResponse"]["name"], "read_file");
        assert_eq!(contents[2]["parts"][0]["functionResponse"]["id"], "call_1");
        assert_eq!(contents[3]["parts"][0]["text"], "summarize");
    }

    #[test]
    fn tool_history_without_provider_ids_stays_paired_across_turns() {
        for streaming in [false, true] {
            let mut ids = Vec::new();
            for name in ["first", "second"] {
                let completion = json!({"candidates":[{"finishReason":"STOP","content":{"parts":[{
                    "functionCall":{"name":name,"args":{}}, "thoughtSignature":format!("sig_{name}")
                }]}}]});
                let id = if streaming {
                    let stream = gemini_sse_to_chat_sse(&format!("data: {completion}\n\n"));
                    let chunk: Value = serde_json::from_str(
                        stream
                            .lines()
                            .next()
                            .unwrap()
                            .strip_prefix("data: ")
                            .unwrap(),
                    )
                    .unwrap();
                    chunk["choices"][0]["delta"]["tool_calls"][0]["id"].clone()
                } else {
                    gemini_response_to_chat_completion(completion).unwrap()["choices"][0]["message"]
                        ["tool_calls"][0]["id"]
                        .clone()
                };
                ids.push(id.as_str().unwrap().to_string());
            }
            assert_ne!(unsign_call_id(&ids[0]).0, unsign_call_id(&ids[1]).0);
            for [first, second] in [
                [ids[0].clone(), ids[1].clone()],
                [
                    sign_call_id("call_gemini_0", "sig_first"),
                    sign_call_id("call_gemini_0", "sig_second"),
                ],
                ["reused".to_string(), "reused".to_string()],
            ] {
                let converted = responses_to_gemini_request(json!({"input":[
                    {"role":"user","content":"run"},
                    {"type":"function_call","call_id":first,"name":"first","arguments":"{}"},
                    {"type":"function_call_output","call_id":first,"output":"result-1"},
                    {"type":"function_call_output","call_id":first,"output":"duplicate"},
                    {"type":"function_call","call_id":second,"name":"second","arguments":"{}"},
                    {"type":"function_call_output","call_id":second,"output":"result-2"}
                ]}))
                .unwrap();
                let turns = &converted["contents"];
                assert_eq!(turns[2]["parts"].as_array().unwrap().len(), 1);
                assert_eq!(turns[2]["parts"][0]["functionResponse"]["name"], "first");
                assert_eq!(
                    turns[2]["parts"][0]["functionResponse"]["response"]["output"],
                    "result-1"
                );
                assert_eq!(turns[4]["parts"][0]["functionResponse"]["name"], "second");
                assert_eq!(
                    turns[4]["parts"][0]["functionResponse"]["response"]["output"],
                    "result-2"
                );
                if first != "reused" {
                    assert_eq!(turns[1]["parts"][0]["thoughtSignature"], "sig_first");
                    assert_eq!(turns[3]["parts"][0]["thoughtSignature"], "sig_second");
                }
            }
        }
    }

    #[test]
    fn namespace_and_custom_tools_keep_declarations_history_and_choice() {
        let mut request = json!({"tools":[
            {"type":"function","name":"read"},
            {"type":"namespace","name":"files","tools":[
                {"type":"function","name":"read","parameters":{"type":"object","required":["path"]}}
            ]},
            {"type":"custom","name":"cmd"}
        ],"input":[
            {"role":"user","content":"inspect"},
            {"type":"function_call","namespace":"files","name":"read","call_id":"a","arguments":"{}"},
            {"type":"function_call_output","name":"read","call_id":"a","output":"first"},
            {"type":"custom_tool_call","name":"cmd","call_id":"b","input":"date"},
            {"type":"custom_tool_call_output","call_id":"b","output":"second"}
        ]});
        let out = responses_to_gemini_request(request.clone()).unwrap();
        let declarations = out["tools"][0]["functionDeclarations"].as_array().unwrap();
        assert_eq!(declarations.len(), 3);
        let cmd = declarations
            .iter()
            .find(|decl| decl["name"] == "cmd")
            .unwrap();
        assert_eq!(
            cmd["parametersJsonSchema"]["properties"]["input"]["type"],
            "string"
        );
        let contents = &out["contents"];
        assert_eq!(
            contents[1]["parts"][0]["functionCall"]["name"],
            "files__read"
        );
        assert_eq!(
            contents[2]["parts"][0]["functionResponse"]["name"],
            "files__read"
        );
        assert_eq!(
            contents[3]["parts"][0]["functionCall"]["args"]["input"],
            "date"
        );
        assert_eq!(
            contents[4]["parts"][0]["functionResponse"]["response"]["output"],
            "second"
        );
        let chat = gemini_response_to_chat_completion(json!({"candidates":[{
            "finishReason":"STOP", "content":{"parts":[
                {"functionCall":{"name":"files__read","args":{"path":"file"}}},
                {"functionCall":{"name":"cmd","args":{"input":"date"}}}
            ]}
        }]}))
        .unwrap();
        let mut incremental = request.clone();
        let definitions = incremental["tools"].take();
        incremental["input"]
            .as_array_mut()
            .unwrap()
            .insert(0, json!({"type":"additional_tools","tools":definitions}));
        let projected = responses_to_gemini_request(incremental.clone()).unwrap();
        assert_eq!(projected["tools"], out["tools"]);
        let reply =
            crate::protocol_proxy::chat_completion_to_response_with_request(chat, &incremental)
                .unwrap();
        assert_eq!(reply["output"][0]["name"], "read");
        assert_eq!(reply["output"][0]["namespace"], "files");
        assert_eq!(reply["output"][1]["type"], "custom_tool_call");
        assert_eq!(reply["output"][1]["input"], "date");
        for (choice, expected) in [
            (
                json!({"type":"function","namespace":"files","name":"read"}),
                "files__read",
            ),
            (json!({"type":"custom","name":"cmd"}), "cmd"),
        ] {
            request["tool_choice"] = choice;
            let out = responses_to_gemini_request(request.clone()).unwrap();
            assert_eq!(
                out["toolConfig"]["functionCallingConfig"]["allowedFunctionNames"],
                json!([expected])
            );
            assert_eq!(out["tools"][0]["functionDeclarations"][0]["name"], expected);
        }
        request["tool_choice"] = json!({"type":"allowed_tools","mode":"required","tools":[
            {"type":"custom","name":"cmd"},
            {"type":"function","function":{"namespace":"files","name":"read"}}
        ]});
        let out = responses_to_gemini_request(request.clone()).unwrap();
        assert_eq!(
            out["toolConfig"]["functionCallingConfig"]["allowedFunctionNames"],
            json!(["cmd", "files__read"])
        );

        request["tools"][0]["name"] = json!("files__read");
        assert!(responses_to_gemini_request(request.clone()).is_err());
        request["tool_choice"] = json!({"type":"function","namespace":"files","name":"read"});
        request["tools"].as_array_mut().unwrap().remove(1);
        assert!(responses_to_gemini_request(request).is_err());
    }

    #[test]
    fn schema_literal_booleans_survive_function_and_response_conversion() {
        let flag = json!({"type":"boolean","default":false,"const":true,"enum":[true,false],
            "examples":[{"x-data":true,"items":false}]});
        let schema = json!({"type":"object","properties":{"flag":flag,"ignore":false},
            "additionalProperties":false,"$defs":{"inner":{"anyOf":[{"x-remove":true,"default":false},true]}}});
        let result = responses_to_gemini_request(json!({
            "tools":[{"type":"function","name":"lookup","parameters":schema}],
            "text":{"format":{"type":"json_schema","schema":schema}}
        }))
        .unwrap();
        for converted in [
            &result["tools"][0]["functionDeclarations"][0]["parametersJsonSchema"],
            &result["generationConfig"]["responseJsonSchema"],
        ] {
            assert_eq!(converted["properties"]["flag"], flag);
            assert!(converted["properties"].get("ignore").is_none());
            assert_eq!(converted["additionalProperties"], false);
            assert_eq!(
                converted["$defs"]["inner"]["anyOf"],
                json!([{"default":false},{}])
            );
        }
    }

    #[test]
    fn gemini_blocks_and_invalid_function_calls_fail_with_the_reason() {
        for (reason, upstream) in [
            (
                "SAFETY",
                json!({"promptFeedback":{"blockReason":"SAFETY","blockReasonMessage":"denied"}}),
            ),
            (
                "MALFORMED_FUNCTION_CALL",
                json!({"candidates":[{"finishReason":"MALFORMED_FUNCTION_CALL","finishMessage":"denied"}]}),
            ),
        ] {
            let error = gemini_response_to_chat_completion(upstream.clone())
                .unwrap_err()
                .to_string();
            assert!(error.contains(reason) && error.contains("denied"));
            let mut converter = GeminiSseToResponsesConverter::default();
            let mut result = converter.push_bytes(format!("data: {upstream}\n\n").as_bytes());
            result.extend(converter.finish());
            let text = String::from_utf8(result).unwrap();
            assert!(converter.has_failed());
            assert!(text.contains(reason) && text.contains("denied"));
            assert!(!text.contains("event: response.completed"));
            assert_eq!(text.matches("event: response.failed").count(), 1);
        }
    }

    #[test]
    fn gemini_thinking_config_maps_persistent_and_ultra_to_highest_tier() {
        for effort in ["persistent", "ultra"] {
            let gen4 = responses_to_gemini_request(json!({
                "model": "gemini-4-hydrogen",
                "reasoning": { "effort": effort },
                "input": "hi",
            }))
            .unwrap();
            assert_eq!(
                gen4["generationConfig"]["thinkingConfig"]["thinkingLevel"],
                "XHIGH",
                "Gemini 4 {effort}"
            );
            let gen25 = responses_to_gemini_request(json!({
                "model": "gemini-2.5-pro",
                "reasoning": { "effort": effort },
                "input": "hi",
            }))
            .unwrap();
            assert_eq!(
                gen25["generationConfig"]["thinkingConfig"]["thinkingBudget"],
                16384,
                "Gemini 2.5 {effort}"
            );
        }
    }

    #[test]
    fn gemini4_thinking_levels_match_each_model_and_use_generate_content_enum_values() {
        for model in [
            "gemini-helium",
            "gemini-helium-cyber-permissive",
            "gemini-4-neon",
            "gemini-4-neon-cyber-permissive",
            "gemini-4-hydrogen",
        ] {
            for effort in ["low", "medium", "high", "xhigh"] {
                let request = responses_to_gemini_request(json!({
                    "model": model,
                    "reasoning": { "effort": effort },
                    "input": "hi",
                }))
                .unwrap();
                assert_eq!(
                    request["generationConfig"]["thinkingConfig"]["thinkingLevel"],
                    effort.to_ascii_uppercase(),
                    "{model} / {effort}"
                );
            }
        }

        for model in [
            "gemini-4-carbon",
            "gemini-4-carbon-cyber-permissive",
            "gemini-4-argon",
            "gemini-4-argon-cyber-permissive",
        ] {
            for effort in ["low", "medium", "high"] {
                let request = responses_to_gemini_request(json!({
                    "model": model,
                    "reasoning": { "effort": effort },
                    "input": "hi",
                }))
                .unwrap();
                assert_eq!(
                    request["generationConfig"]["thinkingConfig"]["thinkingLevel"],
                    effort.to_ascii_uppercase(),
                    "{model} / {effort}"
                );
            }
            let request = responses_to_gemini_request(json!({
                "model": model,
                "reasoning": { "effort": "xhigh" },
                "input": "hi",
            }))
            .unwrap();
            assert_eq!(
                request["generationConfig"]["thinkingConfig"]["thinkingLevel"],
                "HIGH",
                "{model} 不应发送官方不支持的 xhigh"
            );
        }

        for model in ["gemini-helium", "gemini-helium-cyber-permissive"] {
            let request = responses_to_gemini_request(json!({
                "model": model,
                "reasoning": { "effort": "minimal" },
                "input": "hi",
            }))
            .unwrap();
            assert_eq!(
                request["generationConfig"]["thinkingConfig"]["thinkingLevel"],
                "MINIMAL",
                "{model} 支持 MINIMAL"
            );
        }
    }

    #[test]
    fn current_gemini_models_ignore_sampling_and_respect_single_request_output_caps() {
        for model in [
            "gemini-helium",
            "gemini-helium-cyber-permissive",
            "gemini-4-neon",
            "gemini-4-neon-cyber-permissive",
            "gemini-4-hydrogen",
            "gemini-4-carbon",
            "gemini-4-carbon-cyber-permissive",
            "gemini-4-argon",
            "gemini-4-argon-cyber-permissive",
        ] {
            let non_stream_limit = if model.contains("carbon") || model.contains("argon") {
                32_768
            } else {
                65_536
            };
            for (is_stream, expected_limit) in [(false, non_stream_limit), (true, 65_536)] {
                let request = responses_to_gemini_request_with_streaming(
                    json!({
                        "model": model,
                        "temperature": 0.4,
                        "top_p": 0.8,
                        "max_output_tokens": 1_048_576,
                        "input": "hi",
                    }),
                    is_stream,
                )
                .unwrap();
                assert_eq!(
                    request["generationConfig"]["maxOutputTokens"],
                    expected_limit,
                    "{model} / stream={is_stream}"
                );
                assert!(
                    request["generationConfig"].get("temperature").is_none(),
                    "{model} must omit ignored temperature"
                );
                assert!(
                    request["generationConfig"].get("topP").is_none(),
                    "{model} must omit ignored topP"
                );
            }
        }
    }

    #[test]
    fn unsigned_function_call_gets_skip_signature_and_missing_response_is_paired() {
        let req = json!({
            "model": "gemini-2.5-flash",
            "input": [
                { "type": "message", "role": "user", "content": "run tool" },
                { "type": "function_call", "call_id": "call_raw", "name": "ping", "arguments": "{}" }
            ]
        });
        let out = responses_to_gemini_request(req).unwrap();
        let contents = out["contents"].as_array().unwrap();
        assert_eq!(contents[1]["parts"][0]["thoughtSignature"], SKIP_THOUGHT_SIGNATURE);
        // 自动补齐中断的 functionResponse，且末尾不是 model turn。
        assert_eq!(contents.last().unwrap()["role"], "user");
        assert_eq!(contents[2]["parts"][0]["functionResponse"]["id"], "call_raw");
    }

    #[test]
    fn gemini_sse_stream_converts_thought_text_tool_call_and_usage_to_responses() {
        let sse = concat!(
            "data: {\"responseId\":\"resp_1\",\"modelVersion\":\"gemini-2.5-pro\",\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"thinking...\",\"thought\":true}]}}]}\n\n",
            "data: {\"responseId\":\"resp_1\",\"modelVersion\":\"gemini-2.5-pro\",\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"Hello \"},{\"functionCall\":{\"id\":\"fc_1\",\"name\":\"lookup\",\"args\":{\"q\":\"hi\"}},\"thoughtSignature\":\"sig_xyz\"}]}}]}\n\n",
            "data: {\"responseId\":\"resp_1\",\"modelVersion\":\"gemini-2.5-pro\",\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":10,\"candidatesTokenCount\":5,\"thoughtsTokenCount\":3,\"cachedContentTokenCount\":4,\"totalTokenCount\":18}}\n\n"
        );
        let request = json!({ "model": "gemini-2.5-pro" });
        let responses_sse = String::from_utf8(gemini_sse_to_responses_sse(sse, &request)).unwrap();
        assert!(responses_sse.contains("response.reasoning_summary_text.delta") || responses_sse.contains("thinking..."));
        assert!(responses_sse.contains("Hello "));
        assert!(responses_sse.contains("lookup"));
        assert!(responses_sse.contains("response.completed"));
        // 确认 thoughtSignature 已编码进 call_id 且可以还原。
        let start = responses_sse.find("fc_1__gts").expect("signed call_id in stream");
        let end = responses_sse[start..].find('"').unwrap() + start;
        let (clean, sig) = unsign_call_id(&responses_sse[start..end]);
        assert_eq!(clean, "fc_1");
        assert_eq!(sig.as_deref(), Some("sig_xyz"));
    }

    #[test]
    fn gemini_non_stream_json_converts_to_chat_completion() {
        let raw = json!({
            "responseId": "r1",
            "modelVersion": "gemini-2.5-pro",
            "candidates": [{
                "content": {
                    "role": "model",
                    "parts": [
                        { "text": "plan", "thought": true },
                        { "text": "answer" }
                    ]
                },
                "finishReason": "STOP"
            }],
            "usageMetadata": {
                "promptTokenCount": 12,
                "candidatesTokenCount": 4,
                "thoughtsTokenCount": 2,
                "totalTokenCount": 18
            }
        });
        let chat = gemini_response_to_chat_completion(raw).unwrap();
        assert_eq!(chat["choices"][0]["message"]["content"], "answer");
        assert_eq!(chat["choices"][0]["message"]["reasoning_content"], "plan");
        assert_eq!(chat["choices"][0]["finish_reason"], "stop");
        assert_eq!(chat["usage"]["prompt_tokens"], 12);
        assert_eq!(chat["usage"]["completion_tokens"], 6);
        assert_eq!(chat["usage"]["completion_tokens_details"]["reasoning_tokens"], 2);
    }

    #[test]
    fn responses_to_gemini_preserves_plaintext_agent_message_and_rejects_opaque() {
        // #3510：Multi-Agent v2 确认明文形态的 agent_message 转为 user 消息保留任务内容。
        let plaintext = json!({
            "model": "gemini-2.5-pro",
            "input": [{
                "type": "agent_message",
                "author": "parent",
                "recipient": "worker",
                "content": [
                    { "type": "input_text", "text": "Agent task\nPayload:" },
                    { "type": "encrypted_content", "encrypted_content": "请检查 src/main.rs 的错误处理" }
                ]
            }]
        });
        let converted = responses_to_gemini_request(plaintext).expect("明文 agent_message 应转换成功");
        let turns = converted["contents"].as_array().unwrap();
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0]["role"], "user");
        let joined: String = turns[0]["parts"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|part| part["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(joined.contains("From parent to worker"), "{joined}");
        assert!(joined.contains("请检查 src/main.rs 的错误处理"), "{joined}");

        // 顶层含 encrypted_content 或内部为 opaque 密文时 fail-closed，不得静默丢弃。
        let opaque = json!({
            "model": "gemini-2.5-pro",
            "input": [{
                "type": "agent_message",
                "content": [
                    { "type": "input_text", "text": "Agent task\nPayload:" },
                    {
                        "type": "encrypted_content",
                        "encrypted_content": "gAAAAABn8x7y9z0a1b2c3d4e5f6g7h8i9j0k1l2m3n4o5p6q7r8s9t0u1v2w3x4y5z6A7B8C9D0E1F2G3H4I5J6K7L8M9N0=="
                    }
                ]
            }]
        });
        let err = responses_to_gemini_request(opaque).expect_err("opaque 密文必须报错");
        assert!(
            err.downcast_ref::<crate::protocol_proxy::UnsupportedEncryptedAgentContent>()
                .is_some(),
            "应返回 UnsupportedEncryptedAgentContent：{err:#}"
        );

        let top_level_encrypted = json!({
            "model": "gemini-2.5-pro",
            "input": [{
                "type": "agent_message",
                "encrypted_content": "secret",
                "content": [{ "type": "input_text", "text": "hello" }]
            }]
        });
        assert!(responses_to_gemini_request(top_level_encrypted).is_err());
    }

    #[test]
    fn gemini_3_8_thinking_config_respects_disabled_effort_and_summary() {
        let req_none = json!({
            "model": "gemini-3.8-flash",
            "reasoning": { "effort": "none" },
            "input": [{ "type": "message", "role": "user", "content": "hi" }]
        });
        let out_none = responses_to_gemini_request(req_none).unwrap();
        assert_eq!(
            out_none["generationConfig"]["thinkingConfig"],
            json!({ "includeThoughts": false, "thinkingLevel": "MINIMAL" })
        );

        let req_summary_none = json!({
            "model": "gemini-3.8-flash",
            "reasoning": { "effort": "medium", "summary": "none" },
            "input": [{ "type": "message", "role": "user", "content": "hi" }]
        });
        let out_summary_none = responses_to_gemini_request(req_summary_none).unwrap();
        assert_eq!(
            out_summary_none["generationConfig"]["thinkingConfig"],
            json!({ "includeThoughts": false, "thinkingLevel": "MEDIUM" })
        );
    }

    #[test]
    fn gemini_3_8_mixed_thought_and_text_parts_stay_separated() {
        let sse = concat!(
            "data: {\"responseId\":\"resp_38\",\"modelVersion\":\"gemini-3.8-flash\",\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"先分析\",\"thought\":true,\"thoughtSignature\":\"sig_t\"},{\"text\":\"正式回答\",\"thoughtSignature\":\"sig_a\"}]}}]}\n\n",
            "data: {\"responseId\":\"resp_38\",\"modelVersion\":\"gemini-3.8-flash\",\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"补充思考\",\"thought\":\"true\"},{\"text\":\"继续正文\"}]},\"finishReason\":\"STOP\"}]}\n\n"
        );
        let chat_sse = gemini_sse_to_chat_sse(sse);
        assert!(chat_sse.contains("\"reasoning_content\":\"先分析\""), "{chat_sse}");
        assert!(chat_sse.contains("\"reasoning_content\":\"补充思考\""), "{chat_sse}");
        assert!(chat_sse.contains("\"content\":\"正式回答\""), "{chat_sse}");
        assert!(chat_sse.contains("\"content\":\"继续正文\""), "{chat_sse}");
        assert!(!chat_sse.contains("\"content\":\"先分析\""), "{chat_sse}");
        assert!(!chat_sse.contains("\"content\":\"补充思考\""), "{chat_sse}");

        let non_stream = gemini_response_to_chat_completion(json!({
            "responseId": "r38",
            "modelVersion": "gemini-3.8-flash",
            "candidates": [{
                "content": {
                    "role": "model",
                    "parts": [
                        { "text": "内部推理", "thought": "true", "thoughtSignature": "s1" },
                        { "text": "最终结论", "thoughtSignature": "s2" }
                    ]
                },
                "finishReason": "STOP"
            }]
        }))
        .unwrap();
        assert_eq!(non_stream["choices"][0]["message"]["reasoning_content"], "内部推理");
        assert_eq!(non_stream["choices"][0]["message"]["content"], "最终结论");
    }
}
