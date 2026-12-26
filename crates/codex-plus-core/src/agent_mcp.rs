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
//! | 停用 | `enabled = false` | 确认后移至 Codex++ 私有存储 | `enabled = false` |
//!
//! 写入只改动目标条目。补丁写入保留未知键，Grok 编辑器提交整张表以支持删除高级字段。
//! 写前备份，写时若文件已被其他程序改过就拒绝覆盖（复用 Computer Use 的写入路径）。

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, bail, ensure};
use serde::Serialize;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use toml_edit::{DocumentMut, InlineTable, Item, Table};

use crate::computer_use::{parse_json_object, read_text, write_with_backup};
use crate::gateway::agents::{files::parse_jsonc, jsonc_edit};
use crate::mcp_config::{
    McpKeyValue, McpServerForm, McpTransport, build_mcp_toml_body, is_sse_transport,
    json_unsupported_fields, parse_mcp_toml_body, set_server_enabled, validate_mcp_transport,
};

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
        (_, McpAgent::Claude) => read_claude(text.as_deref().unwrap_or("{}"), path)?,
        (None, McpAgent::Json { custom: true, .. }) => bail!("绑定的 MCP 配置不存在"),
        (None, _) => Vec::new(),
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
    Ok(is_sse_transport(doc.as_table()))
}

/// 导入确认只传回版本号。路径、原生字段和停用副本均参与比较，其他顶层配置不影响预览。
pub struct McpTargetSnapshot {
    pub ids: HashSet<String>,
    pub revision: String,
}

impl McpTargetSnapshot {
    pub fn from_toml(path: &Path, configs: &[&str]) -> anyhow::Result<Self> {
        let mut ids = HashSet::new();
        let mut servers = Vec::new();
        for config in configs {
            let doc = crate::relay_config::parse_toml_document(config)?;
            let mut selected = DocumentMut::new();
            if let Some(item) = doc.get("mcp_servers") {
                let table = item.as_table_like().context("mcp_servers 必须是 TOML 表")?;
                ids.extend(table.iter().map(|(id, _)| id.to_owned()));
                selected["mcp_servers"] = item.clone();
            }
            servers.push(selected.to_string());
        }
        Self::new(path, ids, &servers)
    }

    fn new(path: &Path, ids: HashSet<String>, servers: impl Serialize) -> anyhow::Result<Self> {
        let bytes = serde_json::to_vec(&(path.as_os_str().as_encoded_bytes(), servers))?;
        Ok(Self {
            ids,
            revision: format!("{:x}", Sha256::digest(bytes)),
        })
    }
}

/// 写入或移除一条。`toml_body` 为 `None` 表示移除；返回备份文件位置（没有改动或新建文件时为空）。
pub fn save_at(
    agent: McpAgent,
    path: &Path,
    id: &str,
    toml_body: Option<&str>,
) -> anyhow::Result<Option<PathBuf>> {
    let mut change = McpUpdate::read_at(agent, path)?;
    change.set(id, toml_body)?;
    change.commit()
}

/// 同一目标的所有变动先在内存里渲染，全部校验通过才备份并原子发布一次。
pub struct McpUpdate {
    agent: McpAgent,
    path: PathBuf,
    before: Option<String>,
    rendered: Option<String>,
    paused_before: Map<String, Value>,
    paused: Map<String, Value>,
}

impl McpUpdate {
    pub fn read_at(agent: McpAgent, path: &Path) -> anyhow::Result<Self> {
        let before = read_text(path)?;
        let paused = if agent == McpAgent::Claude {
            read_paused_claude(path)?
        } else {
            Map::new()
        };
        Ok(Self {
            agent,
            path: path.to_path_buf(),
            before,
            rendered: None,
            paused_before: paused.clone(),
            paused,
        })
    }

    pub fn snapshot(&self) -> anyhow::Result<McpTargetSnapshot> {
        let before = self.before.as_deref();
        if self.agent == McpAgent::Grok {
            return McpTargetSnapshot::from_toml(&self.path, &[before.unwrap_or_default()]);
        }
        let mut root = if self.agent == McpAgent::Claude {
            Value::Object(parse_json_object(before.unwrap_or("{}"), &self.path)?)
        } else {
            json_root(self.agent, before, &self.path)?
        };
        let (servers, _) = json_servers(self.agent, &mut root)?;
        let ids = servers
            .keys()
            .chain(self.paused_before.keys())
            .cloned()
            .collect();
        McpTargetSnapshot::new(&self.path, ids, (servers, &self.paused_before))
    }

    /// 直接编辑提交的是完整表体。新建和跨列复制必须基于同一份原生快照检查重名。
    pub fn set_from_editor(
        &mut self,
        id: &str,
        body: &str,
        create_only: bool,
    ) -> anyhow::Result<()> {
        if create_only {
            ensure!(
                !self.snapshot()?.ids.contains(id),
                "目标 Agent 已有同名服务器，请从列表中编辑。"
            );
        }
        self.render(id, Some(body), true)
    }

    pub fn set(&mut self, id: &str, toml_body: Option<&str>) -> anyhow::Result<()> {
        self.render(id, toml_body, false)
    }

    fn render(&mut self, id: &str, toml_body: Option<&str>, replace: bool) -> anyhow::Result<()> {
        validate_id(id)?;
        let form = toml_body
            .map(|body| -> anyhow::Result<_> {
                let doc = body
                    .parse::<DocumentMut>()
                    .context("MCP 配置不是合法的 TOML")?;
                validate_mcp_transport(doc.as_table())?;
                let form = parse_mcp_toml_body(body)?;
                if self.agent != McpAgent::Grok {
                    let fields = json_unsupported_fields(&form)?;
                    ensure!(
                        fields.is_empty(),
                        "此 Agent 无法保留以下字段，未写入：{}",
                        fields.join("、")
                    );
                }
                Ok(form)
            })
            .transpose()?;
        if let Some(form) = &form
            && is_sse(&form.extra_toml)?
        {
            ensure!(
                form.transport == McpTransport::Http && !form.url.trim().is_empty(),
                "SSE 服务缺少 URL"
            );
            ensure!(
                matches!(
                    self.agent.id(),
                    "claude"
                        | "gemini-cli"
                        | "qwen-code"
                        | "vscode"
                        | "vscode-insiders"
                        | "vscodium"
                ),
                "无法确认此 Agent 支持 SSE，未写入"
            );
        }
        let current = self.rendered.as_deref().or(self.before.as_deref());
        let rendered = match self.agent {
            McpAgent::Claude => {
                render_claude(current, &self.path, id, form.as_ref(), &mut self.paused)?
            }
            McpAgent::Grok => render_grok(current, &self.path, id, form.as_ref(), replace)?,
            McpAgent::Json { .. } => {
                render_json(self.agent, current, &self.path, id, form.as_ref())?
            }
        };
        if rendered.is_some() {
            self.rendered = rendered;
        }
        Ok(())
    }

    pub fn commit(self) -> anyhow::Result<Option<PathBuf>> {
        // Computer Use 也会改写这些原生文件。跨进程共用锁，在锁内复核和发布。
        crate::computer_use::with_lock(|| self.commit_locked(write_paused_claude))
    }

    fn commit_locked(
        self,
        write_paused: impl Fn(&Path, &Map<String, Value>) -> anyhow::Result<()>,
    ) -> anyhow::Result<Option<PathBuf>> {
        let path = &self.path;
        ensure!(
            read_text(path)? == self.before,
            "{} 在写入期间被修改，请刷新后重试",
            path.display()
        );
        if self.agent == McpAgent::Claude {
            ensure!(
                read_paused_claude(path)? == self.paused_before,
                "Claude Code 的停用配置已变化，请刷新后重试"
            );
        }
        // 停用先保存副本，启用先恢复原生文件。第二步失败只撤销仍属于本次提交的改动。
        let stash_changed = self.paused != self.paused_before;
        let stashing = stash_changed && self.paused.len() >= self.paused_before.len();
        if self.rendered.is_some()
            && let Some(parent) = path.parent()
        {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("创建 {} 失败", parent.display()))?;
        }
        if stashing {
            write_paused(path, &self.paused)?;
        }
        let backup = if let Some(rendered) = self.rendered.as_deref() {
            match write_with_backup(path, self.before.as_deref(), rendered) {
                Ok(backup) => backup,
                Err(error) => {
                    if stashing && read_paused_claude(path)? == self.paused {
                        write_paused(path, &self.paused_before).with_context(|| {
                            format!("原生配置写入失败（{error}），恢复停用副本失败")
                        })?;
                    }
                    return Err(error);
                }
            }
        } else {
            None
        };
        if stash_changed
            && !stashing
            && let Err(error) = write_paused(path, &self.paused)
        {
            if self.rendered.is_some() {
                ensure!(
                    read_text(path)? == self.rendered,
                    "清理停用副本失败，Claude Code 配置已另行修改，请刷新检查：{error}"
                );
                let restored = match self.before {
                    Some(before) => crate::settings::atomic_write(path, before.as_bytes()),
                    None => std::fs::remove_file(path).map_err(anyhow::Error::from),
                };
                restored.with_context(|| {
                    format!("无法恢复 Claude Code 配置，原生变更可能已生效，请刷新检查：{error}")
                })?;
            }
            return Err(error).context("清理 Claude Code 停用副本失败，请重试");
        }
        Ok(backup)
    }
}

/// 开关只修改该 Agent 当前的原生条目，不经跨 Agent 表单换算。
pub fn set_enabled_at(
    agent: McpAgent,
    path: &Path,
    id: &str,
    enabled: bool,
) -> anyhow::Result<Option<PathBuf>> {
    validate_id(id)?;
    let mut change = McpUpdate::read_at(agent, path)?;
    let before = change.before.as_deref();
    let rendered = match agent {
        McpAgent::Claude => toggle_claude(before, path, id, enabled, &mut change.paused)?,
        McpAgent::Grok => {
            let mut doc: DocumentMut = before
                .unwrap_or("")
                .parse()
                .context("Grok 配置不是合法 TOML")?;
            let server = doc
                .get_mut("mcp_servers")
                .and_then(|servers| servers.get_mut(id))
                .and_then(Item::as_table_like_mut)
                .context("Grok 的 MCP 配置已变化，请刷新后重试")?;
            set_server_enabled(server, enabled)?;
            doc.to_string()
        }
        McpAgent::Json { .. } => {
            let mut root = json_root(agent, before, path)?;
            let (servers, _) = json_servers(agent, &mut root)?;
            let entry = servers
                .get_mut(id)
                .and_then(Value::as_object_mut)
                .context("MCP 配置已变化，请刷新后重试")?;
            set_json_enabled(agent, entry, enabled);
            jsonc_edit::render(before, &root)?
        }
    };
    if before != Some(&rendered) {
        change.rendered = Some(rendered);
    }
    change.commit()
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

fn set_json_enabled(agent: McpAgent, entry: &mut Map<String, Value>, enabled: bool) {
    let uses_enabled = entry.contains_key("enabled") || agent.id() == "opencode";
    if uses_enabled {
        entry.insert("enabled".into(), Value::Bool(enabled));
    }
    if enabled {
        entry.remove("disabled");
    } else if !uses_enabled || entry.contains_key("disabled") {
        entry.insert("disabled".into(), Value::Bool(true));
    }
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
        let sse = is_sse(&form.extra_toml)?;
        let typed = entry.contains_key("type");
        apply_claude_form(entry, form)?;
        set_json_enabled(agent, entry, form.enabled);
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

// Claude Code 不支持原生停用。按实际配置路径隔离，完整保存表单无法表达的字段。
fn paused_claude_path(path: &Path) -> PathBuf {
    let digest = Sha256::digest(path.as_os_str().as_encoded_bytes());
    crate::paths::default_app_state_dir()
        .join("disabled-mcp")
        .join(format!("claude-{digest:x}.json"))
}

fn read_paused_claude(path: &Path) -> anyhow::Result<Map<String, Value>> {
    let stash = paused_claude_path(path);
    let Some(text) = read_text(&stash)? else {
        return Ok(Map::new());
    };
    parse_json_object(&text, &stash)
}

fn write_paused_claude(path: &Path, entries: &Map<String, Value>) -> anyhow::Result<()> {
    crate::settings::atomic_write_secret(&paused_claude_path(path), &serde_json::to_vec(entries)?)
        .context("无法保存 Claude Code 的停用配置")
}

fn read_claude(text: &str, path: &Path) -> anyhow::Result<Vec<AgentMcpEntry>> {
    let root = parse_json_object(text, path)?;
    let paused = read_paused_claude(path)?;
    let empty = Map::new();
    let servers = match root.get("mcpServers") {
        Some(value) => value
            .as_object()
            .context("Claude Code 的 mcpServers 不是对象")?,
        None => &empty,
    };
    let mut entries = Vec::new();
    for (enabled, group) in [(true, servers), (false, &paused)] {
        for (id, value) in group {
            if !enabled && servers.contains_key(id) {
                continue;
            }
            let Some(object) = value.as_object() else {
                continue;
            };
            let mut form = claude_to_form(object);
            form.enabled = enabled;
            entries.push(AgentMcpEntry {
                id: id.clone(),
                toml_body: build_mcp_toml_body(&form)?,
                enabled,
            });
        }
    }
    Ok(entries)
}

fn toggle_claude(
    before: Option<&str>,
    path: &Path,
    id: &str,
    enabled: bool,
    paused: &mut Map<String, Value>,
) -> anyhow::Result<String> {
    let mut root = parse_json_object(before.unwrap_or("{}"), path)?;
    let servers = root
        .entry("mcpServers")
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .context("Claude Code 的 mcpServers 不是对象")?;
    if enabled {
        let original = paused
            .remove(id)
            .context("找不到 Claude Code 的停用配置，请刷新后重试")?;
        ensure!(original.is_object(), "Claude Code 的停用配置无效");
        if let Some(active) = servers.get(id) {
            // 上次在清理前中断：只有原生对象完全一致才允许补做清理。
            ensure!(active == &original, "Claude Code 已有同名配置，请刷新后重试");
            return Ok(before.unwrap_or_default().to_owned());
        }
        servers.insert(id.into(), original);
    } else {
        let original = servers
            .remove(id)
            .context("Claude Code 的 MCP 配置已变化，请刷新后重试")?;
        ensure!(original.is_object(), "Claude Code 的 MCP 配置无效");
        paused.insert(id.into(), original);
    }
    Ok(format!("{}\n", serde_json::to_string_pretty(&root)?))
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
    let kind = text("type").trim().to_ascii_lowercase();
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

fn render_claude(
    before: Option<&str>,
    path: &Path,
    id: &str,
    form: Option<&McpServerForm>,
    paused: &mut Map<String, Value>,
) -> anyhow::Result<Option<String>> {
    let mut root = parse_json_object(before.unwrap_or("{}"), path)?;
    let changed = match form {
        None => {
            paused.remove(id);
            let servers = root.get_mut("mcpServers").and_then(Value::as_object_mut);
            servers.is_some_and(|servers| servers.remove(id).is_some())
        }
        Some(form) if !form.enabled => {
            // 停用必须由明确的开关操作发起。已停用的本机条目可以继续编辑。
            ensure!(
                root.get("mcpServers")
                    .and_then(|servers| servers.get(id))
                    .is_none(),
                "Claude Code 不支持直接写入停用标记，请使用停用开关"
            );
            let entry = paused
                .get_mut(id)
                .and_then(Value::as_object_mut)
                .context("Claude Code 无法导入停用的 MCP 服务器")?;
            apply_claude_form(entry, form)?;
            false
        }
        Some(form) => {
            let servers = root
                .entry("mcpServers".to_string())
                .or_insert_with(|| Value::Object(Map::new()))
                .as_object_mut()
                .with_context(|| format!("{} 的 mcpServers 不是对象，未修改", path.display()))?;
            let previous = paused.remove(id);
            let mut entry = match servers.get(id).or(previous.as_ref()) {
                Some(value) => value
                    .as_object()
                    .with_context(|| format!("{id} 不是对象，未修改"))?
                    .clone(),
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
    if !changed {
        return Ok(None);
    }
    Ok(Some(format!("{}\n", serde_json::to_string_pretty(&root)?)))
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
            let sse = is_sse(&form.extra_toml)?;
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
        let enabled = crate::relay_config::context_entry_enabled(table);
        entries.push(AgentMcpEntry { id: id.to_string(), toml_body: body.to_string(), enabled });
    }
    Ok(entries)
}

fn render_grok(
    before: Option<&str>,
    path: &Path,
    id: &str,
    form: Option<&McpServerForm>,
    replace: bool,
) -> anyhow::Result<Option<String>> {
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
                .as_table_like_mut()
                .with_context(|| format!("{} 的 mcp_servers 不是表，未修改", path.display()))?;
            // 普通补丁保留未知键。编辑器提交完整表体，允许用户主动删除高级字段。
            let mut merged = match servers.get(id) {
                Some(item) if replace && item.is_table_like() => Table::new(),
                Some(item) => item.clone().into_table().map_err(|_| anyhow::anyhow!("{id} 不是表，未修改"))?,
                None => Table::new(),
            };
            for key in ["command", "args", "env", "cwd", "url", "headers", "startup_timeout_sec", "enabled", "disabled", "type"] {
                merged.remove(key);
            }
            for (key, value) in next.iter() {
                merged.insert(key, value.clone());
            }
            merged.set_implicit(false);
            servers.insert(id, Item::Table(merged));
            true
        }
    };
    // Item::Table 的显示结果不包含子表。比较完整文档，保留只修改工具限制的写入。
    Ok(changed.then(|| doc.to_string()).filter(|rendered| before != Some(rendered.as_str())))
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
    fn mcp_editor_rejects_unrepresentable_json_fields_and_invalid_transports() {
        let dir = tempfile::tempdir().unwrap();
        for agent in [
            McpAgent::Claude,
            McpAgent::Grok,
            McpAgent::Json {
                id: "opencode",
                custom: false,
                local_only: false,
            },
        ] {
            let path = dir.path().join(agent.id());
            save_at(agent, &path, "demo", Some("command = 'existing'")).unwrap();
            let original = std::fs::read(&path).unwrap();
            for body in [
                "args = ['only']",
                "command = '  '",
                "url = ''",
                "type = 'http'\ncommand = 'old'",
                "command = 'x'\nurl = 'https://example.invalid'",
            ] {
                assert!(save_at(agent, &path, "demo", Some(body)).is_err());
            }
            let mut update = McpUpdate::read_at(agent, &path).unwrap();
            assert!(
                update
                    .set_from_editor("demo", "command = 'new'", true)
                    .is_err()
            );
            if agent != McpAgent::Grok {
                let limited = "command = 'local'\ncwd = '/work'\nstartup_timeout_sec = 10\ndisabled_tools = ['write']\n[tools.read]\nenabled = false";
                let error = update
                    .set_from_editor("copy", limited, true)
                    .unwrap_err()
                    .to_string();
                for field in ["cwd", "startup_timeout_sec", "disabled_tools", "tools"] {
                    assert!(error.contains(field));
                }
                for body in [
                    "url = 'https://example.invalid'\nenv = { DEMO = 'example' }",
                    "command = 'demo'\nhttp_headers = { Example = 'example' }",
                ] {
                    assert!(update.set_from_editor("copy", body, true).is_err());
                }
            }
            assert_eq!(std::fs::read(path).unwrap(), original);
        }
    }

    #[test]
    fn mcp_editor_replaces_grok_table_and_http_replaces_previous_sse() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("grok.toml");
        let body = "command = 'local'\ndisabled_tools = ['write']\n[tools.read]\nenabled = false";
        save_at(McpAgent::Grok, &path, "demo", Some(body)).unwrap();
        let mut edit = McpUpdate::read_at(McpAgent::Grok, &path).unwrap();
        edit.set_from_editor("demo", "command = 'changed'", false)
            .unwrap();
        edit.commit().unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let doc = text.parse::<DocumentMut>().unwrap();
        let demo = &doc["mcp_servers"]["demo"];
        assert_eq!(demo["command"].as_str(), Some("changed"));
        assert!(demo.get("disabled_tools").is_none() && demo.get("tools").is_none());

        let claude = dir.path().join("claude.json");
        let sse = "url = 'https://example.invalid/events'\ntype = 'sse'";
        save_at(McpAgent::Claude, &claude, "demo", Some(sse)).unwrap();
        save_at(McpAgent::Claude, &claude, "demo", Some(HTTP)).unwrap();
        let saved: Value = serde_json::from_slice(&std::fs::read(claude).unwrap()).unwrap();
        assert_eq!(saved["mcpServers"]["demo"]["type"], "http");
    }

    #[test]
    fn mcp_claude_cleanup_failure_rolls_back_and_identical_retry_only_cleans_stash() {
        let _guard = crate::paths::settings_path_test_guard();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("claude.json");
        let active = r#"{"mcpServers":{"one":{"command":"local","unknown":42}}}"#;
        std::fs::write(&path, active).unwrap();
        set_enabled_at(McpAgent::Claude, &path, "one", false).unwrap();
        let disabled = std::fs::read_to_string(&path).unwrap();
        let mut edit = McpUpdate::read_at(McpAgent::Claude, &path).unwrap();
        assert!(
            edit.set_from_editor("one", "command = 'other'", true)
                .is_err()
        );
        edit.rendered =
            Some(toggle_claude(Some(&disabled), &path, "one", true, &mut edit.paused).unwrap());
        assert!(
            edit.commit_locked(|_, _| bail!("模拟停用文件不可写"))
                .is_err()
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), disabled);
        assert!(read_paused_claude(&path).unwrap().contains_key("one"));

        // 旧版进程在恢复原生条目后中断。完全相同的原生对象只清副本，不重新格式化。
        std::fs::write(&path, active).unwrap();
        assert!(
            set_enabled_at(McpAgent::Claude, &path, "one", true)
                .unwrap()
                .is_none()
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), active);
        assert!(read_paused_claude(&path).unwrap().is_empty());
    }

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
    fn claude_disabled_import_cannot_remove_an_active_entry() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".claude.json");
        save_at(McpAgent::Claude, &path, "github", Some(STDIO)).unwrap();
        assert!(
            save_at(McpAgent::Claude, &path, "github", Some(STDIO))
                .unwrap()
                .is_none(),
            "内容没变就不写"
        );
        let original = std::fs::read(&path).unwrap();
        for flag in ["enabled = false", "disabled = true"] {
            assert!(
                save_at(
                    McpAgent::Claude,
                    &path,
                    "github",
                    Some(&format!("{flag}\ncommand = 'other'"))
                )
                .is_err()
            );
            assert_eq!(std::fs::read(&path).unwrap(), original);
        }
        save_at(McpAgent::Claude, &path, "github", None).unwrap();
        assert!(load_at(McpAgent::Claude, &path).unwrap().entries.is_empty());
    }

    #[test]
    fn claude_pause_keeps_single_server_and_restores_the_exact_native_object() {
        let _guard = crate::paths::settings_path_test_guard();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("claude.json");
        let original = serde_json::json!({
            "mcpServers": { "one": { "command": "claude", "args": ["--local"], "custom": {"mode": 3} } },
            "unrelated": true
        });
        std::fs::write(&path, original.to_string()).unwrap();
        set_enabled_at(McpAgent::Claude, &path, "one", false).unwrap();
        let actual: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert!(actual["mcpServers"].get("one").is_none());
        assert_eq!(actual["unrelated"], true);
        let paused = load_at(McpAgent::Claude, &path).unwrap();
        assert_eq!(paused.entries.len(), 1);
        assert!(!paused.entries[0].enabled);
        assert_eq!(
            parse_mcp_toml_body(&paused.entries[0].toml_body)
                .unwrap()
                .command,
            "claude"
        );
        assert!(
            load_at(McpAgent::Claude, &dir.path().join("elsewhere.json"))
                .unwrap()
                .entries
                .is_empty()
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(paused_claude_path(&path))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
        set_enabled_at(McpAgent::Claude, &path, "one", true).unwrap();
        let actual: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(actual, original);
        assert!(read_paused_claude(&path).unwrap().is_empty());
    }

    #[test]
    fn paused_claude_entry_is_editable_deletable_and_cannot_replace_a_newer_entry() {
        let _guard = crate::paths::settings_path_test_guard();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("claude.json");
        save_at(McpAgent::Claude, &path, "one", Some("command = 'local'")).unwrap();
        set_enabled_at(McpAgent::Claude, &path, "one", false).unwrap();
        save_at(
            McpAgent::Claude,
            &path,
            "one",
            Some("enabled = false\ncommand = 'changed'"),
        )
        .unwrap();
        let entry = &load_at(McpAgent::Claude, &path).unwrap().entries[0];
        assert!(!entry.enabled);
        assert_eq!(
            parse_mcp_toml_body(&entry.toml_body).unwrap().command,
            "changed"
        );
        let external = r#"{"mcpServers":{"one":{"command":"external"}}}"#;
        std::fs::write(&path, external).unwrap();
        assert!(set_enabled_at(McpAgent::Claude, &path, "one", true).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), external);
        set_enabled_at(McpAgent::Claude, &path, "one", false).unwrap();
        save_at(McpAgent::Claude, &path, "one", None).unwrap();
        assert!(load_at(McpAgent::Claude, &path).unwrap().entries.is_empty());
    }

    #[test]
    fn toggling_grok_and_json_changes_only_the_native_root_switch() {
        let dir = tempfile::tempdir().unwrap();
        let grok = dir.path().join("grok.toml");
        std::fs::write(&grok, "[mcp_servers.one]\ncommand = 'grok' # keep\n[mcp_servers.one.tools.search]\nenabled = false\n").unwrap();
        for enabled in [false, true] {
            set_enabled_at(McpAgent::Grok, &grok, "one", enabled).unwrap();
            let text = std::fs::read_to_string(&grok).unwrap();
            assert!(text.contains("# keep"));
            let doc = text.parse::<DocumentMut>().unwrap();
            assert_eq!(
                doc["mcp_servers"]["one"]["enabled"].as_bool(),
                Some(enabled)
            );
            assert_eq!(
                doc["mcp_servers"]["one"]["tools"]["search"]["enabled"].as_bool(),
                Some(false)
            );
        }
        let agent = McpAgent::Json {
            id: "cursor",
            custom: false,
            local_only: false,
        };
        let json = dir.path().join("cursor.json");
        let original = serde_json::json!({"mcpServers": {"one": {"command": "cursor", "env": {"PORT": 8000}, "extra": 1}}});
        std::fs::write(&json, original.to_string()).unwrap();
        set_enabled_at(agent, &json, "one", false).unwrap();
        assert!(!load_at(agent, &json).unwrap().entries[0].enabled);
        set_enabled_at(agent, &json, "one", true).unwrap();
        let actual: Value = serde_json::from_slice(&std::fs::read(&json).unwrap()).unwrap();
        assert_eq!(actual, original);
    }

    #[test]
    fn staged_grok_edit_detects_nested_only_changes_and_rejects_a_stale_batch() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("grok.toml");
        let original = "command = 'demo'\n[tools.search]\nenabled = false\n";
        save_at(McpAgent::Grok, &path, "demo", Some(original)).unwrap();
        let mut stale = McpUpdate::read_at(McpAgent::Grok, &path).unwrap();
        stale.set("another", Some("command = 'other'")).unwrap();
        let updated = original.replace("false", "true");
        save_at(McpAgent::Grok, &path, "demo", Some(&updated)).unwrap();
        assert!(stale.commit().is_err());
        let doc = std::fs::read_to_string(&path)
            .unwrap()
            .parse::<DocumentMut>()
            .unwrap();
        assert_eq!(
            doc["mcp_servers"]["demo"]["tools"]["search"]["enabled"].as_bool(),
            Some(true)
        );
        assert!(doc["mcp_servers"].get("another").is_none());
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
