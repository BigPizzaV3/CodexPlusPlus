//! 部分 Responses 中转会把 namespace 里的工具拆成顶层函数再转给卖家，不同分组里的同名工具
//! （如 `mcp__artifact_session` 与 `mcp__cua_repl` 的 `js`）就会撞名，整包 400（#4025）。
//!
//! 只在上游明确这样拒收后才展开：工具名换成 `namespace__tool`，响应按返回的改写记录还原。

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::responses_exec::{
    LITE_NAMESPACE, ToolAdaptation, adapt_custom_request, flat_tool_name, flatten_namespaced_call,
};

const TTL: Duration = Duration::from_secs(30 * 60);
const CAPACITY: usize = 256;

type Remembered = HashMap<(String, String), (Instant, bool)>;

fn cache() -> &'static Mutex<Remembered> {
    static CACHE: OnceLock<Mutex<Remembered>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

/// 这个上游拒收过重名工具。`with_exec` 表示它同时不认 custom `exec`。
pub(crate) fn remember(relay_id: &str, endpoint: &str, with_exec: bool) {
    let mut cache = cache().lock().unwrap_or_else(|error| error.into_inner());
    cache.retain(|_, (at, _)| at.elapsed() < TTL);
    if cache.len() < CAPACITY {
        cache.insert((relay_id.into(), endpoint.into()), (Instant::now(), with_exec));
    }
}

pub(crate) fn remembered(relay_id: &str, endpoint: &str) -> Option<bool> {
    let cache = cache().lock().unwrap_or_else(|error| error.into_inner());
    cache
        .get(&(relay_id.into(), endpoint.into()))
        .filter(|(at, _)| at.elapsed() < TTL)
        .map(|(_, with_exec)| *with_exec)
}

pub(crate) fn is_conflict_rejection(status: u16, body: &[u8]) -> bool {
    if status != 400 {
        return false;
    }
    let Ok(body) = serde_json::from_slice::<Value>(body) else {
        return false;
    };
    let error = body.get("error").unwrap_or(&body);
    error["code"] == "tool_namespace_conflict"
        || error["message"]
            .as_str()
            .is_some_and(|message| message.contains("must be unique across namespaces"))
}

/// 请求里声明工具的各处：顶层 `tools`、`additional_tools` 与检索结果。
fn tool_lists(body: &Value) -> impl Iterator<Item = &Vec<Value>> {
    let history = body["input"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|item| declares_tools(item))
        .filter_map(|item| item["tools"].as_array());
    body["tools"].as_array().into_iter().chain(history)
}

fn declares_tools(item: &Value) -> bool {
    matches!(
        item["type"].as_str(),
        Some("additional_tools" | "tool_search_output")
    )
}

fn is_named_function(tool: &Value) -> bool {
    tool["type"] == "function" && tool["name"].as_str().is_some_and(|name| !name.is_empty())
}

/// `(namespace, 子工具名)`，只含能展开的 function。
fn namespaced_functions(body: &Value) -> impl Iterator<Item = (&str, &str)> {
    tool_lists(body)
        .flatten()
        .filter(|tool| tool["type"] == "namespace")
        .filter_map(|tool| Some((tool["name"].as_str()?, tool["tools"].as_array()?)))
        .flat_map(|(namespace, children)| {
            children
                .iter()
                .filter(|child| is_named_function(child))
                .filter_map(move |child| Some((namespace, child["name"].as_str()?)))
        })
        .filter(|(namespace, _)| !namespace.is_empty())
}

fn top_level_names(body: &Value) -> BTreeSet<&str> {
    tool_lists(body)
        .flatten()
        .filter(|tool| tool["type"] != "namespace")
        .filter_map(|tool| tool["name"].as_str())
        .collect()
}

pub(crate) fn has_namespaces(body: &Value) -> bool {
    namespaced_functions(body).next().is_some()
}

/// 去掉分组后有没有同名工具。
pub(crate) fn has_conflict(body: &Value) -> bool {
    let top_level = top_level_names(body);
    let mut owners = BTreeMap::new();
    namespaced_functions(body).any(|(namespace, name)| {
        top_level.contains(name) || *owners.entry(name).or_insert(namespace) != namespace
    })
}

/// 把 namespace 展开成顶层函数，历史调用与 tool_choice 同步改名。`with_exec` 时一并转换 custom `exec`。
pub(crate) fn flatten(body: &mut Value, with_exec: bool) -> ToolAdaptation {
    let mut adaptation = ToolAdaptation::default();
    if with_exec {
        let exec = ToolAdaptation::exec().custom;
        if let Ok(adapted) = adapt_custom_request(body.clone(), &exec) {
            *body = adapted;
            adaptation.custom = exec;
        }
    }
    let top_level: BTreeSet<String> = top_level_names(body).into_iter().map(str::to_owned).collect();
    let mut register = |namespace: &str, name: &str| {
        let flat = flat_tool_name(namespace, name);
        // `functions` 是客户端内置函数的分组，展开后就是裸名，不需要还原。
        if namespace != LITE_NAMESPACE && !name.is_empty() && !top_level.contains(&flat) {
            adaptation
                .namespaced
                .entry(flat)
                .or_insert_with(|| (namespace.to_owned(), name.to_owned()));
        }
    };
    for (namespace, name) in namespaced_functions(body) {
        register(namespace, name);
    }
    let is_call = |item: &Value| {
        matches!(
            item["type"].as_str(),
            Some("function_call" | "function_call_output")
        )
    };
    for item in body["input"].as_array().into_iter().flatten().filter(|item| is_call(item)) {
        if let Some(namespace) = item["namespace"].as_str().filter(|value| !value.is_empty()) {
            register(namespace, item["name"].as_str().unwrap_or_default());
        }
    }

    if let Some(choice) = body.get_mut("tool_choice") {
        flatten_choice(choice, &adaptation.namespaced);
    }
    if let Some(Value::Array(tools)) = body.get_mut("tools") {
        flatten_list(tools, &top_level);
    }
    if let Some(Value::Array(items)) = body.get_mut("input") {
        for item in items {
            if is_call(item) {
                flatten_namespaced_call(item);
            } else if declares_tools(item)
                && let Some(Value::Array(tools)) = item.get_mut("tools")
            {
                flatten_list(tools, &top_level);
            }
        }
    }
    adaptation
}

/// 就地展开一个工具列表。延迟加载标记保留在子工具上；分组里 function 以外的工具留在原分组。
fn flatten_list(tools: &mut Vec<Value>, top_level: &BTreeSet<String>) {
    let mut names = BTreeSet::new();
    let mut flattened = Vec::with_capacity(tools.len());
    for mut tool in std::mem::take(tools) {
        let namespace = tool["name"].as_str().unwrap_or_default().to_owned();
        if tool["type"] != "namespace" || namespace.is_empty() || !tool["tools"].is_array() {
            flattened.push(tool);
            continue;
        }
        let description = tool["description"].as_str().unwrap_or_default().to_owned();
        let children = tool["tools"].as_array_mut().map(std::mem::take).unwrap_or_default();
        let (functions, others): (Vec<_>, Vec<_>) = children.into_iter().partition(is_named_function);
        for mut function in functions {
            let flat = flat_tool_name(&namespace, function["name"].as_str().unwrap_or_default());
            if top_level.contains(&flat) || !names.insert(flat.clone()) {
                continue;
            }
            let combined = crate::protocol_proxy::combine_namespace_description(
                &description,
                function["description"].as_str().unwrap_or_default(),
            );
            function["name"] = json!(flat);
            if !combined.is_empty() {
                function["description"] = json!(combined);
            }
            flattened.push(function);
        }
        if !others.is_empty() {
            tool["tools"] = Value::Array(others);
            flattened.push(tool);
        }
    }
    *tools = flattened;
}

/// 指定单个函数时换成扁平名；`allowed_tools` 里选中整个分组的换成它的每个子工具。
fn flatten_choice(choice: &mut Value, namespaced: &BTreeMap<String, (String, String)>) {
    if choice["type"] != "allowed_tools" {
        return flatten_namespaced_call(choice);
    }
    let list = if choice.get("allowed_tools").is_some() {
        choice.pointer_mut("/allowed_tools/tools")
    } else {
        choice.get_mut("tools")
    };
    let Some(Value::Array(selected)) = list else {
        return;
    };
    let mut flattened = Vec::with_capacity(selected.len());
    for mut tool in std::mem::take(selected) {
        if tool["type"] == "namespace" {
            let before = flattened.len();
            flattened.extend(
                namespaced
                    .iter()
                    .filter(|(_, (namespace, _))| tool["name"] == namespace.as_str())
                    .map(|(flat, _)| json!({"type":"function", "name":flat})),
            );
            if flattened.len() > before {
                continue;
            }
        } else {
            flatten_namespaced_call(&mut tool);
        }
        flattened.push(tool);
    }
    *selected = flattened;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request() -> Value {
        json!({
            "model": "deepseek-v4.1-flash",
            "tools": [
                {"type":"function","name":"shell"},
                {"type":"namespace","name":"mcp__cua_repl","description":"Browser","tools":[
                    {"type":"function","name":"js","description":"Run","defer_loading":true}
                ]}
            ],
            "tool_choice": {"type":"allowed_tools","mode":"auto","tools":[
                {"type":"function","name":"shell"}, {"type":"namespace","name":"mcp__cua_repl"}
            ]},
            "input": [
                {"type":"message","role":"user","content":"go"},
                {"type":"tool_search_output","call_id":"s","tools":[
                    {"type":"namespace","name":"mcp__artifact_session","tools":[{"type":"function","name":"js"}]}
                ]},
                {"type":"function_call","namespace":"mcp__artifact_session","name":"js","call_id":"c","arguments":"{}"}
            ]
        })
    }

    #[test]
    fn conflicting_namespaces_get_unique_names_and_restore() {
        let mut body = request();
        assert!(has_conflict(&body));
        let adaptation = flatten(&mut body, false);
        assert!(!has_namespaces(&body));
        assert_eq!(body["tools"][1]["name"], "mcp__cua_repl__js");
        assert_eq!(body["tools"][1]["description"], "Browser\n\nRun");
        assert_eq!(body["tools"][1]["defer_loading"], true);
        assert_eq!(body["input"][1]["tools"][0]["name"], "mcp__artifact_session__js");
        assert_eq!(body["input"][2]["name"], "mcp__artifact_session__js");
        assert!(body["input"][2].get("namespace").is_none());
        assert_eq!(body["tool_choice"]["tools"][1]["name"], "mcp__cua_repl__js");

        let mut call = json!({"type":"function_call","name":"mcp__cua_repl__js","call_id":"d","arguments":"{}"});
        crate::responses_exec::restore_adapted_item(&mut call, &adaptation);
        assert_eq!(call["name"], "js");
        assert_eq!(call["namespace"], "mcp__cua_repl");
    }

    #[test]
    fn distinct_names_are_not_a_conflict() {
        let mut body = request();
        body["input"] = json!("go");
        assert!(!has_conflict(&body));
        body["tools"][0]["name"] = json!("js");
        assert!(has_conflict(&body));
    }

    #[test]
    fn only_the_explicit_rejection_matches() {
        let conflict = br#"{"error":{"message":"The tool 'js' is declared in both 'a' and 'b'.","code":"tool_namespace_conflict"}}"#;
        assert!(is_conflict_rejection(400, conflict));
        assert!(!is_conflict_rejection(500, conflict));
        assert!(!is_conflict_rejection(400, br#"{"error":{"message":"bad","code":"invalid_request_error"}}"#));
    }
}
