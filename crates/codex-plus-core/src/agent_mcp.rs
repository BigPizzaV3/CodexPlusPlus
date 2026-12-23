//! MCP 服务器读写，供「全局管理 · MCP」同时管理多个 Agent。
//!
//! Codex 的 MCP 仍走 Codex++ 的公共配置（context entries）。
//! 对前端统一用 Codex 规范的 `[mcp_servers.<id>]` 表体（TOML 文本）交换，表单与解析逻辑
//! 全部复用 [`crate::mcp_config`]；格式差异在这里换算：
//!
//! | | Codex 规范（交换格式） | Claude Code `~/.claude.json` | Grok `~/.grok/config.toml` |
//! |---|---|---|---|
//! | 位置 | — | 顶层 `mcpServers` 对象 | `[mcp_servers.<id>]` 表 |
//! | HTTP 头 | `http_headers` | `headers` | `headers` |
//! | Bearer | `bearer_token` | 写成 `Authorization` 头 | 写成 `Authorization` 头 |
//! | 停用 | `enabled = false` | 无此概念：停用即移除 | `enabled = false` |
//!
//! 写入只改动目标那一条，其余内容（包括同一条里本工具不认识的键）原样保留；
//! 写前备份，写时若文件已被其他程序改过就拒绝覆盖（复用 Computer Use 的写入路径）。

use std::path::{Path, PathBuf};

use anyhow::{Context, bail, ensure};
use serde::Serialize;
use serde_json::{Map, Value};
use toml_edit::{DocumentMut, InlineTable, Item, Table};

use crate::computer_use::{parse_json_object, read_text, write_with_backup};
use crate::gateway::agents::{files::parse_jsonc, jsonc_edit};
use crate::mcp_config::{McpKeyValue, McpServerForm, McpTransport, build_mcp_toml_body, parse_mcp_toml_body};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpAgent {
    Claude,
    Grok,
    Json { id: &'static str, custom: bool, local_only: bool },
}

impl McpAgent {
    pub fn resolve(value: &str) -> anyhow::Result<(Self, PathBuf, &'static str)> {
        let agent = crate::management_agents::list()?.into_iter()
            .find(|agent| agent.id == value && agent.id != "codex")
            .with_context(|| format!("不支持的 Agent：{value}"))?;
        if let Some(error) = agent.mcp_error {
            bail!("{error}");
        }
        let path = agent.mcp.context("尚未绑定 MCP 配置")?;
        let kind = match agent.id {
            "claude" => Self::Claude,
            "grok" => Self::Grok,
            id => Self::Json { id, custom: agent.custom_mcp, local_only: agent.local_only },
        };
        Ok((kind, path, agent.name))
    }

    pub fn id(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Grok => "grok",
            Self::Json { id, .. } => id,
        }
    }
}

/// 一条 MCP 服务器：`toml_body` 是 Codex 规范的表体，可直接交给 `parse_mcp_entry` 解析成表单。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentMcpEntry {
    pub id: String,
    pub toml_body: String,
    pub enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentMcpConfig {
    pub agent: String,
    pub config_path: String,
    pub exists: bool,
    pub entries: Vec<AgentMcpEntry>,
}

pub fn load_at(agent: McpAgent, path: &Path) -> anyhow::Result<AgentMcpConfig> {
    let text = read_text(path)?;
    let entries = match (&text, agent) {
        (None, McpAgent::Json { custom: true, .. }) => bail!("绑定的 MCP 配置不存在"),
        (None, _) => Vec::new(),
        (Some(text), McpAgent::Claude) => read_claude(text, path)?,
        (Some(text), McpAgent::Grok) => read_grok(text, path)?,
        (Some(text), McpAgent::Json { .. }) => read_json(agent, text, path)?,
    };
    Ok(AgentMcpConfig {
        agent: agent.id().to_string(),
        config_path: path.to_string_lossy().into_owned(),
        exists: text.is_some(),
        entries,
    })
}

// 用表单已有的 extra_toml 保留 SSE，编辑、启停及跨 Agent 复制都经过同一表体。
const SSE_TYPE: &str = "type = \"sse\"\n";

pub fn is_sse(body: &str) -> anyhow::Result<bool> {
    let doc: DocumentMut = body.parse().context("MCP 配置不是合法的 TOML")?;
    Ok(doc.get("type").and_then(Item::as_str) == Some("sse"))
}

/// 写入或移除一条。`toml_body` 为 `None` 表示移除；返回备份文件位置（没有改动或新建文件时为空）。
pub fn save_at(agent: McpAgent, path: &Path, id: &str, toml_body: Option<&str>) -> anyhow::Result<Option<PathBuf>> {
    validate_id(id)?;
    let form = toml_body.map(parse_mcp_toml_body).transpose()?;
    if let Some(form) = &form && is_sse(&form.extra_toml)? {
        ensure!(form.transport == McpTransport::Http && !form.url.trim().is_empty(), "SSE 服务缺少 URL");
        ensure!(matches!(agent.id(), "claude" | "gemini-cli" | "qwen-code" | "vscode" | "vscode-insiders" | "vscodium"),
            "无法确认此 Agent 支持 SSE，未写入");
    }
    let before = read_text(path)?;
    let rendered = match agent {
        McpAgent::Claude => render_claude(before.as_deref(), path, id, form.as_ref())?,
        McpAgent::Grok => render_grok(before.as_deref(), path, id, form.as_ref())?,
        McpAgent::Json { .. } => render_json(agent, before.as_deref(), path, id, form.as_ref())?,
    };
    let Some(rendered) = rendered else {
        return Ok(None);
    };
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("创建 {} 失败", parent.display()))?;
    }
    write_with_backup(path, before.as_deref(), &rendered)
}

// JSON 客户端复用 Claude 的字段转换，原生字段、容器与传输协议在此处映射。
fn json_root(agent: McpAgent, before: Option<&str>, path: &Path) -> anyhow::Result<Value> {
    if matches!(agent, McpAgent::Json { custom: true, .. }) {
        let root = parse_json_object(before.context("绑定的 MCP 配置不存在")?, path)?;
        ensure!(root.get("mcpServers").is_some_and(Value::is_object), "绑定的配置中没有 mcpServers 对象");
        Ok(Value::Object(root))
    } else {
        parse_jsonc(before.unwrap_or("{}")).with_context(|| format!("无法解析 {}", path.display()))
    }
}

fn json_servers(agent: McpAgent, value: &mut Value) -> anyhow::Result<(&mut Map<String, Value>, bool)> {
    // v1 的 mcp 直接是服务器表；v2 增加 servers 层。已有文件不主动迁移。
    let opencode_v2 = agent.id() == "opencode" && match value.get("mcp") {
        Some(mcp) => mcp.get("servers").is_some_and(|servers| !servers.get("type").is_some_and(Value::is_string)),
        None => value.get("provider").is_none(),
    };
    let keys: &[&str] = match agent.id() {
        "opencode" if opencode_v2 => &["mcp", "servers"],
        "opencode" => &["mcp"],
        "vscode" | "vscode-insiders" | "vscodium" => &["servers"],
        "zcode" => &["mcp", "servers"],
        "zed" => &["context_servers"],
        _ => &["mcpServers"],
    };
    let mut object = value.as_object_mut().context("MCP 配置根节点不是对象")?;
    for key in keys {
        object = object.entry(*key).or_insert_with(|| Value::Object(Map::new()))
            .as_object_mut().with_context(|| format!("{key} 不是对象，未修改"))?;
    }
    Ok((object, opencode_v2))
}

fn read_json(agent: McpAgent, text: &str, path: &Path) -> anyhow::Result<Vec<AgentMcpEntry>> {
    let mut root = json_root(agent, Some(text), path)?;
    let mut entries = Vec::new();
    let (servers, opencode_v2) = json_servers(agent, &mut root)?;
    for (id, value) in servers {
        let entry = value.as_object_mut().with_context(|| format!("MCP 服务器 {id} 不是对象"))?;
        if agent.id() == "opencode" && let Some(command) = entry.remove("command") {
            let args = command.as_array().with_context(|| format!("{id} 的 command 不是数组"))?;
            let (first, rest) = args.split_first().context("OpenCode command 不能为空")?;
            entry.insert("command".into(), first.clone());
            entry.insert("args".into(), Value::Array(rest.to_vec()));
            if !opencode_v2 && let Some(env) = entry.remove("environment") {
                entry.insert("env".into(), env);
            }
        }
        if matches!(agent.id(), "gemini-cli" | "qwen-code") && entry.contains_key("url") {
            ensure!(!entry.contains_key("httpUrl"), "{id} 同时包含 SSE 和 HTTP 地址，未转换");
            entry.insert("type".into(), Value::String("sse".into()));
        }
        let url_key = match agent.id() {
            "gemini-cli" | "qwen-code" => Some("httpUrl"),
            "windsurf" => Some("serverUrl"),
            _ => None,
        };
        if let Some(url) = url_key.and_then(|key| entry.remove(key)) {
            entry.insert("url".into(), url);
        }
        if let Some(args) = entry.get("args") {
            ensure!(args.as_array().is_some_and(|args| args.iter().all(Value::is_string)), "{id} 的 args 必须是字符串数组");
        }
        let mut form = claude_to_form(entry);
        ensure!(!form.command.is_empty() || !form.url.is_empty(), "{id} 缺少可识别的命令或 URL");
        form.enabled = entry.get("enabled").and_then(Value::as_bool).unwrap_or(true)
            && !entry.get("disabled").and_then(Value::as_bool).unwrap_or(false);
        entries.push(AgentMcpEntry { id: id.clone(), toml_body: build_mcp_toml_body(&form)?, enabled: form.enabled });
    }
    Ok(entries)
}

fn render_json(agent: McpAgent, before: Option<&str>, path: &Path, id: &str, form: Option<&McpServerForm>) -> anyhow::Result<Option<String>> {
    let mut root = json_root(agent, before, path)?;
    let (servers, opencode_v2) = json_servers(agent, &mut root)?;
    if let Some(form) = form {
        ensure!(!form.command.trim().is_empty() || !form.url.trim().is_empty(), "请填写启动命令或 URL");
        let local = form.transport == McpTransport::Stdio;
        ensure!(local || !matches!(agent, McpAgent::Json { local_only: true, .. }), "此 Agent 仅支持本地命令");
        let entry = servers.entry(id).or_insert_with(|| Value::Object(Map::new()))
            .as_object_mut().with_context(|| format!("{id} 不是对象，未修改"))?;
        if matches!(agent.id(), "gemini-cli" | "qwen-code") {
            ensure!(!(entry.contains_key("url") && entry.contains_key("httpUrl")),
                "{id} 同时包含 SSE 和 HTTP 地址，未修改");
        }
        let sse = is_sse(&form.extra_toml)? || entry.contains_key("url") && !entry.contains_key("httpUrl");
        let typed = entry.contains_key("type");
        apply_claude_form(entry, form)?;
        let has_disabled = entry.contains_key("disabled");
        let has_enabled = entry.contains_key("enabled");
        if has_enabled || agent.id() == "opencode" {
            entry.insert("enabled".into(), Value::Bool(form.enabled));
        }
        if has_disabled {
            if form.enabled {
                entry.remove("disabled");
            } else {
                entry.insert("disabled".into(), Value::Bool(true));
            }
        } else if !form.enabled && !has_enabled && agent.id() != "opencode" {
            // Cursor / VSCode / Gemini / Windsurf / Zed 等默认没有启停键：停用时写入 disabled = true。
            entry.insert("disabled".into(), Value::Bool(true));
        }
        match agent.id() {
            "opencode" => {
                entry.insert("type".into(), Value::String(if local { "local" } else { "remote" }.into()));
                entry.remove("environment");
                entry.remove("args");
                if local {
                    entry.insert("command".into(), Value::Array(std::iter::once(&form.command)
                        .chain(&form.args).cloned().map(Value::String).collect()));
                    if !opencode_v2 && let Some(env) = entry.remove("env") {
                        entry.insert("environment".into(), env);
                    }
                }
            }
            "copilot-cli" => {
                if local { entry.insert("type".into(), Value::String("local".into())); }
                entry.entry("tools").or_insert_with(|| serde_json::json!(["*"]));
            }
            "vscode" | "vscode-insiders" | "vscodium" | "droid" => {}
            "zed" => { entry.remove("type"); }
            "gemini-cli" | "qwen-code" | "windsurf" => {
                entry.remove("type");
                let windsurf = agent.id() == "windsurf";
                let key = if windsurf { "serverUrl" } else { "httpUrl" };
                entry.remove(key);
                if !local && (windsurf || !sse) {
                    entry.remove("url");
                    entry.insert(key.into(), Value::String(form.url.clone()));
                }
            }
            _ if !typed => { entry.remove("type"); }
            _ => {}
        }
    } else if servers.remove(id).is_none() {
        return Ok(None);
    }
    let rendered = jsonc_edit::render(before, &root)?;
    Ok((before != Some(&rendered)).then_some(rendered))
}

fn validate_id(id: &str) -> anyhow::Result<()> {
    let id = id.trim();
    if id.is_empty() {
        bail!("服务器名称不能为空");
    }
    if id.chars().any(|ch| ch.is_control() || ch == '"' || ch == '\\') {
        bail!("服务器名称不能包含引号、反斜杠或控制字符：{id}");
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Claude Code：~/.claude.json 顶层 mcpServers
// ---------------------------------------------------------------------------

fn read_claude(text: &str, path: &Path) -> anyhow::Result<Vec<AgentMcpEntry>> {
    let root = parse_json_object(text, path)?;
    let Some(servers) = root.get("mcpServers").and_then(Value::as_object) else {
        return Ok(Vec::new());
    };
    let mut entries = Vec::new();
    for (id, value) in servers {
        let Some(object) = value.as_object() else { continue };
        let form = claude_to_form(object);
        entries.push(AgentMcpEntry { id: id.clone(), toml_body: build_mcp_toml_body(&form)?, enabled: true });
    }
    Ok(entries)
}

fn claude_to_form(object: &Map<String, Value>) -> McpServerForm {
    let text = |key: &str| object.get(key).and_then(Value::as_str).unwrap_or_default().to_string();
    let pairs = |key: &str| -> Vec<McpKeyValue> {
        object
            .get(key)
            .and_then(Value::as_object)
            .map(|map| {
                map.iter()
                    .map(|(key, value)| McpKeyValue {
                        key: key.clone(),
                        value: value.as_str().map(str::to_string).unwrap_or_else(|| value.to_string()),
                    })
                    .collect()
            })
            .unwrap_or_default()
    };
    let url = text("url");
    let kind = text("type");
    let http = !url.is_empty() || kind == "http" || kind == "sse";
    McpServerForm {
        transport: if http { McpTransport::Http } else { McpTransport::Stdio },
        extra_toml: if kind == "sse" { SSE_TYPE.into() } else { String::new() },
        command: text("command"),
        args: object
            .get("args")
            .and_then(Value::as_array)
            .map(|items| items.iter().filter_map(|item| item.as_str().map(str::to_string)).collect())
            .unwrap_or_default(),
        env: pairs("env"),
        url,
        http_headers: pairs("headers"),
        enabled: true,
        ..Default::default()
    }
}

fn render_claude(before: Option<&str>, path: &Path, id: &str, form: Option<&McpServerForm>) -> anyhow::Result<Option<String>> {
    let mut root = parse_json_object(before.unwrap_or("{}"), path)?;
    // Claude Code 没有「停用」：停用等同于移除。
    let form = form.filter(|form| form.enabled);
    let changed = match form {
        None => {
            let servers = root.get_mut("mcpServers").and_then(Value::as_object_mut);
            servers.is_some_and(|servers| servers.remove(id).is_some())
        }
        Some(form) => {
            let servers = root
                .entry("mcpServers".to_string())
                .or_insert_with(|| Value::Object(Map::new()))
                .as_object_mut()
                .with_context(|| format!("{} 的 mcpServers 不是对象，未修改", path.display()))?;
            let mut entry = match servers.get(id) {
                Some(value) => value.as_object().with_context(|| format!("{id} 不是对象，未修改"))?.clone(),
                None => Map::new(),
            };
            apply_claude_form(&mut entry, form)?;
            let next = Value::Object(entry);
            if servers.get(id) == Some(&next) {
                false
            } else {
                servers.insert(id.to_string(), next);
                true
            }
        }
    };
    Ok(changed.then(|| format!("{}\n", serde_json::to_string_pretty(&Value::Object(root)).unwrap_or_default())))
}

/// 在已有条目上改写本工具管理的键；其余键（例如 oauth 之类）原样保留。
fn apply_claude_form(entry: &mut Map<String, Value>, form: &McpServerForm) -> anyhow::Result<()> {
    for key in ["command", "args", "env", "url", "headers"] {
        entry.remove(key);
    }
    match form.transport {
        McpTransport::Stdio => {
            entry.insert("type".into(), Value::String("stdio".into()));
            entry.insert("command".into(), Value::String(form.command.clone()));
            if !form.args.is_empty() {
                entry.insert("args".into(), Value::Array(form.args.iter().cloned().map(Value::String).collect()));
            }
            if !form.env.is_empty() {
                entry.insert("env".into(), pairs_to_json(&form.env));
            }
        }
        McpTransport::Http => {
            let sse = is_sse(&form.extra_toml)? || entry.get("type").and_then(Value::as_str) == Some("sse");
            entry.insert("type".into(), Value::String(if sse { "sse" } else { "http" }.into()));
            entry.insert("url".into(), Value::String(form.url.clone()));
            let headers = headers_with_bearer(form);
            if !headers.is_empty() {
                entry.insert("headers".into(), pairs_to_json(&headers));
            }
        }
    }
    Ok(())
}

fn pairs_to_json(pairs: &[McpKeyValue]) -> Value {
    Value::Object(pairs.iter().map(|pair| (pair.key.clone(), Value::String(pair.value.clone()))).collect())
}

/// Codex 的 `bearer_token` 在 Claude / Grok 里没有对应字段，换成 Authorization 头（已有同名头时不覆盖）。
fn headers_with_bearer(form: &McpServerForm) -> Vec<McpKeyValue> {
    let mut headers = form.http_headers.clone();
    let token = form.bearer_token.trim();
    if !token.is_empty() && !headers.iter().any(|pair| pair.key.eq_ignore_ascii_case("authorization")) {
        headers.push(McpKeyValue { key: "Authorization".into(), value: format!("Bearer {token}") });
    }
    headers
}

// ---------------------------------------------------------------------------
// Grok：~/.grok/config.toml 的 [mcp_servers.<id>]，与 Codex 同构，HTTP 头叫 headers
// ---------------------------------------------------------------------------

fn read_grok(text: &str, path: &Path) -> anyhow::Result<Vec<AgentMcpEntry>> {
    let doc: DocumentMut = text.parse().with_context(|| format!("{} 不是合法 TOML", path.display()))?;
    let Some(servers) = doc.get("mcp_servers").and_then(Item::as_table_like) else {
        return Ok(Vec::new());
    };
    let mut entries = Vec::new();
    for (id, item) in servers.iter() {
        let Some(table) = item.as_table_like() else { continue };
        let mut body = DocumentMut::new();
        for (key, value) in table.iter() {
            let key = if key == "headers" { "http_headers" } else { key };
            body.as_table_mut().insert(key, value.clone());
        }
        let enabled = table.get("enabled").and_then(Item::as_bool).unwrap_or(true);
        entries.push(AgentMcpEntry { id: id.to_string(), toml_body: body.to_string(), enabled });
    }
    Ok(entries)
}

fn render_grok(before: Option<&str>, path: &Path, id: &str, form: Option<&McpServerForm>) -> anyhow::Result<Option<String>> {
    let mut doc: DocumentMut = before
        .unwrap_or("")
        .parse()
        .with_context(|| format!("{} 不是合法 TOML，未修改", path.display()))?;
    let changed = match form {
        None => doc
            .get_mut("mcp_servers")
            .and_then(Item::as_table_like_mut)
            .is_some_and(|servers| servers.remove(id).is_some()),
        Some(form) => {
            let next = grok_table(form)?;
            if !doc.contains_key("mcp_servers") {
                let mut servers = Table::new();
                servers.set_implicit(true);
                doc.insert("mcp_servers", Item::Table(servers));
            }
            let servers = doc["mcp_servers"]
                .as_table_mut()
                .with_context(|| format!("{} 的 mcp_servers 不是表，未修改", path.display()))?;
            let previous = servers.get(id).map(|item| item.to_string());
            // 保留旧表里本工具不认识的键（例如 tool_timeouts），再用表单覆盖认识的键。
            let mut merged = servers.get(id).and_then(Item::as_table).cloned().unwrap_or_default();
            for key in ["command", "args", "env", "cwd", "url", "headers", "startup_timeout_sec", "enabled"] {
                merged.remove(key);
            }
            for (key, value) in next.iter() {
                merged.insert(key, value.clone());
            }
            merged.set_implicit(false);
            let changed = previous.as_deref() != Some(&Item::Table(merged.clone()).to_string());
            servers.insert(id, Item::Table(merged));
            changed
        }
    };
    Ok(changed.then(|| doc.to_string()))
}

fn grok_table(form: &McpServerForm) -> anyhow::Result<Table> {
    let mut codex_form = form.clone();
    // Grok 没有 bearer_token / http_headers：合成 headers 后单独写。
    let headers = headers_with_bearer(form);
    codex_form.bearer_token.clear();
    codex_form.http_headers.clear();
    let body = build_mcp_toml_body(&codex_form)?;
    let parsed: DocumentMut = body.parse().context("MCP 配置不是合法的 TOML")?;
    let mut table = Table::new();
    for (key, value) in parsed.as_table().iter() {
        table.insert(key, value.clone());
    }
    if matches!(form.transport, McpTransport::Http) && !headers.is_empty() {
        let mut inline = InlineTable::new();
        for pair in &headers {
            inline.insert(&pair.key, pair.value.as_str().into());
        }
        table.insert("headers", Item::Value(toml_edit::Value::InlineTable(inline)));
    }
    Ok(table)
}

#[cfg(test)]
mod tests {
    use super::*;

    const STDIO: &str = "command = \"npx\"\nargs = [\"-y\", \"@modelcontextprotocol/server-github\"]\nenv = { GITHUB_TOKEN = \"t\" }\n";
    const HTTP: &str = "url = \"https://mcp.example.com/mcp\"\nbearer_token = \"abc\"\nhttp_headers = { X-Team = \"core\" }\n";

    #[test]
    fn native_json_servers_use_client_specific_containers_and_transports() {
        let temp = tempfile::tempdir().unwrap();
        for (id, pointer, http_field) in [
            ("opencode", "/mcp/servers/tools", "url"),
            ("gemini-cli", "/mcpServers/tools", "httpUrl"),
            ("qwen-code", "/mcpServers/tools", "httpUrl"),
            ("vscode", "/servers/tools", "url"),
            ("zed", "/context_servers/tools", "url"),
            ("droid", "/mcpServers/tools", "url"),
            ("kimi-code", "/mcpServers/tools", "url"),
            ("windsurf", "/mcpServers/tools", "serverUrl"),
            ("copilot-cli", "/mcpServers/tools", "url"),
            ("cursor", "/mcpServers/tools", "url"),
        ] {
            let agent = McpAgent::Json { id, custom: false, local_only: false };
            let file = temp.path().join(format!("{id}.json"));
            std::fs::write(&file, "{\n // keep\n \"other\": 5,\n}\n").unwrap();
            assert!(save_at(agent, &file, "tools", Some(STDIO)).unwrap().is_some());
            let text = std::fs::read_to_string(&file).unwrap();
            assert!(text.contains("// keep"));
            let value = parse_jsonc(&text).unwrap();
            let entry = value.pointer(pointer).unwrap();
            assert_eq!(value["other"], 5);
            if id == "opencode" {
                assert_eq!(entry["command"][0], "npx");
                assert_eq!(entry["env"]["GITHUB_TOKEN"], "t");
            } else {
                assert_eq!(entry["command"], "npx");
            }
            let config = load_at(agent, &file).unwrap();
            let form = parse_mcp_toml_body(&config.entries[0].toml_body).unwrap();
            assert_eq!(form.args[0], "-y");
            assert_eq!(form.env[0].value, "t");
            save_at(agent, &file, "tools", Some(HTTP)).unwrap();
            let value = parse_jsonc(&std::fs::read_to_string(&file).unwrap()).unwrap();
            let entry = value.pointer(pointer).unwrap();
            assert_eq!(entry[http_field], "https://mcp.example.com/mcp");
            assert_eq!(entry["headers"]["Authorization"], "Bearer abc");
            assert!(entry.get("command").is_none());
            assert!(load_at(agent, &file).unwrap().entries[0].toml_body.contains("https://mcp.example.com"));
            save_at(agent, &file, "tools", None).unwrap();
            assert!(load_at(agent, &file).unwrap().entries.is_empty());
        }
    }

    #[test]
    fn cross_agent_sse_survives_the_form_and_rejects_unknown_targets() {
        let temp = tempfile::tempdir().unwrap();
        let json = |id: &'static str| McpAgent::Json { id, custom: false, local_only: false };
        let source = temp.path().join("gemini.json");
        std::fs::write(&source, r#"{"mcpServers":{"tools":{"url":"https://example.org/events"}}}"#).unwrap();
        let loaded = load_at(json("gemini-cli"), &source).unwrap();
        let form = parse_mcp_toml_body(&loaded.entries[0].toml_body).unwrap();
        let body = build_mcp_toml_body(&form).unwrap();
        assert!(is_sse(&body).unwrap());
        let target = temp.path().join("qwen.json");
        save_at(json("qwen-code"), &target, "tools", Some(&body)).unwrap();
        let saved: Value = serde_json::from_slice(&std::fs::read(&target).unwrap()).unwrap();
        assert_eq!(saved["mcpServers"]["tools"]["url"], "https://example.org/events");
        assert!(saved["mcpServers"]["tools"].get("httpUrl").is_none());
        let claude = temp.path().join("claude.json");
        save_at(McpAgent::Claude, &claude, "tools", Some(&body)).unwrap();
        let saved: Value = serde_json::from_slice(&std::fs::read(&claude).unwrap()).unwrap();
        assert_eq!(saved["mcpServers"]["tools"]["type"], "sse");
        let unknown = temp.path().join("other.json");
        assert!(save_at(json("cursor"), &unknown, "tools", Some(&body)).is_err());
        assert!(!unknown.exists());
        let ambiguous = r#"{"mcpServers":{"tools":{"url":"sse","httpUrl":"http"}}}"#;
        std::fs::write(&source, ambiguous).unwrap();
        assert!(load_at(json("gemini-cli"), &source).is_err());
        assert!(save_at(json("gemini-cli"), &source, "tools", Some(&body)).is_err());
        assert_eq!(std::fs::read_to_string(source).unwrap(), ambiguous);
    }

    #[test]
    fn existing_opencode_v1_settings_keep_their_original_schema() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("opencode.jsonc");
        let agent = McpAgent::Json { id: "opencode", custom: false, local_only: false };
        std::fs::write(&file, r#"{"mcp":{"servers":{"type":"local","command":["test"]}}}"#).unwrap();
        save_at(agent, &file, "tools", Some(STDIO)).unwrap();
        let value = parse_jsonc(&std::fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(value["mcp"]["tools"]["environment"]["GITHUB_TOKEN"], "t");
        assert_eq!(value["mcp"]["servers"]["command"][0], "test");
        assert_eq!(load_at(agent, &file).unwrap().entries.len(), 2);
    }

    #[test]
    fn invalid_bound_files_and_unsupported_remote_transports_are_never_overwritten() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("config.json");
        let custom = McpAgent::Json { id: "pencil", custom: true, local_only: false };
        assert!(save_at(custom, &file, "tools", Some(STDIO)).is_err());
        for before in [r#"{"other":1}"#, r#"{"mcpServers":{"tools":7}}"#] {
            std::fs::write(&file, before).unwrap();
            assert!(save_at(custom, &file, "tools", Some(STDIO)).is_err());
            assert_eq!(std::fs::read_to_string(&file).unwrap(), before);
        }
        let zcode = McpAgent::Json { id: "zcode", custom: false, local_only: true };
        std::fs::write(&file, r#"{"mcp":{"servers":{"tools":{"command":"old","custom":42}}}}"#).unwrap();
        assert!(save_at(zcode, &file, "tools", Some(HTTP)).is_err());
        save_at(zcode, &file, "tools", Some(STDIO)).unwrap();
        let value: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(value["mcp"]["servers"]["tools"]["custom"], 42);
        assert_eq!(value["mcp"]["servers"]["tools"]["command"], "npx");
    }

    #[test]
    fn claude_write_read_round_trip_keeps_other_keys() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".claude.json");
        std::fs::write(&path, r#"{"numStartups": 3, "mcpServers": {"keep": {"type": "stdio", "command": "keep-me"}}}"#).unwrap();

        let backup = save_at(McpAgent::Claude, &path, "github", Some(STDIO)).unwrap();
        assert!(backup.is_some(), "改动已有文件前要备份");
        let root: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(root["numStartups"], 3, "其它顶层键保留");
        assert_eq!(root["mcpServers"]["keep"]["command"], "keep-me", "其它服务器保留");
        assert_eq!(root["mcpServers"]["github"]["type"], "stdio");
        assert_eq!(root["mcpServers"]["github"]["args"][1], "@modelcontextprotocol/server-github");
        assert_eq!(root["mcpServers"]["github"]["env"]["GITHUB_TOKEN"], "t");

        let config = load_at(McpAgent::Claude, &path).unwrap();
        let github = config.entries.iter().find(|entry| entry.id == "github").unwrap();
        let form = parse_mcp_toml_body(&github.toml_body).unwrap();
        assert_eq!(form.command, "npx");
        assert_eq!(form.env[0].key, "GITHUB_TOKEN");
    }

    #[test]
    fn claude_http_bearer_becomes_authorization_header() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".claude.json");
        save_at(McpAgent::Claude, &path, "remote", Some(HTTP)).unwrap();
        let root: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let entry = &root["mcpServers"]["remote"];
        assert_eq!(entry["type"], "http");
        assert_eq!(entry["headers"]["Authorization"], "Bearer abc");
        assert_eq!(entry["headers"]["X-Team"], "core");
        // 读回来时 headers 落在 http_headers
        let config = load_at(McpAgent::Claude, &path).unwrap();
        let form = parse_mcp_toml_body(&config.entries[0].toml_body).unwrap();
        assert!(form.http_headers.iter().any(|pair| pair.key == "Authorization"));
    }

    #[test]
    fn claude_disabled_or_none_removes_entry_and_unchanged_write_is_noop() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".claude.json");
        save_at(McpAgent::Claude, &path, "github", Some(STDIO)).unwrap();
        assert!(save_at(McpAgent::Claude, &path, "github", Some(STDIO)).unwrap().is_none(), "内容没变就不写");
        save_at(McpAgent::Claude, &path, "github", Some(&format!("enabled = false\n{STDIO}"))).unwrap();
        assert!(load_at(McpAgent::Claude, &path).unwrap().entries.is_empty(), "停用即移除");
        save_at(McpAgent::Claude, &path, "github", Some(STDIO)).unwrap();
        save_at(McpAgent::Claude, &path, "github", None).unwrap();
        assert!(load_at(McpAgent::Claude, &path).unwrap().entries.is_empty());
    }

    #[test]
    fn grok_uses_headers_and_keeps_unknown_keys() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[ui]\ntheme = \"dark\"\n\n[mcp_servers.remote]\nurl = \"https://old\"\ntool_timeouts = { slow_op = 120 }\n").unwrap();

        save_at(McpAgent::Grok, &path, "remote", Some(HTTP)).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let doc: DocumentMut = text.parse().unwrap();
        assert_eq!(doc["ui"]["theme"].as_str(), Some("dark"), "其它表保留");
        let remote = &doc["mcp_servers"]["remote"];
        assert_eq!(remote["url"].as_str(), Some("https://mcp.example.com/mcp"));
        assert_eq!(remote["headers"]["Authorization"].as_str(), Some("Bearer abc"));
        assert!(remote.get("http_headers").is_none() && remote.get("bearer_token").is_none(), "不写 Grok 不认识的键");
        assert_eq!(remote["tool_timeouts"]["slow_op"].as_integer(), Some(120), "保留本工具不认识的键");

        let config = load_at(McpAgent::Grok, &path).unwrap();
        let form = parse_mcp_toml_body(&config.entries[0].toml_body).unwrap();
        assert_eq!(form.transport, McpTransport::Http);
        assert!(form.http_headers.iter().any(|pair| pair.key == "X-Team"));
    }

    #[test]
    fn grok_disabled_is_kept_with_enabled_false_and_none_removes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        save_at(McpAgent::Grok, &path, "github", Some(&format!("enabled = false\n{STDIO}"))).unwrap();
        let config = load_at(McpAgent::Grok, &path).unwrap();
        assert_eq!(config.entries.len(), 1);
        assert!(!config.entries[0].enabled);
        save_at(McpAgent::Grok, &path, "github", None).unwrap();
        assert!(load_at(McpAgent::Grok, &path).unwrap().entries.is_empty());
    }

    #[test]
    fn missing_file_reads_empty_and_rejects_bad_names() {
        let dir = tempfile::tempdir().unwrap();
        let config = load_at(McpAgent::Grok, &dir.path().join("none.toml")).unwrap();
        assert!(!config.exists && config.entries.is_empty());
        assert!(save_at(McpAgent::Claude, &dir.path().join("x.json"), "bad\"name", Some(STDIO)).is_err());
    }

    #[test]
    fn json_agents_persist_disable_and_reenable_toggles() {
        let temp = tempfile::tempdir().unwrap();
        let disabled_stdio = format!("enabled = false\n{STDIO}");
        for (id, pointer) in [
            ("cursor", "/mcpServers/tools"),
            ("vscode", "/servers/tools"),
            ("gemini-cli", "/mcpServers/tools"),
            ("windsurf", "/mcpServers/tools"),
            ("zed", "/context_servers/tools"),
            ("opencode", "/mcp/servers/tools"),
        ] {
            let agent = McpAgent::Json { id, custom: false, local_only: false };
            let file = temp.path().join(format!("{id}-toggle.json"));
            save_at(agent, &file, "tools", Some(STDIO)).unwrap();
            assert!(load_at(agent, &file).unwrap().entries[0].enabled);

            // 停用：opencode 写 enabled = false，其余默认写 disabled = true。
            assert!(save_at(agent, &file, "tools", Some(&disabled_stdio)).unwrap().is_some());
            let value = parse_jsonc(&std::fs::read_to_string(&file).unwrap()).unwrap();
            let entry = value.pointer(pointer).unwrap();
            if id == "opencode" {
                assert_eq!(entry["enabled"], false);
                assert!(entry.get("disabled").is_none());
            } else {
                assert_eq!(entry["disabled"], true);
            }
            assert!(!load_at(agent, &file).unwrap().entries[0].enabled);

            // 重新启用：opencode 恢复 enabled = true，其余移除 disabled。
            assert!(save_at(agent, &file, "tools", Some(STDIO)).unwrap().is_some());
            let value = parse_jsonc(&std::fs::read_to_string(&file).unwrap()).unwrap();
            let entry = value.pointer(pointer).unwrap();
            if id == "opencode" {
                assert_eq!(entry["enabled"], true);
            } else {
                assert!(entry.get("disabled").is_none());
            }
            assert!(load_at(agent, &file).unwrap().entries[0].enabled);
        }
    }
}
