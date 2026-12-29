//! DeepSeek 能力工具：把 DeepSeek 的独立能力 API（联网搜索 Search、网页读取 Fetch）
//! 做成本机 stdio MCP 服务，交给 Codex、Claude Code 等支持 MCP 的客户端直接调用（issue #3118）。
//!
//! - Key 与要开放的能力由管理器保存在状态目录的 `deepseek-tools.json`（0600），
//!   MCP 条目里只有启动命令和 `--state-dir`，Key 不进客户端配置、不进对话、不进日志。
//! - MCP 进程每次调用都重读这份文件，管理器里改了 Key 立刻生效；能力开关影响工具列表，
//!   客户端新会话才会重新拉取。
//! - 按 Agent 启停走「MCP 与 Skills」页的通用写入路径，这里只提供条目内容和服务本身。
//!
//! 接口见 <https://api-docs.deepseek.com/zh-cn/guides/search/>：
//! `POST /v1/tools/search`、`POST /v1/tools/fetch`，Bearer 鉴权，按成功次数计费。

use std::ffi::OsString;
use std::io::{BufRead, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::mcp_config::{McpServerForm, McpTransport, build_mcp_toml_body, parse_mcp_toml_body};

/// 「MCP 与 Skills」里这条服务的 id（`[mcp_servers.deepseek_tools]`）。
pub const SERVER_ID: &str = "deepseek_tools";
/// 启动参数首项：主程序见到它就进入本 MCP 服务。
pub const MCP_FLAG: &str = "--codex-plus-deepseek-mcp";
pub const DEFAULT_BASE_URL: &str = "https://api.deepseek.com";
pub const SEARCH_TOOL: &str = "deepseek_search";
pub const FETCH_TOOL: &str = "deepseek_fetch";

const CONFIG_FILE: &str = "deepseek-tools.json";
pub(crate) const MAX_REQUEST_BYTES: usize = 1024 * 1024;
/// Codex 调 MCP 工具默认 60 秒超时；这里先一步放弃，模型能拿到明确的错误而不是超时。
const REQUEST_TIMEOUT: Duration = Duration::from_secs(50);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// 接口限制：query / ori_question 1–128 字，count 1–50，url 1–8192 字。
const QUERY_MAX_CHARS: usize = 128;
const COUNT_MAX: u64 = 50;
const DEFAULT_COUNT: u64 = 10;
const URL_MAX_CHARS: usize = 8192;
/// 读网页时单次返回的正文上限，超出部分用 start_index 续读。
const DEFAULT_MAX_LENGTH: usize = 20_000;
const MAX_LENGTH_LIMIT: usize = 100_000;

/// Codex 把 MCP 工具折叠成延迟加载的命名空间，只给模型看说明开头一小段，
/// 所以什么时候用、怎么加载必须写在最前面。
const INSTRUCTIONS: &str = "DeepSeek 联网搜索（deepseek_search）与网页读取（deepseek_fetch），由 Codex++ 提供。需要最新信息、查中文资料、找出处，或读取某个网址的正文时使用；可以和客户端自带的搜索并存，用户指定用 DeepSeek 时用这里。工具没出现时先用 tool_search 搜 deepseek 加载。每次成功调用按次计费，先搜索、再只读需要的链接。";

// ---------------------------------------------------------------------------
// 设置：Key 与开放的能力
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeepseekToolsConfig {
    #[serde(default)]
    pub api_key: String,
    /// 开放联网搜索。
    #[serde(default = "default_true")]
    pub search: bool,
    /// 开放网页读取。
    #[serde(default = "default_true")]
    pub fetch: bool,
}

fn default_true() -> bool {
    true
}

impl Default for DeepseekToolsConfig {
    fn default() -> Self {
        Self { api_key: String::new(), search: true, fetch: true }
    }
}

/// 给管理器界面看的设置：不含 Key 本身，只有末四位。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeepseekToolsView {
    pub configured: bool,
    pub key_hint: String,
    pub search: bool,
    pub fetch: bool,
}

impl DeepseekToolsConfig {
    pub fn view(&self) -> DeepseekToolsView {
        let key = self.api_key.trim();
        DeepseekToolsView {
            configured: !key.is_empty(),
            key_hint: key_hint(key),
            search: self.search,
            fetch: self.fetch,
        }
    }
}

fn key_hint(key: &str) -> String {
    let chars: Vec<char> = key.chars().collect();
    if chars.is_empty() {
        return String::new();
    }
    if chars.len() <= 8 {
        return "••••".to_string();
    }
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("••••{tail}")
}

pub fn config_path(state_dir: &Path) -> PathBuf {
    state_dir.join(CONFIG_FILE)
}

/// 读设置；文件不存在时是默认值（未设置 Key、两项能力都开放）。
pub fn load_config(state_dir: &Path) -> anyhow::Result<DeepseekToolsConfig> {
    let path = config_path(state_dir);
    match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .with_context(|| format!("DeepSeek 工具设置文件损坏：{}", path.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(DeepseekToolsConfig::default()),
        Err(error) => Err(error).with_context(|| format!("无法读取 {}", path.display())),
    }
}

pub fn save_config(state_dir: &Path, config: &DeepseekToolsConfig) -> anyhow::Result<()> {
    let mut config = config.clone();
    config.api_key = config.api_key.trim().to_string();
    if config.api_key.chars().any(char::is_control) {
        bail!("Key 里不能有换行或控制字符");
    }
    let bytes = serde_json::to_vec_pretty(&config)?;
    crate::settings::atomic_write_with(&config_path(state_dir), |file| {
        make_private(file)?;
        file.write_all(&bytes)
    })
    .context("无法保存 DeepSeek 工具设置")
}

/// 管理器的保存操作：`api_key` 为 `None` 表示 Key 不变，`Some("")` 表示清除。
pub fn update_config(
    state_dir: &Path,
    api_key: Option<&str>,
    search: Option<bool>,
    fetch: Option<bool>,
) -> anyhow::Result<DeepseekToolsConfig> {
    let mut config = load_config(state_dir)?;
    if let Some(key) = api_key {
        config.api_key = key.trim().to_string();
    }
    if let Some(search) = search {
        config.search = search;
    }
    if let Some(fetch) = fetch {
        config.fetch = fetch;
    }
    save_config(state_dir, &config)?;
    Ok(config)
}

fn make_private(file: &std::fs::File) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    #[cfg(not(unix))]
    let _ = file;
    Ok(())
}

// ---------------------------------------------------------------------------
// MCP 条目
// ---------------------------------------------------------------------------

/// 写进各 Agent 配置的条目：只有启动命令与状态目录，没有 Key。
pub fn mcp_server_form(executable: &Path, state_dir: &Path) -> McpServerForm {
    McpServerForm {
        transport: McpTransport::Stdio,
        command: executable.to_string_lossy().into_owned(),
        args: vec![
            MCP_FLAG.to_string(),
            "--state-dir".to_string(),
            state_dir.to_string_lossy().into_owned(),
        ],
        env: Vec::new(),
        cwd: String::new(),
        url: String::new(),
        http_headers: Vec::new(),
        bearer_token: String::new(),
        startup_timeout_sec: String::new(),
        enabled: true,
        extra_toml: String::new(),
    }
}

/// `[mcp_servers.deepseek_tools]` 的表体（Codex 规范，Claude / Grok 的格式由 agent_mcp 换算）。
pub fn mcp_toml_body(executable: &Path, state_dir: &Path) -> anyhow::Result<String> {
    build_mcp_toml_body(&mcp_server_form(executable, state_dir))
}

/// 某个 Agent 里已有的条目是否指向当前程序与状态目录；应用挪了位置或换了状态目录时为 false。
pub fn entry_is_current(body: &str, executable: &Path, state_dir: &Path) -> bool {
    let Ok(form) = parse_mcp_toml_body(body) else {
        return false;
    };
    let expected = mcp_server_form(executable, state_dir);
    form.transport == McpTransport::Stdio && form.command == expected.command && form.args == expected.args
}

// ---------------------------------------------------------------------------
// DeepSeek 接口
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SearchRequest {
    pub query: String,
    pub count: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ori_question: Option<String>,
    pub need_content: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct SearchResponse {
    #[serde(default)]
    pub results: Vec<SearchResult>,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct SearchResult {
    #[serde(default)]
    pub rerank_score: Option<f64>,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub snippet: String,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub content: String,
    #[serde(default)]
    pub site_name: Option<String>,
    #[serde(default)]
    pub date: Option<String>,
    #[serde(default)]
    pub authority: Option<i64>,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct FetchResponse {
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub content: String,
}

/// 接口返回的非 200：状态码加接口给的说明（不含 Key）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiError {
    pub status: u16,
    pub message: String,
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let hint = match self.status {
            400 | 422 => "请求参数不被接受，调整参数后再试",
            401 | 403 => "DeepSeek Key 无效或没有权限，请在 Codex++「MCP 与 Skills」里更新 Key",
            402 => "DeepSeek 账户余额不足，充值后再试",
            404 => "目标网页不存在或无法读取",
            408 | 504 => "请求超时，稍后再试",
            429 => "请求太频繁，稍等再试",
            500..=599 => "DeepSeek 服务暂时不可用，稍后再试",
            _ => "请求失败",
        };
        if self.message.is_empty() {
            write!(f, "DeepSeek 返回 {}：{hint}", self.status)
        } else {
            write!(f, "DeepSeek 返回 {}：{hint}（{}）", self.status, self.message)
        }
    }
}

impl std::error::Error for ApiError {}

pub struct DeepseekClient {
    http: reqwest::Client,
    base_url: String,
    api_key: String,
}

const RESPONSE_BODY_LIMIT: usize = 16 * 1024 * 1024;

impl DeepseekClient {
    pub fn new(http: reqwest::Client, base_url: &str, api_key: &str) -> Self {
        Self {
            http,
            base_url: base_url.trim_end_matches('/').to_string(),
            api_key: api_key.trim().to_string(),
        }
    }

    pub async fn search(&self, request: &SearchRequest) -> anyhow::Result<SearchResponse> {
        self.post("/v1/tools/search", &serde_json::to_value(request)?).await
    }

    pub async fn fetch(&self, url: &str) -> anyhow::Result<FetchResponse> {
        self.post("/v1/tools/fetch", &json!({ "url": url })).await
    }

    async fn post<T: for<'de> Deserialize<'de>>(&self, path: &str, body: &Value) -> anyhow::Result<T> {
        let response = self
            .http
            .post(format!("{}{path}", self.base_url))
            .bearer_auth(&self.api_key)
            .json(body)
            .send()
            .await
            .map_err(|error| anyhow::anyhow!("无法连接 DeepSeek：{}", self.scrub(&error.without_url().to_string())))?;
        let status = response.status().as_u16();
        let bytes = crate::http_client::read_response_bytes_limited(response, RESPONSE_BODY_LIMIT)
            .await
            .context("读取 DeepSeek 响应失败")?;
        // OCR 等接口在已返回 200 后仍可能把错误放进 body；Search / Fetch 一并检查。
        let value: Option<Value> = serde_json::from_slice(&bytes).ok();
        let error_message = value.as_ref().and_then(|value| value.get("error")).and_then(|error| {
            match error {
                Value::Null | Value::Bool(false) => return None,
                Value::String(text) if text.trim().is_empty() => return None,
                Value::Array(items) if items.is_empty() => return None,
                Value::Object(fields) if fields.is_empty() => return None,
                _ => {}
            }
            let message = [error.get("message"), error.get("code"), Some(error)]
                .into_iter()
                .flatten()
                .find_map(|value| match value {
                    Value::String(text) if !text.trim().is_empty() => Some(self.scrub(text.trim())),
                    Value::Number(code) => Some(self.scrub(&code.to_string())),
                    _ => None,
                });
            Some(message.unwrap_or_default())
        });
        if status != 200 || error_message.is_some() {
            return Err(ApiError {
                status: if status == 200 { 500 } else { status },
                message: error_message.unwrap_or_default(),
            }
            .into());
        }
        let value = value.context("DeepSeek 返回的不是 JSON")?;
        serde_json::from_value(value).context("DeepSeek 返回的格式不符合预期")
    }

    /// 防御性处理：任何要给模型看的文字里都不能出现 Key。
    fn scrub(&self, text: &str) -> String {
        if self.api_key.len() >= 4 {
            text.replace(&self.api_key, "[已隐藏]")
        } else {
            text.to_string()
        }
    }
}

// ---------------------------------------------------------------------------
// 工具参数与结果
// ---------------------------------------------------------------------------

pub fn tool_definitions(config: &DeepseekToolsConfig) -> Vec<Value> {
    let mut tools = Vec::new();
    if config.search {
        tools.push(json!({
            "name": SEARCH_TOOL,
            "title": "DeepSeek 联网搜索",
            "description": "用 DeepSeek 搜索引擎查网页，中文内容覆盖好。适合：需要训练截止后的新信息、查中文资料与国内站点、找可引用的出处链接。返回每条结果的标题、链接、站点、日期、权威度和一段 600–800 字的摘要；需要全文时把感兴趣的链接交给 deepseek_fetch。query 支持 site:、-site:、\"精确短语\"、-排除词、lang:zh、after:2025、before:2026 等语法。和客户端自带的搜索可以并存，用户指定用 DeepSeek 时用这个。每次成功搜索按次计费。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "搜索词，1–128 字。用关键词而不是整句提问，可带搜索语法。" },
                    "count": { "type": "integer", "minimum": 1, "maximum": COUNT_MAX, "default": DEFAULT_COUNT, "description": "返回条数，默认 10。" },
                    "ori_question": { "type": "string", "description": "可选：用户的原始问题（超过 128 字会截断），帮助对结果排序。" },
                    "need_content": { "type": "boolean", "default": false, "description": "是否同时返回每条结果的正文。正文很长，一般先只看摘要，需要时再用 deepseek_fetch 读单个链接。" }
                },
                "required": ["query"],
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": true, "openWorldHint": true }
        }));
    }
    if config.fetch {
        tools.push(json!({
            "name": FETCH_TOOL,
            "title": "DeepSeek 网页读取",
            "description": "用 DeepSeek 读取一个网址，返回页面标题和 Markdown 正文（已去掉导航、广告等噪音）。适合：读搜索结果里的文章、文档、新闻原文，或用户给的链接。只支持公开的 http/https 网址；内容过长时分段返回，按提示用 start_index 续读（每次调用都会重新抓取并计费一次）。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "url": { "type": "string", "description": "要读取的 http/https 网址。" },
                    "max_length": { "type": "integer", "minimum": 1000, "maximum": MAX_LENGTH_LIMIT, "default": DEFAULT_MAX_LENGTH, "description": "本次最多返回的正文字数，默认 20000。" },
                    "start_index": { "type": "integer", "minimum": 0, "default": 0, "description": "从正文的第几个字开始返回，用于续读被截断的内容。" }
                },
                "required": ["url"],
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": true, "openWorldHint": true }
        }));
    }
    tools
}

pub fn parse_search_args(arguments: &Value) -> anyhow::Result<SearchRequest> {
    let query = arguments
        .get("query")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default();
    if query.is_empty() {
        bail!("query 不能为空");
    }
    let length = query.chars().count();
    if length > QUERY_MAX_CHARS {
        bail!("query 有 {length} 字，超过 {QUERY_MAX_CHARS} 字上限，请改用更短的关键词");
    }
    let count = match arguments.get("count") {
        None | Some(Value::Null) => DEFAULT_COUNT,
        Some(value) => value
            .as_u64()
            .filter(|count| (1..=COUNT_MAX).contains(count))
            .with_context(|| format!("count 必须是 1–{COUNT_MAX} 的整数"))?,
    };
    let ori_question = arguments
        .get("ori_question")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(|text| text.chars().take(QUERY_MAX_CHARS).collect::<String>());
    let need_content = match arguments.get("need_content") {
        None | Some(Value::Null) => false,
        Some(value) => value.as_bool().context("need_content 必须是 true 或 false")?,
    };
    Ok(SearchRequest { query: query.to_string(), count, ori_question, need_content })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchArgs {
    pub url: String,
    pub max_length: usize,
    pub start_index: usize,
}

pub fn parse_fetch_args(arguments: &Value) -> anyhow::Result<FetchArgs> {
    let url = arguments
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default();
    if url.is_empty() {
        bail!("url 不能为空");
    }
    if url.chars().count() > URL_MAX_CHARS {
        bail!("url 超过 {URL_MAX_CHARS} 字上限");
    }
    let parsed = reqwest::Url::parse(url).context("url 不是有效的网址")?;
    if !matches!(parsed.scheme(), "http" | "https") {
        bail!("只支持 http / https 网址");
    }
    if parsed.host_str().is_none_or(str::is_empty) {
        bail!("url 缺少主机名");
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        bail!("url 里不能带用户名或密码");
    }
    let max_length = match arguments.get("max_length") {
        None | Some(Value::Null) => DEFAULT_MAX_LENGTH,
        Some(value) => value
            .as_u64()
            .map(|value| value as usize)
            .filter(|value| (1000..=MAX_LENGTH_LIMIT).contains(value))
            .with_context(|| format!("max_length 必须是 1000–{MAX_LENGTH_LIMIT} 的整数"))?,
    };
    let start_index = match arguments.get("start_index") {
        None | Some(Value::Null) => 0,
        Some(value) => value.as_u64().context("start_index 必须是非负整数")? as usize,
    };
    Ok(FetchArgs { url: url.to_string(), max_length, start_index })
}

/// 搜索结果排成给模型读的文本。
pub fn format_search(request: &SearchRequest, response: &SearchResponse) -> String {
    if response.results.is_empty() {
        return format!("「{}」没有搜到结果。可以换关键词、去掉过严的 site: / 时间限制再试。", request.query);
    }
    let mut text = format!("DeepSeek 搜索「{}」，共 {} 条结果：\n", request.query, response.results.len());
    for (index, item) in response.results.iter().enumerate() {
        let title = if item.title.trim().is_empty() { "（无标题）" } else { item.title.trim() };
        text.push_str(&format!("\n{}. {title}\n   {}\n", index + 1, item.url.trim()));
        let mut meta = Vec::new();
        if let Some(site) = item.site_name.as_deref().map(str::trim).filter(|site| !site.is_empty()) {
            meta.push(site.to_string());
        }
        if let Some(date) = item.date.as_deref().map(str::trim).filter(|date| !date.is_empty()) {
            meta.push(date.split('T').next().unwrap_or(date).to_string());
        }
        if let Some(authority) = item.authority.filter(|authority| *authority >= 0) {
            meta.push(format!("权威度 {authority}/4"));
        }
        if let Some(score) = item.rerank_score {
            meta.push(format!("相关度 {score:.1}/3"));
        }
        if !meta.is_empty() {
            text.push_str(&format!("   {}\n", meta.join(" · ")));
        }
        let summary = if item.summary.trim().is_empty() { item.snippet.trim() } else { item.summary.trim() };
        if !summary.is_empty() {
            text.push_str(&format!("   {}\n", summary.replace('\n', "\n   ")));
        }
        if request.need_content && !item.content.trim().is_empty() {
            text.push_str(&format!("   正文：\n{}\n", item.content.trim()));
        }
    }
    text
}

/// 网页正文按字（Unicode 标量）分段，超出部分提示用 start_index 续读。
pub fn format_fetch(args: &FetchArgs, response: &FetchResponse) -> String {
    let content = response.content.trim();
    let total = content.chars().count();
    let title = response.title.trim();
    let mut text = String::new();
    if !title.is_empty() {
        text.push_str(&format!("# {title}\n"));
    }
    text.push_str(&format!("来源：{}\n\n", args.url));
    if total == 0 {
        text.push_str("（页面没有可读取的正文）");
        return text;
    }
    if args.start_index >= total {
        text.push_str(&format!("（start_index {} 超出正文长度 {total}，没有更多内容）", args.start_index));
        return text;
    }
    let end = (args.start_index + args.max_length).min(total);
    let part: String = content.chars().skip(args.start_index).take(end - args.start_index).collect();
    text.push_str(&part);
    if end < total {
        text.push_str(&format!(
            "\n\n[正文共 {total} 字，这里是第 {}–{end} 字。需要后面的内容时用 start_index={end} 再调用 {FETCH_TOOL}。]",
            args.start_index
        ));
    }
    text
}

// ---------------------------------------------------------------------------
// MCP 服务
// ---------------------------------------------------------------------------

pub struct DeepseekToolsServer {
    state_dir: PathBuf,
    base_url: String,
    http: reqwest::Client,
}

impl DeepseekToolsServer {
    pub fn new(state_dir: PathBuf) -> anyhow::Result<Self> {
        let http = crate::http_client::proxied_client_for_url_with_timeouts(
            concat!("CodexPlusPlus/", env!("CARGO_PKG_VERSION"), " deepseek-tools"),
            DEFAULT_BASE_URL,
            CONNECT_TIMEOUT,
            REQUEST_TIMEOUT,
        )?;
        Ok(Self::with_client(state_dir, DEFAULT_BASE_URL, http))
    }

    /// 指定接口地址与 HTTP client，供测试接本地模拟服务。
    pub fn with_client(state_dir: PathBuf, base_url: &str, http: reqwest::Client) -> Self {
        Self { state_dir, base_url: base_url.to_string(), http }
    }

    fn config(&self) -> DeepseekToolsConfig {
        // 设置读不出来时按「什么都没开放」处理，工具调用会给出明确提示。
        load_config(&self.state_dir).unwrap_or(DeepseekToolsConfig {
            api_key: String::new(),
            search: false,
            fetch: false,
        })
    }

    pub async fn handle_request(&self, request: Value) -> Option<Value> {
        let Some(object) = request.as_object() else {
            return Some(rpc_error(Value::Null, -32600, "请求必须是 JSON-RPC 对象"));
        };
        // 通知没有响应。
        let id = object.get("id").cloned()?;
        if object.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
            return Some(rpc_error(Value::Null, -32600, "JSON-RPC 请求格式无效"));
        }
        let Some(method) = object.get("method").and_then(Value::as_str) else {
            return Some(rpc_error(id, -32600, "缺少请求方法"));
        };
        let params = object.get("params").cloned().unwrap_or_else(|| json!({}));
        let result = match method {
            "initialize" => {
                let requested = params
                    .get("protocolVersion")
                    .and_then(Value::as_str)
                    .unwrap_or("2024-11-05");
                let version = if matches!(requested, "2024-11-05" | "2025-03-26" | "2025-06-18") {
                    requested
                } else {
                    "2025-06-18"
                };
                json!({
                    "protocolVersion": version,
                    "capabilities": { "tools": { "listChanged": false } },
                    "serverInfo": { "name": "codex-plus-deepseek-tools", "version": env!("CARGO_PKG_VERSION") },
                    "instructions": INSTRUCTIONS,
                })
            }
            "ping" => json!({}),
            "tools/list" => json!({ "tools": tool_definitions(&self.config()) }),
            "tools/call" => {
                let Some(name) = params.get("name").and_then(Value::as_str) else {
                    return Some(rpc_error(id, -32602, "tools/call 缺少工具名"));
                };
                let arguments = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
                match self.call_tool(name, &arguments).await {
                    Ok(text) => json!({ "content": [{ "type": "text", "text": text }], "isError": false }),
                    Err(error) => json!({ "content": [{ "type": "text", "text": format!("{error:#}") }], "isError": true }),
                }
            }
            "resources/list" => json!({ "resources": [] }),
            "resources/templates/list" => json!({ "resourceTemplates": [] }),
            "prompts/list" => json!({ "prompts": [] }),
            _ => return Some(rpc_error(id, -32601, "未实现的 MCP 方法")),
        };
        Some(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
    }

    pub async fn call_tool(&self, name: &str, arguments: &Value) -> anyhow::Result<String> {
        let config = self.config();
        let enabled = match name {
            SEARCH_TOOL => config.search,
            FETCH_TOOL => config.fetch,
            _ => bail!("没有这个工具：{name}"),
        };
        if !enabled {
            bail!("{name} 已在 Codex++ 里关闭，请改用其他工具");
        }
        // 先校验参数，参数错了不必去查 Key。
        enum Call {
            Search(SearchRequest),
            Fetch(FetchArgs),
        }
        let call = if name == SEARCH_TOOL {
            Call::Search(parse_search_args(arguments)?)
        } else {
            Call::Fetch(parse_fetch_args(arguments)?)
        };
        if config.api_key.trim().is_empty() {
            bail!("还没有设置 DeepSeek Key：请用户在 Codex++「MCP 与 Skills」的 DeepSeek 工具里填写 Key");
        }
        let client = DeepseekClient::new(self.http.clone(), &self.base_url, &config.api_key);
        match call {
            Call::Search(request) => {
                let response = client.search(&request).await?;
                Ok(format_search(&request, &response))
            }
            Call::Fetch(args) => {
                let response = client.fetch(&args.url).await?;
                Ok(format_fetch(&args, &response))
            }
        }
    }
}

pub(crate) fn rpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

/// stdio 循环：每行一个 JSON-RPC 请求。工具调用并行处理，慢的网页读取不挡后面的请求。
pub async fn serve(server: DeepseekToolsServer) -> anyhow::Result<()> {
    let server = Arc::new(server);
    let (sender, mut receiver) = tokio::sync::mpsc::channel::<Option<Vec<u8>>>(16);
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        let mut reader = stdin.lock();
        loop {
            match read_bounded_line(&mut reader) {
                Ok(Some(line)) => {
                    if sender.blocking_send(line).is_err() {
                        break;
                    }
                }
                Ok(None) | Err(_) => break,
            }
        }
    });
    let mut tasks = tokio::task::JoinSet::new();
    while let Some(line) = receiver.recv().await {
        let server = server.clone();
        tasks.spawn(async move {
            let response = match line {
                None => Some(rpc_error(Value::Null, -32600, "请求行超过 1 MiB 上限")),
                Some(line) if line.iter().all(u8::is_ascii_whitespace) => None,
                Some(line) => match serde_json::from_slice::<Value>(&line) {
                    Ok(request) => server.handle_request(request).await,
                    Err(_) => Some(rpc_error(Value::Null, -32700, "JSON 解析失败")),
                },
            };
            if let Some(response) = response {
                write_message(&response);
            }
        });
        // 回收已完成的任务，避免 JoinSet 无限增长。
        while tasks.try_join_next().is_some() {}
    }
    // stdin 关闭后把在途的调用做完再退出。
    while tasks.join_next().await.is_some() {}
    Ok(())
}

pub(crate) fn write_message(message: &Value) {
    let Ok(mut line) = serde_json::to_vec(message) else {
        return;
    };
    line.push(b'\n');
    let stdout = std::io::stdout();
    let mut output = stdout.lock();
    let _ = output.write_all(&line);
    let _ = output.flush();
}

pub(crate) fn read_bounded_line(reader: &mut impl BufRead) -> std::io::Result<Option<Option<Vec<u8>>>> {
    let mut line = Vec::new();
    let read = reader
        .by_ref()
        .take(MAX_REQUEST_BYTES as u64 + 1)
        .read_until(b'\n', &mut line)?;
    if read == 0 {
        return Ok(None);
    }
    if line.len() > MAX_REQUEST_BYTES && line.last() != Some(&b'\n') {
        let mut rest = Vec::new();
        reader.read_until(b'\n', &mut rest)?;
        return Ok(Some(None));
    }
    Ok(Some(Some(line)))
}

/// 解析 `--state-dir <绝对目录>`；不带参数时用默认状态目录。
pub fn state_dir_from_args(args: &[OsString]) -> anyhow::Result<PathBuf> {
    let directory = match args {
        [] => crate::paths::default_app_state_dir(),
        [flag, directory] if flag == "--state-dir" => PathBuf::from(directory),
        _ => bail!("用法：{MCP_FLAG} [--state-dir <绝对目录>]"),
    };
    if !directory.is_absolute() {
        bail!("--state-dir 必须是绝对目录");
    }
    Ok(directory)
}

/// 主程序入口：客户端以 `--codex-plus-deepseek-mcp --state-dir <目录>` 拉起的 stdio 进程。
pub fn run_mcp(args: &[OsString]) -> anyhow::Result<()> {
    let state_dir = state_dir_from_args(args)?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .context("无法启动 DeepSeek 工具 MCP 运行时")?;
    runtime.block_on(async move { serve(DeepseekToolsServer::new(state_dir)?).await })
}

/// 管理器里的「测试 Key」：搜一条，确认 Key 能用（计费一次搜索）。
pub async fn verify_key(api_key: &str) -> anyhow::Result<usize> {
    let http = crate::http_client::proxied_client_for_url_with_timeouts(
        concat!("CodexPlusPlus/", env!("CARGO_PKG_VERSION"), " deepseek-tools"),
        DEFAULT_BASE_URL,
        CONNECT_TIMEOUT,
        REQUEST_TIMEOUT,
    )?;
    let client = DeepseekClient::new(http, DEFAULT_BASE_URL, api_key);
    let response = client
        .search(&SearchRequest { query: "DeepSeek".to_string(), count: 1, ori_question: None, need_content: false })
        .await?;
    Ok(response.results.len())
}
