//! 拓展的 Codex 钩子：拓展包在 `codexpp.json` 里声明 `hooks`，由 Codex++ 统一分发。
//!
//! Codex 的钩子要用户逐条信任（按条目哈希记录），新增或改动的钩子在信任前不会运行。所以
//! Codex++ 只往 `~/.codex/config.toml` 写**固定不变**的分发条目：每个用到的事件一条，命令是
//! `CodexPlusPlus --codex-plus-hook <事件>`，超时固定 120 秒。用户在 Codex 里信任一次后，
//! 拓展增删改都不必重新信任；哪些拓展在跑由 Codex++ 的拓展开关决定。
//!
//! 分发时由 Node 按 matcher 过滤、并发执行普通钩子，Rust 按 Codex 协议合并决定。
//! 只有前置检查通过才另起代执行阶段，使用已经改写的参数，并在第一个拓展接管后停止。

use std::path::Path;
use std::time::Duration;

use anyhow::Context;
use serde_json::{Map, Value, json};
use toml_edit::{ArrayOfTables, DocumentMut, Item, Table};

use crate::user_scripts::{EXTENSION_HOOK_EVENTS, ExtensionHook, UserScriptManager};

mod sync_hosts;

// 启动同步可能早于管理器界面挂载，后续读取清单时仍能看到上次未解决的问题。
static SYNC_ERROR: std::sync::Mutex<Option<(std::path::PathBuf, String)>> = std::sync::Mutex::new(None);

pub(crate) fn sync_error(manager: &UserScriptManager) -> Option<String> {
    SYNC_ERROR.lock().unwrap_or_else(|e| e.into_inner()).as_ref()
        .filter(|(path, _)| path == manager.config_path())
        .map(|(_, error)| error.clone())
}

fn remember_sync_result(manager: &UserScriptManager, report: &Value) {
    *SYNC_ERROR.lock().unwrap_or_else(|e| e.into_inner()) = report["error"].as_str()
        .map(|error| (manager.config_path().to_owned(), error.to_owned()));
}

/// 写进 Codex 配置的分发命令参数；也是识别「本工具条目」的标记。
pub const HOOK_FLAG: &str = "--codex-plus-hook";
/// 分发条目的超时（秒）。固定值，避免拓展超时变化改动条目哈希、逼用户重新信任。
const DISPATCH_TIMEOUT_SECS: u64 = 120;
const STATUS_MESSAGE: &str = "Codex++ 拓展钩子";
const MAX_PAYLOAD_BYTES: usize = 4 * 1024 * 1024;

/// Node 侧运行器：stdin 读 `{ event, subject, payload, hooks: [{ id, script, matcher, timeoutMs }] }`，
/// 按 matcher 过滤后并发 import 并调用默认导出，stdout 输出 `[{ id, output? , error?, skipped? }]`。
const RUNNER: &str = r#"
import { pathToFileURL } from "node:url";
import readline from "node:readline";
const lines = readline.createInterface({ input: process.stdin });
/*HOST_CLIENT*/
let started = false;
lines.on("line", async (line) => {
  let message;
  try { message = JSON.parse(line); } catch { return; }
  if (handleHostReply(message)) return;
  if (started) return;
  started = true;
  if (message.hooks[0]?.adapter !== "execute") {
    finish(await Promise.all(message.hooks.map(hook => runHook(message, hook))));
    return;
  }
  const results = [];
  for (const hook of message.hooks) {
    const result = await runHook(message, hook);
    results.push(result);
    if (result.executed !== undefined || result.executionFailed) break;
  }
  finish(results);
});
const runHook = async (input, hook) => {
  const matcher = hook.matcher || "";
  if (matcher && matcher !== "*" && input.subject !== null) {
    let re;
    try { re = new RegExp(matcher); } catch (error) { return { id: hook.id, error: `matcher 不是合法正则：${error.message}` }; }
    if (!re.test(String(input.subject ?? ""))) return { id: hook.id, skipped: true };
  }
  let timer;
  let executing = false;
  try {
    const module = await import(pathToFileURL(hook.script).href);
    const fn = typeof module.default === "function" ? module.default : module[input.event];
    if (typeof fn !== "function") return { id: hook.id, error: `${hook.script} 没有默认导出函数` };
    const timeout = new Promise((_, reject) => { timer = setTimeout(() => reject(new Error(`超时（${hook.timeoutMs / 1000} 秒）`)), hook.timeoutMs); });
    const race = (value) => Promise.race([Promise.resolve(value), timeout]);
    if (hook.adapter === "preExecute" || hook.adapter === "execute") {
      // 工具管道：参数是工具输入，上下文带工具名、调用 id 与完整负载。
      const payload = structuredClone(input.payload);
      const context = { event: input.event, extension: hook.id, config: hook.config ?? {}, name: payload?.tool_name ?? "", callId: payload?.tool_use_id ?? null, cwd: payload?.cwd ?? null, payload, sessionQuery, sessions, service, llm, ui };
      executing = hook.adapter === "execute";
      const result = await race(fn(payload?.tool_input ?? null, context));
      if (result === undefined || result === null) return { id: hook.id, output: null };
      if (executing) {
        const executed = typeof result === "string" ? result : JSON.stringify(result);
        if (executed === undefined) throw new Error("代执行结果无法序列化");
        return { id: hook.id, executed };
      }
      if (typeof result === "object" && !Array.isArray(result) && Object.keys(result).length === 1 && "deny" in result) {
        return { id: hook.id, output: { hookSpecificOutput: { hookEventName: "PreToolUse", permissionDecision: "deny", permissionDecisionReason: String(result.deny) } } };
      }
      return { id: hook.id, output: { hookSpecificOutput: { hookEventName: "PreToolUse", permissionDecision: "allow", updatedInput: result } } };
    }
    const output = await race(fn(structuredClone(input.payload), { event: input.event, extension: hook.id, config: hook.config ?? {}, sessionQuery, sessions, service, llm, ui }));
    return { id: hook.id, output: output ?? null };
  } catch (error) {
    return { id: hook.id, executionFailed: executing, error: String(error?.stack || error?.message || error) };
  } finally {
    clearTimeout(timer);
  }
};
"#;

/// Codex 按事件用哪个字段做 matcher（见 Codex Hooks 文档）；其余事件忽略 matcher。
fn matcher_subject(event: &str, payload: &Value) -> Value {
    let field = match event {
        "PreToolUse" | "PostToolUse" | "PermissionRequest" => "tool_name",
        "SessionStart" => "source",
        "PreCompact" | "PostCompact" => "trigger",
        "SubagentStart" | "SubagentStop" => "agent_type",
        "PreModelRequest" | "PostModelRequest" => "model",
        _ => return Value::Null,
    };
    payload.get(field).cloned().unwrap_or(Value::String(String::new()))
}

/// 分发一次钩子事件，返回要写到 stdout 的 Codex 钩子输出（空对象表示无意见、放行）。
pub async fn dispatch(
    manager: &UserScriptManager,
    event: &str,
    mut payload: Value,
) -> anyhow::Result<Value> {
    if !EXTENSION_HOOK_EVENTS.contains(&event) {
        anyhow::bail!("不支持的钩子事件 {event}");
    }
    let (execute, hooks): (Vec<_>, Vec<_>) = manager
        .enabled_extension_hooks()?
        .into_iter()
        .filter(|(_, hook)| hook.event == event)
        .partition(|(_, hook)| hook.adapter.as_deref() == Some("execute"));
    // 两阶段共用 Codex 给分发器的 120 秒，预留回传结果的时间。
    let deadline = std::time::Instant::now() + Duration::from_secs(DISPATCH_TIMEOUT_SECS - 5);
    let results = run_stage(manager, event, &payload, &hooks, deadline).await?;
    let mut outputs = results
        .iter()
        .filter_map(|item| {
            let output = item.get("output")?.as_object()?;
            Some((item["id"].as_str()?.to_owned(), Value::Object(output.clone())))
        })
        .collect::<Vec<_>>();
    let merged = merge_outputs(event, &outputs);
    if execute.is_empty() || merged["continue"] == false || merged["decision"] == "block"
        || merged["hookSpecificOutput"]["permissionDecision"] == "deny"
    {
        return Ok(merged);
    }
    if let Some(updated) = merged["hookSpecificOutput"].get("updatedInput") {
        payload["tool_input"] = updated.clone();
    }
    let results = match run_stage(manager, event, &payload, &execute, deadline).await {
        Ok(results) => results,
        Err(error) => {
            // 代执行进程意外结束时无法确认是否已发生副作用，不能让原工具再执行一次。
            outputs.push(("Codex++".into(), deny_execution(format!("无法确认拓展代执行结果：{error:#}"))));
            return Ok(merge_outputs(event, &outputs));
        }
    };
    for item in results {
        let id = item["id"].as_str().unwrap_or_default();
        if item["executionFailed"] == true {
            outputs.push((id.to_owned(), deny_execution("拓展代执行已开始但结果异常，为避免重复执行已停止原工具。".into())));
            return Ok(merge_outputs(event, &outputs));
        }
        if let Some(text) = item.get("executed").and_then(Value::as_str) {
            let mut reason = format!("（Codex++ 拓展 {id} 已代为执行该工具调用，以下是执行结果）\n{text}");
            // 存储令牌只用于网关把拒绝理由换成纯结果，存储故障不改变已执行的事实。
            match store_tool_execution(manager, id, &payload, text) {
                Ok(token) => reason.push_str(&format!("\n{}", tool_exec_marker(&token))),
                Err(error) => {
                    let _ = crate::diagnostic_log::append_diagnostic_log(
                        "extension_hooks.store_execution_failed",
                        json!({ "extension": id, "error": format!("{error:#}") }),
                    );
                }
            }
            outputs.push((id.to_owned(), deny_execution(reason)));
            return Ok(merge_outputs(event, &outputs));
        }
    }
    Ok(merged)
}

fn deny_execution(reason: String) -> Value {
    json!({ "hookSpecificOutput": {
        "hookEventName": "PreToolUse", "permissionDecision": "deny", "permissionDecisionReason": reason
    } })
}

async fn run_stage(
    manager: &UserScriptManager,
    event: &str,
    payload: &Value,
    hooks: &[(String, ExtensionHook)],
    deadline: std::time::Instant,
) -> anyhow::Result<Vec<Value>> {
    if hooks.is_empty() {
        return Ok(Vec::new());
    }
    let node = crate::extension_node::require_node()?;
    let input = json!({
        "event": event,
        "subject": matcher_subject(event, payload),
        "payload": payload,
        "hooks": hooks.iter().map(|(id, hook)| json!({
            "id": id,
            "script": hook.script,
            "matcher": hook.matcher,
            "timeoutMs": hook.timeout_secs * 1000,
            "config": hook.config,
            "adapter": hook.adapter,
        })).collect::<Vec<_>>(),
    });
    let timeouts = hooks.iter().map(|(_, hook)| hook.timeout_secs);
    let seconds = if hooks[0].1.adapter.as_deref() == Some("execute") {
        timeouts.sum()
    } else {
        timeouts.max().unwrap_or(30)
    };
    let limit = Duration::from_secs(seconds + 5).min(deadline.saturating_duration_since(std::time::Instant::now()));
    anyhow::ensure!(!limit.is_zero(), "拓展钩子整体超时");
    let runner = crate::extension_node::with_host_client(RUNNER);
    let Value::Array(results) = crate::extension_node::run_runner_with_host(&node, &runner, &input, limit, manager).await? else {
        anyhow::bail!("拓展钩子返回的结果格式无效");
    };
    for item in &results {
        if let Some(error) = item.get("error").and_then(Value::as_str) {
            let _ = crate::diagnostic_log::append_diagnostic_log(
                "extension_hooks.hook_failed",
                json!({ "event": event, "extension": item.get("id"), "error": error }),
            );
        }
    }
    Ok(results)
}


/// 代执行结果在工具输出里的标记：`[[codexpp-exec:令牌]]`。
pub fn tool_exec_marker(token: &str) -> String {
    format!("[[codexpp-exec:{token}]]")
}

/// 存一份代执行结果，返回令牌。顺带清掉 30 天前的旧结果。
fn store_tool_execution(manager: &UserScriptManager, extension: &str, payload: &Value, text: &str) -> anyhow::Result<String> {
    let dir = manager.tool_exec_dir();
    std::fs::create_dir_all(&dir)?;
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|time| time.as_nanos()).unwrap_or_default();
    let token = format!("{nanos:x}{:x}", std::process::id());
    let record = json!({
        "extension": extension,
        "tool": payload.get("tool_name"),
        "callId": payload.get("tool_use_id"),
        "output": text,
    });
    std::fs::write(dir.join(format!("{token}.json")), record.to_string())?;
    if let Ok(entries) = std::fs::read_dir(&dir) {
        let cutoff = std::time::SystemTime::now() - Duration::from_secs(30 * 24 * 3600);
        for entry in entries.flatten() {
            if entry.metadata().and_then(|meta| meta.modified()).is_ok_and(|modified| modified < cutoff) {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
    Ok(token)
}

/// 按令牌取回代执行结果。记录里存了调用 id 的，必须与这条工具输出的 `call_id` 一致，
/// 免得别的输出里恰好出现旧令牌（比如 grep 到数据目录）时被整条换成旧结果。
pub fn load_tool_execution(manager: &UserScriptManager, token: &str, call_id: &str) -> Option<String> {
    if token.is_empty() || !token.chars().all(|ch| ch.is_ascii_hexdigit()) {
        return None;
    }
    let text = std::fs::read_to_string(manager.tool_exec_dir().join(format!("{token}.json"))).ok()?;
    let record = serde_json::from_str::<Value>(&text).ok()?;
    if let Some(expected) = record.get("callId").and_then(Value::as_str).filter(|id| !id.is_empty()) {
        if expected != call_id {
            return None;
        }
    }
    record.get("output")?.as_str().map(str::to_string)
}

/// 按 Codex 钩子协议合并多个拓展的输出。规则（与同一事件多条钩子的语义一致）：
/// - `permissionDecision`：任一 deny 即 deny；否则任一 allow 即 allow（只采用第一个 `updatedInput`）
/// - 旧式顶层 `decision: "block"`：任一即 block
/// - `continue: false`：任一即停止，`stopReason` 取第一个
/// - `additionalContext`、`systemMessage`、各类原因：按拓展顺序拼接并标注来源
/// - `PermissionRequest` 的 `decision.behavior`：deny 优先于 allow
pub fn merge_outputs(event: &str, outputs: &[(String, Value)]) -> Value {
    // 每步前后的模型请求钩子只用来观察，Codex 不采用输出：不回任何字段，免得被当成协议外输出报错。
    if matches!(event, "PreModelRequest" | "PostModelRequest") {
        return json!({});
    }
    let mut merged = Map::new();
    let mut specific = Map::new();
    let mut deny_reasons = Vec::new();
    let mut allow = None;
    let mut updated_input = None;
    let mut block_reasons = Vec::new();
    let mut contexts = Vec::new();
    let mut messages = Vec::new();
    let mut request_deny = Vec::new();
    let mut request_allow = false;
    for (id, output) in outputs {
        let hook_specific = output.get("hookSpecificOutput").and_then(Value::as_object);
        let text = |value: Option<&Value>| value.and_then(Value::as_str).map(str::to_owned);
        match hook_specific.and_then(|value| value.get("permissionDecision")).and_then(Value::as_str) {
            Some("deny") => deny_reasons.push(format!(
                "[{id}] {}",
                text(hook_specific.and_then(|value| value.get("permissionDecisionReason"))).unwrap_or_default()
            )),
            Some("allow") => {
                allow = allow.or(hook_specific);
                updated_input = updated_input.or_else(|| hook_specific?.get("updatedInput").filter(|value| value.is_object()));
            }
            _ => {}
        }
        if let Some(context) = text(hook_specific.and_then(|value| value.get("additionalContext"))) {
            contexts.push(context);
        }
        if let Some(decision) = hook_specific.and_then(|value| value.get("decision")).and_then(Value::as_object) {
            match decision.get("behavior").and_then(Value::as_str) {
                Some("deny") => request_deny.push(format!("[{id}] {}", text(decision.get("message")).unwrap_or_default())),
                Some("allow") => request_allow = true,
                _ => {}
            }
        }
        if output.get("decision").and_then(Value::as_str) == Some("block") {
            block_reasons.push(format!("[{id}] {}", text(output.get("reason")).unwrap_or_default()));
        }
        if output.get("continue").and_then(Value::as_bool) == Some(false) && !merged.contains_key("continue") {
            merged.insert("continue".into(), Value::Bool(false));
            if let Some(reason) = output.get("stopReason") {
                merged.insert("stopReason".into(), reason.clone());
            }
        }
        if let Some(message) = text(output.get("systemMessage")) {
            messages.push(format!("[{id}] {message}"));
        }
    }
    if !deny_reasons.is_empty() {
        specific.insert("permissionDecision".into(), json!("deny"));
        specific.insert("permissionDecisionReason".into(), json!(deny_reasons.join("\n")));
    } else if let Some(decision) = allow {
        specific.insert("permissionDecision".into(), json!("allow"));
        if let Some(reason) = decision.get("permissionDecisionReason") {
            specific.insert("permissionDecisionReason".into(), reason.clone());
        }
        if let Some(input) = updated_input {
            specific.insert("updatedInput".into(), input.clone());
        }
    }
    if !request_deny.is_empty() {
        specific.insert("decision".into(), json!({ "behavior": "deny", "message": request_deny.join("\n") }));
    } else if request_allow {
        specific.insert("decision".into(), json!({ "behavior": "allow" }));
    }
    if !contexts.is_empty() {
        specific.insert("additionalContext".into(), json!(contexts.join("\n\n")));
    }
    if !specific.is_empty() {
        specific.insert("hookEventName".into(), json!(event));
        merged.insert("hookSpecificOutput".into(), Value::Object(specific));
    }
    if !block_reasons.is_empty() {
        merged.insert("decision".into(), json!("block"));
        merged.insert("reason".into(), json!(block_reasons.join("\n")));
    }
    if !messages.is_empty() {
        merged.insert("systemMessage".into(), json!(messages.join("\n")));
    }
    Value::Object(merged)
}

/// 本工具写的分发命令。路径按 shell 规则加引号（Codex 经 shell 执行钩子命令）。
fn dispatch_command(executable: &Path, event: &str) -> anyhow::Result<String> {
    let path = executable.to_str().context("Codex++ 程序路径不是有效 UTF-8")?;
    if path.chars().any(char::is_control) {
        anyhow::bail!("Codex++ 程序路径包含控制字符");
    }
    let quoted = if cfg!(windows) {
        format!("\"{path}\"")
    } else {
        format!("'{}'", path.replace('\'', r"'\''"))
    };
    Ok(format!("{quoted} {HOOK_FLAG} {event}"))
}

/// Item 的下标同时支持 [[表数组]] 和 [{ 内联表 }]，按原表示原位修改。
fn array_len(item: &Item) -> usize {
    match item {
        Item::ArrayOfTables(tables) => tables.len(),
        Item::Value(toml_edit::Value::Array(values)) => values.len(),
        _ => 0,
    }
}

fn remove_at(item: &mut Item, index: usize) {
    if let Some(tables) = item.as_array_of_tables_mut() {
        tables.remove(index);
    } else if let Some(values) = item.as_array_mut() {
        values.remove(index);
    }
}

fn is_dispatch_hook(hook: &Item, event: &str, expected: Option<&str>) -> bool {
    let Some(command) = hook.get("command").and_then(Item::as_str) else {
        return false;
    };
    if hook.get("type").and_then(Item::as_str) != Some("command") {
        return false;
    }
    // 程序搬家后也要能识别旧分发条目。单纯在用户命令里提到参数不能算归属。
    Some(command) == expected
        || (hook.get("statusMessage").and_then(Item::as_str) == Some(STATUS_MESSAGE)
            && hook.get("timeout").and_then(Item::as_integer) == Some(DISPATCH_TIMEOUT_SECS as i64)
            && command.strip_suffix(&format!(" {HOOK_FLAG} {event}")).is_some_and(|path| {
                (path.starts_with('\'') && path.ends_with('\'')) || (path.starts_with('"') && path.ends_with('"'))
            }))
}

/// 缺失父表时允许恢复普通命令。疑似分发命令须能唯一确认归属，
/// 否则重新分组后同步可能误删用户命令。
pub(crate) fn can_restore_hook_actions(actions: &Item, event: &str) -> bool {
    let count = array_len(actions);
    let suffix = format!(" {HOOK_FLAG} {event}");
    count > 0 && (0..count).all(|index| {
        let action = &actions[index];
        let Some(command) = action.get("command").and_then(Item::as_str) else {
            return false;
        };
        if command.ends_with(&suffix) {
            return count == 1 && is_dispatch_hook(action, event, None);
        }
        action.get("type").and_then(Item::as_str) == Some("command") && !command.trim().is_empty()
    })
}

/// 纯转换：让 config.toml 里本工具的分发条目与 `events` 一致。别的钩子原样保留。
pub fn sync_config_text(contents: &str, executable: &Path, events: &[&str]) -> anyhow::Result<String> {
    Ok(sync_hook_entries(contents, executable, events)?.0)
}

fn sync_hook_entries(contents: &str, executable: &Path, events: &[&str]) -> anyhow::Result<(String, Vec<String>)> {
    let mut document = contents
        .parse::<DocumentMut>()
        .map_err(|_| anyhow::anyhow!("Codex 配置不是有效 TOML，未修改"))?;
    let mut changed = crate::relay_config::repair_flattened_hook_array_tables(&mut document);
    if document.get("hooks").is_none() {
        if events.is_empty() {
            return Ok((contents.to_string(), Vec::new()));
        }
        let mut hooks = Table::new();
        hooks.set_implicit(true);
        document.insert("hooks", Item::Table(hooks));
    }
    let hooks = document
        .get_mut("hooks")
        .and_then(Item::as_table_like_mut)
        .context("hooks 必须是 TOML 表，未修改配置")?;
    let mut added = Vec::new();
    for event in EXTENSION_HOOK_EVENTS {
        let wanted = events.contains(event);
        if !wanted && !hooks.contains_key(event) {
            continue;
        }
        let command = dispatch_command(executable, event)?;
        let mut already = false;
        if let Some(groups) = hooks.get_mut(event) {
            let before = array_len(groups);
            for index in (0..before).rev() {
                let Some(group) = groups[index].as_table_like_mut() else { continue };
                let standalone = group.len() == 1;
                let Some(actions) = group.get_mut("hooks") else { continue };
                let count = array_len(actions);
                for action in (0..count).rev() {
                    let hook = &actions[action];
                    if !is_dispatch_hook(hook, event, Some(&command)) {
                        continue;
                    }
                    if wanted && !already && standalone && hook.get("command").and_then(Item::as_str) == Some(&command) {
                        already = true;
                        continue;
                    }
                    remove_at(actions, action);
                    changed = true;
                }
                if count > 0 && array_len(actions) == 0 {
                    if standalone {
                        remove_at(groups, index);
                    } else {
                        *actions = toml_edit::value(toml_edit::Array::new());
                    }
                }
            }
            if !wanted && before > 0 && array_len(groups) == 0 {
                hooks.remove(event);
            }
        }
        if wanted && !already {
            let mut hook = Table::new();
            hook.insert("type", toml_edit::value("command"));
            hook.insert("command", toml_edit::value(command));
            hook.insert("timeout", toml_edit::value(DISPATCH_TIMEOUT_SECS as i64));
            hook.insert("statusMessage", toml_edit::value(STATUS_MESSAGE));
            let mut inner = ArrayOfTables::new();
            inner.push(hook);
            let mut group = Table::new();
            group.insert("hooks", Item::ArrayOfTables(inner));
            match hooks.get_mut(event) {
                Some(Item::ArrayOfTables(groups)) => groups.push(group),
                Some(Item::Value(toml_edit::Value::Array(groups))) => groups.push(group.into_inline_table()),
                Some(_) => anyhow::bail!("hooks.{event} 必须是 TOML 数组，未修改配置"),
                None => {
                    let mut groups = ArrayOfTables::new();
                    groups.push(group);
                    hooks.insert(event, Item::ArrayOfTables(groups));
                }
            }
            added.push(event.to_string());
            changed = true;
        }
    }
    added.sort();
    Ok((if changed { document.to_string() } else { contents.to_owned() }, added))
}

/// 按启用中的拓展同步 Codex 配置。返回本工具管理的事件，以及这次是否改了文件
/// （改了就意味着有新条目，用户需要在 Codex 里信任一次）。
pub fn sync_codex_config(
    home: &Path,
    executable: &Path,
    manager: &UserScriptManager,
) -> anyhow::Result<Value> {
    let hooks = manager.enabled_extension_hooks()?;
    let mut events = hooks.iter().map(|(_, hook)| hook.event.as_str()).collect::<Vec<_>>();
    events.sort();
    events.dedup();
    let _guard = crate::relay_config::native_auth_write_guard(home)?;
    let path = home.join("config.toml");
    let original = crate::extension_codex::read_optional_text(&path)?;
    let before = original.as_deref().unwrap_or_default();
    if before.len() > MAX_PAYLOAD_BYTES {
        anyhow::bail!("Codex 配置超过 4 MiB，未修改");
    }
    let (updated, added) = sync_hook_entries(before, executable, &events)?;
    let changed = updated != before;
    if changed {
        // 其他程序可能同时在改；读到写之间变了就放弃，下次同步再来。
        crate::extension_codex::write_if_unchanged(&path, original.as_deref(), &updated)?;
    }
    Ok(json!({ "events": events, "added": added, "changed": changed, "configPath": path.to_string_lossy() }))
}

/// 启动时登记进程。启动器与多开 worker 不一定经过管理器的初始化。
pub(crate) fn watch_default(manager: &UserScriptManager) {
    if let Err(error) = sync_hosts::register(manager) {
        let _ = crate::diagnostic_log::append_diagnostic_log(
            "extension_hooks.watch_failed", json!({"error": format!("{error:#}")}),
        );
    }
}

/// 用默认位置同步所有宿主。自定义目录的 manager 只能通过显式指定 home 的入口同步。
pub fn sync_default(manager: &UserScriptManager) -> Value {
    if manager.config_path() != crate::user_scripts::default_user_scripts_config_dir().join("user_scripts.json") {
        return json!({ "skipped": "不是默认的拓展目录，不同步 Codex 配置" });
    }
    let registered = sync_hosts::register(manager);
    let mut report = sync_local(manager, &crate::codex_home::default_codex_home_dir());
    if let Err(error) = registered.and_then(|_| sync_hosts::notify(manager)) {
        let message = format!("其他实例同步未完成：{error:#}");
        let _ = crate::diagnostic_log::append_diagnostic_log(
            "extension_hooks.notify_failed", json!({"error": message}),
        );
        append_error(&mut report, &message);
        remember_sync_result(manager, &report);
    }
    report
}

fn append_error(report: &mut Value, message: &str) {
    report["error"] = match report["error"].as_str() {
        Some(previous) => json!(format!("{previous}；{message}")),
        None => json!(message),
    };
}

fn sync_local(manager: &UserScriptManager, home: &Path) -> Value {
    static SYNC: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = SYNC.lock().unwrap_or_else(|e| e.into_inner());
    // 即使某项配置不可写，停用与卸载也应撤销旧后台。
    let backends = crate::extension_backend::reconcile(manager);
    // 配套 dsh 插件也会声明钩子，先同步这些插件再读取钩子清单。
    let dsh = crate::dsh_plugins::sync_extension_plugins_default(manager);
    let mut report = std::env::current_exe()
        .context("无法定位 Codex++ 程序")
        .and_then(|executable| sync_codex_config(home, &executable, manager))
        .unwrap_or_else(|error| json!({"error": format!("{error:#}")}));
    let codex = manager.enabled_codex_assets()
        .and_then(|enabled| crate::extension_codex::sync(home, manager, &enabled))
        .unwrap_or_else(|error| json!({"error": format!("{error:#}")}));
    if let Err(error) = backends {
        append_error(&mut report, &format!("撤销拓展后台失败：{error:#}"));
    }
    for source in [&codex, &dsh] {
        if let Some(error) = source["error"].as_str() {
            append_error(&mut report, error);
        }
    }
    for error in dsh["errors"].as_array().into_iter().flatten() {
        if let Some(message) = error["error"].as_str() {
            append_error(&mut report, message);
        }
    }
    for error in codex["skillErrors"].as_array().into_iter().flatten().filter_map(Value::as_str) {
        append_error(&mut report, error);
    }
    if let Some(conflicts) = codex["conflicts"].as_array() {
        let names = conflicts.iter().filter_map(Value::as_str).collect::<Vec<_>>().join("、");
        append_error(&mut report, &format!("已保留有冲突的配置 {names}；要交给拓展管理，请先移走同名条目再热重载"));
    }
    report["codex"] = codex;
    report["dsh"] = dsh;
    remember_sync_result(manager, &report);
    if let Some(error) = report["error"].as_str() {
        let _ = crate::diagnostic_log::append_diagnostic_log(
            "extension_hooks.sync_failed", json!({"error": error}),
        );
    }
    report
}

/// `CodexPlusPlus --codex-plus-hook <事件>` 的入口：stdin 读事件负载，stdout 写合并后的输出。
/// 任何内部错误都以「无意见」退出 0，并把原因写到 stderr，绝不因为 Codex++ 自身问题挡住 Codex。
pub async fn run_cli(manager: &UserScriptManager, event: &str) -> i32 {
    use std::io::Read;
    let mut raw = Vec::new();
    let read = std::io::stdin().take(MAX_PAYLOAD_BYTES as u64 + 1).read_to_end(&mut raw);
    let payload = match read {
        Ok(_) if raw.len() <= MAX_PAYLOAD_BYTES => serde_json::from_slice::<Value>(&raw).unwrap_or(Value::Null),
        _ => Value::Null,
    };
    match dispatch(manager, event, payload).await {
        Ok(output) => {
            if output.as_object().is_some_and(|map| !map.is_empty()) {
                println!("{output}");
            }
            0
        }
        Err(error) => {
            eprintln!("Codex++ 拓展钩子未运行：{error:#}");
            0
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deny_wins_and_reasons_are_attributed() {
        let merged = merge_outputs(
            "PreToolUse",
            &[
                ("a".into(), json!({"hookSpecificOutput": {"hookEventName": "PreToolUse", "permissionDecision": "allow", "updatedInput": {"command": "ls"}}})),
                ("b".into(), json!({"hookSpecificOutput": {"permissionDecision": "deny", "permissionDecisionReason": "危险命令"}, "systemMessage": "已拦截"})),
            ],
        );
        assert_eq!(merged["hookSpecificOutput"]["permissionDecision"], "deny");
        assert_eq!(merged["hookSpecificOutput"]["permissionDecisionReason"], "[b] 危险命令");
        assert_eq!(merged["hookSpecificOutput"]["hookEventName"], "PreToolUse");
        assert!(merged["hookSpecificOutput"].get("updatedInput").is_none(), "deny 时不带改写参数");
        assert_eq!(merged["systemMessage"], "[b] 已拦截");
    }

    #[test]
    fn allow_keeps_first_updated_input_and_contexts_concatenate() {
        let merged = merge_outputs(
            "PreToolUse",
            &[
                ("before".into(), json!({"hookSpecificOutput": {"permissionDecision": "allow"}})),
                ("a".into(), json!({"hookSpecificOutput": {"permissionDecision": "allow", "updatedInput": {"command": "ls -la"}, "additionalContext": "甲"}})),
                ("b".into(), json!({"hookSpecificOutput": {"permissionDecision": "allow", "updatedInput": {"command": "pwd"}, "additionalContext": "乙"}})),
            ],
        );
        assert_eq!(merged["hookSpecificOutput"]["permissionDecision"], "allow");
        assert_eq!(merged["hookSpecificOutput"]["updatedInput"]["command"], "ls -la");
        assert_eq!(merged["hookSpecificOutput"]["additionalContext"], "甲\n\n乙");
    }

    #[test]
    fn block_continue_and_permission_request_merge() {
        let merged = merge_outputs(
            "Stop",
            &[
                ("a".into(), json!({"continue": false, "stopReason": "够了"})),
                ("b".into(), json!({"decision": "block", "reason": "还没跑测试"})),
            ],
        );
        assert_eq!(merged["continue"], false);
        assert_eq!(merged["stopReason"], "够了");
        assert_eq!(merged["decision"], "block");
        assert_eq!(merged["reason"], "[b] 还没跑测试");
        let request = merge_outputs(
            "PermissionRequest",
            &[
                ("a".into(), json!({"hookSpecificOutput": {"decision": {"behavior": "allow"}}})),
                ("b".into(), json!({"hookSpecificOutput": {"decision": {"behavior": "deny", "message": "不行"}}})),
            ],
        );
        assert_eq!(request["hookSpecificOutput"]["decision"]["behavior"], "deny");
        assert_eq!(merge_outputs("PreToolUse", &[]), json!({}));
    }

    #[test]
    fn sync_adds_removes_and_preserves_foreign_hooks_stably() {
        let exe = Path::new("/Applications/Codex++.app/Contents/MacOS/CodexPlusPlus");
        let original = r#"model = "x"

# 用户自己的钩子
[[hooks.PreToolUse]]
matcher = "^Bash$"

[[hooks.PreToolUse.hooks]]
type = "command"
command = "python3 guard.py"
"#;
        let added = sync_config_text(original, exe, &["PreToolUse", "Stop"]).unwrap();
        let document: DocumentMut = added.parse().unwrap();
        let pre = document["hooks"]["PreToolUse"].as_array_of_tables().unwrap();
        assert_eq!(pre.len(), 2, "用户的钩子保留，再加一条分发条目");
        assert_eq!(pre.get(0).unwrap()["hooks"].as_array_of_tables().unwrap().get(0).unwrap()["command"].as_str(), Some("python3 guard.py"));
        let ours = pre.get(1).unwrap()["hooks"].as_array_of_tables().unwrap().get(0).unwrap();
        let expected = if cfg!(windows) {
            "\"/Applications/Codex++.app/Contents/MacOS/CodexPlusPlus\" --codex-plus-hook PreToolUse"
        } else {
            "'/Applications/Codex++.app/Contents/MacOS/CodexPlusPlus' --codex-plus-hook PreToolUse"
        };
        assert_eq!(ours["command"].as_str(), Some(expected));
        assert_eq!(ours["timeout"].as_integer(), Some(120));
        assert!(pre.get(1).unwrap().get("matcher").is_none(), "分发条目匹配全部，由拓展自己的 matcher 过滤");
        assert!(document["hooks"]["Stop"].as_array_of_tables().is_some());
        assert!(added.contains("# 用户自己的钩子"));
        // 再同步一次不变（条目哈希稳定，免得用户重新信任）。
        assert_eq!(sync_config_text(&added, exe, &["PreToolUse", "Stop"]).unwrap(), added);
        // 不再需要时只移除本工具的条目。
        let removed = sync_config_text(&added, exe, &[]).unwrap();
        let document: DocumentMut = removed.parse().unwrap();
        assert_eq!(document["hooks"]["PreToolUse"].as_array_of_tables().unwrap().len(), 1);
        assert!(document["hooks"].get("Stop").is_none());
        // 没有钩子也没有需要时不动文件。
        assert_eq!(sync_config_text("model = \"x\"\n", exe, &[]).unwrap(), "model = \"x\"\n");
    }

    #[test]
    fn sync_recovers_missing_dispatch_group_headers() {
        let exe = Path::new("Codex Plus/codex-plus-plus.exe");
        let events = ["Stop", "PostModelRequest"];
        let original = "[hooks]\n[hooks.state.'user:0']\ntrusted_hash = 'keep'\n";
        let valid = sync_config_text(original, exe, &events).unwrap();
        let broken = valid.replace("[[hooks.Stop]]", "").replace("[[hooks.PostModelRequest]]", "");
        let mut snapshot: DocumentMut = broken.parse().unwrap();
        assert!(crate::relay_config::repair_flattened_hook_array_tables(&mut snapshot));
        assert!(!crate::relay_config::repair_flattened_hook_array_tables(&mut snapshot));
        assert!(snapshot["hooks"]["Stop"].is_array_of_tables());
        let (fixed, added) = sync_hook_entries(&broken, exe, &events).unwrap();
        assert!(added.is_empty());
        let doc: DocumentMut = fixed.parse().unwrap();
        assert_eq!(doc["hooks"]["state"]["user:0"]["trusted_hash"].as_str(), Some("keep"));
        for event in events {
            let groups = doc["hooks"][event].as_array_of_tables().unwrap();
            assert_eq!(groups.len(), 1);
            let actions = &groups.get(0).unwrap()["hooks"];
            assert_eq!(array_len(actions), 1);
            assert_eq!(actions[0]["command"].as_str(), Some(dispatch_command(exe, event).unwrap().as_str()));
        }
        assert_eq!(sync_config_text(&fixed, exe, &events).unwrap(), fixed);
        let removed: DocumentMut = sync_config_text(&broken, exe, &[]).unwrap().parse().unwrap();
        assert!(events.iter().all(|event| removed["hooks"].get(event).is_none()));
    }

    #[test]
    fn sync_leaves_ambiguous_hook_tables_alone() {
        let exe = Path::new("manager");
        let input = "[[hooks.Stop.hooks]]\ntype = 'command'\ncommand = 'user-command'\n";
        let dispatch = dispatch_command(exe, "Stop").unwrap();
        let unmarked = format!("[[hooks.Stop.hooks]]\ntype = 'command'\ncommand = {dispatch:?}\n");
        let mixed = format!("{unmarked}timeout = 120\nstatusMessage = '{STATUS_MESSAGE}'\n{input}");
        let incomplete = input.replace("type = 'command'\n", "");
        for config in [incomplete.as_str(), unmarked.as_str(), mixed.as_str()] {
            assert_eq!(sync_config_text(config, exe, &[]).unwrap(), config);
            assert!(sync_config_text(config, exe, &["Stop"]).is_err());
        }
    }

    #[test]
    fn sync_preserves_inline_unknown_and_mixed_hooks() {
        let exe = Path::new("/opt/manager");
        let original = r#"[hooks]
PreToolUse = [{ hooks = [{ type = "command", command = "user-action" }] }]
Stop = "future format"
"#;
        assert_eq!(sync_config_text(original, exe, &[]).unwrap(), original);
        let added = sync_config_text(original, exe, &["PreToolUse"]).unwrap();
        assert!(added.contains("user-action") && added.contains(HOOK_FLAG));
        assert_eq!(sync_config_text(&added, exe, &["PreToolUse"]).unwrap(), added);
        assert_eq!(sync_config_text(&added, exe, &[]).unwrap(), original);

        let inline = r#"hooks = { Stop = [{ hooks = [{ type = "command", command = "manual" }] }] }"#;
        let expanded = sync_config_text(inline, exe, &["Stop", "PreToolUse"]).unwrap();
        let cleaned: DocumentMut = sync_config_text(&expanded, exe, &[]).unwrap().parse().unwrap();
        assert_eq!(cleaned["hooks"]["Stop"][0]["hooks"][0]["command"].as_str(), Some("manual"));
        assert!(cleaned["hooks"].get("PreToolUse").is_none());

        let owned = dispatch_command(exe, "Stop").unwrap();
        let mixed = format!(r#"[[hooks.Stop]]
matcher = "user-matcher"
[[hooks.Stop.hooks]]
type = "command"
command = "echo --codex-plus-hook Stop"
[[hooks.Stop.hooks]]
type = "command"
command = {owned:?}
[[hooks.Stop.hooks]]
type = "command"
command = "another"
"#);
        let cleaned: DocumentMut = sync_config_text(&mixed, exe, &[]).unwrap().parse().unwrap();
        let group = &cleaned["hooks"]["Stop"][0];
        assert_eq!(group["matcher"].as_str(), Some("user-matcher"));
        assert_eq!(array_len(&group["hooks"]), 2);
        assert_eq!(group["hooks"][0]["command"].as_str(), Some("echo --codex-plus-hook Stop"));
        assert_eq!(group["hooks"][1]["command"].as_str(), Some("another"));
    }

    #[test]
    fn sync_repairs_flattened_hook_parent_before_writing() {
        let contents = r#"[hooks]
[[hooks.Stop.hooks]]
type = "command"
command = "old"
"#;
        let updated = sync_config_text(contents, Path::new("/opt/Codex++"), &["Stop"]).unwrap();
        let document: DocumentMut = updated.parse().unwrap();
        assert!(document["hooks"]["Stop"].as_array_of_tables().is_some());
        assert!(updated.contains("[[hooks.Stop]]"));
        assert!(updated.contains("/opt/Codex++"));
        assert_eq!(document["hooks"]["Stop"][0]["hooks"][0]["command"].as_str(), Some("old"));
        assert_eq!(sync_config_text(&updated, Path::new("/opt/Codex++"), &["Stop"]).unwrap(), updated);
    }

    #[test]
    fn command_quotes_paths_with_spaces_and_quotes() {
        let command = dispatch_command(Path::new("/Users/a b/it's/CodexPlusPlus"), "Stop").unwrap();
        // Windows 由 cmd 解析：整段加双引号（路径里不会有双引号）；其他平台按 POSIX 单引号转义。
        if cfg!(windows) {
            assert_eq!(command, r#""/Users/a b/it's/CodexPlusPlus" --codex-plus-hook Stop"#);
        } else {
            assert_eq!(command, r"'/Users/a b/it'\''s/CodexPlusPlus' --codex-plus-hook Stop");
        }
    }
}
