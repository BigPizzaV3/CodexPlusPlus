//! 一键深度链接导入（MCP / Skill / Prompt）：扩展 `codexplusplus://` 协议。
//!
//! 支持的链接前缀（忽略大小写，兼容末尾 `/`）：
//! - `codexplusplus://v1/import/mcp` 与 `codexplusplus://import/mcp`
//! - `codexplusplus://v1/import/skill` 与 `codexplusplus://import/skill`
//! - `codexplusplus://v1/import/prompt` 与 `codexplusplus://import/prompt`
//!
//! 链接到达时只落盘成待确认请求（`pending-resource-import.json`），绝不静默写入用户配置；
//! 前端弹窗展示时读取内容与 SHA-256 指纹，用户确认或取消时带回指纹比对，避免被新链接悄悄覆盖。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::mcp_config::{
    McpKeyValue, McpServerForm, McpTransport, build_mcp_toml_body, parse_mcp_servers_json,
    parse_mcp_toml_body,
};

pub const MCP_IMPORT_URL_V1: &str = "codexplusplus://v1/import/mcp";
pub const MCP_IMPORT_URL_SHORT: &str = "codexplusplus://import/mcp";
pub const SKILL_IMPORT_URL_V1: &str = "codexplusplus://v1/import/skill";
pub const SKILL_IMPORT_URL_SHORT: &str = "codexplusplus://import/skill";
pub const PROMPT_IMPORT_URL_V1: &str = "codexplusplus://v1/import/prompt";
pub const PROMPT_IMPORT_URL_SHORT: &str = "codexplusplus://import/prompt";

const PENDING_RESOURCE_IMPORT_FILE: &str = "pending-resource-import.json";
const DEFAULT_SKILL_BRANCH: &str = "main";
const MAX_MCP_CONFIG_BYTES: usize = 64 * 1024;
const MAX_PROMPT_CONTENT_BYTES: usize = 128 * 1024;
const MAX_PROMPT_NAME_CHARS: usize = 120;
const MAX_MCP_ID_LEN: usize = 128;
const MAX_SLUG_LEN: usize = 100;
const MAX_BRANCH_LEN: usize = 128;

const VALID_MCP_AGENTS: &[&str] = &["codex", "claude", "grok"];
const VALID_PROMPT_AGENTS: &[&str] = &["codex", "claude", "gemini", "opencode", "grok"];

/// 待确认资源导入文件的默认落盘路径。
pub fn default_pending_resource_import_path() -> PathBuf {
    crate::paths::default_app_state_dir().join(PENDING_RESOURCE_IMPORT_FILE)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpImportItem {
    pub id: String,
    pub toml_body: String,
    /// `"stdio"` 或 `"http"`。
    pub transport: String,
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub url: Option<String>,
    /// 仅暴露环境变量键名用于预览，不在此摘要字段中暴露值。
    #[serde(default)]
    pub env_keys: Vec<String>,
    /// 仅暴露 HTTP 请求头键名用于预览，不在此摘要字段中暴露值。
    #[serde(default)]
    pub header_keys: Vec<String>,
    #[serde(default)]
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpImportPayload {
    pub items: Vec<McpImportItem>,
    #[serde(default = "default_mcp_target_agents")]
    pub target_agents: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillImportPayload {
    pub repo: String,
    pub owner: String,
    pub name: String,
    #[serde(default = "default_skill_branch")]
    pub branch: String,
    #[serde(default)]
    pub subdir: Option<String>,
    #[serde(default)]
    pub skill_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PromptImportPayload {
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub content: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub target_agents: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum ResourceImportRequest {
    Mcp(McpImportPayload),
    Skill(SkillImportPayload),
    Prompt(PromptImportPayload),
}

/// 待确认资源导入及其文件内容 SHA-256 指纹。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingResourceImport {
    pub request: ResourceImportRequest,
    pub fingerprint: String,
}

/// 确认时 pending 文件已被新链接覆盖。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PendingResourceImportChanged;

impl std::fmt::Display for PendingResourceImportChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("导入内容已变化，请重新确认")
    }
}

impl std::error::Error for PendingResourceImportChanged {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResourceImportKind {
    Mcp,
    Skill,
    Prompt,
}

fn default_mcp_target_agents() -> Vec<String> {
    vec!["codex".to_string()]
}

fn default_skill_branch() -> String {
    DEFAULT_SKILL_BRANCH.to_string()
}

fn match_resource_import_kind(url: &str) -> Option<ResourceImportKind> {
    let trimmed = url.trim();
    let without_fragment = trimmed.split('#').next().unwrap_or("");
    let base = without_fragment
        .split('?')
        .next()
        .unwrap_or("")
        .trim_end_matches('/');
    if base.eq_ignore_ascii_case(MCP_IMPORT_URL_V1)
        || base.eq_ignore_ascii_case(MCP_IMPORT_URL_SHORT)
    {
        Some(ResourceImportKind::Mcp)
    } else if base.eq_ignore_ascii_case(SKILL_IMPORT_URL_V1)
        || base.eq_ignore_ascii_case(SKILL_IMPORT_URL_SHORT)
    {
        Some(ResourceImportKind::Skill)
    } else if base.eq_ignore_ascii_case(PROMPT_IMPORT_URL_V1)
        || base.eq_ignore_ascii_case(PROMPT_IMPORT_URL_SHORT)
    {
        Some(ResourceImportKind::Prompt)
    } else {
        None
    }
}

/// 判断链接是否为支持的 MCP / Skill / Prompt 导入深度链接。
pub fn is_resource_import_url(url: &str) -> bool {
    match_resource_import_kind(url).is_some()
}

/// 解析并校验 MCP / Skill / Prompt 导入深度链接。
pub fn parse_resource_import_url(url: &str) -> anyhow::Result<ResourceImportRequest> {
    let trimmed = url.trim();
    let kind = match_resource_import_kind(trimmed)
        .context("不是有效的 Codex++ 资源导入链接（仅支持 mcp / skill / prompt）")?;
    let parsed = reqwest::Url::parse(trimmed).context("资源导入链接格式无效")?;
    let mut values = BTreeMap::<String, String>::new();
    for (key, value) in parsed.query_pairs() {
        values.insert(key.into_owned(), value.into_owned());
    }

    match kind {
        ResourceImportKind::Mcp => Ok(ResourceImportRequest::Mcp(parse_mcp_import(&values)?)),
        ResourceImportKind::Skill => Ok(ResourceImportRequest::Skill(parse_skill_import(&values)?)),
        ResourceImportKind::Prompt => {
            Ok(ResourceImportRequest::Prompt(parse_prompt_import(&values)?))
        }
    }
}

/// 解析深度链接并将待确认请求写入默认 pending 文件。
pub fn save_pending_resource_import_from_url(url: &str) -> anyhow::Result<ResourceImportRequest> {
    let request = parse_resource_import_url(url)?;
    save_pending_resource_import_at(&default_pending_resource_import_path(), &request)?;
    Ok(request)
}

/// 原子写入待确认资源导入请求到指定路径。
pub fn save_pending_resource_import_at(
    path: &Path,
    request: &ResourceImportRequest,
) -> anyhow::Result<()> {
    let contents = serde_json::to_string_pretty(request)?;
    crate::settings::atomic_write(path, format!("{contents}\n").as_bytes())
}

/// 从默认路径读取待确认资源导入及其指纹。
pub fn load_pending_resource_import_with_fingerprint()
-> anyhow::Result<Option<PendingResourceImport>> {
    load_pending_resource_import_with_fingerprint_at(&default_pending_resource_import_path())
}

/// 从指定路径读取待确认资源导入及其文件内容 SHA-256 指纹。
pub fn load_pending_resource_import_with_fingerprint_at(
    path: &Path,
) -> anyhow::Result<Option<PendingResourceImport>> {
    let contents = match std::fs::read(path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).with_context(|| {
                format!("读取待确认资源导入失败：{}", path.to_string_lossy())
            });
        }
    };
    let request: ResourceImportRequest =
        serde_json::from_slice(&contents).context("待确认资源导入内容无效")?;
    Ok(Some(PendingResourceImport {
        request,
        fingerprint: pending_fingerprint(&contents),
    }))
}

/// 取消待确认导入：只删除指纹匹配的那一条；若已被新链接覆盖，保留并返回新条目。
pub fn dismiss_pending_resource_import_matching(
    fingerprint: Option<&str>,
) -> anyhow::Result<Option<PendingResourceImport>> {
    dismiss_pending_resource_import_matching_at(
        &default_pending_resource_import_path(),
        fingerprint,
    )
}

/// 在指定路径上按指纹取消待确认导入；未提供指纹时直接清空。
pub fn dismiss_pending_resource_import_matching_at(
    path: &Path,
    fingerprint: Option<&str>,
) -> anyhow::Result<Option<PendingResourceImport>> {
    let Some(fingerprint) = fingerprint.map(str::trim).filter(|value| !value.is_empty()) else {
        clear_pending_resource_import_at(path)?;
        return Ok(None);
    };
    clear_pending_resource_import_if_unchanged_at(path, fingerprint)?;
    load_pending_resource_import_with_fingerprint_at(path)
}

/// 消费待确认导入：校验指纹一致后删除 pending 文件并返回请求；指纹不一致时报错且保留文件。
pub fn take_pending_resource_import_matching(
    fingerprint: &str,
) -> anyhow::Result<Option<ResourceImportRequest>> {
    take_pending_resource_import_matching_at(&default_pending_resource_import_path(), fingerprint)
}

/// 在指定路径上校验指纹并消费待确认导入。
pub fn take_pending_resource_import_matching_at(
    path: &Path,
    fingerprint: &str,
) -> anyhow::Result<Option<ResourceImportRequest>> {
    let Some(pending) = load_pending_resource_import_with_fingerprint_at(path)? else {
        return Ok(None);
    };
    if pending.fingerprint != fingerprint.trim() {
        return Err(PendingResourceImportChanged.into());
    }
    clear_pending_resource_import_if_unchanged_at(path, &pending.fingerprint)?;
    Ok(Some(pending.request))
}

/// 生成 MCP 一键导入链接（使用 `URL_SAFE_NO_PAD` base64 编码 `configB64`）。
pub fn build_mcp_import_url(
    id: &str,
    toml_body: &str,
    agents: &[String],
) -> anyhow::Result<String> {
    let id = validate_mcp_id(id)?;
    // v1 链接用 URL 表示 HTTP，没有无损表达 SSE 的字段。
    if crate::agent_mcp::is_sse(toml_body)? {
        bail!("一键导入链接暂不支持 SSE，请改用复制配置");
    }
    let form = parse_mcp_toml_body(toml_body)?;
    let mut server = Map::new();

    match form.transport {
        McpTransport::Stdio => {
            let command = form.command.trim();
            if command.is_empty() {
                bail!("MCP 服务器 {id} 缺少 command 或 url");
            }
            server.insert("command".to_string(), Value::String(command.to_string()));
            if !form.args.is_empty() {
                server.insert(
                    "args".to_string(),
                    Value::Array(form.args.iter().cloned().map(Value::String).collect()),
                );
            }
            if !form.cwd.trim().is_empty() {
                server.insert("cwd".to_string(), Value::String(form.cwd.trim().to_string()));
            }
            if !form.env.is_empty() {
                let mut env_map = Map::new();
                for kv in &form.env {
                    let key = kv.key.trim();
                    if !key.is_empty() {
                        env_map.insert(key.to_string(), Value::String(kv.value.clone()));
                    }
                }
                if !env_map.is_empty() {
                    server.insert("env".to_string(), Value::Object(env_map));
                }
            }
        }
        McpTransport::Http => {
            let url = form.url.trim();
            validate_http_url(url)?;
            server.insert("url".to_string(), Value::String(url.to_string()));
            if !form.http_headers.is_empty() {
                let mut headers_map = Map::new();
                for kv in &form.http_headers {
                    let key = kv.key.trim();
                    if !key.is_empty() {
                        headers_map.insert(key.to_string(), Value::String(kv.value.clone()));
                    }
                }
                if !headers_map.is_empty() {
                    server.insert("http_headers".to_string(), Value::Object(headers_map));
                }
            }
            if !form.bearer_token.trim().is_empty() {
                server.insert(
                    "bearer_token".to_string(),
                    Value::String(form.bearer_token.trim().to_string()),
                );
            }
        }
    }

    if !form.startup_timeout_sec.trim().is_empty() {
        let parsed: f64 = form
            .startup_timeout_sec
            .trim()
            .parse()
            .context("MCP 启动超时必须是数字")?;
        if !parsed.is_finite() || parsed <= 0.0 {
            bail!("MCP 启动超时必须是正数");
        }
        if parsed.fract() == 0.0 && parsed.abs() < 1e15 {
            server.insert(
                "startup_timeout_sec".to_string(),
                Value::Number(serde_json::Number::from(parsed as i64)),
            );
        } else if let Some(number) = serde_json::Number::from_f64(parsed) {
            server.insert("startup_timeout_sec".to_string(), Value::Number(number));
        }
    }
    if !form.enabled {
        server.insert("enabled".to_string(), Value::Bool(false));
    }

    let mut servers = Map::new();
    servers.insert(id, Value::Object(server));
    let mut root = Map::new();
    root.insert("mcpServers".to_string(), Value::Object(servers));

    let json_bytes = serde_json::to_vec(&Value::Object(root))?;
    if json_bytes.len() > MAX_MCP_CONFIG_BYTES {
        bail!("MCP 配置超出 64 KiB 大小限制，无法生成导入链接");
    }
    let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&json_bytes);
    let mut url = format!("{MCP_IMPORT_URL_V1}?configB64={encoded}");

    if agents.iter().any(|id| !VALID_MCP_AGENTS.contains(&id.trim().to_ascii_lowercase().as_str())) {
        bail!("一键导入暂不支持选中的 MCP Agent");
    }
    let filtered_agents = filter_agents(agents.iter().map(String::as_str), VALID_MCP_AGENTS);
    if !filtered_agents.is_empty() {
        url.push_str("&agents=");
        url.push_str(&filtered_agents.join(","));
    }
    Ok(url)
}

/// 生成 Skill 一键导入链接。
pub fn build_skill_import_url(
    owner: &str,
    name: &str,
    branch: &str,
    subdir: Option<&str>,
    skill_id: Option<&str>,
) -> String {
    let owner = owner.trim();
    let name = name.trim();
    let mut url = format!(
        "{SKILL_IMPORT_URL_V1}?repo={}/{}",
        percent_encode_component(owner),
        percent_encode_component(name)
    );
    let branch = branch.trim();
    if !branch.is_empty() && branch != DEFAULT_SKILL_BRANCH {
        url.push_str("&branch=");
        url.push_str(&percent_encode_path_segments(branch));
    }
    if let Some(subdir) = subdir.map(str::trim).filter(|value| !value.is_empty()) {
        url.push_str("&subdir=");
        url.push_str(&percent_encode_path_segments(subdir.trim_matches('/')));
    }
    if let Some(skill_id) = skill_id.map(str::trim).filter(|value| !value.is_empty()) {
        url.push_str("&id=");
        url.push_str(&percent_encode_component(skill_id));
    }
    url
}

/// 生成 Prompt 一键导入链接（正文使用 `URL_SAFE_NO_PAD` base64 编码写入 `contentB64`）。
pub fn build_prompt_import_url(
    name: &str,
    description: &str,
    content: &str,
    tags: &[String],
    agents: &[String],
) -> String {
    let encoded_content =
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(content.as_bytes());
    let mut url = format!(
        "{PROMPT_IMPORT_URL_V1}?name={}&contentB64={encoded_content}",
        percent_encode_component(name.trim())
    );
    let description = description.trim();
    if !description.is_empty() {
        url.push_str("&description=");
        url.push_str(&percent_encode_component(description));
    }
    let cleaned_tags = normalize_tags(tags.iter().map(String::as_str));
    if !cleaned_tags.is_empty() {
        let encoded_tags = cleaned_tags
            .iter()
            .map(|tag| percent_encode_component(tag))
            .collect::<Vec<_>>()
            .join(",");
        url.push_str("&tags=");
        url.push_str(&encoded_tags);
    }
    let filtered_agents = filter_agents(agents.iter().map(String::as_str), VALID_PROMPT_AGENTS);
    if !filtered_agents.is_empty() {
        url.push_str("&agents=");
        url.push_str(&filtered_agents.join(","));
    }
    url
}

fn parse_mcp_import(values: &BTreeMap<String, String>) -> anyhow::Result<McpImportPayload> {
    let target_agents = parse_mcp_agents(values.get("agents").map(String::as_str))?;

    let raw_config_b64 = values
        .get("configB64")
        .map(|value| value.trim())
        .filter(|value| !value.is_empty());
    let raw_config = values
        .get("config")
        .map(|value| value.trim())
        .filter(|value| !value.is_empty());

    // 模式 A：configB64 或 config JSON
    if raw_config_b64.is_some() || raw_config.is_some() {
        let json_text = if let Some(b64) = raw_config_b64 {
            let bytes = decode_base64_payload(b64, MAX_MCP_CONFIG_BYTES, "MCP 配置")?;
            String::from_utf8(bytes).context("MCP 配置不是有效的 UTF-8 文本")?
        } else {
            let text = raw_config.unwrap_or_default();
            if text.len() > MAX_MCP_CONFIG_BYTES {
                bail!("MCP 配置超出 64 KiB 大小限制");
            }
            text.to_string()
        };

        let import = parse_mcp_servers_json(&json_text)?;
        let entry_count = import.entries.len();
        let override_id = values
            .get("id")
            .or_else(|| values.get("name"))
            .map(|value| value.trim())
            .filter(|value| !value.is_empty());

        let mut claimed_warnings = vec![false; import.warnings.len()];
        let mut items = Vec::with_capacity(entry_count);

        for entry in import.entries {
            let raw_id = if entry_count == 1 && entry.id == "mcp-server" {
                override_id.unwrap_or(&entry.id)
            } else {
                &entry.id
            };
            let id = validate_mcp_id(raw_id)?;
            let form = parse_mcp_toml_body(&entry.toml_body)?;
            if form.transport == McpTransport::Http {
                validate_http_url(&form.url)?;
            }

            let warnings = if entry_count == 1 {
                for claimed in &mut claimed_warnings {
                    *claimed = true;
                }
                import.warnings.clone()
            } else {
                let prefix = format!("{}：", entry.id);
                let mut matched = Vec::new();
                for (index, warning) in import.warnings.iter().enumerate() {
                    if warning.starts_with(&prefix) {
                        claimed_warnings[index] = true;
                        matched.push(warning.clone());
                    }
                }
                matched
            };

            items.push(mcp_item_from_form(id, entry.toml_body, &form, warnings));
        }

        // 将未归属到具体条目的告警（例如已跳过项）附加到首条，避免信息丢失。
        if let Some(first) = items.first_mut() {
            for (index, warning) in import.warnings.iter().enumerate() {
                if !claimed_warnings[index] {
                    first.warnings.push(warning.clone());
                }
            }
        }

        return Ok(McpImportPayload {
            items,
            target_agents,
        });
    }

    // 模式 B：结构化查询参数
    let raw_id = values
        .get("id")
        .or_else(|| values.get("name"))
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .context("MCP 导入链接缺少 id（或 name）参数")?;
    let id = validate_mcp_id(raw_id)?;

    let url_param = values
        .get("url")
        .map(|value| value.trim())
        .filter(|value| !value.is_empty());
    let command_param = values
        .get("command")
        .map(|value| value.trim())
        .filter(|value| !value.is_empty());

    if url_param.is_none() && command_param.is_none() {
        bail!("MCP 导入链接缺少 url 或 command 参数");
    }
    if url_param.is_some() && command_param.is_some() {
        bail!("MCP 导入链接不能同时指定 url 和 command");
    }

    let mut form = McpServerForm::default();
    if let Some(url) = url_param {
        validate_http_url(url)?;
        form.transport = McpTransport::Http;
        form.url = url.to_string();
        if let Some(raw_headers) = values
            .get("headers")
            .or_else(|| values.get("httpHeaders"))
            .map(|value| value.trim())
            .filter(|value| !value.is_empty())
        {
            form.http_headers = parse_json_kv_map(raw_headers, "headers")?;
        }
        if let Some(token) = values
            .get("bearerToken")
            .map(|value| value.trim())
            .filter(|value| !value.is_empty())
        {
            form.bearer_token = token.to_string();
        }
    } else if let Some(command) = command_param {
        form.transport = McpTransport::Stdio;
        form.command = command.to_string();
        if let Some(raw_args) = values
            .get("args")
            .map(|value| value.trim())
            .filter(|value| !value.is_empty())
        {
            form.args = parse_mcp_args(raw_args)?;
        }
        if let Some(raw_env) = values
            .get("env")
            .map(|value| value.trim())
            .filter(|value| !value.is_empty())
        {
            form.env = parse_json_kv_map(raw_env, "env")?;
        }
        if let Some(cwd) = values
            .get("cwd")
            .map(|value| value.trim())
            .filter(|value| !value.is_empty())
        {
            form.cwd = cwd.to_string();
        }
    }

    let toml_body = build_mcp_toml_body(&form)?;
    let item = mcp_item_from_form(id, toml_body, &form, Vec::new());

    Ok(McpImportPayload {
        items: vec![item],
        target_agents,
    })
}

fn mcp_item_from_form(
    id: String,
    toml_body: String,
    form: &McpServerForm,
    warnings: Vec<String>,
) -> McpImportItem {
    let transport = match form.transport {
        McpTransport::Stdio => "stdio".to_string(),
        McpTransport::Http => "http".to_string(),
    };
    let command = (!form.command.trim().is_empty()).then(|| form.command.clone());
    let url = (!form.url.trim().is_empty()).then(|| form.url.clone());
    let env_keys = form.env.iter().map(|kv| kv.key.clone()).collect();
    let header_keys = form.http_headers.iter().map(|kv| kv.key.clone()).collect();

    McpImportItem {
        id,
        toml_body,
        transport,
        command,
        args: form.args.clone(),
        url,
        env_keys,
        header_keys,
        warnings,
    }
}

fn parse_mcp_args(raw: &str) -> anyhow::Result<Vec<String>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    if trimmed.starts_with('[') {
        let parsed: Value = serde_json::from_str(trimmed).context("MCP args JSON 数组格式无效")?;
        let Value::Array(items) = parsed else {
            bail!("MCP args 必须是 JSON 字符串数组");
        };
        let mut args = Vec::with_capacity(items.len());
        for item in items {
            match item {
                Value::String(text) => args.push(text),
                Value::Number(number) => args.push(number.to_string()),
                Value::Bool(flag) => args.push(flag.to_string()),
                _ => bail!("MCP args 数组元素仅支持字符串、数字或布尔值"),
            }
        }
        return Ok(args);
    }

    if trimmed.contains(',') {
        Ok(trimmed
            .split(',')
            .map(str::trim)
            .filter(|item| !item.is_empty())
            .map(str::to_string)
            .collect())
    } else {
        Ok(trimmed.split_whitespace().map(str::to_string).collect())
    }
}

fn parse_json_kv_map(raw: &str, field_name: &str) -> anyhow::Result<Vec<McpKeyValue>> {
    let parsed: Value = serde_json::from_str(raw)
        .with_context(|| format!("MCP {field_name} 必须是合法的 JSON 对象"))?;
    let Value::Object(map) = parsed else {
        bail!("MCP {field_name} 必须是 JSON 对象");
    };
    let mut pairs = Vec::with_capacity(map.len());
    for (key, value) in map {
        let key = key.trim().to_string();
        if key.is_empty() {
            continue;
        }
        let string_value = match value {
            Value::String(text) => text,
            Value::Number(number) => number.to_string(),
            Value::Bool(flag) => flag.to_string(),
            _ => bail!("MCP {field_name} 中键 {key} 的值仅支持字符串、数字或布尔值"),
        };
        pairs.push(McpKeyValue {
            key,
            value: string_value,
        });
    }
    Ok(pairs)
}

fn parse_skill_import(values: &BTreeMap<String, String>) -> anyhow::Result<SkillImportPayload> {
    let raw_repo = values
        .get("repo")
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .context("Skill 导入链接缺少 repo 参数")?;
    let (owner, name) = parse_and_validate_repo(raw_repo)?;
    let repo = format!("{owner}/{name}");

    let branch = match values
        .get("branch")
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
    {
        Some(branch) => {
            validate_branch_name(branch)?;
            branch.to_string()
        }
        None => default_skill_branch(),
    };

    let subdir = match values
        .get("subdir")
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
    {
        Some(raw_subdir) => Some(normalize_and_validate_subdir(raw_subdir)?),
        None => None,
    };

    let skill_id = match values
        .get("id")
        .or_else(|| values.get("skill"))
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
    {
        Some(raw_id) => {
            validate_safe_slug(raw_id, "Skill ID")?;
            Some(raw_id.to_string())
        }
        None => None,
    };

    Ok(SkillImportPayload {
        repo,
        owner,
        name,
        branch,
        subdir,
        skill_id,
    })
}

fn parse_prompt_import(values: &BTreeMap<String, String>) -> anyhow::Result<PromptImportPayload> {
    let name = values
        .get("name")
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .context("Prompt 导入链接缺少 name 参数")?;
    if name.chars().count() > MAX_PROMPT_NAME_CHARS {
        bail!("Prompt 名称不能超过 {MAX_PROMPT_NAME_CHARS} 个字符");
    }
    if name.chars().any(|ch| ch.is_control()) {
        bail!("Prompt 名称不能包含控制字符");
    }

    let raw_content_b64 = values
        .get("contentB64")
        .map(|value| value.trim())
        .filter(|value| !value.is_empty());
    let raw_content = values.get("content").map(String::as_str);

    let content = if let Some(b64) = raw_content_b64 {
        let bytes = decode_base64_payload(b64, MAX_PROMPT_CONTENT_BYTES, "Prompt 正文")?;
        String::from_utf8(bytes).context("Prompt 正文不是有效的 UTF-8 文本")?
    } else if let Some(text) = raw_content {
        if text.len() > MAX_PROMPT_CONTENT_BYTES {
            bail!("Prompt 正文超出 128 KiB 大小限制");
        }
        text.to_string()
    } else {
        bail!("Prompt 导入链接缺少 content 或 contentB64 参数");
    };

    if content.trim().is_empty() {
        bail!("Prompt 正文不能为空");
    }

    let description = values
        .get("description")
        .map(|value| value.trim().to_string())
        .unwrap_or_default();

    let tags = values
        .get("tags")
        .map(|raw| normalize_tags(raw.split(',')))
        .unwrap_or_default();

    let target_agents = values
        .get("agents")
        .map(|raw| filter_agents(raw.split(','), VALID_PROMPT_AGENTS))
        .unwrap_or_default();

    Ok(PromptImportPayload {
        name: name.to_string(),
        description,
        content,
        tags,
        target_agents,
    })
}

fn validate_http_url(value: &str) -> anyhow::Result<()> {
    let trimmed = value.trim();
    let parsed = reqwest::Url::parse(trimmed)
        .map_err(|_| anyhow::anyhow!("MCP URL 不是有效的网址：{trimmed}"))?;
    match parsed.scheme() {
        "http" | "https" => {}
        other => bail!("MCP URL 只支持 http:// 或 https:// 地址，不支持 {other}://"),
    }
    if parsed.host_str().is_none_or(str::is_empty) {
        bail!("MCP URL 缺少主机名");
    }
    Ok(())
}

fn validate_mcp_id(raw: &str) -> anyhow::Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("MCP 服务器 ID 不能为空");
    }
    if trimmed.len() > MAX_MCP_ID_LEN {
        bail!("MCP 服务器 ID 过长（最多 {MAX_MCP_ID_LEN} 字节）");
    }
    if trimmed.chars().any(|ch| ch.is_control()) {
        bail!("MCP 服务器 ID 不能包含控制字符");
    }
    Ok(trimmed.to_string())
}

fn parse_and_validate_repo(raw: &str) -> anyhow::Result<(String, String)> {
    let stripped = raw
        .strip_prefix("https://github.com/")
        .or_else(|| raw.strip_prefix("http://github.com/"))
        .unwrap_or(raw);
    let stripped = stripped.strip_suffix(".git").unwrap_or(stripped);
    let parts: Vec<&str> = stripped.split('/').collect();
    if parts.len() != 2 {
        bail!("Skill 仓库格式必须为 owner/name：{raw}");
    }
    validate_safe_slug(parts[0], "Skill 仓库 owner")?;
    validate_safe_slug(parts[1], "Skill 仓库名称")?;
    Ok((parts[0].to_string(), parts[1].to_string()))
}

fn validate_safe_slug(value: &str, label: &str) -> anyhow::Result<()> {
    if value.is_empty()
        || value.len() > MAX_SLUG_LEN
        || value.starts_with('.')
        || value.contains("..")
        || !value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
    {
        bail!("{label} 无效：{value}");
    }
    Ok(())
}

fn validate_branch_name(branch: &str) -> anyhow::Result<()> {
    if branch.is_empty()
        || branch.len() > MAX_BRANCH_LEN
        || branch.starts_with('.')
        || branch.starts_with('-')
        || branch.starts_with('/')
        || branch.ends_with('/')
        || branch.ends_with('.')
        || branch.contains("..")
        || branch.contains("//")
        || !branch
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.' | '/'))
    {
        bail!("Skill 分支名无效：{branch}");
    }
    Ok(())
}

fn normalize_and_validate_subdir(raw: &str) -> anyhow::Result<String> {
    let trimmed = raw.trim();
    if trimmed.starts_with('/') || trimmed.starts_with('\\') || trimmed.contains('\\') {
        bail!("Skill 子目录必须是安全的相对路径：{raw}");
    }
    if trimmed.contains(':') || trimmed.contains('\0') {
        bail!("Skill 子目录包含非法字符：{raw}");
    }
    let without_trailing = trimmed.trim_end_matches('/');
    if without_trailing.is_empty() {
        bail!("Skill 子目录不能为空：{raw}");
    }
    let mut normalized = Vec::new();
    for segment in without_trailing.split('/') {
        if segment.is_empty()
            || segment == "."
            || segment == ".."
            || segment.contains("..")
            || segment.len() > MAX_SLUG_LEN
            || !segment
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
        {
            bail!("Skill 子目录包含不安全的路径段：{raw}");
        }
        normalized.push(segment);
    }
    Ok(normalized.join("/"))
}

fn decode_base64_payload(raw: &str, max_bytes: usize, label: &str) -> anyhow::Result<Vec<u8>> {
    let cleaned: String = raw
        .trim()
        .chars()
        .filter(|ch| !matches!(ch, '\r' | '\n'))
        .collect();
    if cleaned.is_empty() {
        bail!("{label} Base64 内容为空");
    }
    // 提前限制编码后长度，防止超大链接导致无界内存分配。
    let max_encoded_len = (max_bytes / 3 + 2) * 4 + 16;
    if cleaned.len() > max_encoded_len {
        bail!("{label} 超出大小限制（最大 {} KiB）", max_bytes / 1024);
    }

    let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(&cleaned)
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(&cleaned))
        .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(&cleaned))
        .or_else(|_| base64::engine::general_purpose::STANDARD.decode(&cleaned))
        .or_else(|err| {
            if cleaned.contains(' ') {
                // URL 查询串中未转义的 `+` 会被按表单规则解成空格，还原后再尝试标准 Base64。
                let plus_restored = cleaned.replace(' ', "+");
                base64::engine::general_purpose::STANDARD_NO_PAD
                    .decode(&plus_restored)
                    .or_else(|_| base64::engine::general_purpose::STANDARD.decode(&plus_restored))
            } else {
                Err(err)
            }
        })
        .with_context(|| format!("{label} Base64 解码失败"))?;

    if decoded.len() > max_bytes {
        bail!("{label} 超出大小限制（最大 {} KiB）", max_bytes / 1024);
    }
    Ok(decoded)
}

fn parse_mcp_agents(raw: Option<&str>) -> anyhow::Result<Vec<String>> {
    let Some(value) = raw else { return Ok(default_mcp_target_agents()) };
    let filtered = filter_agents(value.split(','), VALID_MCP_AGENTS);
    if filtered.is_empty() {
        bail!("链接中没有受支持的 MCP Agent，请重新选择目标");
    }
    Ok(filtered)
}

fn filter_agents<'a>(iter: impl IntoIterator<Item = &'a str>, allowed: &[&str]) -> Vec<String> {
    let mut result = Vec::new();
    for item in iter {
        let normalized = item.trim().to_ascii_lowercase();
        if allowed.contains(&normalized.as_str()) && !result.contains(&normalized) {
            result.push(normalized);
        }
    }
    result
}

fn normalize_tags<'a>(iter: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut result = Vec::new();
    for item in iter {
        let trimmed = item.trim();
        if !trimmed.is_empty() && !result.iter().any(|existing| existing == trimmed) {
            result.push(trimmed.to_string());
        }
    }
    result
}

fn pending_fingerprint(contents: &[u8]) -> String {
    format!("{:x}", Sha256::digest(contents))
}

fn clear_pending_resource_import_at(path: &Path) -> anyhow::Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error)
            .with_context(|| format!("清理待确认资源导入失败：{}", path.to_string_lossy())),
    }
}

fn clear_pending_resource_import_if_unchanged_at(
    path: &Path,
    fingerprint: &str,
) -> anyhow::Result<()> {
    let current = match std::fs::read(path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(error).with_context(|| {
                format!("读取待确认资源导入失败：{}", path.to_string_lossy())
            });
        }
    };
    if pending_fingerprint(&current) == fingerprint {
        clear_pending_resource_import_at(path)?;
    }
    Ok(())
}

fn percent_encode_component(value: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut output = String::with_capacity(value.len());
    for &byte in value.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            output.push(byte as char);
        } else {
            output.push('%');
            output.push(HEX[(byte >> 4) as usize] as char);
            output.push(HEX[(byte & 0x0F) as usize] as char);
        }
    }
    output
}

fn percent_encode_path_segments(value: &str) -> String {
    value
        .split('/')
        .filter(|segment| !segment.is_empty())
        .map(percent_encode_component)
        .collect::<Vec<_>>()
        .join("/")
}
