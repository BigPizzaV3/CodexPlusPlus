//! 只保留执行状态和技能加载证据，不把工具正文转发给扩展。
use super::*;

pub(super) const MAX_JSON_TEXT_BYTES: usize = 64 * 1024;
const MAX_SKILL_DEPTH: usize = 6;
const MAX_TOOL_USES: usize = 64;
const MAX_COMMAND_BYTES: usize = 128 * 1024;
const MAX_SKILL_NAMES: usize = 64;

struct RawPrefix<'a, const N: usize>(Vec<&'a RawValue>);

impl<'de, const N: usize> Deserialize<'de> for RawPrefix<'de, N> {
    fn deserialize<D: serde::Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        use serde::de::{IgnoredAny, SeqAccess, Visitor};
        struct Prefix<const N: usize>;
        impl<'de, const N: usize> Visitor<'de> for Prefix<N> {
            type Value = RawPrefix<'de, N>;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("receipt or argument array")
            }
            fn visit_seq<S: SeqAccess<'de>>(self, mut seq: S) -> Result<Self::Value, S::Error> {
                let mut items = Vec::new();
                while items.len() < N {
                    let Some(raw) = seq.next_element()? else {
                        return Ok(RawPrefix(items));
                    };
                    items.push(raw);
                }
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(RawPrefix(items))
            }
        }
        de.deserialize_seq(Prefix::<N>)
    }
}

// 只解析分类所用的字段，不复制未知参数中的正文或稠密数组。
struct ArgumentFields(Value);

impl ArgumentFields {
    fn parse(raw: &str, depth: usize) -> serde_json::Result<Self> {
        use serde::de::{IgnoredAny, MapAccess, Visitor};
        struct Fields(usize);
        impl<'de> Visitor<'de> for Fields {
            type Value = ArgumentFields;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("tool arguments")
            }
            fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
                let mut fields = serde_json::Map::new();
                while let Some(key) = map.next_key::<String>()? {
                    let value = match key.as_str() {
                        "cmd" | "command" | "path" | "file_path" | "resource" | "code"
                        | "js_code" => {
                            let raw = map.next_value::<&RawValue>()?.get();
                            if raw.len() <= MAX_COMMAND_BYTES {
                                serde_json::from_str(raw).unwrap_or(Value::Null)
                            } else {
                                Value::Null
                            }
                        }
                        "tool_uses" if self.0 < MAX_SKILL_DEPTH => {
                            #[derive(Deserialize)]
                            struct Subcall<'a> {
                                #[serde(borrow)]
                                recipient_name: std::borrow::Cow<'a, str>,
                                #[serde(borrow)]
                                parameters: &'a RawValue,
                            }
                            let raw = map.next_value::<&RawValue>()?.get();
                            Value::Array(serde_json::from_str::<RawPrefix<MAX_TOOL_USES>>(raw).ok()
                                .into_iter().flat_map(|calls| calls.0)
                                .filter_map(|call| serde_json::from_str::<Subcall<'_>>(call.get()).ok())
                                .filter_map(|call| Some(json!({
                                    "recipient_name":call.recipient_name,
                                    "parameters":ArgumentFields::parse(call.parameters.get(), self.0 + 1).ok()?.0
                                })))
                                .collect())
                        }
                        _ => {
                            map.next_value::<IgnoredAny>()?;
                            if !matches!(
                                key.as_str(),
                                "offset" | "limit" | "start_line" | "end_line"
                            ) {
                                fields.insert("_extra".into(), Value::Null);
                            }
                            continue;
                        }
                    };
                    fields.insert(key, value);
                }
                Ok(ArgumentFields(Value::Object(fields)))
            }
        }
        let mut de = serde_json::Deserializer::from_str(raw);
        let fields = serde::Deserializer::deserialize_map(&mut de, Fields(depth))?;
        de.end()?;
        Ok(fields)
    }
}

/// 只提供分类元数据，不把命令、路径或调用方附带的其他字段传给扩展。
pub(super) fn call(payload: &Value) -> Value {
    let mut result = serde_json::Map::new();
    for key in ["type", "name", "namespace"] {
        if let Some(text) = payload[key].as_str() {
            result.insert(key.into(), json!(text));
        }
    }
    if let Some(id) = payload["call_id"]
        .as_str()
        .or_else(|| payload["id"].as_str())
    {
        result.insert("call_id".into(), json!(id));
    }
    let name = payload["name"].as_str().unwrap_or("");
    let arguments = payload
        .get("arguments")
        .filter(|arguments| !arguments.is_null())
        .or_else(|| payload.get("input"))
        .unwrap_or(&Value::Null);
    let raw = arguments.as_str().unwrap_or("");
    let parsed = raw
        .trim_start()
        .starts_with('{')
        .then(|| ArgumentFields::parse(raw, 0).ok())
        .flatten();
    let args = parsed.as_ref().map_or(arguments, |parsed| &parsed.0);
    let fallback = if raw.trim_start().starts_with(['{', '[']) {
        ""
    } else {
        raw
    };
    let mut names = std::collections::BTreeSet::new();
    let starts_with_read = skill_names(name, args, fallback, &mut names, 0);
    result.insert(
        "arguments".into(),
        json!({
            "skillNames":names,
            "startsWithRead":starts_with_read,
            "singleRead":single_read(name, args, fallback),
        }),
    );
    Value::Object(result)
}

fn single_read(name: &str, args: &Value, fallback: &str) -> bool {
    let shell = ["exec", "shell", "terminal", "commandExecution"]
        .iter()
        .any(|part| name.contains(part));
    if !shell {
        return ["read_file", "read", "open_file"].iter().any(|suffix| {
            name.strip_suffix(suffix)
                .is_some_and(|prefix| prefix.is_empty() || prefix.ends_with(['.', '_']))
        }) && args.as_object().is_some_and(|args| {
            let paths: Vec<_> = ["path", "file_path", "resource"]
                .iter()
                .filter_map(|key| args.get(*key).and_then(Value::as_str))
                .collect();
            args.keys().all(|key| {
                [
                    "path",
                    "file_path",
                    "resource",
                    "offset",
                    "limit",
                    "start_line",
                    "end_line",
                ]
                .contains(&key.as_str())
            }) && paths.len() == 1
                && (paths[0].to_ascii_lowercase().ends_with("/skill.md")
                    || paths[0].to_ascii_lowercase().ends_with("\\skill.md"))
        });
    }
    let command = args["cmd"]
        .as_str()
        .or_else(|| args["command"].as_str())
        .unwrap_or(fallback);
    if command.len() > MAX_COMMAND_BYTES
        || command.chars().any(|c| "`$;\r\n&<>(){}*?[]".contains(c))
    {
        return false;
    }
    let mut tokens = Vec::new();
    let (mut token, mut quote) = (String::new(), None);
    for ch in command.chars().chain(std::iter::once(' ')) {
        if let Some(expected) = quote {
            if ch == expected {
                quote = None;
            } else {
                token.push(ch);
            }
        } else if matches!(ch, '\'' | '"') {
            quote = Some(ch);
        } else if ch.is_whitespace() || ch == '|' {
            if !token.is_empty() {
                tokens.push(std::mem::take(&mut token));
            }
            if ch == '|' {
                tokens.push("|".into());
            }
        } else {
            token.push(ch);
        }
        if tokens.len() > 128 {
            return false;
        }
    }
    if quote.is_some() || tokens.is_empty() {
        return false;
    }
    let pipe = tokens
        .iter()
        .position(|token| token == "|")
        .unwrap_or(tokens.len());
    if pipe < tokens.len() {
        let tail = &tokens[pipe + 1..];
        if tail.len() < 3
            || !tail[0].eq_ignore_ascii_case("Select-Object")
            || tail[1..].len() % 2 != 0
            || !tail[1..].chunks(2).all(|pair| {
                ["-skip", "-first", "-last"].contains(&pair[0].to_ascii_lowercase().as_str())
                    && pair[1].parse::<u64>().is_ok()
            })
        {
            return false;
        }
    }
    let program = tokens[0].to_ascii_lowercase();
    if !["get-content", "cat", "head", "tail", "more", "type"].contains(&program.as_str()) {
        return false;
    }
    let mut paths = 0;
    let mut iter = tokens[1..pipe].iter();
    while let Some(token) = iter.next() {
        let lower = token.to_ascii_lowercase();
        match (program.as_str(), lower.as_str()) {
            ("get-content", "-literalpath" | "-path" | "-raw") => {}
            ("get-content", "-totalcount" | "-tail") | ("head" | "tail", "-n") => {
                if iter.next().and_then(|n| n.parse::<u64>().ok()).is_none() {
                    return false;
                }
            }
            ("get-content", "-encoding") => {
                if !iter.next().is_some_and(|encoding| {
                    [
                        "utf8",
                        "utf8nobom",
                        "utf8bom",
                        "unicode",
                        "ascii",
                        "default",
                    ]
                    .contains(&encoding.to_ascii_lowercase().as_str())
                }) {
                    return false;
                }
            }
            ("cat" | "head" | "tail", "--") => {}
            ("head" | "tail", count)
                if count.starts_with('-') && count[1..].parse::<u64>().is_ok() => {}
            _ if lower.ends_with("/skill.md") || lower.ends_with("\\skill.md") => paths += 1,
            _ => return false,
        }
    }
    paths == 1
}

fn skill_names(
    name: &str,
    args: &Value,
    fallback: &str,
    names: &mut std::collections::BTreeSet<String>,
    depth: usize,
) -> bool {
    if depth > MAX_SKILL_DEPTH || names.len() >= MAX_SKILL_NAMES {
        return false;
    }
    if name.ends_with("parallel") {
        if let Some(calls) = args["tool_uses"].as_array() {
            for call in calls.iter().take(MAX_TOOL_USES) {
                skill_names(
                    call["recipient_name"].as_str().unwrap_or(""),
                    &call["parameters"],
                    "",
                    names,
                    depth + 1,
                );
            }
        }
        return false;
    }
    let selected = [
        "cmd",
        "command",
        "path",
        "file_path",
        "resource",
        "code",
        "js_code",
    ]
    .iter()
    .map(|key| &args[*key])
    .find(|value| value.is_string() || value.is_array());
    let argv;
    let command = if let Some(parts) = selected.and_then(Value::as_array) {
        let mut joined = String::new();
        for part in parts.iter().take(128).filter_map(Value::as_str) {
            if joined.len() + part.len() + 1 > MAX_COMMAND_BYTES {
                break;
            }
            joined.push_str(part);
            joined.push(' ');
        }
        argv = joined;
        argv.as_str()
    } else {
        selected.and_then(Value::as_str).unwrap_or(fallback)
    };
    let shell = ["exec", "shell", "terminal", "commandExecution"]
        .iter()
        .any(|part| name.contains(part));
    let read = [
        "Get-Content",
        "cat ",
        "head ",
        "tail ",
        "sed ",
        "more ",
        "type ",
        "readFile",
    ]
    .iter()
    .any(|part| command.contains(part));
    if command.len() > MAX_COMMAND_BYTES
        || shell && !read
        || !may_read_skill(name)
        || command
            .split([';', '\n'])
            .any(|part| part.trim_start().starts_with("echo "))
    {
        return false;
    }
    for token in command.split(|c: char| c.is_whitespace() || "\"'`;|<>(){},=".contains(c)) {
        let token = token.replace('\\', "/");
        if let Some(parent) = token
            .strip_suffix("/SKILL.md")
            .or_else(|| token.strip_suffix("/skill.md"))
        {
            if let Some(name) = parent.rsplit('/').next().filter(|name| {
                !name.is_empty()
                    && name.len() <= 256
                    && name
                        .chars()
                        .all(|c| c.is_alphanumeric() || "._-:".contains(c))
            }) {
                names.insert(name.to_owned());
                if names.len() >= MAX_SKILL_NAMES {
                    break;
                }
            }
        }
    }
    ["Get-Content ", "cat ", "head ", "more ", "type "]
        .iter()
        .any(|prefix| command.trim_start().starts_with(prefix))
}

pub(super) fn may_read_skill(name: &str) -> bool {
    [
        "exec",
        "shell",
        "terminal",
        "commandExecution",
        "read",
        "open_file",
        "run",
        "js",
    ]
    .iter()
    .any(|part| name.contains(part))
        || name.ends_with("parallel")
}

pub(super) fn failed_text(text: &str) -> bool {
    let text = text.trim_start();
    [
        "error",
        "tool call error:",
        "tool execution failed",
        "tool call failed",
        "failed to call",
        "failed to execute",
        "mcp error",
        "error calling tool",
        "filenotfound",
        "cannot find path",
        "no such file",
        "access denied",
        "access is denied",
    ]
    .iter()
    .any(|prefix| {
        text.get(..prefix.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
    })
}

// 普通工具只读状态字段与执行器回执头，未知字段由 serde 流式跳过。
pub(super) fn execution_output(raw: &RawValue) -> Value {
    if raw.get().len() > MAX_JSON_TEXT_BYTES {
        if let Ok(metadata) = oversized::structured_output(raw.get(), false) {
            return metadata;
        }
    }
    fn project(raw: &RawValue, depth: usize, nodes: &mut usize) -> Value {
        if depth > 5 || *nodes == 0 {
            return json!("");
        }
        *nodes -= 1;
        let raw = raw.get();
        if let Some(text) = raw
            .strip_prefix('"')
            .and_then(|text| text.strip_suffix('"'))
        {
            let prefix = &text[..text.floor_char_boundary(text.len().min(MAX_JSON_TEXT_BYTES))];
            // 只需要回执头。截断大字符串时在有效转义换行之前结束，避免复制剩余正文。
            let decoded;
            let text = if !prefix.contains('\\') {
                prefix
            } else {
                let head = prefix
                    .rmatch_indices(r"\n")
                    .find(|(at, _)| {
                        prefix[..*at]
                            .bytes()
                            .rev()
                            .take_while(|&byte| byte == b'\\')
                            .count()
                            % 2
                            == 0
                    })
                    .map_or_else(
                        || prefix.split('\\').next().unwrap(),
                        |(at, _)| &prefix[..at],
                    );
                decoded = if prefix.len() == text.len() {
                    serde_json::from_str::<String>(raw).ok()
                } else {
                    serde_json::from_str::<String>(&format!("\"{head}\"")).ok()
                };
                decoded.as_deref().unwrap_or(head)
            };
            if text.trim_start().starts_with(['{', '['])
                && let Ok(nested) = serde_json::from_str::<&RawValue>(text)
            {
                return project(nested, depth + 1, nodes);
            }
            return compact_text(text, false);
        }
        if raw.starts_with('[') {
            return json!(
                serde_json::from_str::<RawPrefix<32>>(raw)
                    .ok()
                    .into_iter()
                    .flat_map(|items| items.0)
                    .map(|item| project(item, depth + 1, nodes))
                    .collect::<Vec<_>>()
            );
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Fields<'a> {
            #[serde(borrow)]
            is_error: Option<&'a RawValue>,
            #[serde(borrow)]
            error: Option<&'a RawValue>,
            #[serde(borrow)]
            success: Option<&'a RawValue>,
            #[serde(borrow)]
            status: Option<&'a RawValue>,
            #[serde(borrow)]
            exit_code: Option<&'a RawValue>,
            #[serde(borrow, rename = "exit_code")]
            snake_exit_code: Option<&'a RawValue>,
            #[serde(borrow, rename = "type")]
            kind: Option<&'a RawValue>,
            #[serde(borrow)]
            text: Option<&'a RawValue>,
            #[serde(borrow)]
            content: Option<&'a RawValue>,
        }
        let Ok(fields) = serde_json::from_str::<Fields<'_>>(raw) else {
            return if raw == "null" {
                Value::Null
            } else {
                json!("")
            };
        };
        let mut metadata = serde_json::Map::new();
        for (key, field) in [("isError", fields.is_error), ("success", fields.success)] {
            if let Some(flag) =
                field.and_then(|value| serde_json::from_str::<bool>(value.get()).ok())
            {
                metadata.insert(key.into(), json!(flag));
            }
        }
        if fields
            .error
            .is_some_and(|value| !matches!(value.get(), "null" | "false"))
        {
            metadata.insert("error".into(), json!(true));
        }
        for (key, field) in [
            ("exitCode", fields.exit_code),
            ("exit_code", fields.snake_exit_code),
        ] {
            if let Some(value) =
                field.and_then(|value| serde_json::from_str::<i64>(value.get()).ok())
            {
                metadata.insert(key.into(), json!(value));
            }
        }
        if let Some(status) = fields
            .status
            .filter(|value| value.get().len() <= 128)
            .and_then(|value| serde_json::from_str::<String>(value.get()).ok())
        {
            metadata.insert("status".into(), json!(status));
        }
        if let Some(text) = fields.text
            && fields.kind.is_some_and(|kind| {
                matches!(
                    kind.get(),
                    r#""text""# | r#""input_text""# | r#""output_text""#
                )
            })
        {
            metadata.insert("text".into(), project(text, depth + 1, nodes));
        }
        if let Some(content) = fields.content.filter(|value| value.get().starts_with('[')) {
            metadata.insert("content".into(), project(content, depth + 1, nodes));
        }
        Value::Object(metadata)
    }
    project(raw, 0, &mut 4096)
}

fn compact_text(text: &str, skill_read: bool) -> Value {
    let mut evidence = Vec::new();
    // 仅识别执行器回执头；正文中的同名行不能伪造退出状态。
    if let Some((running, process)) = exec_receipt(text) {
        for line in text
            .trim()
            .lines()
            .take_while(|line| !line.starts_with("Process "))
        {
            if let Some(seconds) = line
                .strip_prefix("Wall time: ")
                .and_then(|time| time.strip_suffix(" seconds"))
                .and_then(|time| time.parse::<f64>().ok())
                .filter(|time| time.is_finite() && *time >= 0.0)
            {
                evidence.push(format!("Wall time: {seconds} seconds"));
            }
        }
        if running {
            evidence.push(format!("Process running with session ID {process}"));
        } else if let Some(code) = text.trim().lines().find_map(|line| {
            line.strip_prefix("Process exited with code ")?
                .split_whitespace()
                .next()?
                .parse::<i32>()
                .ok()
        }) {
            evidence.push(format!("Process exited with code {code}"));
        }
    } else if failed_text(text) {
        evidence.push("Error: tool execution failed".into());
    } else if [
        "status is unknown",
        "outcome is unknown",
        "did not complete",
    ]
    .iter()
    .any(|status| {
        text.trim_start()
            .get(..status.len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(status))
    }) {
        return json!({"status":"unknown"});
    }
    // 用于批量/异步技能读取的结果判定，仅返回名称和“见过文档”标志。
    for line in text.lines().filter(|_| skill_read) {
        if let Some(name) = line.trim().strip_prefix("name:") {
            let name = name.trim().trim_matches(['"', '\'']);
            if !name.is_empty()
                && name.len() <= 128
                && name
                    .chars()
                    .all(|c| c.is_alphanumeric() || "._-:".contains(c))
                && evidence.len() < 16
            {
                evidence.push(format!("name: {name}"));
            }
        }
    }
    if skill_read
        && text.lines().any(|line| {
            let line = line.trim_start();
            line.starts_with("# ") || line.starts_with("## ") || line == "---"
        })
    {
        evidence.push("# Skill content observed".into());
    }
    json!(evidence.join("\n"))
}

pub(super) fn compact(value: &Value, depth: usize, skill_read: bool) -> Value {
    if depth > 5 {
        return Value::Null;
    }
    match value {
        Value::String(text) => {
            if text.len() <= MAX_JSON_TEXT_BYTES {
                if let Ok(parsed) = serde_json::from_str::<Value>(text) {
                    return compact(&parsed, depth + 1, skill_read);
                }
            } else if text.trim_start().starts_with(['{', '['])
                && let Ok(projected) = oversized::structured_output(text, skill_read)
            {
                return if projected.as_array().is_some_and(Vec::is_empty) {
                    json!("")
                } else {
                    projected
                };
            }
            compact_text(text, skill_read)
        }
        Value::Array(parts) => json!(
            parts
                .iter()
                .take(32)
                .map(|part| compact(part, depth + 1, skill_read))
                .collect::<Vec<_>>()
        ),
        Value::Object(object) => {
            let mut result = serde_json::Map::new();
            for key in ["isError", "success"] {
                if let Some(value) = object.get(key).and_then(Value::as_bool) {
                    result.insert(key.into(), json!(value));
                }
            }
            if object
                .get("error")
                .is_some_and(|v| !v.is_null() && *v != false)
            {
                result.insert("error".into(), json!(true));
            }
            for key in ["exit_code", "exitCode"] {
                if let Some(value) = object.get(key).and_then(Value::as_i64) {
                    result.insert(key.into(), json!(value));
                }
            }
            if let Some(status) = object
                .get("status")
                .and_then(Value::as_str)
                .filter(|status| {
                    matches!(
                        *status,
                        "success"
                            | "completed"
                            | "failed"
                            | "error"
                            | "cancelled"
                            | "canceled"
                            | "interrupted"
                            | "unknown"
                            | "pending"
                            | "running"
                            | "in_progress"
                    )
                })
            {
                result.insert("status".into(), json!(status));
            }
            if let Some(kind) = object
                .get("type")
                .and_then(Value::as_str)
                .filter(|kind| matches!(*kind, "text" | "input_text" | "output_text"))
            {
                result.insert("type".into(), json!(kind));
                result.insert(
                    "text".into(),
                    compact(&object["text"], depth + 1, skill_read),
                );
            }
            if let Some(content) = object.get("content").filter(|v| v.is_array()) {
                result.insert("content".into(), compact(content, depth + 1, skill_read));
            }
            Value::Object(result)
        }
        _ => Value::Null,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn array_command_recovers_skill_with_large_unrelated_fields() {
        let raw = json!({
            "irrelevant":"x".repeat(160_000),
            "command":["bash","-lc","cat /skills/fixture/SKILL.md"]
        });
        for args in [raw.clone(), json!(raw.to_string())] {
            let result = call(&json!({"type":"function_call","call_id":"argv",
                "name":"exec_command","arguments":args}));
            assert_eq!(result["arguments"]["skillNames"], json!(["fixture"]));
            assert_eq!(result["arguments"]["singleRead"], false);
            assert!(!result.to_string().contains("/skills/"));
        }
    }

    #[test]
    fn borrowed_receipts_keep_terminal_evidence_without_bodies() {
        let body = "quoted \"output\"\n".repeat(25_000);
        let envelope = json!({
            "unrelated":{"status":"success","body":body},
            "content":[{"type":"text","text":format!(
                "Chunk ID: fixture\nProcess exited with code 2\nOutput:\n{body}"
            )}]
        });
        let raw = serde_json::value::to_raw_value(&envelope).unwrap();
        let compact = execution_output(&raw);
        assert_eq!(compact["content"][0]["text"], "Process exited with code 2");
        assert!(compact.get("unrelated").is_none());
        assert!(!compact.to_string().contains("output"));
        let forged = serde_json::value::to_raw_value(&format!(
            "Output:\n{body}\nProcess exited with code 0"
        ))
        .unwrap();
        assert_eq!(execution_output(&forged), "");
    }

    #[test]
    fn large_nested_receipts_keep_metadata_after_body_and_arrays() {
        let body = "quoted \"output\" \u{1f600}\n".repeat(9_000);
        let mut content = vec![json!(0); 32];
        content.push(json!({
            "text":format!("{body}\nname: fixture\n# Skill"),
            "type":"text"
        }));
        let output = json!({"body":body,"success":false,"content":content}).to_string();
        let raw = serde_json::value::to_raw_value(&output).unwrap();
        let metadata = execution_output(&raw);
        assert_eq!(metadata["success"], false);
        assert!(!metadata.to_string().contains("quoted"));
        let skill = compact(&json!(output), 0, true);
        assert_eq!(skill["success"], false);
        assert_eq!(skill["content"].as_array().unwrap().len(), 1);
        assert_eq!(
            skill["content"][0]["text"],
            "name: fixture\n# Skill content observed"
        );
    }

    #[test]
    fn process_headers_after_long_framing_are_read_without_body() {
        let long = "x".repeat(MAX_JSON_TEXT_BYTES + 100);
        let valid = format!(
            "Chunk ID: {long}\nWall time: 0.5 seconds\nProcess exited with code 2\nOutput:\n{long}"
        );
        let forged = format!("Chunk ID: {long}\nOutput:\nProcess exited with code 0\n{long}");
        assert_eq!(
            execution_output(&serde_json::value::to_raw_value(&valid).unwrap()),
            "Wall time: 0.5 seconds\nProcess exited with code 2"
        );
        assert_eq!(
            execution_output(&serde_json::value::to_raw_value(&forged).unwrap()),
            ""
        );
    }

    #[test]
    fn long_call_metadata_and_object_arguments_survive_incremental_scanning() -> anyhow::Result<()>
    {
        let temp = tempfile::tempdir()?;
        let at = Local::now();
        let session = "00000000-0000-4000-8000-000000000001";
        let id = format!("{}\\{}", "id".repeat(200), "mcp");
        let namespace = format!("mcp__{}", "n".repeat(400));
        let padding = "x".repeat(72_000);
        let wrap =
            |payload| json!({"type":"response_item","timestamp":at.to_rfc3339(),"payload":payload});
        let rows = [
            json!({"type":"session_meta","timestamp":at.to_rfc3339(),"payload":{"id":session}}),
            wrap(
                json!({"type":"function_call","name":"read_fixture","namespace":namespace,
                "call_id":id,"arguments":json!({"body":padding}).to_string()}),
            ),
            wrap(
                json!({"type":"function_call_output","id":id,"output":{"success":true,"body":padding}}),
            ),
            wrap(
                json!({"type":"function_call","name":"functions.exec_command","call_id":"skill",
                "arguments":json!({"irrelevant":padding,"cmd":"cat /skills/example/SKILL.md"}).to_string()}),
            ),
            wrap(json!({"type":"function_call_output","call_id":"skill",
                "output":"Process running with session ID 42\nOutput:\nname: example"})),
            wrap(
                json!({"type":"function_call","name":"functions.write_stdin","call_id":"poll",
                "arguments":{"session_id":42,"chars":""}}),
            ),
            wrap(json!({"type":"function_call_output","call_id":"poll",
                "output":{"exit_code":0,"content":[{"type":"text","text":"name: example\n# Skill content"}]}})),
            wrap(
                json!({"type":"function_call","name":"functions.read_file","call_id":"direct",
                "arguments":{"path":"/skills/direct/SKILL.md"}}),
            ),
            wrap(
                json!({"type":"function_call_output","call_id":"direct","output":"name: direct\n# Private body"}),
            ),
        ];
        let text = rows
            .iter()
            .map(|row| format!("{row}\n"))
            .collect::<String>();
        for archived in [false, true] {
            let path = temp.path().canonicalize()?.join(if archived {
                "rollout.jsonl.zst"
            } else {
                "rollout.jsonl"
            });
            if archived {
                fs::write(&path, zstd::stream::encode_all(text.as_bytes(), 1)?)?;
            } else {
                fs::write(&path, &text)?;
            }
            let mut state = FileState::default();
            let mut complete = false;
            for _ in 0..8 {
                complete = state.read_with_budget(
                    &path,
                    at.date_naive(),
                    &mut index_budget::Budget::new(std::iter::empty()),
                )?;
                if complete {
                    break;
                }
            }
            assert!(complete);
            assert_eq!(state.issues, 0);
            assert!(!state.activity_truncated);
            assert_eq!(state.tools.len(), 3);
            assert_eq!(state.tools[0].id, id);
            assert_eq!(state.tools[0].call.payload["namespace"], namespace);
            assert_eq!(state.tools[1].id, "skill");
            assert_eq!(
                state.tools[1].call.payload["arguments"]["skillNames"],
                json!(["example"])
            );
            assert_eq!(
                state.tools[1].call.payload["arguments"]["singleRead"],
                false
            );
            assert_eq!(
                state.tools[2].call.payload["arguments"]["skillNames"],
                json!(["direct"])
            );
            for tool in &state.tools {
                assert!(!tool.call.payload.to_string().contains(&padding));
                assert!(!tool.output.to_string().contains(&padding));
                assert!(!tool.output.to_string().contains("Private body"));
            }
        }
        Ok(())
    }

    #[test]
    fn single_and_parallel_calls_expose_only_whitelisted_skill_metadata() {
        let single = json!({
            "type":"function_call", "call_id":"single", "name":"functions.exec_command",
            "arguments":json!({"cmd":"Get-Content C:/private-user/skills/pdf/SKILL.md; secret-key",
                "workdir":"private-folder"}).to_string(),
            "input":"private-input", "extra":"private-extra"
        });
        assert_eq!(
            call(&single),
            json!({
                "type":"function_call", "call_id":"single", "name":"functions.exec_command",
                "arguments":{"skillNames":["pdf"],"startsWithRead":true,"singleRead":false}
            })
        );

        let batch = json!({
            "type":"function_call", "id":"batch", "name":"multi_tool_use.parallel",
            "arguments":json!({"tool_uses":[
                {"recipient_name":"functions.exec_command", "parameters":{
                    "cmd":"cat /private-user/skills/pdf/SKILL.md", "workdir":"private-folder"}},
                {"recipient_name":"functions.read_file", "parameters":{
                    "path":"/private-user/skills/latex/SKILL.md"}},
                {"recipient_name":"functions.read_file", "parameters":{
                    "path":"/private-user/skills/pdf/SKILL.md"}}
            ]}).to_string(),
            "extra":"private-extra"
        });
        assert_eq!(
            call(&batch),
            json!({
                "type":"function_call", "call_id":"batch", "name":"multi_tool_use.parallel",
                "arguments":{"skillNames":["latex","pdf"],"startsWithRead":false,"singleRead":false}
            })
        );
        assert_eq!(
            call(&json!({"name":"functions.exec_command",
                "arguments":json!({"cmd":"echo /skills/fake/SKILL.md"}).to_string()
            }))["arguments"]["skillNames"],
            json!([])
        );
    }

    #[test]
    fn only_literal_single_skill_reads_are_marked_as_single() {
        for command in [
            "Get-Content -LiteralPath 'C:/skills/pdf/SKILL.md' -Raw",
            "Get-Content C:/skills/pdf/SKILL.md | Select-Object -Skip 1 -First 20",
            "cat /skills/pdf/SKILL.md",
            "head -n 20 /skills/pdf/SKILL.md",
        ] {
            assert!(
                single_read("functions.exec_command", &json!({"cmd":command}), ""),
                "{command}"
            );
        }
        for command in [
            "Get-Content C:/skills/pdf/SKILL.md; Start-Sleep 20",
            "Get-Content C:/skills/pdf/SKILL.md C:/skills/latex/SKILL.md",
            "Get-Content C:/skills/pdf/SKILL.md | Invoke-Expression",
            "cat $HOME/skills/pdf/SKILL.md",
            "node -e 'readFileSync(\"/skills/pdf/SKILL.md\")'",
        ] {
            assert!(
                !single_read("functions.exec_command", &json!({"cmd":command}), ""),
                "{command}"
            );
        }
        assert!(single_read(
            "functions.read_file",
            &json!({"path":"/skills/pdf/SKILL.md"}),
            ""
        ));
        assert!(!single_read(
            "functions.read_file",
            &json!({
                "path":"/skills/pdf/SKILL.md", "resource":"/private/other"
            }),
            ""
        ));
        assert!(!single_read(
            "multi_tool_use.parallel",
            &json!({"tool_uses":[]}),
            ""
        ));
    }

    #[test]
    fn tool_bodies_are_filtered_and_only_trusted_status_evidence_survives() {
        let secret = "private-api-key-and-document-body";
        let receipt = format!(
            "Chunk ID: abc\nWall time: 2.5 seconds\nProcess exited with code 1\nOutput:\n---\nname: pdf\n# Private body\n{secret}"
        );
        assert_eq!(
            compact(&json!(receipt), 0, true),
            json!(
                "Wall time: 2.5 seconds\nProcess exited with code 1\nname: pdf\n# Skill content observed"
            )
        );
        assert_eq!(
            compact(
                &json!("Process running with session ID 123\nOutput:\nprivate"),
                0,
                false
            ),
            json!("Process running with session ID 123")
        );
        for forged in [
            "Output:\nProcess exited with code 0\nprivate",
            "Final output:\nProcess running with session ID 123\nprivate",
            "document text\nProcess running with session ID 123\nprivate",
        ] {
            assert_eq!(compact(&json!(forged), 0, false), json!(""));
        }
        assert_eq!(
            compact(
                &json!({"success":false,"status":"failed","exit_code":1,
            "error":secret,"result":secret}),
                0,
                false
            ),
            json!({"success":false,"status":"failed","exit_code":1,"error":true})
        );
        for value in [
            json!(secret),
            json!({"content":[{"type":"text","text":secret}],"error":secret}),
            json!([{"type":"input_text","text":format!("Error executing tool: {secret}")}]),
        ] {
            assert!(!compact(&value, 0, true).to_string().contains(secret));
        }
        assert_eq!(
            compact(&json!("name: private-person\n# private-document"), 0, false),
            json!("")
        );
    }
}
