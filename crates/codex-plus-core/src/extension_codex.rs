//! 拓展声明的 Codex 原生能力：技能、子 agent 角色、外部 MCP 服务器、全局指令。
//!
//! 清单（codexpp.json）里的写法：
//! - `skills`：包内含 `SKILL.md` 的目录列表；省略时自动收 `skills/*/SKILL.md`。装进 `~/.codex/skills/<拓展>-<目录名>`。
//! - `agents`：`[{ name, description, instructions?, model?, reasoningEffort?, nicknames? }]`，写成 Codex 的
//!   `[agents.<拓展>-<name>]`，角色配置文件放在 Codex++ 数据目录。`instructions` 可以是包内 .md 路径或文字。
//! - `mcpServers`：`{ 名字: { command, args?, env?, cwd? } | { url, headers? } }`，写成 `[mcp_servers.<拓展>-<名字>]`。
//!   字符串里的 `${extensionDir}` 换成包目录，`${config.键}` 换成拓展配置值。
//! - `instructions`：包内 .md 路径或文字，合并进 `~/.codex/AGENTS.md` 里 Codex++ 托管的一段（官方直连也生效）。
//! - `prompts` / `resources`：经 Codex++ 拓展 MCP 提供的提示词模板与只读资源（不写进 Codex home）。
//!
//! 同步只动自己写过的东西：技能目录带标记文件，配置项与 AGENTS.md 段落记在状态文件里；同名的用户自有条目不覆盖。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::Context;
use serde_json::{Map, Value, json};
use toml_edit::{DocumentMut, Item, Table, value};

use crate::user_scripts::UserScriptManager;
use crate::user_scripts::package::{WriteStaging, entry_exists, lock_file};

/// 技能目录里的归属标记文件，内容是拓展 id。
pub const SKILL_MARKER: &str = ".codexpp-extension";
const INSTRUCTIONS_START: &str = "<!-- codexpp-extensions:start（由 Codex++ 拓展管理，请勿手改这一段） -->";
const INSTRUCTIONS_END: &str = "<!-- codexpp-extensions:end -->";
/// 单个技能目录的大小上限。
const SKILL_MAX_BYTES: u64 = 4 * 1024 * 1024;
const INSTRUCTIONS_MAX_BYTES: u64 = 64 * 1024;

#[derive(Debug, Clone, Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtensionCodexAssets {
    /// 含 SKILL.md 的包内目录（绝对路径）。
    pub skills: Vec<PathBuf>,
    pub agents: Vec<ExtensionAgent>,
    pub mcp_servers: Vec<ExtensionMcpServer>,
    /// 合并进全局 AGENTS.md 的文字。
    pub instructions: Option<String>,
    /// 经 Codex++ 拓展 MCP 提供的提示词模板（prompts/list、prompts/get）。
    pub prompts: Vec<ExtensionPrompt>,
    /// 经 Codex++ 拓展 MCP 提供的只读资源（resources/list、resources/read）。
    pub resources: Vec<ExtensionResource>,
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtensionPrompt {
    pub name: String,
    pub description: String,
    /// [{ name, description, required }]
    pub arguments: Vec<Value>,
    /// 模板文字，`{{参数名}}` 换成调用时给的值。
    pub template: String,
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtensionResource {
    pub name: String,
    pub description: String,
    pub mime_type: String,
    /// 包内文件（绝对路径）。
    pub file: PathBuf,
}

/// 单个资源文件的大小上限。
pub const RESOURCE_MAX_BYTES: u64 = 1024 * 1024;

impl ExtensionCodexAssets {
    pub fn is_empty(&self) -> bool {
        self.skills.is_empty() && self.agents.is_empty() && self.mcp_servers.is_empty() && self.instructions.is_none() && self.prompts.is_empty() && self.resources.is_empty()
    }

    /// 给清单摘要用的计数与名字。
    pub fn summary(&self) -> Value {
        json!({
            "skills": self.skills.iter().filter_map(|dir| dir.file_name().map(|name| name.to_string_lossy().to_string())).collect::<Vec<_>>(),
            "agents": self.agents.iter().map(|agent| agent.name.as_str()).collect::<Vec<_>>(),
            "mcpServers": self.mcp_servers.iter().map(|server| server.name.as_str()).collect::<Vec<_>>(),
            "instructions": self.instructions.is_some(),
            "prompts": self.prompts.iter().map(|prompt| prompt.name.as_str()).collect::<Vec<_>>(),
            "resources": self.resources.iter().map(|resource| resource.name.as_str()).collect::<Vec<_>>(),
        })
    }
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtensionAgent {
    pub name: String,
    pub description: String,
    pub instructions: Option<String>,
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
    pub nicknames: Vec<String>,
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtensionMcpServer {
    pub name: String,
    /// 原样的声明（command / args / env / cwd 或 url / headers），同步时再展开占位符。
    pub spec: Map<String, Value>,
}

fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 48 && name.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
}

/// 包内路径或文字：以 .md / .txt 结尾且文件存在时读文件，否则当文字。
fn text_or_file(root: &Path, text: &str, label: &str) -> anyhow::Result<String> {
    let looks_like_path = !text.contains('\n') && (text.ends_with(".md") || text.ends_with(".txt"));
    if !looks_like_path {
        return Ok(text.to_string());
    }
    let path = crate::user_scripts::resolve_package_path(root, text)?;
    let metadata = std::fs::metadata(&path).with_context(|| format!("{label} 指向的文件不存在：{text}"))?;
    if metadata.len() > INSTRUCTIONS_MAX_BYTES {
        anyhow::bail!("{label} 文件超过 64 KiB：{text}");
    }
    std::fs::read_to_string(&path).with_context(|| format!("无法读取 {label} 文件 {text}"))
}

/// 解析清单里的 skills / agents / mcpServers / instructions。
pub fn parse(root: &Path, raw: &Map<String, Value>) -> anyhow::Result<ExtensionCodexAssets> {
    let mut assets = ExtensionCodexAssets::default();
    assets.skills = match raw.get("skills") {
        None => {
            let mut found = Vec::new();
            if let Ok(entries) = std::fs::read_dir(root.join("skills")) {
                let mut entries = entries.flatten().collect::<Vec<_>>();
                entries.sort_by_key(|entry| entry.file_name());
                for entry in entries {
                    let path = entry.path();
                    let is_dir = std::fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_dir());
                    if is_dir && path.join("SKILL.md").is_file() {
                        found.push(path);
                    }
                }
            }
            found
        }
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| {
                let relative = item.as_str().context("skills 只能是包内目录的字符串数组")?;
                let path = crate::user_scripts::resolve_package_path(root, relative)?;
                if !path.join("SKILL.md").is_file() {
                    anyhow::bail!("skills 里的 {relative} 没有 SKILL.md");
                }
                Ok(path)
            })
            .collect::<anyhow::Result<Vec<_>>>()?,
        Some(_) => anyhow::bail!("skills 只能是包内目录的字符串数组"),
    };
    for skill in &assets.skills {
        let name = skill.file_name().map(|name| name.to_string_lossy().to_string()).unwrap_or_default();
        if !valid_name(&name) {
            anyhow::bail!("技能目录名不合法：{name}（只含字母、数字、- 和 _）");
        }
    }
    assets.agents = match raw.get("agents") {
        None => Vec::new(),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| {
                let item = item.as_object().context("agents 的每一项必须是对象")?;
                let text = |key: &str| item.get(key).and_then(Value::as_str).map(str::trim).filter(|text| !text.is_empty()).map(str::to_string);
                let name = text("name").context("agents 的每一项需要 name")?;
                if !valid_name(&name) {
                    anyhow::bail!("子 agent 名字不合法：{name}（只含字母、数字、- 和 _）");
                }
                let description = text("description").context(format!("子 agent {name} 需要 description（Codex 据此决定何时派它）"))?;
                let instructions = text("instructions").map(|text| text_or_file(root, &text, "agents.instructions")).transpose()?;
                let nicknames = match item.get("nicknames") {
                    None => Vec::new(),
                    Some(Value::Array(list)) => list.iter().filter_map(Value::as_str).map(str::to_string).collect(),
                    Some(_) => anyhow::bail!("agents.nicknames 只能是字符串数组"),
                };
                Ok(ExtensionAgent { name, description, instructions, model: text("model"), reasoning_effort: text("reasoningEffort"), nicknames })
            })
            .collect::<anyhow::Result<Vec<_>>>()?,
        Some(_) => anyhow::bail!("agents 只能是数组"),
    };
    assets.mcp_servers = match raw.get("mcpServers") {
        None => Vec::new(),
        Some(Value::Object(map)) => map
            .iter()
            .map(|(name, spec)| {
                if !valid_name(name) {
                    anyhow::bail!("MCP 服务器名字不合法：{name}（只含字母、数字、- 和 _）");
                }
                let spec = spec.as_object().with_context(|| format!("mcpServers.{name} 必须是对象"))?;
                let has_command = spec.get("command").and_then(Value::as_str).is_some_and(|command| !command.trim().is_empty());
                let has_url = spec.get("url").and_then(Value::as_str).is_some_and(|url| url.starts_with("http://") || url.starts_with("https://"));
                if has_command == has_url {
                    anyhow::bail!("mcpServers.{name} 需要 command（本地进程）或 url（HTTP），二选一");
                }
                for key in spec.keys() {
                    if !matches!(key.as_str(), "command" | "args" | "env" | "cwd" | "url" | "headers" | "startupTimeoutSec" | "toolTimeoutSec") {
                        anyhow::bail!("mcpServers.{name} 不支持 {key}");
                    }
                }
                Ok(ExtensionMcpServer { name: name.clone(), spec: spec.clone() })
            })
            .collect::<anyhow::Result<Vec<_>>>()?,
        Some(_) => anyhow::bail!("mcpServers 必须是对象：{{ \"名字\": {{ \"command\": \"node\", \"args\": [...] }} }}"),
    };
    assets.prompts = match raw.get("prompts") {
        None => Vec::new(),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| {
                let item = item.as_object().context("prompts 的每一项必须是对象")?;
                let name = item.get("name").and_then(Value::as_str).map(str::trim).unwrap_or_default().to_string();
                if !valid_name(&name) {
                    anyhow::bail!("提示词名字不合法：{name:?}（只含字母、数字、- 和 _）");
                }
                let template = item.get("template").and_then(Value::as_str).context(format!("提示词 {name} 需要 template（文字或包内 .md 路径）"))?;
                let arguments = match item.get("arguments") {
                    None => Vec::new(),
                    Some(Value::Array(list)) => list
                        .iter()
                        .map(|argument| {
                            let argument_name = argument.get("name").and_then(Value::as_str).filter(|text| valid_name(text)).context(format!("提示词 {name} 的参数需要合法的 name"))?;
                            Ok(json!({
                                "name": argument_name,
                                "description": argument.get("description").and_then(Value::as_str).unwrap_or_default(),
                                "required": argument.get("required").and_then(Value::as_bool).unwrap_or(false),
                            }))
                        })
                        .collect::<anyhow::Result<Vec<_>>>()?,
                    Some(_) => anyhow::bail!("prompts.arguments 只能是数组"),
                };
                Ok(ExtensionPrompt {
                    description: item.get("description").and_then(Value::as_str).unwrap_or_default().to_string(),
                    template: text_or_file(root, template, "prompts.template")?,
                    name,
                    arguments,
                })
            })
            .collect::<anyhow::Result<Vec<_>>>()?,
        Some(_) => anyhow::bail!("prompts 只能是数组"),
    };
    assets.resources = match raw.get("resources") {
        None => Vec::new(),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| {
                let item = item.as_object().context("resources 的每一项必须是对象")?;
                let relative = item.get("file").and_then(Value::as_str).context("resources 的每一项需要 file（包内路径）")?;
                let file = crate::user_scripts::resolve_package_path(root, relative)?;
                if !file.is_file() {
                    anyhow::bail!("resources 的 {relative} 不是文件");
                }
                let name = item.get("name").and_then(Value::as_str).map(str::to_string).unwrap_or_else(|| relative.to_string());
                let mime_type = item.get("mimeType").and_then(Value::as_str).map(str::to_string).unwrap_or_else(|| {
                    match relative.rsplit('.').next().unwrap_or_default() {
                        "md" => "text/markdown",
                        "json" => "application/json",
                        "png" => "image/png",
                        "jpg" | "jpeg" => "image/jpeg",
                        "csv" => "text/csv",
                        _ => "text/plain",
                    }
                    .to_string()
                });
                Ok(ExtensionResource { name, description: item.get("description").and_then(Value::as_str).unwrap_or_default().to_string(), mime_type, file })
            })
            .collect::<anyhow::Result<Vec<_>>>()?,
        Some(_) => anyhow::bail!("resources 只能是数组"),
    };
    assets.instructions = match raw.get("instructions") {
        None => None,
        Some(Value::String(text)) if text.trim().is_empty() => None,
        Some(Value::String(text)) => Some(text_or_file(root, text, "instructions")?),
        Some(_) => anyhow::bail!("instructions 只能是包内 .md 路径或文字"),
    };
    Ok(assets)
}

/// 一个启用中的拓展要同步的内容。
pub struct EnabledCodexAssets {
    pub id: String,
    pub name: String,
    pub root: PathBuf,
    pub config: Value,
    pub assets: ExtensionCodexAssets,
}

/// 展开 `${extensionDir}`、`${config.键}`。
fn expand(text: &str, root: &Path, config: &Value) -> String {
    // 仅扫描原模板。配置和路径里的占位符属于数据，不能二次展开或递归替换。
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some((prefix, tail)) = rest.split_once("${") {
        out.push_str(prefix);
        if let Some(after) = tail.strip_prefix("extensionDir}") {
            out.push_str(&root.to_string_lossy());
            rest = after;
        } else if let Some((key, after)) = tail.strip_prefix("config.").and_then(|value| value.split_once('}')) {
            match config.get(key) {
                Some(Value::String(value)) => out.push_str(value),
                Some(Value::Null) | None => {}
                Some(other) => out.push_str(&other.to_string()),
            }
            rest = after;
        } else {
            out.push_str("${");
            rest = tail;
        }
    }
    out.push_str(rest);
    out
}

fn expand_value(value: &Value, root: &Path, config: &Value) -> Value {
    match value {
        Value::String(text) => Value::String(expand(text, root, config)),
        Value::Array(items) => Value::Array(items.iter().map(|item| expand_value(item, root, config)).collect()),
        Value::Object(map) => Value::Object(map.iter().map(|(key, item)| (key.clone(), expand_value(item, root, config))).collect()),
        other => other.clone(),
    }
}

fn json_to_toml(value: &Value) -> Option<toml_edit::Value> {
    Some(match value {
        Value::String(text) => text.as_str().into(),
        Value::Bool(flag) => (*flag).into(),
        Value::Number(number) => match number.as_i64() {
            Some(int) => int.into(),
            None => number.as_f64()?.into(),
        },
        Value::Array(items) => {
            let mut array = toml_edit::Array::new();
            for item in items {
                array.push(json_to_toml(item)?);
            }
            toml_edit::Value::Array(array)
        }
        Value::Object(map) => {
            let mut table = toml_edit::InlineTable::new();
            for (key, item) in map {
                table.insert(key, json_to_toml(item)?);
            }
            toml_edit::Value::InlineTable(table)
        }
        Value::Null => return None,
    })
}

fn snake_case(key: &str) -> String {
    let mut out = String::new();
    for ch in key.chars() {
        if ch.is_ascii_uppercase() {
            out.push('_');
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push(ch);
        }
    }
    out
}

/// 归属只在同一 Codex home 下成立，且必须和上次写入的内容一致。
#[derive(Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct SyncState {
    mcp_servers: BTreeMap<String, String>,
    agents: BTreeMap<String, String>,
    role_files: BTreeMap<String, String>,
    // Some 表示此 home 已核验旧记录，不能再次凭同名记录接管后建的用户项。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    legacy_conflicts: Option<Vec<String>>,
}

/// 写入各文件前同时保留上次提交和本次拟写入的指纹，重试时按实际落盘的内容逐项恢复归属。
#[derive(Default, serde::Deserialize)]
struct SyncJournal {
    #[serde(flatten)]
    committed: SyncState,
    #[serde(default)]
    pending: Option<SyncState>,
}

#[derive(serde::Deserialize)]
struct LegacyState {
    #[serde(default)]
    mcp_servers: Vec<String>,
    #[serde(default)]
    agents: Vec<String>,
}

fn sync_dir(manager: &UserScriptManager, home: &Path) -> anyhow::Result<PathBuf> {
    let home = home.canonicalize()?;
    let key = crate::update::sha256_hex(home.as_os_str().as_encoded_bytes());
    Ok(manager.tool_exec_dir().with_file_name(".codex-sync").join(key))
}

pub(crate) fn read_optional_text(path: &Path) -> anyhow::Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("无法读取 {}", path.display())),
    }
}

pub(crate) fn write_if_unchanged(path: &Path, before: Option<&str>, after: &str) -> anyhow::Result<()> {
    if before == Some(after) {
        return Ok(());
    }
    if read_optional_text(path)?.as_deref() != before {
        anyhow::bail!("{} 在同步期间被修改，未覆盖", path.display());
    }
    crate::settings::atomic_write_secret(path, after.as_bytes())
        .with_context(|| format!("无法写入 {}", path.display()))
}

fn entry_fingerprint(item: &Item) -> String {
    // into_value 会递归包含子表，直接格式化 Table 会漏掉 [mcp_servers.*.env] 等嵌套内容。
    let value = item.clone().into_value().expect("配置项有值");
    crate::update::sha256_hex(value.to_string().trim().as_bytes())
}

fn role_path(directory: &Path, name: &str) -> anyhow::Result<PathBuf> {
    anyhow::ensure!(
        !name.is_empty() && name.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_'),
        "拓展同步状态中有无效的角色名"
    );
    Ok(directory.join("agents").join(format!("{name}.toml")))
}

fn recover_pending(
    document: &DocumentMut,
    directory: &Path,
    committed: &mut SyncState,
    pending: SyncState,
) -> anyhow::Result<()> {
    for (section, current, proposed) in [
        ("agents", &mut committed.agents, pending.agents),
        ("mcp_servers", &mut committed.mcp_servers, pending.mcp_servers),
    ] {
        for (name, hash) in proposed {
            // 配置尚未写入时，已写好的角色文件也需要能在后续停用时清理。
            let entry = document.get(section).and_then(|table| table.get(&name));
            if entry.is_none_or(|entry| entry_fingerprint(entry) == hash) {
                current.insert(name, hash);
            }
        }
    }
    for (name, hash) in pending.role_files {
        if let Some(text) = read_optional_text(&role_path(directory, &name)?)?
            && crate::update::sha256_hex(text.as_bytes()) == hash
        {
            committed.role_files.insert(name, hash);
        }
    }
    Ok(())
}

/// 旧记录仅有名称。先在当前 home 复核旧版实际生成的完整条目（包括旧角色路径和正文），
/// 通过后把旧记录绑定到这个 home，避免另一个实例接管恰好同名的手写配置。
fn migrate_legacy(
    directory: &Path,
    document: &DocumentMut,
    state: &mut SyncState,
    agents: &BTreeMap<String, Table>,
    roles: &BTreeMap<String, String>,
    servers: &BTreeMap<String, Table>,
) -> anyhow::Result<()> {
    if let Some(conflicts) = &mut state.legacy_conflicts {
        conflicts.retain(|entry| {
            entry.split_once('.').is_some_and(|(section, name)| {
                document.get(section).and_then(|table| table.get(name)).is_some()
            })
        });
        return Ok(());
    }
    let legacy_dir = directory.parent().context("缺少拓展同步目录")?;
    let Some(text) = read_optional_text(&legacy_dir.join("state.json"))? else {
        return Ok(());
    };
    let _guard = lock_file(&legacy_dir.join("migration.lock"))?;
    let binding = legacy_dir.join("legacy-home");
    let home_key = directory.file_name().and_then(|key| key.to_str()).context("缺少 Codex home 标识")?;
    let previous = read_optional_text(&binding)?;
    if previous.as_deref().is_some_and(|key| key != home_key) {
        return Ok(());
    }
    let legacy: LegacyState = serde_json::from_str(&text).context("无法读取旧版拓展同步状态")?;
    let mut adopted = false;
    let mut conflicts = Vec::new();
    for (section, names, owned, wanted) in [
        ("agents", legacy.agents, &mut state.agents, agents),
        ("mcp_servers", legacy.mcp_servers, &mut state.mcp_servers, servers),
    ] {
        for name in names {
            if owned.contains_key(&name) {
                continue;
            }
            let Some(current) = document.get(section).and_then(|table| table.get(&name)) else {
                continue;
            };
            conflicts.push(format!("{section}.{name}"));
            let Some(entry) = wanted.get(&name) else { continue };
            let mut expected = entry.clone();
            if section == "agents" {
                let file = role_path(legacy_dir, &name)?;
                expected["config_file"] = value(file.to_string_lossy().as_ref());
                if read_optional_text(&file)?.as_ref() != roles.get(&name) {
                    continue;
                }
            } else if entry.contains_key("http_headers") {
                expected = Table::new();
                for (key, field) in entry {
                    let key = if key == "http_headers" { "headers" } else { key };
                    expected.insert(key, field.clone());
                }
            }
            let hash = entry_fingerprint(current);
            if hash == entry_fingerprint(&Item::Table(expected)) {
                owned.insert(name, hash);
                conflicts.pop();
                adopted = true;
            }
        }
    }
    if adopted {
        write_if_unchanged(&binding, previous.as_deref(), home_key)?;
    }
    state.legacy_conflicts = Some(conflicts);
    Ok(())
}

/// 把 config.toml 文本里 Codex++ 拥有的 agents / mcp_servers 条目调整成 `wanted`。
/// 返回新文本与新的归属列表；同名的用户条目不动，并记进 `conflicts`。
fn sync_config_text(
    mut document: DocumentMut,
    state: &SyncState,
    agents: &BTreeMap<String, Table>,
    servers: &BTreeMap<String, Table>,
    conflicts: &mut Vec<String>,
) -> anyhow::Result<(String, SyncState)> {
    let mut next = SyncState {
        legacy_conflicts: state.legacy_conflicts.clone(),
        ..SyncState::default()
    };
    for (section, owned, wanted, out) in [
        ("agents", &state.agents, agents, &mut next.agents),
        ("mcp_servers", &state.mcp_servers, servers, &mut next.mcp_servers),
    ] {
        if wanted.is_empty() && owned.is_empty() {
            continue;
        }
        if document.get(section).is_none() {
            if wanted.is_empty() {
                continue;
            }
            let mut table = Table::new();
            table.set_implicit(true);
            document.insert(section, Item::Table(table));
        }
        let inline = document[section].is_inline_table();
        let table = document[section]
            .as_table_like_mut()
            .with_context(|| format!("{section} 必须是 TOML 表，未修改配置"))?;
        for (name, fingerprint) in owned {
            if !wanted.contains_key(name) && let Some(current) = table.get(name) {
                if entry_fingerprint(current) == *fingerprint {
                    table.remove(name);
                } else {
                    conflicts.push(format!("{section}.{name}"));
                }
            }
        }
        for (name, entry) in wanted {
            let entry = if inline {
                value(entry.clone().into_inline_table())
            } else {
                Item::Table(entry.clone())
            };
            let fingerprint = entry_fingerprint(&entry);
            if let Some(current) = table.get(name) {
                let existing = entry_fingerprint(current);
                if owned.get(name) != Some(&existing) {
                    conflicts.push(format!("{section}.{name}"));
                    continue;
                }
                if existing == fingerprint {
                    out.insert(name.clone(), fingerprint);
                    continue;
                }
            }
            table.insert(name, entry);
            out.insert(name.clone(), fingerprint);
        }
    }
    Ok((document.to_string(), next))
}

/// AGENTS.md 里替换（或去掉）Codex++ 托管的一段。
pub fn sync_instructions_text(contents: &str, block: Option<&str>) -> String {
    let mut text = contents.to_string();
    if let (Some(start), Some(end)) = (text.find(INSTRUCTIONS_START), text.find(INSTRUCTIONS_END)) {
        if end > start {
            let mut end = end + INSTRUCTIONS_END.len();
            if text[end..].starts_with('\n') {
                end += 1;
            }
            text.replace_range(start..end, "");
        }
    }
    let Some(block) = block else {
        return text.trim_end().to_string() + if text.trim().is_empty() { "" } else { "\n" };
    };
    let mut out = text.trim_end().to_string();
    if !out.is_empty() {
        out.push_str("\n\n");
    }
    out.push_str(INSTRUCTIONS_START);
    out.push('\n');
    out.push_str(block.trim());
    out.push('\n');
    out.push_str(INSTRUCTIONS_END);
    out.push('\n');
    out
}

/// 复制目录（跳过符号链接）。
fn copy_dir(from: &Path, to: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let path = entry.path();
        let meta = std::fs::symlink_metadata(&path)?;
        let target = to.join(entry.file_name());
        if meta.is_dir() {
            copy_dir(&path, &target)?;
        } else if meta.is_file() {
            std::fs::copy(&path, &target)?;
        }
    }
    Ok(())
}

/// 完整遍历，目录或文件不可读时不能把部分内容误判为一次成功的更新。
fn skill_fingerprint(path: &Path) -> anyhow::Result<Option<String>> {
    let mut total = 0;
    let mut parts = Vec::new();
    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir)? {
            let file = entry?.path();
            let meta = std::fs::symlink_metadata(&file)?;
            if meta.is_dir() {
                stack.push(file);
            } else if meta.is_file() {
                total += meta.len();
                if total > SKILL_MAX_BYTES {
                    return Ok(None);
                }
                let hash = crate::update::sha256_hex(&std::fs::read(&file)?);
                parts.push(format!("{:?}|{hash}", file.strip_prefix(path)?));
            }
        }
    }
    parts.sort();
    Ok(Some(crate::update::sha256_hex(parts.join("\n").as_bytes())))
}

fn managed_skill(path: &Path) -> anyhow::Result<bool> {
    let marker = path.join(SKILL_MARKER);
    Ok(std::fs::symlink_metadata(path)?.is_dir()
        && entry_exists(&marker)?
        && std::fs::symlink_metadata(marker)?.is_file())
}

fn sync_skills(home: &Path, wanted: &[(String, PathBuf)], report: &mut Map<String, Value>) -> anyhow::Result<()> {
    let skills_dir = home.join("skills");
    let mut installed = Vec::new();
    let mut errors = Vec::new();
    // 去掉不再需要的（只认带标记文件的目录）。
    if entry_exists(&skills_dir)? {
        for entry in std::fs::read_dir(&skills_dir)? {
            let entry = entry?;
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            if wanted.iter().any(|(wanted, _)| *wanted == name) || !managed_skill(&path)? {
                continue;
            }
            if let Err(error) = std::fs::remove_dir_all(&path) {
                errors.push(format!("{name}：{error}"));
            }
        }
    }
    for (name, source) in wanted {
        let target = skills_dir.join(name);
        let replacing = entry_exists(&target)?;
        if replacing && !managed_skill(&target)? {
            errors.push(format!("{name}：~/.codex/skills 里已有同名的技能，没有覆盖"));
            continue;
        }
        let Some(fingerprint) = skill_fingerprint(source).with_context(|| format!("无法读取技能 {name}"))? else {
            errors.push(format!("{name}：技能目录超过 4 MiB"));
            continue;
        };
        let marker = format!("{}\n{fingerprint}\n", source.display());
        if replacing && read_optional_text(&target.join(SKILL_MARKER))?.as_ref() == Some(&marker)
            && target.join("SKILL.md").is_file()
        {
            installed.push(name.clone());
            continue;
        }
        std::fs::create_dir_all(&skills_dir)?;
        let staging = WriteStaging::new(&skills_dir, None)?;
        copy_dir(source, &staging.candidate).with_context(|| format!("无法安装技能 {name}"))?;
        anyhow::ensure!(
            staging.candidate.join("SKILL.md").is_file()
                && skill_fingerprint(&staging.candidate)?.as_ref() == Some(&fingerprint),
            "技能 {name} 在复制期间已变化，未替换"
        );
        std::fs::write(staging.candidate.join(SKILL_MARKER), &marker)?;
        if replacing {
            anyhow::ensure!(managed_skill(&target)?, "技能 {name} 的归属已变化，未替换");
        }
        staging.publish(&target, replacing, |_| Ok(()))?;
        installed.push(name.clone());
    }
    report.insert("skills".into(), json!(installed));
    if !errors.is_empty() {
        report.insert("skillErrors".into(), json!(errors));
    }
    Ok(())
}

/// <拓展>-<资源> 拼接并非一一对应。先检查全部目标，避免先写入的资源被后一个包覆盖。
fn check_target_names(enabled: &[EnabledCodexAssets]) -> anyhow::Result<()> {
    let mut owners = BTreeMap::new();
    let mut collisions = Vec::new();
    for item in enabled {
        let mut register = |section: &str, name: &str| {
            let target = format!("{}-{name}", item.id);
            // 角色文件与技能目录还要兼容大小写不敏感的文件系统。
            let key = if section == "mcp_servers" { target.clone() } else { target.to_ascii_lowercase() };
            let owner = format!("{}/{} ({})", item.id, name, item.root.display());
            if let Some(previous) = owners.insert((section.to_owned(), key), owner.clone()) {
                collisions.push(format!("{section}.{target}：{previous} 与 {owner}"));
            }
        };
        for dir in &item.assets.skills {
            register("skills", &dir.file_name().unwrap_or_default().to_string_lossy());
        }
        for agent in &item.assets.agents {
            register("agents", &agent.name);
        }
        for server in &item.assets.mcp_servers {
            register("mcp_servers", &server.name);
        }
    }
    anyhow::ensure!(collisions.is_empty(), "拓展资源名称冲突，未同步：{}", collisions.join("；"));
    Ok(())
}

/// 把启用中拓展的技能、子 agent、MCP 服务器、全局指令同步进 Codex home。
pub fn sync(home: &Path, manager: &UserScriptManager, enabled: &[EnabledCodexAssets]) -> anyhow::Result<Value> {
    check_target_names(enabled)?;
    let _guard = crate::relay_config::native_auth_write_guard(home)?;
    let mut report = Map::new();
    let state_dir = sync_dir(manager, home)?;
    let state_path = state_dir.join("state.json");
    let state_text = read_optional_text(&state_path)?;
    let journal: SyncJournal = match state_text.as_deref() {
        Some(text) => serde_json::from_str(text).context("无法读取拓展同步状态")?,
        None => SyncJournal::default(),
    };
    let mut state = journal.committed;
    let path = home.join("config.toml");
    let before_config = read_optional_text(&path)?;
    let document = before_config.as_deref().unwrap_or_default().parse::<DocumentMut>()
        .map_err(|_| anyhow::anyhow!("Codex 配置不是有效 TOML，未修改"))?;
    if let Some(pending) = journal.pending {
        recover_pending(&document, &state_dir, &mut state, pending)?;
    }
    let agents_md = home.join("AGENTS.md");
    let before_instructions = read_optional_text(&agents_md)?;

    // 技能。
    let skills = enabled
        .iter()
        .flat_map(|item| item.assets.skills.iter().map(move |dir| (format!("{}-{}", item.id, dir.file_name().unwrap_or_default().to_string_lossy()), dir.clone())))
        .collect::<Vec<_>>();

    // 子 agent：角色配置文件写在 Codex++ 数据目录，config.toml 里只放描述和路径。
    let agents_dir = state_dir.join("agents");
    let mut agents = BTreeMap::new();
    let mut roles = BTreeMap::new();
    for item in enabled {
        for agent in &item.assets.agents {
            let name = format!("{}-{}", item.id, agent.name);
            let mut role = DocumentMut::new();
            if let Some(model) = &agent.model {
                role["model"] = value(model.as_str());
            }
            if let Some(effort) = &agent.reasoning_effort {
                role["model_reasoning_effort"] = value(effort.as_str());
            }
            if let Some(instructions) = &agent.instructions {
                role["developer_instructions"] = value(expand(instructions, &item.root, &item.config));
            }
            let file = agents_dir.join(format!("{name}.toml"));
            roles.insert(name.clone(), role.to_string());
            let mut entry = Table::new();
            entry["description"] = value(agent.description.as_str());
            entry["config_file"] = value(file.to_string_lossy().as_ref());
            if !agent.nicknames.is_empty() {
                let mut list = toml_edit::Array::new();
                for nickname in &agent.nicknames {
                    list.push(nickname.as_str());
                }
                entry["nickname_candidates"] = value(list);
            }
            agents.insert(name, entry);
        }
    }

    // MCP 服务器。
    let mut servers = BTreeMap::new();
    for item in enabled {
        for server in &item.assets.mcp_servers {
            let spec = expand_value(&Value::Object(server.spec.clone()), &item.root, &item.config);
            let mut entry = Table::new();
            for (key, field) in spec.as_object().into_iter().flatten() {
                if let Some(converted) = json_to_toml(field) {
                    let field = if key == "headers" { "http_headers".to_owned() } else { snake_case(key) };
                    entry[&field] = value(converted);
                }
            }
            servers.insert(format!("{}-{}", item.id, server.name), entry);
        }
    }
    // 先核对角色文件，再决定能否接管对应的 [agents.*]。手改过的角色随其配置一起保留。
    let mut conflicts = Vec::new();
    migrate_legacy(&state_dir, &document, &mut state, &agents, &roles, &servers)?;
    let mut old_roles = BTreeMap::new();
    for name in agents.keys().chain(state.agents.keys()) {
        if old_roles.contains_key(name) {
            continue;
        }
        let file = role_path(&state_dir, name)?;
        old_roles.insert(name.clone(), read_optional_text(&file)?);
    }
    for (name, previous) in &old_roles {
        if let Some(text) = previous
            && state.role_files.get(name) != Some(&crate::update::sha256_hex(text.as_bytes()))
        {
            conflicts.push(format!("agents.{name}"));
            state.agents.remove(name);
            agents.remove(name);
        }
    }
    let (updated, mut next_state) = sync_config_text(document, &state, &agents, &servers, &mut conflicts)?;
    for name in next_state.agents.keys() {
        next_state.role_files.insert(name.clone(), crate::update::sha256_hex(roles[name].as_bytes()));
    }
    let pending = if state != next_state {
        let mut journal = serde_json::to_value(&state)?;
        journal["pending"] = serde_json::to_value(&next_state)?;
        let text = serde_json::to_string_pretty(&journal)?;
        write_if_unchanged(&state_path, state_text.as_deref(), &text)?;
        Some(text)
    } else {
        None
    };
    for name in next_state.agents.keys() {
        let role = &roles[name];
        let file = agents_dir.join(format!("{name}.toml"));
        write_if_unchanged(&file, old_roles[name].as_deref(), role)?;
    }
    if before_config.is_some() || !updated.is_empty() {
        write_if_unchanged(&path, before_config.as_deref(), &updated)?;
    }
    for name in state.agents.keys() {
        if !next_state.agents.contains_key(name) && !conflicts.contains(&format!("agents.{name}")) {
            let file = agents_dir.join(format!("{name}.toml"));
            if old_roles[name].is_some() && read_optional_text(&file)? == old_roles[name] {
                std::fs::remove_file(file)?;
            }
        }
    }
    let expected = pending.as_deref().or(state_text.as_deref());
    write_if_unchanged(&state_path, expected, &serde_json::to_string_pretty(&next_state)?)?;
    sync_skills(home, &skills, &mut report)?;
    report.insert("agents".into(), json!(next_state.agents.keys().collect::<Vec<_>>()));
    report.insert("mcpServers".into(), json!(next_state.mcp_servers.keys().collect::<Vec<_>>()));
    if let Some(legacy) = &next_state.legacy_conflicts {
        for name in legacy {
            if !conflicts.contains(name) {
                conflicts.push(name.clone());
            }
        }
    }
    if !conflicts.is_empty() {
        report.insert("conflicts".into(), json!(conflicts));
    }

    // 全局指令：AGENTS.md 托管段。
    let blocks = enabled
        .iter()
        .filter_map(|item| item.assets.instructions.as_ref().map(|text| format!("## {}\n\n{}", item.name, expand(text, &item.root, &item.config).trim())))
        .collect::<Vec<_>>();
    let before = before_instructions.as_deref().unwrap_or_default();
    let block = (!blocks.is_empty()).then(|| blocks.join("\n\n"));
    if block.is_some() || before.contains(INSTRUCTIONS_START) {
        let after = sync_instructions_text(before, block.as_deref());
        write_if_unchanged(&agents_md, before_instructions.as_deref(), &after)?;
    }
    report.insert("instructions".into(), json!(blocks.len()));
    Ok(Value::Object(report))
}

/// 拓展资源的 MCP 地址：`codexpp://<拓展 id>/<包内路径>`。
pub fn resource_uri(extension: &str, root: &Path, file: &Path) -> String {
    let relative = file.strip_prefix(root).unwrap_or(file).to_string_lossy().replace('\\', "/");
    format!("codexpp://{extension}/{relative}")
}

/// 把模板里的 `{{参数名}}` 换成值；没给的换成空串。
pub fn render_prompt(template: &str, arguments: &Value) -> String {
    let mut out = String::new();
    let mut rest = template;
    while let Some(start) = rest.find("{{") {
        let Some(end) = rest[start + 2..].find("}}").map(|end| start + 2 + end) else {
            break;
        };
        out.push_str(&rest[..start]);
        let key = rest[start + 2..end].trim();
        match arguments.get(key) {
            Some(Value::String(text)) => out.push_str(text),
            Some(Value::Null) | None => {}
            Some(other) => out.push_str(&other.to_string()),
        }
        rest = &rest[end + 2..];
    }
    out.push_str(rest);
    out
}
