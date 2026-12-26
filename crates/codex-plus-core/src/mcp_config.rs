//! MCP 服务器配置的结构化读写。
//!
//! 两个用途：把 `[mcp_servers.<id>]` 表体拆成表单字段再拼回去，以及把社区文档里
//! 常见的 Claude 风格 JSON 转成 Codex 的 TOML。
//!
//! # 为什么字段映射要显式写
//!
//! codex 的 `RawMcpServerConfig` 没有 `deny_unknown_fields`——未知字段会被 serde
//! **静默丢弃**，不报错也不生效。用 `codex -c '<key>=<错误类型的值>'` 实测（真字段
//! 会因类型不符报错，未知字段则毫无反应）：
//!
//! | 字段 | 结论 |
//! |---|---|
//! | `command` / `cwd` / `url` / `bearer_token` | 真字段（string）|
//! | `env` / `http_headers` | 真字段（map）|
//! | `args` | 真字段（list）|
//! | `enabled` | 真字段（bool）|
//! | `startup_timeout_sec` | 真字段（f64）|
//! | `type` / `headers` / `description` | **未知，静默丢弃** |
//!
//! 所以 Claude 风格 JSON 里的 `headers` 必须重命名成 `http_headers`，否则认证头
//! 会无声消失——配置看着是对的，运行时才失败。这类改写都会记进 warnings 告诉用户，
//! 而不是悄悄处理掉。

use anyhow::Context;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use toml_edit::{Array, DocumentMut, InlineTable, Item, Table, Value as TomlValue};

/// 表单直接支持的键。其余键一律进 `extra_toml` 原样保留，
/// 免得用户手写的 oauth / scopes 之类被表单一存就抹掉。
const FORM_KEYS: [&str; 10] = [
    "command",
    "args",
    "env",
    "cwd",
    "url",
    "http_headers",
    "bearer_token",
    "startup_timeout_sec",
    "enabled",
    "disabled",
];

// JSON 和一键链接共同支持的高级配置。只透传明确支持的键，未知字段不能随外部链接写入配置。
pub(crate) const MCP_EXTRA_FIELDS: &[&str] = &[
    "enabled_tools",
    "disabled_tools",
    "tools",
    "tool_timeout_sec",
    "default_tools_approval_mode",
    "required",
    "startup_timeout_ms",
    "env_vars",
    "env_http_headers",
    "bearer_token_env_var",
    "scopes",
    "oauth_resource",
];

/// JSON 里出现就丢掉的键，附带说明用于 warning。
const DROPPED_JSON_KEYS: [(&str, &str); 2] = [
    ("description", "codex 不读这个字段"),
    ("disabled", "codex 用 enabled 表达启停"),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum McpTransport {
    #[default]
    Stdio,
    Http,
}

/// MCP 条目的表单视图。空字符串统一表示「不写这个键」，
/// 与 RelayProfile 里 context_window / auto_compact_limit 的处理一致。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpServerForm {
    #[serde(default)]
    pub transport: McpTransport,
    #[serde(default)]
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    /// 有序 Vec 而不是 map：保住用户写的顺序，diff 才稳定。
    #[serde(default)]
    pub env: Vec<McpKeyValue>,
    #[serde(default)]
    pub cwd: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub http_headers: Vec<McpKeyValue>,
    #[serde(default)]
    pub bearer_token: String,
    #[serde(default)]
    pub startup_timeout_sec: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// 表单不认识的键，原样存放，保存时合并回去。
    #[serde(default)]
    pub extra_toml: String,
}

fn default_true() -> bool {
    true
}

/// Claude 和通用 JSON 适配器无法表示的字段。显式传输类型由适配器自己转换。
pub(crate) fn json_unsupported_fields(form: &McpServerForm) -> anyhow::Result<Vec<String>> {
    let extra: toml::Table = form.extra_toml.parse().context("MCP 高级配置格式无效")?;
    let mut fields = extra
        .keys()
        .filter(|key| *key != "type")
        .cloned()
        .collect::<Vec<_>>();
    if !form.cwd.is_empty() {
        fields.push("cwd".into());
    }
    if !form.startup_timeout_sec.is_empty() {
        fields.push("startup_timeout_sec".into());
    }
    if form.transport == McpTransport::Http {
        if !form.args.is_empty() {
            fields.push("args".into());
        }
        if !form.env.is_empty() {
            fields.push("env".into());
        }
    } else {
        if !form.http_headers.is_empty() {
            fields.push("http_headers".into());
        }
        if !form.bearer_token.is_empty() {
            fields.push("bearer_token".into());
        }
    }
    Ok(fields)
}

/// 表单切换模式允许未完成的草稿，实际写入时只接受一个与声明类型一致的启动入口。
pub(crate) fn validate_mcp_transport(table: &dyn toml_edit::TableLike) -> anyhow::Result<()> {
    for key in ["enabled", "disabled"] {
        if table.get(key).is_some_and(|item| !item.is_bool()) {
            anyhow::bail!("MCP 的 {key} 必须是布尔值");
        }
    }
    let field = |key: &str| {
        table
            .get(key)
            .map(|item| {
                item.as_str()
                    .with_context(|| format!("MCP 的 {key} 必须是字符串"))
            })
            .transpose()
    };
    validate_transport_fields(field("command")?, field("url")?, field("type")?)
}

pub(crate) fn is_sse_transport(table: &dyn toml_edit::TableLike) -> bool {
    table
        .get("type")
        .and_then(Item::as_str)
        .is_some_and(|kind| kind.trim().eq_ignore_ascii_case("sse"))
}

pub(crate) fn validate_codex_transport(table: &dyn toml_edit::TableLike) -> anyhow::Result<()> {
    validate_mcp_transport(table)?;
    anyhow::ensure!(!is_sse_transport(table), "Codex 无法无损写入 SSE 服务");
    Ok(())
}

fn validate_transport_fields(
    command: Option<&str>,
    url: Option<&str>,
    declared: Option<&str>,
) -> anyhow::Result<()> {
    let remote = match (command, url) {
        (Some(_), Some(_)) => anyhow::bail!("MCP 条目不能同时包含 command 和 url"),
        (Some(value), None) if !value.trim().is_empty() => false,
        (None, Some(value)) if !value.trim().is_empty() => true,
        _ => anyhow::bail!("MCP 条目缺少 command 或 url，请填写非空启动命令或地址"),
    };
    match declared
        .map(|value| value.trim().to_ascii_lowercase())
        .as_deref()
    {
        None => Ok(()),
        Some("stdio" | "local") if !remote => Ok(()),
        Some(
            "http" | "sse" | "streamable-http" | "streamable_http" | "streamablehttp" | "remote",
        ) if remote => Ok(()),
        _ => anyhow::bail!("MCP 传输类型不受支持或与 command、url 不匹配"),
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct McpCommandInspection {
    pub code: String,
    pub message: String,
    pub replacement_command: Option<String>,
}

pub async fn inspect_current_mcp_startup(form: McpServerForm) -> anyhow::Result<McpCommandInspection> {
    let task = tokio::task::spawn_blocking(move || {
        let cli = if cfg!(windows) { crate::app_paths::find_desktop_managed_codex_cli() } else { None };
        inspect_mcp_startup(&form, cli.as_deref())
    });
    tokio::time::timeout(std::time::Duration::from_secs(3), task).await
        .map_err(|_| anyhow::anyhow!("MCP 路径检查超时，配置保持不变。"))?
        .map_err(|_| anyhow::anyhow!("MCP 路径检查失败，配置保持不变。"))
}

fn is_known_packaged_codex_cli(command: &str) -> bool {
    let normalized = command.replace('\\', "/").to_ascii_lowercase();
    let bytes = normalized.as_bytes();
    if bytes.len() < 3 || !bytes[0].is_ascii_alphabetic() || &bytes[1..3] != b":/" {
        return false;
    }
    let parts: Vec<_> = normalized.split('/').collect();
    let Some(index) = parts.iter().position(|part| *part == "windowsapps") else { return false; };
    let tail = &parts[index + 1..];
    tail.len() == 4
        && ["openai.codex_", "openai.codexbeta_", "openai.chatgpt-desktop_"]
            .iter().any(|prefix| tail[0].starts_with(prefix))
        && tail[0].ends_with("__2p2nqsd0c76g0")
        && tail[1..] == ["app", "resources", "codex.exe"]
}

/// 仅检查文件与已知命令来源，不执行用户命令、不改变配置或正在运行的服务器。
pub fn inspect_mcp_startup(form: &McpServerForm, current_cli: Option<&std::path::Path>) -> McpCommandInspection {
    let report = |code: &str, message: &str, replacement: Option<String>| McpCommandInspection {
        code: code.into(), message: message.into(), replacement_command: replacement,
    };
    if form.transport != McpTransport::Stdio {
        return report("http", "HTTP MCP 不使用本地启动命令。", None);
    }
    let normalized = form.command.trim().replace('\\', "/");
    let filename = normalized.rsplit('/').next().unwrap_or("").to_ascii_lowercase();
    if ["chatgpt.exe", "chatgpt (beta).exe", "codex.app"].contains(&filename.as_str())
        && form.args.iter().all(|arg| arg.trim().is_empty())
    {
        return report("desktop_executable", "这是桌面程序，不是已验证的 stdio MCP 入口。请从插件运行时清单恢复 Node/worker 与配套参数，不要仅替换版本号。", None);
    }
    if crate::app_paths::is_windows_store_cli_path(&form.command) {
        if is_known_packaged_codex_cli(&form.command)
            && form.args.first().is_some_and(|arg| arg == "mcp-server") {
            if let Some(candidate) = current_cli.filter(|path| path.is_file()
                && path.file_name().is_some_and(|name| name.to_string_lossy().eq_ignore_ascii_case("codex.exe"))
                && !crate::app_paths::is_windows_store_cli_path(&path.to_string_lossy())) {
                return report("replacement_available", "已找到桌面版当前维护的 Codex CLI，可将新入口放入草稿。尚未验证 MCP 握手，不会重启服务器。", Some(candidate.to_string_lossy().into()));
            }
        }
        return report("versioned_package", "启动命令依赖 WindowsApps 包版本。当前无法确认可替换的运行时，请从原插件重新接入；不会猜测程序或自动重启。", None);
    }
    if normalized.starts_with("//") || !std::path::Path::new(&form.command).is_absolute() {
        return report("unverified", "此命令依赖 PATH 或网络路径，未执行命令，也未验证 MCP 握手。", None);
    }
    if std::path::Path::new(&form.command).is_file() {
        report("present", "启动文件存在；这不代表 MCP 握手或工具列表已就绪。", None)
    } else {
        report("missing", "启动文件不存在，请核对安装来源与入口；不会自动改写未知程序。", None)
    }
}

/// 手写 Default 而不是 derive：derive 会给 `enabled` 填 `false`，
/// 绕过 serde 的 `default_true`，于是每条新建的 MCP 都会莫名带上
/// `enabled = false`——建完就是停用的。
impl Default for McpServerForm {
    fn default() -> Self {
        Self {
            transport: McpTransport::default(),
            command: String::new(),
            args: Vec::new(),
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
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct McpKeyValue {
    pub key: String,
    pub value: String,
}

impl McpKeyValue {
    fn new(key: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            value: value.into(),
        }
    }
}

/// JSON 导入里的一条 server。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct McpJsonEntry {
    pub id: String,
    pub toml_body: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct McpJsonImport {
    pub entries: Vec<McpJsonEntry>,
    /// 改写和丢弃都如实回报，不做无声处理。
    pub warnings: Vec<String>,
}

/// 旧配置也可能用 disabled。只处理服务器根表，保留子表、注释和多行字符串。
pub(crate) fn set_server_enabled(
    table: &mut dyn toml_edit::TableLike,
    enabled: bool,
) -> anyhow::Result<()> {
    for key in ["enabled", "disabled"] {
        if table.get(key).is_some_and(|item| !item.is_bool()) {
            anyhow::bail!("MCP 的 {key} 必须是布尔值");
        }
    }
    if !table.contains_key("enabled") && table.contains_key("disabled") {
        // 迁移旧写法时把原键和值两侧的注释一起带过去。
        let decor = table.key("disabled").map(|key| key.leaf_decor().clone());
        if let Some(value) = table.remove("disabled") {
            table.insert("enabled", value);
            if let (Some(mut key), Some(decor)) = (table.key_mut("enabled"), decor) {
                *key.leaf_decor_mut() = decor;
            }
        }
    } else if table.contains_key("disabled") {
        // 两个开关同时存在时也保留各自的注释，并消除相互矛盾的状态。
        crate::managed_mcp::set_value_preserving_decor(table, "disabled", (!enabled).into());
    }
    crate::managed_mcp::set_value_preserving_decor(table, "enabled", enabled.into());
    Ok(())
}

pub fn set_mcp_body_enabled(body: &str, enabled: bool) -> anyhow::Result<String> {
    let mut doc: DocumentMut = body.parse().context("MCP 配置不是合法的 TOML")?;
    set_server_enabled(doc.as_table_mut(), enabled)?;
    Ok(doc.to_string())
}

/// 把 `[mcp_servers.<id>]` 的表体拆成表单字段。
///
/// 表单不认识的键收进 `extra_toml`；传输方式由 `url` 是否存在推断。
pub fn parse_mcp_toml_body(body: &str) -> anyhow::Result<McpServerForm> {
    let doc: DocumentMut = body.parse().context("MCP 配置不是合法的 TOML")?;
    let table = doc.as_table();

    let mut form = McpServerForm {
        command: string_field(table, "command"),
        args: string_list_field(table, "args"),
        env: map_field(table, "env"),
        cwd: string_field(table, "cwd"),
        url: string_field(table, "url"),
        http_headers: map_field(table, "http_headers"),
        bearer_token: string_field(table, "bearer_token"),
        startup_timeout_sec: number_field(table, "startup_timeout_sec"),
        enabled: crate::relay_config::context_entry_enabled(table),
        ..Default::default()
    };
    form.transport = if form.url.is_empty() {
        McpTransport::Stdio
    } else {
        McpTransport::Http
    };

    // 剩下的键原样留着，保存时再合并回去
    let mut extra = doc.clone();
    for key in FORM_KEYS {
        extra.as_table_mut().remove(key);
    }
    let extra_text = extra.to_string();
    form.extra_toml = if extra_text.trim().is_empty() {
        String::new()
    } else {
        ensure_trailing_newline(extra_text)
    };

    Ok(form)
}

/// 表单字段拼回 TOML 表体。空值不写；`extra_toml` 里的键最后合并进来。
pub fn build_mcp_toml_body(form: &McpServerForm) -> anyhow::Result<String> {
    let mut doc = DocumentMut::new();
    let table = doc.as_table_mut();

    match form.transport {
        McpTransport::Stdio => {
            set_string(table, "command", &form.command);
            if !form.args.is_empty() {
                let mut array = Array::new();
                for arg in &form.args {
                    array.push(arg.as_str());
                }
                table["args"] = Item::Value(TomlValue::Array(array));
            }
            set_string(table, "cwd", &form.cwd);
            set_inline_map(table, "env", &form.env);
        }
        McpTransport::Http => {
            set_string(table, "url", &form.url);
            set_inline_map(table, "http_headers", &form.http_headers);
            set_string(table, "bearer_token", &form.bearer_token);
        }
    }

    let timeout = form.startup_timeout_sec.trim();
    if !timeout.is_empty() {
        let parsed: f64 = timeout
            .parse()
            .with_context(|| format!("启动超时必须是数字：{timeout}"))?;
        if !parsed.is_finite() || parsed <= 0.0 {
            anyhow::bail!("启动超时必须是正数：{timeout}");
        }
        // 整数写成整数：toml_edit::value(30.0) 会产出 `30.0`，
        // 而 codex 那边期望 f64，两种都收，但配置文件里 `30` 更干净。
        if parsed.fract() == 0.0 && parsed.abs() < 1e15 {
            table["startup_timeout_sec"] = toml_edit::value(parsed as i64);
        } else {
            table["startup_timeout_sec"] = toml_edit::value(parsed);
        }
    }

    // enabled = true 是默认值，不写进去省得每条都带一行噪音
    if !form.enabled {
        table["enabled"] = toml_edit::value(false);
    }

    if !form.extra_toml.trim().is_empty() {
        let extra: DocumentMut = form
            .extra_toml
            .parse()
            .context("高级 TOML 片段不是合法的 TOML")?;
        for (key, item) in extra.as_table().iter() {
            // 表单字段优先：extra 里若残留同名键，以表单为准
            if !FORM_KEYS.contains(&key) {
                table.insert(key, item.clone());
            }
        }
    }

    let text = doc.to_string();
    Ok(if text.trim().is_empty() {
        String::new()
    } else {
        ensure_trailing_newline(text)
    })
}

/// 解析社区文档里常见的 MCP JSON。
///
/// 接受四种外层形状：`{"mcpServers":{…}}`（Claude 标准）、`{"servers":{…}}`
/// （VS Code）、裸的 `{id: cfg}`，以及单个 server 对象（此时 id 留空由调用方填）。
pub fn parse_mcp_servers_json(json: &str) -> anyhow::Result<McpJsonImport> {
    let trimmed = json.trim();
    if trimmed.is_empty() {
        anyhow::bail!("请先粘贴 MCP 配置 JSON");
    }
    let root: Value = serde_json::from_str(trimmed).context("不是合法的 JSON")?;
    let Value::Object(root) = root else {
        anyhow::bail!("JSON 顶层必须是对象");
    };

    let servers = if let Some(Value::Object(map)) = root.get("mcpServers") {
        map.clone()
    } else if let Some(Value::Object(map)) = root.get("servers") {
        map.clone()
    } else if looks_like_single_server(&root) {
        // 单个 server 对象，没有 id，用占位 id 让用户在界面上改
        let mut map = Map::new();
        map.insert("mcp-server".to_string(), Value::Object(root));
        map
    } else {
        root
    };

    if servers.is_empty() {
        anyhow::bail!("JSON 里没有找到任何 MCP 服务器");
    }

    let mut import = McpJsonImport::default();
    let mut names = std::collections::BTreeMap::new();
    for (original, config) in servers {
        let id = original.trim().to_owned();
        anyhow::ensure!(!id.is_empty(), "MCP 服务器 ID 不能为空");
        if let Some(previous) = names.insert(id.clone(), original.clone()) {
            anyhow::bail!("MCP 服务器 ID 去除首尾空白后重名：{previous:?} 和 {original:?}");
        }
        let Value::Object(config) = config else {
            import.warnings.push(format!("已跳过 {id}：配置不是对象"));
            continue;
        };
        match json_server_to_toml(&id, &config, &mut import.warnings) {
            Ok(toml_body) => import.entries.push(McpJsonEntry { id, toml_body }),
            Err(error) => import.warnings.push(format!("已跳过 {id}：{error}")),
        }
    }

    if import.entries.is_empty() {
        anyhow::bail!("JSON 里没有可导入的 MCP 服务器：{}", import.warnings.join("；"));
    }
    Ok(import)
}

/// Codex 批量导入的预览与提交共用过滤结果，不能把 SSE 默认为 HTTP。
pub fn parse_codex_mcp_servers_json(json: &str) -> anyhow::Result<McpJsonImport> {
    let mut import = parse_mcp_servers_json(json)?;
    let mut supported = Vec::new();
    for entry in import.entries {
        if crate::agent_mcp::is_sse(&entry.toml_body)? {
            import
                .warnings
                .push(format!("已跳过 {}：Codex 无法无损写入 SSE 服务", entry.id));
        } else {
            supported.push(entry);
        }
    }
    anyhow::ensure!(!supported.is_empty(), "{}", import.warnings.join("；"));
    import.entries = supported;
    Ok(import)
}

/// 只有 command 或 url、且没有嵌套的 server 对象，就当成单个 server。
fn looks_like_single_server(root: &Map<String, Value>) -> bool {
    (root.contains_key("command") || root.contains_key("url"))
        && !root.values().any(|value| {
            value
                .as_object()
                .map(|obj| obj.contains_key("command") || obj.contains_key("url"))
                .unwrap_or(false)
        })
}

fn json_server_to_toml(
    id: &str,
    config: &Map<String, Value>,
    warnings: &mut Vec<String>,
) -> anyhow::Result<String> {
    let mut form = McpServerForm::default();
    let field = |key: &str| {
        config.get(key).map(|value| {
            value.as_str().with_context(|| format!("{key} 必须是字符串"))
        }).transpose()
    };
    let declared = field("type")?;
    validate_transport_fields(field("command")?, field("url")?, declared)?;
    for key in ["enabled", "disabled"] {
        if config.get(key).is_some_and(|value| !value.is_boolean()) {
            anyhow::bail!("{key} 必须是布尔值");
        }
    }

    for (key, description) in DROPPED_JSON_KEYS {
        if config.contains_key(key) {
            // disabled 语义上等价于 enabled 取反，别只是丢掉
            if key == "disabled"
                && let Some(disabled) = config.get(key).and_then(Value::as_bool)
            {
                form.enabled = !disabled;
                warnings.push(format!("{id}：已把 disabled 转成 enabled"));
                continue;
            }
            warnings.push(format!("{id}：已忽略 {key} 字段（{description}）"));
        }
    }

    form.command = json_string(config, "command");
    form.args = config
        .get("args")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .map(|item| json_scalar_to_string(item))
                .collect()
        })
        .unwrap_or_default();
    form.env = json_map(config, "env");
    form.cwd = json_string(config, "cwd");
    form.url = json_string(config, "url");
    form.bearer_token = json_string(config, "bearer_token");

    // 关键改写：Claude 风格的 headers 在 codex 里叫 http_headers，
    // 不改名的话认证头会被静默丢弃，运行时才发现连不上。
    form.http_headers = if config.contains_key("http_headers") {
        json_map(config, "http_headers")
    } else if config.contains_key("headers") {
        warnings.push(format!("{id}：headers 已重命名为 http_headers"));
        json_map(config, "headers")
    } else {
        Vec::new()
    };

    if let Some(timeout) = config.get("startup_timeout_sec").and_then(Value::as_f64) {
        form.startup_timeout_sec = format_number(timeout);
    }
    if let Some(enabled) = config.get("enabled").and_then(Value::as_bool) {
        form.enabled &= enabled;
    }
    let mut extra = toml::Table::new();
    if let Some(kind) = declared {
        if kind.trim().eq_ignore_ascii_case("sse") {
            extra.insert("type".into(), toml::Value::String("sse".into()));
        } else {
            warnings.push(format!("{id}：已按 command 或 url 转换 type 字段"));
        }
    }
    for (key, value) in config {
        if MCP_EXTRA_FIELDS.contains(&key.as_str()) {
            let field = toml::Value::try_from(value)
                .with_context(|| format!("{key} 无法转换为 TOML"))?;
            extra.insert(key.clone(), field);
        } else if !FORM_KEYS.contains(&key.as_str()) && key != "headers" && key != "type"
            && !DROPPED_JSON_KEYS.iter().any(|(known, _)| key == known)
        {
            warnings.push(format!("{id}：已忽略不支持的字段 {key}"));
        }
    }
    form.extra_toml = toml::to_string(&extra)?;

    form.transport = if form.url.is_empty() {
        McpTransport::Stdio
    } else {
        McpTransport::Http
    };
    build_mcp_toml_body(&form)
}

fn json_string(config: &Map<String, Value>, key: &str) -> String {
    config
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn json_map(config: &Map<String, Value>, key: &str) -> Vec<McpKeyValue> {
    config
        .get(key)
        .and_then(Value::as_object)
        .map(|map| {
            map.iter()
                .map(|(k, v)| McpKeyValue::new(k, json_scalar_to_string(v)))
                .collect()
        })
        .unwrap_or_default()
}

/// env / args 里偶尔混进数字或布尔，转成字符串而不是整条丢掉。
fn json_scalar_to_string(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Number(number) => number.to_string(),
        Value::Bool(flag) => flag.to_string(),
        _ => String::new(),
    }
}

fn string_field(table: &Table, key: &str) -> String {
    table
        .get(key)
        .and_then(Item::as_str)
        .unwrap_or_default()
        .to_string()
}

fn number_field(table: &Table, key: &str) -> String {
    match table.get(key) {
        Some(item) if item.as_float().is_some() => format_number(item.as_float().unwrap_or(0.0)),
        Some(item) if item.as_integer().is_some() => item.as_integer().unwrap_or(0).to_string(),
        _ => String::new(),
    }
}

fn string_list_field(table: &Table, key: &str) -> Vec<String> {
    table
        .get(key)
        .and_then(Item::as_array)
        .map(|array| {
            array
                .iter()
                .map(|value| toml_scalar_to_string(value))
                .collect()
        })
        .unwrap_or_default()
}

/// env / http_headers 既可能写成行内表也可能是独立子表，两种都要认。
fn map_field(table: &Table, key: &str) -> Vec<McpKeyValue> {
    let Some(item) = table.get(key) else {
        return Vec::new();
    };
    let Some(table_like) = item.as_table_like() else {
        return Vec::new();
    };
    table_like
        .iter()
        .map(|(k, v)| {
            let value = v.as_value().map(toml_scalar_to_string).unwrap_or_default();
            McpKeyValue::new(k, value)
        })
        .collect()
}

fn toml_scalar_to_string(value: &TomlValue) -> String {
    match value {
        TomlValue::String(text) => text.value().to_string(),
        TomlValue::Integer(number) => number.value().to_string(),
        TomlValue::Float(number) => format_number(*number.value()),
        TomlValue::Boolean(flag) => flag.value().to_string(),
        _ => String::new(),
    }
}

fn set_string(table: &mut Table, key: &str, value: &str) {
    let trimmed = value.trim();
    if !trimmed.is_empty() {
        table[key] = toml_edit::value(trimmed);
    }
}

fn set_inline_map(table: &mut Table, key: &str, pairs: &[McpKeyValue]) {
    let usable: Vec<&McpKeyValue> = pairs
        .iter()
        .filter(|pair| !pair.key.trim().is_empty())
        .collect();
    if usable.is_empty() {
        return;
    }
    let mut inline = InlineTable::new();
    for pair in usable {
        inline.insert(pair.key.trim(), pair.value.as_str().into());
    }
    table[key] = Item::Value(TomlValue::InlineTable(inline));
}

/// 整数值不带 `.0` 后缀，避免 30 被写成 30.0。
fn format_number(value: f64) -> String {
    if value.fract() == 0.0 && value.abs() < 1e15 {
        format!("{}", value as i64)
    } else {
        value.to_string()
    }
}

fn ensure_trailing_newline(mut text: String) -> String {
    if !text.ends_with('\n') {
        text.push('\n');
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kv(pairs: &[(&str, &str)]) -> Vec<McpKeyValue> {
        pairs
            .iter()
            .map(|(k, v)| McpKeyValue::new(*k, *v))
            .collect()
    }

    #[test]
    fn parses_a_stdio_entry_into_form_fields() {
        let form = parse_mcp_toml_body(
            r#"command = "npx"
args = ["-y", "@upstash/context7-mcp"]
env = { KEY = "value" }
"#,
        )
        .unwrap();

        assert_eq!(form.transport, McpTransport::Stdio);
        assert_eq!(form.command, "npx");
        assert_eq!(form.args, vec!["-y", "@upstash/context7-mcp"]);
        assert_eq!(form.env, kv(&[("KEY", "value")]));
        assert!(form.enabled);
        assert!(form.extra_toml.is_empty());
    }

    /// url 存在就是 HTTP，codex 自己也是这么区分的。
    #[test]
    fn infers_http_transport_from_url() {
        let form = parse_mcp_toml_body(
            r#"url = "https://example.com/mcp"
http_headers = { "X-Api-Key" = "secret" }
"#,
        )
        .unwrap();

        assert_eq!(form.transport, McpTransport::Http);
        assert_eq!(form.url, "https://example.com/mcp");
        assert_eq!(form.http_headers, kv(&[("X-Api-Key", "secret")]));
    }

    /// env 写成独立子表（[mcp_servers.x.env]）时同样要认。
    #[test]
    fn reads_env_written_as_a_child_table() {
        let form = parse_mcp_toml_body(
            r#"command = "node"

[env]
A = "1"
B = "2"
"#,
        )
        .unwrap();

        assert_eq!(form.env, kv(&[("A", "1"), ("B", "2")]));
    }

    /// 表单一存就把用户手写的高级配置抹掉是最难查的那类 bug，这里钉死。
    #[test]
    fn round_trip_preserves_fields_the_form_does_not_know() {
        let original = r#"command = "npx"
scopes = ["read", "write"]

[oauth]
client_id = "abc"
"#;

        let form = parse_mcp_toml_body(original).unwrap();
        assert!(form.extra_toml.contains("scopes"));
        assert!(form.extra_toml.contains("[oauth]"));

        let rebuilt = build_mcp_toml_body(&form).unwrap();
        assert!(rebuilt.contains(r#"command = "npx""#));
        assert!(rebuilt.contains("scopes"));
        assert!(rebuilt.contains("[oauth]"));
        assert!(rebuilt.contains(r#"client_id = "abc""#));
    }

    #[test]
    fn empty_fields_are_not_written() {
        let body = build_mcp_toml_body(&McpServerForm {
            transport: McpTransport::Stdio,
            command: "npx".to_string(),
            ..Default::default()
        })
        .unwrap();

        assert_eq!(body, "command = \"npx\"\n");
        assert!(!body.contains("args"));
        assert!(!body.contains("env"));
        assert!(!body.contains("cwd"));
        // enabled = true 是默认，不该写出来
        assert!(!body.contains("enabled"));
    }

    #[test]
    fn disabled_entries_write_the_enabled_flag() {
        let body = build_mcp_toml_body(&McpServerForm {
            command: "npx".to_string(),
            enabled: false,
            ..Default::default()
        })
        .unwrap();

        assert!(body.contains("enabled = false"));
    }

    #[test]
    fn switching_root_state_preserves_comments_strings_and_nested_tool_switches() {
        use crate::relay_config::{
            sync_live_config_context_entries, upsert_context_entry_in_common_config,
        };
        let original = r#"command = "example"
# 服务器开关
disabled = true # 历史写法
description = """
enabled = false
disabled = true
"""
[tools.search]
enabled = false # 工具开关
disabled = true
"#;
        let enabled = set_mcp_body_enabled(original, true).unwrap();
        assert!(enabled.contains("# 服务器开关\nenabled = true # 历史写法"));
        assert!(enabled.contains("# 工具开关"));
        let common = upsert_context_entry_in_common_config("", "mcp", "example", &enabled).unwrap();
        let live = sync_live_config_context_entries("", &common).unwrap();
        for text in [&common, &live] {
            let doc = text.parse::<DocumentMut>().unwrap();
            let entry = &doc["mcp_servers"]["example"];
            assert_eq!(entry["enabled"].as_bool(), Some(true));
            assert!(entry.get("disabled").is_none());
            assert_eq!(
                entry["description"].as_str(),
                Some("enabled = false\ndisabled = true\n")
            );
            assert_eq!(entry["tools"]["search"]["enabled"].as_bool(), Some(false));
            assert_eq!(entry["tools"]["search"]["disabled"].as_bool(), Some(true));
        }
        let disabled = set_mcp_body_enabled(&enabled, false).unwrap();
        assert!(disabled.contains("# 服务器开关\nenabled = false # 历史写法"));
        assert_eq!(set_mcp_body_enabled(&disabled, true).unwrap(), enabled);
        assert!(set_mcp_body_enabled("enabled = 'no'", true).is_err());
        let both = "enabled = false # 首选\ndisabled = true # 旧版\n";
        assert_eq!(
            set_mcp_body_enabled(both, true).unwrap(),
            "enabled = true # 首选\ndisabled = false # 旧版\n"
        );
    }

    #[test]
    fn codex_toggle_keeps_the_managed_table_and_supports_live_only_servers() {
        use crate::relay_config::{
            set_mcp_enabled_in_common_config, sync_live_config_context_entries,
        };
        let common = r#"# 服务器说明
[mcp_servers.example] # 表头
command = "kept"
enabled = true # 根开关
notes = """
enabled = false
[mcp_servers.example]
"""
[mcp_servers.example.tools.search] # 单独限制
enabled = false # 工具开关
disabled = true
"#;
        let stale = "command = 'stale'";
        let off = set_mcp_enabled_in_common_config(common, "example", stale, false).unwrap();
        assert_eq!(off, common.replacen("enabled = true", "enabled = false", 1));
        let live = sync_live_config_context_entries(common, &off).unwrap();
        assert!(!live.contains("command ="));
        let on = set_mcp_enabled_in_common_config(&off, "example", stale, true).unwrap();
        assert_eq!(on, common);
        let live = sync_live_config_context_entries(&live, &on).unwrap();
        assert!(live.contains("# 工具开关"));
        let doc = live.parse::<DocumentMut>().unwrap();
        let server = &doc["mcp_servers"]["example"];
        assert_eq!(server["command"].as_str(), Some("kept"));
        assert_eq!(server["tools"]["search"]["enabled"].as_bool(), Some(false));
        assert_eq!(server["tools"]["search"]["disabled"].as_bool(), Some(true));

        let body = "command = 'local'\n[metadata]\nenabled = false\n";
        let managed = set_mcp_enabled_in_common_config("", "new", body, false).unwrap();
        let doc = managed.parse::<DocumentMut>().unwrap();
        assert_eq!(doc["mcp_servers"]["new"]["enabled"].as_bool(), Some(false));
        assert_eq!(
            doc["mcp_servers"]["new"]["metadata"]["enabled"].as_bool(),
            Some(false)
        );
    }

    #[test]
    fn http_transport_only_writes_http_fields() {
        let body = build_mcp_toml_body(&McpServerForm {
            transport: McpTransport::Http,
            // 传输切成 HTTP 后，stdio 那些字段不该跟着写出去
            command: "npx".to_string(),
            args: vec!["-y".to_string()],
            url: "https://example.com/mcp".to_string(),
            http_headers: kv(&[("X-Key", "v")]),
            ..Default::default()
        })
        .unwrap();

        assert!(body.contains("url ="));
        assert!(body.contains("http_headers"));
        assert!(!body.contains("command"));
        assert!(!body.contains("args"));
    }

    #[test]
    fn startup_timeout_rejects_non_numeric_values() {
        let error = build_mcp_toml_body(&McpServerForm {
            command: "npx".to_string(),
            startup_timeout_sec: "abc".to_string(),
            ..Default::default()
        })
        .unwrap_err();

        assert!(error.to_string().contains("启动超时"));
    }

    #[test]
    fn integer_timeouts_do_not_gain_a_decimal_suffix() {
        let body = build_mcp_toml_body(&McpServerForm {
            command: "npx".to_string(),
            startup_timeout_sec: "30".to_string(),
            ..Default::default()
        })
        .unwrap();

        assert!(body.contains("startup_timeout_sec = 30"));
        assert!(!body.contains("30.0"));
    }

    /// 最关键的一条：headers 不改名的话认证头会被 codex 静默丢弃。
    #[test]
    fn json_import_renames_headers_to_http_headers_and_warns() {
        let import = parse_mcp_servers_json(
            r#"{"mcpServers":{"remote":{"url":"https://example.com/mcp","headers":{"Authorization":"Bearer x"}}}}"#,
        )
        .unwrap();

        assert_eq!(import.entries.len(), 1);
        let body = &import.entries[0].toml_body;
        assert!(body.contains("http_headers"));
        assert!(body.contains("Authorization"));
        assert!(!body.contains("\nheaders"));
        assert!(
            import
                .warnings
                .iter()
                .any(|warning| warning.contains("http_headers"))
        );
    }

    #[test]
    fn json_import_drops_unknown_keys_and_says_so() {
        let import = parse_mcp_servers_json(
            r#"{"mcpServers":{"fetch":{"type":"stdio","command":"uvx","args":["mcp-server-fetch"],"description":"demo"}}}"#,
        )
        .unwrap();

        let body = &import.entries[0].toml_body;
        assert!(body.contains(r#"command = "uvx""#));
        assert!(!body.contains("type"));
        assert!(!body.contains("description"));
        assert!(import.warnings.iter().any(|w| w.contains("type")));
        assert!(import.warnings.iter().any(|w| w.contains("description")));
    }

    /// disabled 是语义等价的，转成 enabled 而不是直接丢。
    #[test]
    fn json_import_converts_disabled_into_enabled() {
        let import =
            parse_mcp_servers_json(r#"{"mcpServers":{"x":{"command":"npx","disabled":true}}}"#)
                .unwrap();

        assert!(import.entries[0].toml_body.contains("enabled = false"));
        assert!(import.warnings.iter().any(|w| w.contains("disabled")));
    }

    #[test]
    fn json_import_accepts_the_common_wrapper_shapes() {
        let claude = parse_mcp_servers_json(r#"{"mcpServers":{"a":{"command":"x"}}}"#).unwrap();
        assert_eq!(claude.entries[0].id, "a");

        let vscode = parse_mcp_servers_json(r#"{"servers":{"b":{"command":"x"}}}"#).unwrap();
        assert_eq!(vscode.entries[0].id, "b");

        let bare = parse_mcp_servers_json(r#"{"c":{"command":"x"}}"#).unwrap();
        assert_eq!(bare.entries[0].id, "c");

        let single = parse_mcp_servers_json(r#"{"command":"x","args":["y"]}"#).unwrap();
        assert_eq!(single.entries.len(), 1);
        assert!(single.entries[0].toml_body.contains(r#"command = "x""#));
    }

    #[test]
    fn mcp_inline_entries_can_be_listed_edited_disabled_and_synced() {
        use crate::relay_config::{
            list_context_entries_from_common_config, set_mcp_enabled_in_common_config,
            sync_live_config_context_entries, upsert_context_entry_in_common_config,
        };
        for contents in [
            "[mcp_servers]\nlocal = { command = 'old', args = ['a'], disabled = true }",
            "mcp_servers = { local = { command = 'old', args = ['a'], disabled = true } }",
        ] {
            let entries = list_context_entries_from_common_config(contents).unwrap();
            let entry = &entries.mcp_servers[0];
            assert!(!entry.enabled);
            assert_eq!(entry.id, "local");
            assert_eq!(parse_mcp_toml_body(&entry.toml_body).unwrap().args, ["a"]);
            let enabled = set_mcp_enabled_in_common_config(contents, "local", "", true).unwrap();
            let edited = upsert_context_entry_in_common_config(
                &enabled,
                "mcp",
                "local",
                "command = 'new'\nargs = ['']\n[tools.read]\nenabled = false",
            )
            .unwrap();
            let synced = sync_live_config_context_entries(contents, &edited).unwrap();
            let doc = synced.parse::<DocumentMut>().unwrap();
            let server = &doc["mcp_servers"]["local"];
            assert_eq!(server["command"].as_str(), Some("new"));
            assert_eq!(server["args"][0].as_str(), Some(""));
            assert_eq!(server["tools"]["read"]["enabled"].as_bool(), Some(false));
            let disabled = sync_live_config_context_entries(&synced, contents).unwrap();
            assert!(
                list_context_entries_from_common_config(&disabled)
                    .unwrap()
                    .mcp_servers
                    .is_empty()
            );
        }
    }

    #[test]
    fn mcp_empty_argument_list_and_explicit_empty_arguments_round_trip() {
        use crate::relay_config::{
            list_context_entries_from_common_config, sync_live_config_context_entries,
            upsert_context_entry_in_common_config,
        };
        let mut live = "[mcp_servers.demo]\ncommand = 'test'\nargs = ['old']".to_owned();
        for args in [
            vec![],
            vec![String::new()],
            vec!["first".to_owned(), String::new()],
        ] {
            let body = build_mcp_toml_body(&McpServerForm {
                command: "test".to_owned(),
                args: args.clone(),
                ..Default::default()
            })
            .unwrap();
            let common = upsert_context_entry_in_common_config("", "mcp", "demo", &body).unwrap();
            live = sync_live_config_context_entries(&live, &common).unwrap();
            let entries = list_context_entries_from_common_config(&live).unwrap();
            let body = &entries.mcp_servers[0].toml_body;
            assert_eq!(parse_mcp_toml_body(body).unwrap().args, args);
            assert_eq!(live.contains("args ="), !args.is_empty());
        }
    }

    #[test]
    fn mcp_json_preserves_sse_and_codex_filters_it_before_writing() {
        let input = r#"{"mcpServers":{"events":{"type":"sse","url":"https://example.invalid"},"local":{"command":"demo"}}}"#;
        let generic = parse_mcp_servers_json(input).unwrap();
        let events = generic
            .entries
            .iter()
            .find(|item| item.id == "events")
            .unwrap();
        assert!(crate::agent_mcp::is_sse(&events.toml_body).unwrap());
        let codex = parse_codex_mcp_servers_json(input).unwrap();
        assert_eq!(codex.entries.len(), 1);
        assert_eq!(codex.entries[0].id, "local");
        assert!(
            codex
                .warnings
                .iter()
                .any(|text| text.contains("events") && text.contains("SSE"))
        );
        assert!(
            parse_codex_mcp_servers_json(r#"{"type":"sse","url":"https://example.invalid"}"#)
                .is_err()
        );
        for body in ["args = []", "command = ' '", "url = ''", &events.toml_body] {
            assert!(
                crate::relay_config::upsert_context_entry_in_common_config(
                    "", "mcp", "invalid", body
                )
                .is_err()
            );
        }
        let duplicate = r#"{"mcpServers":{" demo ":{"command":"one"},"demo":{"command":"two"}}}"#;
        assert!(
            parse_mcp_servers_json(duplicate)
                .unwrap_err()
                .to_string()
                .contains("重名")
        );
    }

    #[test]
    fn json_import_handles_multiple_servers_at_once() {
        let import = parse_mcp_servers_json(
            r#"{"mcpServers":{
                "a":{"command":"npx","args":["-y","pkg-a"]},
                "b":{"url":"https://b.example/mcp"}
            }}"#,
        )
        .unwrap();

        assert_eq!(import.entries.len(), 2);
        let ids: Vec<&str> = import.entries.iter().map(|e| e.id.as_str()).collect();
        assert!(ids.contains(&"a"));
        assert!(ids.contains(&"b"));
    }

    /// 一条坏的不该让整批导入失败。
    #[test]
    fn json_import_skips_bad_entries_but_keeps_the_rest() {
        let import = parse_mcp_servers_json(
            r#"{"mcpServers":{"good":{"command":"npx"},"bad":{"note":"没有 command 也没有 url"}}}"#,
        )
        .unwrap();

        assert_eq!(import.entries.len(), 1);
        assert_eq!(import.entries[0].id, "good");
        assert!(import.warnings.iter().any(|w| w.contains("bad")));
    }

    #[test]
    fn json_import_stringifies_non_string_env_values() {
        let import =
            parse_mcp_servers_json(r#"{"mcpServers":{"x":{"command":"n","env":{"PORT":8080}}}}"#)
                .unwrap();

        assert!(import.entries[0].toml_body.contains(r#"PORT = "8080""#));
    }

    #[test]
    fn json_import_rejects_input_it_cannot_use() {
        assert!(parse_mcp_servers_json("").is_err());
        assert!(parse_mcp_servers_json("not json").is_err());
        assert!(parse_mcp_servers_json("[]").is_err());
        assert!(parse_mcp_servers_json(r#"{"mcpServers":{}}"#).is_err());
    }

    /// 导入产物必须能被我们自己的表单解析器读回来。
    #[test]
    fn imported_bodies_parse_back_into_the_form() {
        let import = parse_mcp_servers_json(
            r#"{"mcpServers":{"x":{"command":"npx","args":["-y","pkg"],"env":{"K":"V"}}}}"#,
        )
        .unwrap();

        let form = parse_mcp_toml_body(&import.entries[0].toml_body).unwrap();
        assert_eq!(form.command, "npx");
        assert_eq!(form.args, vec!["-y", "pkg"]);
        assert_eq!(form.env, kv(&[("K", "V")]));
    }
}
