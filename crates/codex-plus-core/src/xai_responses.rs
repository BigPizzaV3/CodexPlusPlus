//! 发往 xAI Responses 接口（api.x.ai 与 SuperGrok 订阅代理）前的请求整理。
//!
//! xAI 的 Responses 只认自己那套工具类型和字段，Codex 的请求里有不少它会整包拒绝的东西：
//! custom 工具（apply_patch / exec）、namespace（MCP 工具分组）、客户端执行的 tool_search、
//! 根不是 object 的函数参数、`required: null`、带 `content: null` 的 reasoning、
//! agent_message 等。这里一次整理干净，并记下工具改写（[`ToolAdaptation`]），
//! 响应侧由 `responses_exec` / `responses_exec_sse` 按它还原成 Codex 认的形式。

use std::collections::{BTreeMap, BTreeSet};

use anyhow::Result;
use serde_json::{Map, Value, json};

use crate::protocol_proxy::{UnsupportedToolChoice, chat_function_name, chat_function_namespace};
use crate::responses_exec::{
    TOOL_SEARCH_NAME, ToolAdaptation, adapt_request_for, flat_tool_name,
    tool_adaptation_without_custom_types,
};

/// xAI Responses 接受的工具类型，取自它 422 报错里列出的 expected 列表。
const XAI_TOOL_TYPES: &[&str] = &[
    "function",
    "web_search",
    "x_search",
    "image_generation",
    "collections_search",
    "file_search",
    "code_execution",
    "code_interpreter",
    "mcp",
    "shell",
    "tool_search",
];

/// xAI 的 `include` 只认这一项。
const XAI_INCLUDE: &str = "reasoning.encrypted_content";

/// 联合类型嵌套时最多往里折叠几层。
const MAX_UNION_DEPTH: usize = 8;

/// SuperGrok 订阅代理按 `x-grok-conv-id` 认出同一段对话（命中缓存），
/// 官方 CLI 取请求里的 `prompt_cache_key`。api.x.ai 不加。
pub(crate) fn with_conversation_header(
    mut relay: crate::settings::RelayProfile,
    body: &Value,
) -> crate::settings::RelayProfile {
    const HEADER: &str = "x-grok-conv-id";
    let subscription_proxy = reqwest::Url::parse(relay.base_url.trim())
        .ok()
        .and_then(|url| url.host_str().map(str::to_ascii_lowercase))
        .is_some_and(|host| host == "grok.com" || host.ends_with(".grok.com"));
    let Some(key) = body
        .get("prompt_cache_key")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|key| !key.is_empty())
    else {
        return relay;
    };
    if subscription_proxy
        && !relay
            .custom_headers
            .iter()
            .any(|header| header.key.trim().eq_ignore_ascii_case(HEADER))
    {
        relay
            .custom_headers
            .push(crate::settings::RelayHeaderKeyValue {
                key: HEADER.to_string(),
                value: key.to_string(),
            });
    }
    relay
}

/// 整理请求体，返回整理后的请求和响应还原需要的工具改写记录。
pub(crate) fn shape_request(mut body: Value) -> Result<(Value, ToolAdaptation)> {
    expand_search_history(&mut body)?;
    let selected = restrict_tools(&mut body)?;
    let tool_search = tool_search_as_function(&mut body);
    let mut adaptation = tool_adaptation_without_custom_types(&body);
    // 兼容旧请求中 functions 下的裸函数名，但显式选择时需要还原原命名空间。
    for (flat, original) in selected {
        if adaptation.custom.contains(&flat) || (tool_search && flat == TOOL_SEARCH_NAME) {
            return Err(UnsupportedToolChoice("xAI 无法区分同名的工具和历史调用").into());
        }
        adaptation.namespaced.insert(flat, original);
    }
    adaptation.tool_search = tool_search;
    let mut body = adapt_request_for(body, &adaptation)?;
    let dropped = tidy_tools(&mut body);
    if !dropped.is_empty() {
        let _ = crate::diagnostic_log::append_diagnostic_log(
            "xai_responses.unsupported_tools_dropped",
            json!({ "toolTypes": dropped }),
        );
    }
    tidy_tool_choice(&mut body)?;
    tidy_include(&mut body);
    tidy_input(&mut body);
    Ok((body, adaptation))
}

fn is_client_search(tool: &Value) -> bool {
    tool["type"] == TOOL_SEARCH_NAME && tool["execution"] == "client"
}

/// 过滤后才改写声明，避免把普通的同名 function 误作客户端检索。
fn tool_search_as_function(body: &mut Value) -> bool {
    let mut search = false;
    if let Some(Value::Array(tools)) = body.get_mut("tools") {
        for tool in tools.iter_mut().filter(|tool| is_client_search(tool)) {
            let mut function = json!({"type":"function", "name":TOOL_SEARCH_NAME});
            for key in ["description", "parameters"] {
                if let Some(value) = tool.get(key) {
                    function[key] = value.clone();
                }
            }
            *tool = function;
            search = true;
        }
    }
    if search && body["tool_choice"]["type"] == TOOL_SEARCH_NAME {
        body["tool_choice"] = json!({"type":"function", "name":TOOL_SEARCH_NAME});
    }
    search
}

/// 补充声明也要经过同一次选择过滤，不能将未过滤的 additional_tools 留在历史中。
fn expand_search_history(body: &mut Value) -> Result<()> {
    let mut additional = Vec::new();
    let mut found = Vec::new();
    if let Some(Value::Array(items)) = body.get_mut("input") {
        for item in items.iter_mut() {
            match item.get("type").and_then(Value::as_str) {
                Some("additional_tools") => {
                    let tools = item["tools"]
                        .as_array_mut()
                        .ok_or(UnsupportedToolChoice("additional_tools 缺少工具列表"))?;
                    additional.append(tools);
                }
                Some("tool_search_call") => {
                    let arguments = item.get("arguments").cloned().unwrap_or_else(|| json!({}));
                    let arguments = match arguments {
                        Value::String(text) => text,
                        other => other.to_string(),
                    };
                    *item = json!({
                        "type": "function_call",
                        "call_id": item.get("call_id").cloned().unwrap_or(Value::Null),
                        "name": TOOL_SEARCH_NAME,
                        "arguments": arguments,
                    });
                }
                Some("tool_search_output") => {
                    let mut tools = item
                        .get("tools")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    tools.iter_mut().for_each(undefer);
                    let summary = search_found(&tools);
                    found.extend(tools);
                    *item = json!({
                        "type": "function_call_output",
                        "call_id": item.get("call_id").cloned().unwrap_or(Value::Null),
                        "output": summary,
                    });
                }
                _ => {}
            }
        }
        items.retain(|item| item["type"] != "additional_tools");
    }
    if !additional.is_empty() {
        if body["tools"].is_null() {
            body["tools"] = json!([]);
        }
        let tools = body["tools"]
            .as_array_mut()
            .ok_or(UnsupportedToolChoice("xAI 工具声明必须是数组"))?;
        for tool in additional {
            add_tool(tools, tool);
        }
    }
    if let Some(Value::Array(tools)) = body.get_mut("tools")
        && tools.iter().any(is_client_search)
    {
        for tool in found {
            add_tool(tools, tool);
        }
    }
    Ok(())
}

/// 去掉检索到的工具及其 namespace 子工具上的 `defer_loading`。
fn undefer(tool: &mut Value) {
    if let Some(object) = tool.as_object_mut() {
        object.remove("defer_loading");
    }
    if let Some(Value::Array(children)) = tool.get_mut("tools") {
        for child in children.iter_mut().filter_map(Value::as_object_mut) {
            child.remove("defer_loading");
        }
    }
}

/// 检索结果给模型看的文字：现在能调的工具，按它在请求里的名字列出。
fn search_found(tools: &[Value]) -> String {
    let mut names = Vec::new();
    for tool in tools {
        let name = tool.get("name").and_then(Value::as_str).unwrap_or_default();
        match tool.get("type").and_then(Value::as_str) {
            Some("function") if !name.is_empty() => names.push(name.to_owned()),
            Some("namespace") => {
                for child in tool
                    .get("tools")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    let child_name = child
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    if child.get("type").and_then(Value::as_str) == Some("function")
                        && !child_name.is_empty()
                    {
                        names.push(flat_tool_name(name, child_name));
                    }
                }
            }
            _ => {}
        }
    }
    if names.is_empty() {
        "No tools matched the search.".to_string()
    } else {
        format!(
            "These tools are now available to call: {}",
            names.join(", ")
        )
    }
}

/// 同名工具只加一次；同名 namespace 再出现时补上它缺的子工具。
fn add_tool(tools: &mut Vec<Value>, tool: Value) {
    let key = tool_key(&tool);
    let Some(existing) = tools.iter_mut().find(|existing| tool_key(existing) == key) else {
        tools.push(tool);
        return;
    };
    let both_namespaces = [&*existing, &tool]
        .iter()
        .all(|value| value.get("type").and_then(Value::as_str) == Some("namespace"));
    if !both_namespaces {
        return;
    }
    let more = tool
        .get("tools")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if let Some(Value::Array(children)) = existing.get_mut("tools") {
        for child in more {
            let name = child.get("name");
            if !children.iter().any(|known| known.get("name") == name) {
                children.push(child);
            }
        }
    }
}

fn tool_key(tool: &Value) -> (&str, &str, &str) {
    (
        tool["type"].as_str().unwrap_or_default(),
        chat_function_name(tool).unwrap_or_default(),
        tool["server_label"].as_str().unwrap_or_default(),
    )
}

/// 工具声明整理：去掉 xAI 不认的类型、web_search 的 `external_web_access`，
/// 函数参数根折叠成普通 object，删掉 schema 里的 `required: null`。返回去掉的类型。
fn tidy_tools(body: &mut Value) -> Vec<String> {
    let Some(Value::Array(tools)) = body.get_mut("tools") else {
        return Vec::new();
    };
    let mut dropped = Vec::new();
    tools.retain(|tool| {
        let kind = tool.get("type").and_then(Value::as_str).unwrap_or_default();
        let supported = XAI_TOOL_TYPES.contains(&kind);
        if !supported {
            dropped.push(kind.to_string());
        }
        supported
    });
    for tool in tools.iter_mut() {
        let Some(object) = tool.as_object_mut() else {
            continue;
        };
        object.remove("external_web_access");
        if let Some(Value::Object(parameters)) = object.get_mut("parameters") {
            fold_object_root(parameters);
        }
        if let Some(parameters) = object.get_mut("parameters") {
            drop_null_required(parameters);
        }
    }
    dropped
}

/// 先在原始声明上按类型、命名空间和函数名筛选，再由适配层展开名称。
/// 同名的顶层函数不能代替调用方指定的命名空间子函数。
fn restrict_tools(body: &mut Value) -> Result<BTreeMap<String, (String, String)>> {
    let mut choice = body["tool_choice"].clone();
    if !choice.is_object() {
        return Ok(BTreeMap::new());
    }
    let selectors = if choice["type"] == "allowed_tools" {
        let allowed = choice.get("allowed_tools").unwrap_or(&choice);
        let mode = crate::protocol_proxy::allowed_tool_mode(&choice)?;
        body["tool_choice"] = json!(mode);
        allowed["tools"]
            .as_array()
            .cloned()
            .ok_or(UnsupportedToolChoice("allowed_tools 缺少工具列表"))?
    } else {
        if choice["type"] == "function" && choice.get("function").is_some() {
            choice = json!({"type":"function", "name":chat_function_name(&choice),
                "namespace":chat_function_namespace(&choice)});
            body["tool_choice"] = choice.clone();
        }
        vec![choice]
    };

    let mut selected = BTreeMap::new();
    let mut collision = false;
    let mut matches = |tool: &Value, namespace: &str| {
        let kind = tool["type"].as_str().unwrap_or_default();
        let name = chat_function_name(tool);
        let allowed = selectors.iter().any(|selector| {
            selector["type"] == kind
                && chat_function_namespace(selector) == namespace
                && match kind {
                    "function" | "custom" => {
                        name.is_some_and(|n| !n.is_empty()) && name == chat_function_name(selector)
                    }
                    _ => ["name", "server_label"].iter().all(|key| {
                        selector
                            .get(*key)
                            .is_none_or(|value| tool.get(*key) == Some(value))
                    }),
                }
        });
        if allowed && (matches!(kind, "function" | "custom") || is_client_search(tool)) {
            let name = if is_client_search(tool) {
                TOOL_SEARCH_NAME
            } else {
                name.unwrap_or_default()
            };
            let flat = if namespace.is_empty() {
                name.to_owned()
            } else {
                flat_tool_name(namespace, name)
            };
            collision |= selected
                .insert(flat, (namespace.to_owned(), name.to_owned()))
                .is_some();
        }
        allowed
    };
    if let Some(Value::Array(tools)) = body.get_mut("tools") {
        tools.retain_mut(|tool| {
            if tool["type"] != "namespace" {
                return matches(tool, "");
            }
            let Some(namespace) = tool["name"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
            else {
                return false;
            };
            let Some(Value::Array(children)) = tool.get_mut("tools") else {
                return false;
            };
            children.retain(|child| child["type"] == "function" && matches(child, &namespace));
            !children.is_empty()
        });
    }
    if collision {
        return Err(UnsupportedToolChoice("xAI 工具选择展开后存在同名函数").into());
    }
    selected.retain(|_, (namespace, _)| !namespace.is_empty());
    Ok(selected)
}

fn tidy_tool_choice(body: &mut Value) -> Result<()> {
    let tools = body["tools"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let choice = &body["tool_choice"];
    if choice.is_object()
        && !tools.iter().any(|tool| {
            tool["type"] == choice["type"]
                && chat_function_name(choice)
                    .is_none_or(|name| chat_function_name(tool) == Some(name))
        })
    {
        return Err(UnsupportedToolChoice("xAI 无法使用指定工具").into());
    }
    if tools.is_empty() {
        if choice == "required" {
            return Err(UnsupportedToolChoice("xAI 没有可用的必选工具").into());
        }
        if let Some(object) = body.as_object_mut() {
            object.remove("tool_choice");
        }
    }
    Ok(())
}

/// `include` 只保留 xAI 支持的 `reasoning.encrypted_content`（跨轮携带加密推理要用），
/// 其余（如 `output.encrypted_content`）会让整个请求 400；剩不下就整个去掉。
fn tidy_include(body: &mut Value) {
    let Some(object) = body.as_object_mut() else {
        return;
    };
    let kept = object
        .get("include")
        .and_then(Value::as_array)
        .map(|include| {
            include
                .iter()
                .filter(|value| value.as_str() == Some(XAI_INCLUDE))
                .cloned()
                .collect::<Vec<_>>()
        });
    match kept {
        Some(kept) if !kept.is_empty() => {
            object.insert("include".to_string(), Value::Array(kept));
        }
        _ => {
            object.remove("include");
        }
    }
}

/// 历史整理：reasoning 的 `content: null` 会让 xAI 解不开同条里的加密推理（第二轮起 400），
/// 去掉；agent_message（子代理的任务或回复）xAI 不认，改成 user 消息。
fn tidy_input(body: &mut Value) {
    let Some(Value::Array(items)) = body.get_mut("input") else {
        return;
    };
    for item in items.iter_mut() {
        if item.get("type").and_then(Value::as_str) == Some("reasoning")
            && item.get("content").is_some_and(Value::is_null)
            && let Some(object) = item.as_object_mut()
        {
            object.remove("content");
        }
        if let Some(message) = agent_message_as_user(item) {
            *item = message;
        }
    }
}

/// 把去程的明文任务和回程的文本结果（#3519）转成 user 消息，并标出发送方和接收方。
/// 顶层加密的、空的、载荷 opaque 的或含其他类型内容的保持原样。
pub(crate) fn agent_message_as_user(item: &Value) -> Option<Value> {
    if item.get("type").and_then(Value::as_str) != Some("agent_message")
        || item.get("encrypted_content").is_some()
    {
        return None;
    }
    let content = item.get("content")?;
    let parts = content.as_array()?;
    if parts.is_empty() {
        return None;
    }
    let confirmed_plaintext =
        crate::protocol_proxy::agent_message_has_confirmed_plaintext_shape(content);
    let mut body_parts = Vec::with_capacity(parts.len());
    for part in parts {
        match part.get("type").and_then(Value::as_str) {
            Some("input_text")
                if part.get("encrypted_content").is_none()
                    && part.get("text").is_some_and(Value::is_string) =>
            {
                body_parts.push(part.clone());
            }
            Some("output_text")
                if confirmed_plaintext
                    && part.get("encrypted_content").is_none()
                    && part.get("text").is_some_and(Value::is_string) =>
            {
                body_parts.push(json!({ "type": "input_text", "text": part["text"] }));
            }
            Some("input_image")
                if part.get("encrypted_content").is_none()
                    && part.get("image_url").is_some_and(Value::is_string) =>
            {
                body_parts.push(part.clone());
            }
            Some("encrypted_content") if confirmed_plaintext => {
                let value = crate::protocol_proxy::readable_agent_payload(part)?;
                body_parts.push(json!({ "type": "input_text", "text": value }));
            }
            _ => return None,
        }
    }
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
    let mut content = Vec::with_capacity(body_parts.len() + 1);
    if !header.is_empty() {
        content.push(json!({ "type": "input_text", "text": format!("{header}\n\n") }));
    }
    content.extend(body_parts);
    Some(json!({ "type": "message", "role": "user", "content": content }))
}

/// xAI 要求函数参数根是不带 anyOf / oneOf / allOf 的普通 object
/// （Codex 桌面版的 automation_update 就是对象的 anyOf）。
/// allOf 各支全部合并；anyOf / oneOf 合并各对象分支的属性，各分支都必填的字段保持必填。
/// 分支本身是联合时先折叠，同一字段在不同分支 schema 不同时取它们的 anyOf。
fn fold_object_root(schema: &mut Map<String, Value>) -> bool {
    let root = Value::Object(schema.clone());
    fold_object_root_in(&root, schema, 0)
}

fn fold_object_root_in(root: &Value, schema: &mut Map<String, Value>, depth: usize) -> bool {
    let is_union = ["anyOf", "oneOf", "allOf"]
        .iter()
        .any(|key| schema.contains_key(*key));
    if schema.get("type").and_then(Value::as_str) == Some("object") && !is_union {
        return false;
    }
    let mut properties = schema
        .get("properties")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut required = schema
        .get("required")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if let Some(Value::Array(branches)) = schema.remove("allOf") {
        for branch in branches
            .iter()
            .filter_map(|branch| object_branch(root, branch, depth))
        {
            for (key, value) in branch
                .get("properties")
                .and_then(Value::as_object)
                .into_iter()
                .flatten()
            {
                properties
                    .entry(key.clone())
                    .or_insert_with(|| value.clone());
            }
            required.extend(
                branch
                    .get("required")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default(),
            );
        }
    }
    let mut branches = Vec::new();
    for key in ["anyOf", "oneOf"] {
        let Some(Value::Array(list)) = schema.remove(key) else {
            continue;
        };
        for branch in &list {
            let Some(branch) = object_branch(root, branch, depth) else {
                continue;
            };
            if branch.get("type").and_then(Value::as_str) != Some("object")
                && !branch.contains_key("properties")
            {
                continue;
            }
            branches.push(branch);
        }
    }
    // 各分支都必填的字段；以及根上没有、由分支带来的字段的各种 schema
    let mut common: Vec<Value> = Vec::new();
    let mut from_branches: Vec<(String, Vec<Value>)> = Vec::new();
    for (index, branch) in branches.iter().enumerate() {
        if let Some(branch_properties) = branch.get("properties").and_then(Value::as_object) {
            let mut keys = branch_properties.keys().collect::<Vec<_>>();
            keys.sort();
            for key in keys {
                if properties.contains_key(key) {
                    continue;
                }
                let value = &branch_properties[key];
                match from_branches.iter_mut().find(|(name, _)| name == key) {
                    Some((_, values)) => {
                        if !values.contains(value) {
                            values.push(value.clone());
                        }
                    }
                    None => from_branches.push((key.clone(), vec![value.clone()])),
                }
            }
        }
        let branch_required = branch
            .get("required")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if index == 0 {
            common = branch_required;
        } else {
            common.retain(|name| branch_required.contains(name));
        }
    }
    for (key, mut values) in from_branches {
        let value = if values.len() == 1 {
            values.remove(0)
        } else {
            json!({ "anyOf": values })
        };
        properties.insert(key, value);
    }
    let mut seen = BTreeSet::new();
    let required = required
        .into_iter()
        .chain(common)
        .filter(|name| {
            name.as_str()
                .is_none_or(|name| seen.insert(name.to_owned()))
        })
        .collect::<Vec<_>>();
    schema.insert("type".to_string(), json!("object"));
    schema.insert("properties".to_string(), Value::Object(properties));
    if required.is_empty() {
        schema.remove("required");
    } else {
        schema.insert("required".to_string(), Value::Array(required));
    }
    true
}

/// 分支本身，或它的本地 `$ref` 指向根 `$defs` / `definitions` 里的定义。
fn object_branch(root: &Value, branch: &Value, depth: usize) -> Option<Map<String, Value>> {
    let mut schema = resolve_ref(root, branch)?;
    if depth < MAX_UNION_DEPTH
        && ["anyOf", "oneOf", "allOf"]
            .iter()
            .any(|key| schema.contains_key(*key))
    {
        fold_object_root_in(root, &mut schema, depth + 1);
    }
    Some(schema)
}

fn resolve_ref(root: &Value, branch: &Value) -> Option<Map<String, Value>> {
    let branch = branch.as_object()?;
    let Some(reference) = branch.get("$ref").and_then(Value::as_str) else {
        return Some(branch.clone());
    };
    ["$defs", "definitions"].iter().find_map(|key| {
        let name = reference.strip_prefix(&format!("#/{key}/"))?;
        root.get(*key)?.get(name)?.as_object().cloned()
    })
}

/// 递归删掉 schema 里的 `"required": null`（xAI 按 schema 校验，要求它是数组）。
fn drop_null_required(value: &mut Value) {
    match value {
        Value::Object(object) => {
            if object.get("required").is_some_and(Value::is_null) {
                object.remove("required");
            }
            // 只遍历子 schema；default、examples、const、enum 里的对象是业务数据。
            for (key, child) in object {
                match key.as_str() {
                    "properties" | "patternProperties" | "$defs" | "definitions"
                    | "dependentSchemas" | "dependencies" => {
                        if let Some(children) = child.as_object_mut() {
                            children.values_mut().for_each(drop_null_required);
                        }
                    }
                    "items"
                    | "prefixItems"
                    | "contains"
                    | "additionalItems"
                    | "unevaluatedItems"
                    | "additionalProperties"
                    | "unevaluatedProperties"
                    | "propertyNames"
                    | "contentSchema"
                    | "anyOf"
                    | "oneOf"
                    | "allOf"
                    | "not"
                    | "if"
                    | "then"
                    | "else" => drop_null_required(child),
                    _ => {}
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(drop_null_required),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::responses_exec::adapt_response_for;

    #[test]
    fn nested_all_of_preserves_required_fields_and_literal_data() {
        let literal = json!({"required":null, "type":"alpha"});
        let (shaped, _) = shape_request(json!({"tools":[{
            "type":"function", "name":"read", "parameters":{
                "allOf":[{"$ref":"#/$defs/outer"}],
                "$defs":{"outer":{"allOf":[{"type":"object","required":["path"],
                    "properties":{"path":{"type":"string"},"opts":{
                        "type":"object", "required":null,
                        "properties":{"required":{"type":"string"}},
                        "default":literal,"examples":[literal],"enum":[literal],"const":literal
                    }}
                }]}}
            }
        }]}))
        .unwrap();
        let schema = &shaped["tools"][0]["parameters"];
        assert_eq!(schema["required"], json!(["path"]));
        assert_eq!(schema["properties"]["path"]["type"], "string");
        let opts = &schema["properties"]["opts"];
        assert!(opts.get("required").is_none());
        assert_eq!(opts["properties"]["required"]["type"], "string");
        for value in [
            &opts["default"],
            &opts["examples"][0],
            &opts["enum"][0],
            &opts["const"],
        ] {
            assert_eq!(value, &literal);
        }
    }

    #[test]
    fn client_tool_search_becomes_a_function_and_its_history_too() {
        let request = json!({
            "tools": [
                {"type": "function", "name": "shell", "parameters": {"type": "object"}},
                {"type": "tool_search", "execution": "client", "description": "find tools",
                 "parameters": {"type": "object", "properties": {"query": {"type": "string"}}}}
            ],
            "input": [
                {"type": "tool_search_call", "id": "tsc_1", "call_id": "s1",
                 "execution": "client", "arguments": {"query": "files"}},
                {"type": "tool_search_output", "call_id": "s1", "tools": [
                    {"type": "namespace", "name": "mcp__fs", "tools": [
                        {"type": "function", "name": "read", "defer_loading": true,
                         "parameters": {"type": "object"}}
                    ]}
                ]}
            ]
        });
        let (shaped, adaptation) = shape_request(request).unwrap();
        assert!(adaptation.tool_search);
        let tools = shaped["tools"].as_array().unwrap();
        assert_eq!(
            tools
                .iter()
                .map(|tool| (
                    tool["type"].as_str().unwrap(),
                    tool["name"].as_str().unwrap()
                ))
                .collect::<Vec<_>>(),
            vec![
                ("function", "shell"),
                ("function", "tool_search"),
                ("function", "mcp__fs__read")
            ],
            "检索到的 namespace 工具补进 tools 并展开"
        );
        assert!(tools[2].get("defer_loading").is_none());
        assert_eq!(
            shaped["input"][0],
            json!({"type": "function_call", "call_id": "s1", "name": "tool_search",
                   "arguments": "{\"query\":\"files\"}"})
        );
        assert_eq!(
            shaped["input"][1],
            json!({"type": "function_call_output", "call_id": "s1",
                   "output": "These tools are now available to call: mcp__fs__read"})
        );

        let response = adapt_response_for(
            json!({"status": "completed", "output": [
                {"type": "function_call", "id": "fc_9", "call_id": "s2",
                 "name": "tool_search", "arguments": "{\"query\":\"git\"}"},
                {"type": "function_call", "id": "fc_8", "call_id": "c8",
                 "name": "mcp__fs__read", "arguments": "{}"}
            ]}),
            &adaptation,
        )
        .unwrap();
        assert_eq!(
            response["output"][0],
            json!({"type": "tool_search_call", "id": "fc_9", "call_id": "s2",
                   "execution": "client", "arguments": {"query": "git"}})
        );
        assert_eq!(response["output"][1]["name"], "read");
        assert_eq!(response["output"][1]["namespace"], "mcp__fs");
        assert_eq!(response["output"][1]["encrypted_function_args"], json!([]));
    }

    #[test]
    fn history_search_without_an_offered_search_is_rewritten_but_adds_nothing() {
        let request = json!({
            "tools": [],
            "tool_choice": "auto",
            "input": [
                {"type": "tool_search_call", "call_id": "s1", "arguments": {"query": "x"}},
                {"type": "tool_search_output", "call_id": "s1", "tools": []}
            ]
        });
        let (shaped, adaptation) = shape_request(request).unwrap();
        assert!(!adaptation.tool_search);
        assert_eq!(shaped["tools"], json!([]));
        assert!(
            shaped.get("tool_choice").is_none(),
            "没有工具时去掉 tool_choice"
        );
        assert_eq!(shaped["input"][0]["type"], "function_call");
        assert_eq!(shaped["input"][1]["output"], "No tools matched the search.");
    }

    #[test]
    fn allowed_tools_are_filtered_before_flattening_and_keep_their_mode() {
        let tools = json!([
            {"type":"function","name":"read","parameters":{"properties":{"topPath":{}}}},
            {"type":"function","name":"list"},
            {"type":"namespace","name":"functions","tools":[
                {"type":"function","name":"read","parameters":{"properties":{"path":{}}}}
            ]}
        ]);
        for mode in ["auto", "required"] {
            let (shaped, _) = shape_request(json!({"tools":tools,"tool_choice":{
                "type":"allowed_tools","mode":mode,"tools":[{"type":"function","name":"read"}]
            }}))
            .unwrap();
            assert_eq!(shaped["tool_choice"], mode);
            assert_eq!(shaped["tools"].as_array().unwrap().len(), 1);
            assert!(
                shaped["tools"][0]["parameters"]["properties"]
                    .get("topPath")
                    .is_some()
            );
        }
        let selected = json!({"type":"function","namespace":"functions","name":"read"});
        let (shaped, adaptation) =
            shape_request(json!({"tools":tools,"tool_choice":selected})).unwrap();
        assert_eq!(
            shaped["tool_choice"],
            json!({"type":"function","name":"read"})
        );
        assert_eq!(shaped["tools"].as_array().unwrap().len(), 1);
        assert!(
            shaped["tools"][0]["parameters"]["properties"]
                .get("path")
                .is_some()
        );
        assert_eq!(
            adaptation.namespaced["read"],
            ("functions".into(), "read".into())
        );
        for choice in [
            json!({"type":"custom","name":"missing"}),
            json!({"type":"allowed_tools","mode":"required","tools":[{"type":"function","name":"missing"}]}),
            json!({"type":"allowed_tools","mode":"auto","tools":[selected,{"type":"function","name":"read"}]}),
        ] {
            let err = shape_request(json!({"tools":tools,"tool_choice":choice}))
                .err()
                .unwrap();
            assert!(err.is::<UnsupportedToolChoice>());
        }
    }

    #[test]
    fn xai_additional_tools_follow_the_same_allow_list() {
        let (shaped, _) = shape_request(json!({
            "tools":[{"type":"function","name":"read"}],
            "input":[{"type":"additional_tools","tools":[
                {"type":"namespace","name":"functions","tools":[
                    {"type":"function","name":"read","parameters":{"properties":{"path":{}}}}
                ]},
                {"type":"function","name":"list"}
            ]},{"role":"user","content":"inspect"}],
            "tool_choice":{"type":"allowed_tools","mode":"required","tools":[
                {"type":"function","namespace":"functions","name":"read"}
            ]}
        }))
        .unwrap();
        assert_eq!(
            shaped["input"],
            json!([{"role":"user","content":"inspect"}])
        );
        assert_eq!(shaped["tools"].as_array().unwrap().len(), 1);
        assert_eq!(shaped["tool_choice"], "required");
        assert!(
            shaped["tools"][0]["parameters"]["properties"]
                .get("path")
                .is_some()
        );
    }

    #[test]
    fn explicit_xai_selection_distinguishes_client_search_from_a_same_named_function() {
        let tools = json!([
            {"type":"tool_search","execution":"client","description":"client search"},
            {"type":"function","name":"tool_search","description":"ordinary"},
            {"type":"function","name":"list"}
        ]);
        for (choice, expected, client) in [
            (json!({"type":"tool_search"}), "client search", true),
            (
                json!({"type":"function","function":{"name":"tool_search"}}),
                "ordinary",
                false,
            ),
        ] {
            let (shaped, adaptation) =
                shape_request(json!({"tools":tools,"tool_choice":choice})).unwrap();
            assert_eq!(shaped["tools"].as_array().unwrap().len(), 1);
            assert_eq!(shaped["tools"][0]["description"], expected);
            assert_eq!(
                shaped["tool_choice"],
                json!({"type":"function","name":"tool_search"})
            );
            assert_eq!(adaptation.tool_search, client);
        }
        let (shaped, adaptation) = shape_request(json!({"tools":tools,"tool_choice":{
            "type":"allowed_tools","allowed_tools":{"mode":"required","tools":[
                {"type":"function","function":{"name":"list"}}
            ]}
        }}))
        .unwrap();
        assert_eq!(shaped["tool_choice"], "required");
        assert!(!adaptation.tool_search);
        assert_eq!(shaped["tools"], json!([{"type":"function","name":"list"}]));
    }

    #[test]
    fn tools_and_history_are_tidied_for_xai() {
        let request = json!({
            "tools": [
                {"type": "web_search", "external_web_access": true},
                {"type": "local_shell"},
                {"type": "function", "name": "automation_update", "parameters": {
                    "anyOf": [
                        {"type": "object", "properties": {"id": {"type": "string"},
                         "mode": {"const": "a"}}, "required": ["id", "mode"]},
                        {"$ref": "#/$defs/b"}
                    ],
                    "$defs": {"b": {"type": "object", "properties": {"id": {"type": "string"},
                     "mode": {"const": "b"}, "extra": {"type": "integer"}}, "required": ["id"]}}
                }},
                {"type": "function", "name": "lookup", "parameters": {
                    "type": "object", "required": null,
                    "properties": {"q": {"type": "object", "required": null}}
                }}
            ],
            "input": [
                {"type": "reasoning", "id": "rs_1", "content": null,
                 "encrypted_content": "sealed", "summary": []},
                {"type": "agent_message", "author": "lead", "recipient": "worker",
                 "content": [{"type": "input_text", "text": "do it"}]},
                {"type": "agent_message", "encrypted_content": "sealed", "content": []}
            ]
        });
        let (shaped, _) = shape_request(request).unwrap();
        let tools = shaped["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 3, "local_shell 去掉");
        assert_eq!(tools[0], json!({"type": "web_search"}));
        let folded = &tools[1]["parameters"];
        assert_eq!(folded["type"], "object");
        assert!(folded.get("anyOf").is_none());
        assert_eq!(
            folded["required"],
            json!(["id"]),
            "只保留各分支都必填的字段"
        );
        assert_eq!(folded["properties"]["id"], json!({"type": "string"}));
        assert_eq!(
            folded["properties"]["mode"],
            json!({"anyOf": [{"const": "a"}, {"const": "b"}]})
        );
        assert_eq!(folded["properties"]["extra"], json!({"type": "integer"}));
        assert!(tools[2]["parameters"].get("required").is_none());
        assert!(
            tools[2]["parameters"]["properties"]["q"]
                .get("required")
                .is_none()
        );

        let input = shaped["input"].as_array().unwrap();
        assert!(input[0].get("content").is_none());
        assert_eq!(input[0]["encrypted_content"], "sealed");
        assert_eq!(
            input[1],
            json!({"type": "message", "role": "user", "content": [
                {"type": "input_text", "text": "From lead to worker\n\n"},
                {"type": "input_text", "text": "do it"}
            ]})
        );
        assert_eq!(input[2]["type"], "agent_message", "加密的保持原样");
    }

    #[test]
    fn confirmed_plaintext_agent_message_becomes_user_for_xai() {
        // multi_agent v2 的真实形态：Payload: 头部 + 明文 encrypted_content 载荷。
        let request = json!({
            "input": [
                {"type": "agent_message", "id": "amsg_real_shape",
                 "author": "/root/orchestrator", "recipient": "/root/worker",
                 "content": [
                     {"type": "input_text",
                      "text": "Message Type: NEW_TASK Task name: /root/worker Payload:"},
                     {"type": "encrypted_content",
                      "encrypted_content": "收到任务：请核对改动并把结论整理成三段发回。"}
                 ]}
            ]
        });
        let (shaped, _) = shape_request(request).unwrap();
        let item = &shaped["input"][0];
        assert_eq!(item["type"], "message");
        assert_eq!(item["role"], "user");
        assert_eq!(
            item["content"],
            json!([
                {"type": "input_text",
                 "text": "From /root/orchestrator to /root/worker\n\n"},
                {"type": "input_text",
                 "text": "Message Type: NEW_TASK Task name: /root/worker Payload:"},
                {"type": "input_text",
                 "text": "收到任务：请核对改动并把结论整理成三段发回。"}
            ])
        );
    }

    #[test]
    fn agent_text_only_return_becomes_user_message() {
        // #3519：Multi-Agent v2 回程把 FINAL_ANSWER 的头和正文放在同一个文本片段里，
        // 没有 encrypted_content 载荷片段；兼容转换必须保留结果正文。
        let request = json!({"input": [{
            "type": "agent_message",
            "author": "/root/worker",
            "recipient": "/root",
            "content": [{"type": "input_text", "text": "Message Type: FINAL_ANSWER\nTask name: /root\nSender: /root/worker\nPayload:\nTASK-SEEN demo"}]
        }]});
        let (shaped, _) = shape_request(request.clone()).unwrap();
        assert_eq!(shaped["input"][0]["type"], "message");
        assert_eq!(shaped["input"][0]["role"], "user");
        let text = shaped["input"][0]["content"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|part| part.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            text.contains("TASK-SEEN demo"),
            "xAI return text lost: {text}"
        );

        let chat = crate::protocol_proxy::responses_to_chat_completions(request).unwrap();
        assert_eq!(chat["messages"][0]["role"], "user");
        assert!(
            chat["messages"][0]["content"]
                .as_str()
                .unwrap()
                .contains("TASK-SEEN demo")
        );

        // output_text 回程同样转为 user 消息。
        let output_text_return = json!({"input": [{
            "type": "agent_message",
            "author": "/root/worker",
            "recipient": "/root",
            "content": [{"type": "output_text", "text": "Message Type: FINAL_ANSWER\nPayload:\nOUTPUT-TEXT-SEEN"}]
        }]});
        let (shaped_out, _) = shape_request(output_text_return).unwrap();
        assert_eq!(shaped_out["input"][0]["type"], "message");
        assert_eq!(shaped_out["input"][0]["role"], "user");
        assert!(
            shaped_out["input"][0]["content"]
                .to_string()
                .contains("OUTPUT-TEXT-SEEN")
        );

        // 顶层加密的回程在 xAI 和 Chat 路径都保持 fail-closed：不透传正文。
        let sealed = json!({"input": [{
            "type": "agent_message",
            "encrypted_content": "top-level-marker",
            "author": "/root/worker",
            "recipient": "/root",
            "content": [{"type": "input_text", "text": "sealed-return-marker"}]
        }]});
        let (shaped, _) = shape_request(sealed.clone()).unwrap();
        assert_eq!(shaped["input"][0]["type"], "agent_message");
        let chat_sealed = crate::protocol_proxy::responses_to_chat_completions(sealed).unwrap();
        let chat_text = chat_sealed["messages"][0]["content"].as_str().unwrap_or("");
        assert!(
            !chat_text.contains("sealed-return-marker"),
            "顶层加密的 agent_message 在 Chat 路径绝不能透传正文：{chat_text}"
        );
        assert!(
            chat_text.contains("[Context note]"),
            "顶层加密的 agent_message 应降级为不可读占位说明：{chat_text}"
        );
    }

    #[test]
    fn opaque_agent_message_payload_stays_untouched_for_xai() {
        let request = json!({
            "input": [
                {"type": "agent_message",
                 "content": [
                     {"type": "input_text", "text": "Task Payload:"},
                     {"type": "encrypted_content",
                      "encrypted_content": "AAECAwQFBgcICQoLDA0ODxAREhMUFRYX"}
                 ]},
                {"type": "agent_message",
                 "content": [
                     {"type": "encrypted_content", "encrypted_content": "plain text"}
                 ]}
            ]
        });
        let (shaped, _) = shape_request(request).unwrap();
        assert_eq!(
            shaped["input"][0]["type"], "agent_message",
            "opaque 载荷保持原样"
        );
        assert_eq!(
            shaped["input"][1]["type"], "agent_message",
            "缺 Payload: 头部的不算已确认明文形态，保持原样"
        );
    }

    #[test]
    fn subscription_proxy_gets_the_conversation_header() {
        let relay = |base_url: &str| crate::settings::RelayProfile {
            base_url: base_url.to_string(),
            ..Default::default()
        };
        let body = json!({"prompt_cache_key": "conv-1"});
        let headers = with_conversation_header(relay("https://cli-chat-proxy.grok.com/v1"), &body)
            .custom_headers;
        assert_eq!(headers.len(), 1);
        assert_eq!(headers[0].key, "x-grok-conv-id");
        assert_eq!(headers[0].value, "conv-1");
        assert!(
            with_conversation_header(relay("https://api.x.ai/v1"), &body)
                .custom_headers
                .is_empty()
        );
        assert!(
            with_conversation_header(relay("https://cli-chat-proxy.grok.com/v1"), &json!({}))
                .custom_headers
                .is_empty()
        );
    }

    #[test]
    fn include_keeps_only_reasoning_encrypted_content() {
        let (shaped, _) = shape_request(json!({"include": [
            "reasoning.encrypted_content", "output.encrypted_content", "message.output_text.logprobs"
        ]}))
        .unwrap();
        assert_eq!(shaped["include"], json!(["reasoning.encrypted_content"]));

        let (shaped, _) = shape_request(json!({"include": ["output.encrypted_content"]})).unwrap();
        assert!(shaped.get("include").is_none(), "剩不下就整个去掉");

        let (shaped, _) = shape_request(json!({"include": "reasoning.encrypted_content"})).unwrap();
        assert!(shaped.get("include").is_none(), "不是数组的也去掉");

        let (shaped, _) = shape_request(json!({"model": "grok"})).unwrap();
        assert_eq!(shaped, json!({"model": "grok"}));
    }

    #[test]
    fn long_flat_names_are_cut_with_a_hash_and_lite_namespace_stays_plain() {
        let long = flat_tool_name(
            "mcp__a_really_long_server_name_for_testing",
            "an_even_longer_tool_name",
        );
        assert_eq!(long.len(), 64);
        assert_ne!(
            long,
            flat_tool_name(
                "mcp__a_really_long_server_name_for_testing",
                "an_even_longer_tool_name2"
            )
        );
        assert_eq!(flat_tool_name("functions", "exec_command"), "exec_command");

        let request = json!({
            "tools": [{"type": "namespace", "name": "functions", "tools": [
                {"type": "function", "name": "exec_command", "parameters": {"type": "object"}}
            ]}],
            "input": [{"type": "function_call", "call_id": "c1", "namespace": "functions",
                       "name": "exec_command", "arguments": "{}"}]
        });
        let (shaped, adaptation) = shape_request(request).unwrap();
        assert!(
            adaptation.namespaced.is_empty(),
            "functions 里的调用回来不带 namespace"
        );
        assert_eq!(shaped["tools"][0]["name"], "exec_command");
        assert_eq!(shaped["input"][0]["name"], "exec_command");
        assert!(shaped["input"][0].get("namespace").is_none());
    }
}
