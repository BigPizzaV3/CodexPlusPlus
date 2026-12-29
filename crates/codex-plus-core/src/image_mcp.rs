//! Codex++ 自带的生图 MCP（issue #3564）：把本地服务里配置的生图模型做成一个 stdio MCP 工具
//! `generate_image`，交给 Claude Code、Grok 这类自己不会生图的 Agent 调用。
//!
//! - 写进 Agent 配置的条目里只有启动命令、`--state-dir` 和 `--agent`（写进哪个 Agent 就是哪个），
//!   没有任何 token；是否写进去由用户在管理器「MCP」页里手动打开（opt-in）。
//! - 每次调用现读网关状态：本地服务端口、这个 Agent 的本地 token。这个 Agent 没开本地服务模式时
//!   （例如 Claude Code 直连官方订阅），借用任一已开本地服务模式的 Agent 的身份，生图模型也按那个 Agent 的设置选。
//! - 请求走 `POST /gw/<agent>/v1/images/generations`：选上游、轮换 Key、尺寸规整、链接转图片都由网关完成，
//!   用量也照常记进请求日志。这里只把结果落盘，返回文件路径和一张预览图。

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, bail, ensure};
use base64::Engine as _;
use serde_json::{Value, json};
use tokio::sync::watch;

use crate::deepseek_tools::{read_bounded_line, rpc_error, write_message};
use crate::gateway::store::{GatewaySettings, GatewayStore};
use crate::mcp_config::{McpServerForm, McpTransport, build_mcp_toml_body, parse_mcp_toml_body};
use crate::tools::ToolId;

/// 各 Agent 配置里这条服务的 id（`mcpServers.codex_plus_image`）。
pub const SERVER_ID: &str = "codex_plus_image";
/// 启动参数首项：主程序见到它就进入本 MCP 服务。
pub const MCP_FLAG: &str = "--codex-plus-image-mcp";
pub const TOOL_NAME: &str = "generate_image";

/// 调用方没写模型时请求里带的名字（与 Codex 内置生图一致）。生图模型选「自动」时，
/// 有这个模型的供应商用它，没有的用自己的第一个生图模型；固定了生图模型时网关会换掉它。
const DEFAULT_REQUEST_MODEL: &str = "gpt-image-2";
const PROMPT_MAX_CHARS: usize = 32_000;
const MAX_IMAGES: u64 = 4;
/// 单张图（含按链接下载的）上限。
const MAX_IMAGE_BYTES: usize = 50 * 1024 * 1024;
/// 网关的答复上限：base64 比原图大三分之一，再留几张图的余量。
const MAX_RESPONSE_BYTES: usize = 300 * 1024 * 1024;
/// 生图慢（高清图常要一两分钟），网关还可能换几家上游重试。
const REQUEST_TIMEOUT: Duration = Duration::from_secs(600);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// 超过这个大小的图，预览先缩成 JPEG 再交给 Agent，免得撑大对话上下文。
const PREVIEW_COMPRESS_MIN_BYTES: usize = 256 * 1024;
/// 缩不了（如 WebP）又大于这个大小的图不附预览，只给路径。
const PREVIEW_MAX_RAW_BYTES: usize = 2 * 1024 * 1024;
/// Grok 等沿用 Codex 规范的客户端默认 60 秒工具超时，生图不够用。Claude Code 没有这个字段，写入时会丢掉。
const TOOL_TIMEOUT_TOML: &str = "tool_timeout_sec = 600";

const INSTRUCTIONS: &str = "Codex++ 提供的生图工具（generate_image）：用 Codex++ 本地服务里配置的生图模型，根据文字描述生成图片，保存到本机并返回文件路径和预览。用户要画图、做插图 / 图标 / 海报 / 配图时使用。用户要把图放进项目时，用 output_dir 指定项目里的目录。工具没出现时先用 tool search 搜 generate_image 加载。";

// ---------------------------------------------------------------------------
// MCP 条目
// ---------------------------------------------------------------------------

/// 写进某个 Agent 配置的条目：只有启动命令、状态目录和 Agent 身份，没有 token。
pub fn mcp_server_form(executable: &Path, state_dir: &Path, agent: &ToolId) -> McpServerForm {
    McpServerForm {
        transport: McpTransport::Stdio,
        command: executable.to_string_lossy().into_owned(),
        args: vec![
            MCP_FLAG.to_string(),
            "--state-dir".to_string(),
            state_dir.to_string_lossy().into_owned(),
            "--agent".to_string(),
            agent.as_str().to_string(),
        ],
        enabled: true,
        extra_toml: if matches!(agent, ToolId::Claude) {
            String::new()
        } else {
            TOOL_TIMEOUT_TOML.to_string()
        },
        ..Default::default()
    }
}

/// 某个 Agent 的 `[mcp_servers.codex_plus_image]` 表体（Codex 规范，Claude / Grok 的格式由 agent_mcp 换算）。
pub fn mcp_toml_body(executable: &Path, state_dir: &Path, agent: &ToolId) -> anyhow::Result<String> {
    build_mcp_toml_body(&mcp_server_form(executable, state_dir, agent))
}

/// 已有条目是否指向当前程序、状态目录和这个 Agent；应用挪了位置或换了状态目录时为 false。
pub fn entry_is_current(body: &str, executable: &Path, state_dir: &Path, agent: &ToolId) -> bool {
    let Ok(form) = parse_mcp_toml_body(body) else {
        return false;
    };
    let expected = mcp_server_form(executable, state_dir, agent);
    form.transport == McpTransport::Stdio && form.command == expected.command && form.args == expected.args
}

/// 启动参数：`--state-dir <绝对目录>`、`--agent <id>`，都可省略（默认状态目录、Claude Code）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpArgs {
    pub state_dir: PathBuf,
    pub agent: ToolId,
}

pub fn parse_args(args: &[OsString]) -> anyhow::Result<McpArgs> {
    let usage = || format!("用法：{MCP_FLAG} [--state-dir <绝对目录>] [--agent <id>]");
    let mut state_dir = None;
    let mut agent = None;
    let mut pairs = args.chunks_exact(2);
    for pair in &mut pairs {
        match pair[0].to_str() {
            Some("--state-dir") if state_dir.is_none() => {
                let directory = PathBuf::from(&pair[1]);
                ensure!(directory.is_absolute(), "--state-dir 必须是绝对目录");
                state_dir = Some(directory);
            }
            Some("--agent") if agent.is_none() => {
                let id = pair[1]
                    .to_str()
                    .map(str::trim)
                    .filter(|id| {
                        !id.is_empty()
                            && id.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
                    })
                    .with_context(|| format!("--agent 不是合法的 Agent id；{}", usage()))?;
                agent = Some(ToolId::parse(id));
            }
            _ => bail!(usage()),
        }
    }
    ensure!(pairs.remainder().is_empty(), usage());
    Ok(McpArgs {
        state_dir: state_dir.unwrap_or_else(crate::paths::default_app_state_dir),
        agent: agent.unwrap_or(ToolId::Claude),
    })
}

// ---------------------------------------------------------------------------
// 本地服务
// ---------------------------------------------------------------------------

/// 一次生图要访问的本地服务地址与凭据。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GatewayEndpoint {
    /// `http://127.0.0.1:<端口>/gw/<agent>`（不含 `/v1`）。
    pub base_url: String,
    pub token: String,
    /// 实际借用的 Agent 身份（生图模型按它的设置选）。
    pub agent: ToolId,
}

/// 先用 `preferred` 自己的本地服务身份；它没开本地服务模式时，按 Claude Code、Codex、Grok、其余的顺序
/// 借第一个开着的。都没开时报错，说明要去哪里打开。
pub fn resolve_endpoint(gateway: &GatewaySettings, preferred: &ToolId, port: u16) -> anyhow::Result<GatewayEndpoint> {
    let mut order = vec![preferred.clone()];
    let rest = [ToolId::Claude, ToolId::Codex, ToolId::Grok]
        .into_iter()
        .chain(gateway.bindings.keys().map(|key| ToolId::parse(key)));
    for agent in rest {
        if !order.contains(&agent) {
            order.push(agent);
        }
    }
    for agent in order {
        if let Some(binding) = gateway.active_binding(&agent)
            && !binding.token.trim().is_empty()
        {
            return Ok(GatewayEndpoint {
                base_url: crate::gateway::apply::gateway_base_url(port, &agent),
                token: binding.token.trim().to_string(),
                agent,
            });
        }
    }
    bail!(
        "Codex++ 本地服务模式还没有开启：请在 Codex++ 的「Agent 接入」里为任一 Agent 打开本地服务模式，并在供应商里配好生图模型"
    )
}

/// 生图模型的说明（写进工具描述）：可选的模型名，以及这个 Agent 当前的生图设置。
fn model_hint(gateway: &GatewaySettings, agent: &ToolId) -> String {
    let mut models: Vec<String> = Vec::new();
    for option in crate::gateway::images::options(gateway) {
        if !models.iter().any(|model| model.eq_ignore_ascii_case(&option.model)) {
            models.push(option.model);
        }
    }
    let wanted = gateway.image_model_for(agent).trim();
    let current = if wanted.is_empty() {
        "Codex++ 里当前为自动选择，可用 model 指定模型名".to_string()
    } else if wanted.eq_ignore_ascii_case(crate::gateway::images::IMAGE_OFF) {
        "Codex++ 里这个 Agent 的生图已关闭".to_string()
    } else {
        format!("Codex++ 里固定使用 {wanted}，model 参数不起作用")
    };
    if models.is_empty() {
        format!("{current}；本地服务里暂时没有识别出生图模型。")
    } else {
        format!("{current}；可用模型：{}。", models.join("、"))
    }
}

// ---------------------------------------------------------------------------
// 工具参数
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GenerateArgs {
    pub prompt: String,
    pub size: Option<String>,
    pub aspect_ratio: Option<String>,
    pub model: Option<String>,
    pub n: u64,
    /// 保存目录；None 时用服务的默认目录。相对路径按 MCP 进程的工作目录（Agent 的项目目录）解析。
    pub output_dir: Option<PathBuf>,
    /// 文件名（不含扩展名）。
    pub file_name: Option<String>,
}

fn optional_text(arguments: &Value, key: &str) -> anyhow::Result<Option<String>> {
    match arguments.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.trim().to_string()).filter(|text| !text.is_empty())),
        Some(_) => bail!("{key} 必须是字符串"),
    }
}

pub fn parse_generate_args(arguments: &Value) -> anyhow::Result<GenerateArgs> {
    let Some(object) = arguments.as_object() else {
        bail!("参数必须是对象");
    };
    for key in object.keys() {
        if !matches!(
            key.as_str(),
            "prompt" | "size" | "aspect_ratio" | "model" | "n" | "output_dir" | "file_name"
        ) {
            bail!("不认识的参数：{key}");
        }
    }
    let prompt = optional_text(arguments, "prompt")?.context("prompt 不能为空：写清楚要画什么")?;
    ensure!(prompt.chars().count() <= PROMPT_MAX_CHARS, "prompt 太长（上限 {PROMPT_MAX_CHARS} 字）");
    let size = optional_text(arguments, "size")?;
    if let Some(size) = &size {
        ensure!(
            size.len() <= 32 && size.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'*' | b':')),
            "size 写成 宽x高（如 1024x1024）或 1K / 2K / 4K"
        );
    }
    let aspect_ratio = optional_text(arguments, "aspect_ratio")?;
    if let Some(ratio) = &aspect_ratio {
        ensure!(
            ratio.len() <= 16 && ratio.bytes().all(|byte| byte.is_ascii_digit() || byte == b':'),
            "aspect_ratio 写成 宽:高（如 1:1、16:9、9:16）"
        );
    }
    let model = optional_text(arguments, "model")?;
    if let Some(model) = &model {
        ensure!(model.len() <= 200 && !model.chars().any(char::is_control), "model 不是合法的模型名");
    }
    let n = match arguments.get("n") {
        None | Some(Value::Null) => 1,
        Some(value) => value
            .as_u64()
            .filter(|n| (1..=MAX_IMAGES).contains(n))
            .with_context(|| format!("n 必须是 1 到 {MAX_IMAGES} 之间的整数"))?,
    };
    let output_dir = optional_text(arguments, "output_dir")?.map(PathBuf::from);
    let file_name = optional_text(arguments, "file_name")?
        .map(|name| sanitize_file_stem(&name))
        .filter(|name| !name.is_empty());
    Ok(GenerateArgs { prompt, size, aspect_ratio, model, n, output_dir, file_name })
}

/// 发给本地服务的请求体（OpenAI Images 格式）。
pub fn request_body(args: &GenerateArgs) -> Value {
    let mut body = json!({
        "model": args.model.as_deref().unwrap_or(DEFAULT_REQUEST_MODEL),
        "prompt": args.prompt,
    });
    if let Some(size) = &args.size {
        body["size"] = json!(size);
    }
    if let Some(aspect_ratio) = &args.aspect_ratio {
        body["aspect_ratio"] = json!(aspect_ratio);
    }
    if args.n > 1 {
        body["n"] = json!(args.n);
    }
    body
}

/// 文件名去掉扩展名、路径分隔符和各平台的非法字符；中文等保留。
fn sanitize_file_stem(name: &str) -> String {
    let name = Path::new(name.trim())
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let stem = match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() && ext.len() <= 5 => stem.to_string(),
        _ => name,
    };
    let cleaned: String = stem
        .chars()
        .map(|ch| if ch.is_control() || r#"<>:"/\|?*"#.contains(ch) { '-' } else { ch })
        .collect();
    cleaned.trim_matches(|ch: char| ch == '.' || ch.is_whitespace()).chars().take(100).collect()
}

// ---------------------------------------------------------------------------
// 结果处理
// ---------------------------------------------------------------------------

/// 按文件头认图片格式：(MIME, 扩展名)。
pub fn sniff_image(bytes: &[u8]) -> Option<(&'static str, &'static str)> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some(("image/png", "png"))
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some(("image/jpeg", "jpg"))
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some(("image/webp", "webp"))
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some(("image/gif", "gif"))
    } else {
        None
    }
}

/// 一张生成好的图。
#[derive(Debug, Clone)]
pub struct GeneratedImage {
    pub bytes: Vec<u8>,
    pub mime: &'static str,
    pub extension: &'static str,
    pub revised_prompt: Option<String>,
}

fn decode_base64_image(text: &str) -> anyhow::Result<Vec<u8>> {
    // 个别上游给的是 data URL。
    let payload = text.split_once(";base64,").map_or(text, |(_, payload)| payload);
    let payload: String = payload.chars().filter(|ch| !ch.is_whitespace()).collect();
    ensure!(payload.len() <= MAX_IMAGE_BYTES / 3 * 4 + 4, "图片超过 {} MB 上限", MAX_IMAGE_BYTES / 1024 / 1024);
    base64::engine::general_purpose::STANDARD
        .decode(payload.as_bytes())
        .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(payload.as_bytes()))
        .context("图片数据不是合法的 base64")
}

async fn download_image(client: &reqwest::Client, url: &str) -> anyhow::Result<Vec<u8>> {
    let parsed = reqwest::Url::parse(url).context("图片链接无效")?;
    ensure!(matches!(parsed.scheme(), "http" | "https"), "图片链接只支持 http / https");
    let mut response = client.get(parsed).send().await.context("下载图片失败")?;
    ensure!(response.status().is_success(), "下载图片失败：HTTP {}", response.status().as_u16());
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.context("下载图片失败")? {
        ensure!(
            chunk.len() <= MAX_IMAGE_BYTES.saturating_sub(bytes.len()),
            "图片超过 {} MB 上限",
            MAX_IMAGE_BYTES / 1024 / 1024
        );
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

/// 从 Images 答复里取出图片：`b64_json` 直接解码，只给了 `url` 的下载下来。
pub async fn collect_images(response: &Value, download: &reqwest::Client) -> anyhow::Result<Vec<GeneratedImage>> {
    let items = response.get("data").and_then(Value::as_array).context("本地服务的答复里没有图片（缺少 data）")?;
    let mut images = Vec::new();
    for item in items {
        let bytes = if let Some(data) = item.get("b64_json").and_then(Value::as_str).filter(|data| !data.is_empty()) {
            decode_base64_image(data)?
        } else if let Some(url) = item.get("url").and_then(Value::as_str).filter(|url| !url.is_empty()) {
            if url.starts_with("data:") {
                decode_base64_image(url)?
            } else {
                download_image(download, url).await?
            }
        } else {
            continue;
        };
        // 先校验整批图片，再进入保存和预览。仅有文件头的残片也能通过 sniff_image。
        let (bytes, mime, extension) = tokio::task::spawn_blocking(move || {
            let (mime, extension) = sniff_image(&bytes)
                .filter(|(mime, _)| crate::vision::remote_image_media_type(&bytes) == Some(*mime))?;
            Some((bytes, mime, extension))
        })
        .await
        .context("校验生成的图片失败")?
        .context("本地服务返回的数据不是可识别的图片或图片不完整（PNG / JPEG / WebP / GIF）")?;
        let revised_prompt = item
            .get("revised_prompt")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_string);
        images.push(GeneratedImage { bytes, mime, extension, revised_prompt });
    }
    ensure!(!images.is_empty(), "本地服务的答复里没有图片");
    Ok(images)
}

/// 先落盘到同目录的临时文件，再用硬链接发布完整图片，保留同名文件。
fn create_unique(dir: &Path, stem: &str, image: &GeneratedImage, stop: &watch::Sender<bool>) -> anyhow::Result<PathBuf> {
    use std::io::Write as _;
    let extension = image.extension;
    let tmp = dir.join(format!(".codex-image-{}.tmp", uuid::Uuid::new_v4()));
    let mut file = std::fs::File::create_new(&tmp).with_context(|| format!("在 {} 创建临时文件失败", dir.display()))?;
    let result = (|| {
        file.write_all(&image.bytes)
            .and_then(|_| file.sync_all())
            .with_context(|| format!("写入 {stem}.{extension} 失败"))?;
        drop(file);
        for attempt in 1..=1000 {
            let name = if attempt == 1 { format!("{stem}.{extension}") } else { format!("{stem}-{attempt}.{extension}") };
            let path = dir.join(name);
            // 发布与取消互斥，避免检查之后又在取消已生效时创建文件。
            let cancelled = stop.borrow();
            ensure!(!*cancelled, "生图已取消");
            match std::fs::hard_link(&tmp, &path) {
                Ok(()) => return Ok(path),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error).with_context(|| format!("创建 {} 失败", path.display())),
            }
        }
        bail!("{} 里同名文件太多", dir.display())
    })();
    let _ = std::fs::remove_file(tmp);
    result
}

fn timestamp_stem() -> String {
    let now = time::OffsetDateTime::now_utc();
    format!(
        "image-{:04}{:02}{:02}-{:02}{:02}{:02}",
        now.year(),
        u8::from(now.month()),
        now.day(),
        now.hour(),
        now.minute(),
        now.second()
    )
}

/// 把图片存进 `dir`，返回各自的路径。多张时文件名后加 `-1`、`-2`…
pub fn save_images(images: &[GeneratedImage], dir: &Path, file_name: Option<&str>) -> anyhow::Result<Vec<PathBuf>> {
    save_images_until_cancelled(images, dir, file_name, &watch::Sender::new(false))
}

fn save_images_until_cancelled(
    images: &[GeneratedImage],
    dir: &Path,
    file_name: Option<&str>,
    stop: &watch::Sender<bool>,
) -> anyhow::Result<Vec<PathBuf>> {
    ensure!(!*stop.borrow(), "生图已取消");
    std::fs::create_dir_all(dir).with_context(|| format!("创建目录 {} 失败", dir.display()))?;
    let stem = file_name.map(str::to_string).unwrap_or_else(timestamp_stem);
    let mut paths = Vec::with_capacity(images.len());
    for (index, image) in images.iter().enumerate() {
        ensure!(!*stop.borrow(), "生图已取消");
        let stem = if images.len() > 1 { format!("{stem}-{}", index + 1) } else { stem.clone() };
        match create_unique(dir, &stem, image, stop) {
            Ok(path) => paths.push(path),
            Err(error) if paths.is_empty() => return Err(error),
            Err(error) => {
                let saved = paths.iter().map(|path| format!("- {}", path.display())).collect::<Vec<_>>().join("\n");
                return Err(error.context(format!("已保存以下图片：\n{saved}\n后续图片保存失败")));
            }
        }
    }
    Ok(paths)
}

/// 给 Agent 看的预览：小图原样，大的 PNG / JPEG 缩成 JPEG，缩不了又太大的不给。
fn preview(image: &GeneratedImage) -> Option<(String, String)> {
    let encode = |bytes: &[u8]| base64::engine::general_purpose::STANDARD.encode(bytes);
    if image.bytes.len() <= PREVIEW_COMPRESS_MIN_BYTES {
        return Some((image.mime.to_string(), encode(&image.bytes)));
    }
    let data_url = format!("data:{};base64,{}", image.mime, encode(&image.bytes));
    if let Some(compressed) = crate::image_compress::compress_data_url(&data_url)
        && let Some((meta, payload)) = compressed.split_once(";base64,")
    {
        let mime = meta.trim_start_matches("data:").to_string();
        return Some((mime, payload.to_string()));
    }
    (image.bytes.len() <= PREVIEW_MAX_RAW_BYTES).then(|| (image.mime.to_string(), encode(&image.bytes)))
}

/// 默认保存位置：`~/Pictures/Codex++`。
pub fn default_output_dir() -> PathBuf {
    crate::user_dirs::BaseDirs::new()
        .map(|dirs| dirs.home_dir().to_path_buf())
        .unwrap_or_else(std::env::temp_dir)
        .join("Pictures")
        .join("Codex++")
}

/// 解析生图设置的保存目录（#3620）：配置了自定义路径（支持 `~` 前缀）则用自定义目录，否则用默认目录。
pub fn configured_output_dir(gateway: &GatewaySettings) -> PathBuf {
    let raw = gateway.image_config.output_dir.trim();
    if raw.is_empty() {
        return default_output_dir();
    }
    if raw == "~" {
        return crate::user_dirs::BaseDirs::new()
            .map(|dirs| dirs.home_dir().to_path_buf())
            .unwrap_or_else(default_output_dir);
    }
    if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\")) {
        if let Some(dirs) = crate::user_dirs::BaseDirs::new() {
            return dirs.home_dir().join(rest);
        }
    }
    PathBuf::from(raw)
}

// ---------------------------------------------------------------------------
// MCP 服务
// ---------------------------------------------------------------------------

enum EndpointSource {
    /// 每次调用现读网关状态（正式运行）。
    Gateway(ToolId),
    /// 固定地址（测试接本地模拟服务）。
    Fixed(GatewayEndpoint),
}

type ImageCalls = Arc<Mutex<HashMap<Value, watch::Sender<bool>>>>;

struct PendingImageCall {
    calls: ImageCalls,
    id: Value,
    stop: watch::Sender<bool>,
}

impl PendingImageCall {
    // 已取消的 ID 可立即重用。旧调用退出时只移除自己的登记。
    fn unregister(&self) -> bool {
        let mut calls = self.calls.lock().unwrap_or_else(|error| error.into_inner());
        if calls.get(&self.id).is_some_and(|stop| stop.same_channel(&self.stop)) {
            calls.remove(&self.id);
            return true;
        }
        false
    }
}

impl Drop for PendingImageCall {
    fn drop(&mut self) {
        if self.unregister() {
            self.stop.send_replace(true);
        }
    }
}

pub struct ImageMcpServer {
    source: EndpointSource,
    calls: ImageCalls,
    /// 访问本地服务：不走系统代理。
    gateway_http: reqwest::Client,
    /// 下载上游只给了链接的图片：走系统代理。
    download_http: reqwest::Client,
    default_dir: PathBuf,
    cwd: PathBuf,
}

impl ImageMcpServer {
    pub fn new(agent: ToolId) -> anyhow::Result<Self> {
        let user_agent = concat!("CodexPlusPlus/", env!("CARGO_PKG_VERSION"), " image-mcp");
        let gateway_http = reqwest::Client::builder()
            .user_agent(user_agent)
            .no_proxy()
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(REQUEST_TIMEOUT)
            .build()
            .context("无法创建本地服务 HTTP client")?;
        let download_http = crate::http_client::proxied_client_with_timeouts(user_agent, CONNECT_TIMEOUT, REQUEST_TIMEOUT)?;
        Ok(Self {
            source: EndpointSource::Gateway(agent),
            calls: ImageCalls::default(),
            gateway_http,
            download_http,
            default_dir: default_output_dir(),
            cwd: std::env::current_dir().unwrap_or_else(|_| std::env::temp_dir()),
        })
    }

    /// 指定本地服务地址、HTTP client 与保存目录，供测试接本地模拟服务。相对的 `output_dir` 按 `default_dir` 解析。
    pub fn with_endpoint(endpoint: GatewayEndpoint, http: reqwest::Client, default_dir: PathBuf) -> Self {
        Self {
            source: EndpointSource::Fixed(endpoint),
            calls: ImageCalls::default(),
            gateway_http: http.clone(),
            download_http: http,
            cwd: default_dir.clone(),
            default_dir,
        }
    }

    fn load_gateway(agent: &ToolId) -> GatewaySettings {
        GatewayStore::default()
            .load()
            .unwrap_or_default()
            .with_extension_providers()
            .into_agent_scope(agent)
    }

    fn endpoint(&self) -> anyhow::Result<GatewayEndpoint> {
        match &self.source {
            EndpointSource::Fixed(endpoint) => Ok(endpoint.clone()),
            EndpointSource::Gateway(agent) => {
                let gateway = GatewayStore::default().load().unwrap_or_default();
                resolve_endpoint(&gateway, agent, crate::protocol_proxy::protocol_proxy_port())
            }
        }
    }

    fn effective_default_dir(&self) -> PathBuf {
        match &self.source {
            EndpointSource::Fixed(_) => self.default_dir.clone(),
            EndpointSource::Gateway(_) => {
                let gateway = GatewayStore::default().load().unwrap_or_default();
                configured_output_dir(&gateway)
            }
        }
    }

    pub fn tool_definitions(&self) -> Vec<Value> {
        let default_dir = self.effective_default_dir();
        let hint = match &self.source {
            EndpointSource::Fixed(_) => String::new(),
            EndpointSource::Gateway(agent) => {
                let gateway = GatewayStore::default().load().unwrap_or_default();
                let agent = resolve_endpoint(&gateway, agent, 0).map_or_else(|_| agent.clone(), |endpoint| endpoint.agent);
                model_hint(&Self::load_gateway(&agent), &agent)
            }
        };
        vec![json!({
            "name": TOOL_NAME,
            "title": "生成图片（Codex++）",
            "description": format!(
                "用 Codex++ 本地服务里配置的生图模型，根据文字描述生成图片。图片保存为本机文件，返回文件路径和预览。默认保存到 {}；用户要把图放进项目时用 output_dir 指定目录。{hint}",
                default_dir.display()
            ),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "prompt": { "type": "string", "description": "要画什么：主体、风格、构图、颜色、文字内容等，越具体越好。" },
                    "size": { "type": "string", "description": "可选：尺寸，写成 宽x高（如 1024x1024、1536x1024、1024x1536）或 1K / 2K / 4K。不写使用 Codex++ 生图默认设置或由模型决定。" },
                    "aspect_ratio": { "type": "string", "description": "可选：画面比例，写成 宽:高（如 1:1、16:9、9:16、4:3、3:4）。" },
                    "model": { "type": "string", "description": "可选：生图模型名。不写用 Codex++ 里为这个 Agent 选的生图模型。" },
                    "n": { "type": "integer", "minimum": 1, "maximum": MAX_IMAGES, "description": "可选：生成几张，默认 1。" },
                    "output_dir": { "type": "string", "description": "可选：保存目录。绝对路径，或相对当前工作目录的路径；不存在会自动创建。" },
                    "file_name": { "type": "string", "description": "可选：文件名（不含扩展名，扩展名按图片格式自动加）。同名文件不会被覆盖。" }
                },
                "required": ["prompt"],
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": false, "idempotentHint": false, "openWorldHint": true }
        })]
    }

    // 在分派到 Tokio 之前按输入顺序登记，否则紧随 tools/call 的取消可能先执行。
    fn register_call(&self, request: &Value) -> Option<PendingImageCall> {
        if request["jsonrpc"] != "2.0" {
            return None;
        }
        if request["method"] == "notifications/cancelled" && request.get("id").is_none() {
            let id = request.pointer("/params/requestId")?;
            let stop = self.calls.lock().unwrap_or_else(|error| error.into_inner()).remove(id);
            if let Some(stop) = stop {
                stop.send_replace(true);
            }
            return None;
        }
        if request["method"] != "tools/call" {
            return None;
        }
        let id = request.get("id")?.clone();
        let mut calls = self.calls.lock().unwrap_or_else(|error| error.into_inner());
        if calls.contains_key(&id) {
            return None;
        }
        let stop = watch::Sender::new(false);
        calls.insert(id.clone(), stop.clone());
        Some(PendingImageCall { calls: self.calls.clone(), id, stop })
    }

    pub async fn handle_request(&self, request: Value) -> Option<Value> {
        let pending = self.register_call(&request);
        self.respond(request, pending).await
    }

    async fn respond(&self, request: Value, pending: Option<PendingImageCall>) -> Option<Value> {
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
                let requested = params.get("protocolVersion").and_then(Value::as_str).unwrap_or("2024-11-05");
                let version = if matches!(requested, "2024-11-05" | "2025-03-26" | "2025-06-18") {
                    requested
                } else {
                    "2025-06-18"
                };
                json!({
                    "protocolVersion": version,
                    "capabilities": { "tools": { "listChanged": false } },
                    "serverInfo": { "name": "codex-plus-image", "version": env!("CARGO_PKG_VERSION") },
                    "instructions": INSTRUCTIONS,
                })
            }
            "ping" => json!({}),
            "tools/list" => json!({ "tools": self.tool_definitions() }),
            "tools/call" => {
                let Some(call) = pending.as_ref() else {
                    return Some(rpc_error(id, -32600, "请求 ID 正在使用中"));
                };
                let Some(name) = params.get("name").and_then(Value::as_str) else {
                    return Some(rpc_error(id, -32602, "tools/call 缺少工具名"));
                };
                let arguments = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
                let mut cancelled = call.stop.subscribe();
                let output = tokio::select! {
                    biased;
                    _ = cancelled.wait_for(|stop| *stop) => return None,
                    result = self.call_tool_until_cancelled(name, &arguments, &call.stop) => result,
                };
                match output {
                    Ok(content) => json!({ "content": content, "isError": false }),
                    Err(error) => json!({ "content": [{ "type": "text", "text": format!("{error:#}") }], "isError": true }),
                }
            }
            "resources/list" => json!({ "resources": [] }),
            "resources/templates/list" => json!({ "resourceTemplates": [] }),
            "prompts/list" => json!({ "prompts": [] }),
            _ => return Some(rpc_error(id, -32601, "未实现的 MCP 方法")),
        };
        let response = json!({ "jsonrpc": "2.0", "id": id, "result": result });
        if pending.as_ref().is_some_and(|call| !call.unregister()) {
            return None;
        }
        Some(response)
    }

    /// 调一次工具，返回 MCP 的 content 数组：一段说明文字，后面每张图一个预览。
    pub async fn call_tool(&self, name: &str, arguments: &Value) -> anyhow::Result<Vec<Value>> {
        self.call_tool_until_cancelled(name, arguments, &watch::Sender::new(false)).await
    }

    async fn call_tool_until_cancelled(
        &self,
        name: &str,
        arguments: &Value,
        stop: &watch::Sender<bool>,
    ) -> anyhow::Result<Vec<Value>> {
        if name != TOOL_NAME {
            bail!("没有这个工具：{name}");
        }
        let args = parse_generate_args(arguments)?;
        let endpoint = self.endpoint()?;
        let response = self.request(&endpoint, &request_body(&args)).await?;
        ensure!(!*stop.borrow(), "生图已取消");
        let images = collect_images(&response, &self.download_http).await?;
        ensure!(!*stop.borrow(), "生图已取消");
        let dir = match &args.output_dir {
            Some(dir) if dir.is_absolute() => dir.clone(),
            Some(dir) => self.cwd.join(dir),
            None => self.effective_default_dir(),
        };
        let stop = stop.clone();
        tokio::task::spawn_blocking(move || {
            let mut previews = Vec::new();
            for image in &images {
                ensure!(!*stop.borrow(), "生图已取消");
                if let Some((mime, data)) = preview(image) {
                    previews.push(json!({ "type": "image", "data": data, "mimeType": mime }));
                }
            }
            let paths = save_images_until_cancelled(&images, &dir, args.file_name.as_deref(), &stop)?;
            let mut text = format!("已生成 {} 张图片，保存在：", images.len());
            for path in &paths {
                text.push_str(&format!("\n- {}", path.display()));
            }
            if let Some(first) = images.iter().find_map(|image| image.revised_prompt.as_deref()) {
                text.push_str(&format!("\n模型改写后的提示词：{first}"));
            }
            let mut content = vec![json!({ "type": "text", "text": text })];
            content.extend(previews);
            Ok(content)
        })
        .await
        .context("处理生成的图片失败")?
    }

    async fn request(&self, endpoint: &GatewayEndpoint, body: &Value) -> anyhow::Result<Value> {
        let url = format!("{}/v1/images/generations", endpoint.base_url.trim_end_matches('/'));
        let mut response = self
            .gateway_http
            .post(&url)
            .bearer_auth(&endpoint.token)
            .json(body)
            .send()
            .await
            .map_err(|error| {
                if error.is_connect() {
                    anyhow::anyhow!("连不上 Codex++ 本地服务（{}）：请确认 Codex++ 正在运行", endpoint.base_url)
                } else if error.is_timeout() {
                    anyhow::anyhow!("生图超时（{} 秒）", REQUEST_TIMEOUT.as_secs())
                } else {
                    anyhow::Error::new(error).context("请求 Codex++ 本地服务失败")
                }
            })?;
        let status = response.status();
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.context("读取 Codex++ 本地服务的答复失败")? {
            ensure!(
                chunk.len() <= MAX_RESPONSE_BYTES.saturating_sub(bytes.len()),
                "Codex++ 本地服务的答复过大"
            );
            bytes.extend_from_slice(&chunk);
        }
        if !status.is_success() {
            let message = serde_json::from_slice::<Value>(&bytes)
                .ok()
                .and_then(|value| {
                    value
                        .pointer("/error/message")
                        .or_else(|| value.get("message"))
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
                .unwrap_or_else(|| String::from_utf8_lossy(&bytes).chars().take(500).collect());
            bail!("生图失败（HTTP {}）：{message}", status.as_u16());
        }
        serde_json::from_slice(&bytes).context("Codex++ 本地服务的答复不是 JSON")
    }
}

/// stdio 循环：每行一个 JSON-RPC 请求。工具调用并行处理，慢的生图不挡后面的请求。
pub async fn serve(server: ImageMcpServer) -> anyhow::Result<()> {
    let server = Arc::new(server);
    let (sender, mut receiver) = tokio::sync::mpsc::channel::<Option<Vec<u8>>>(16);
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        let mut reader = stdin.lock();
        while let Ok(Some(line)) = read_bounded_line(&mut reader) {
            if sender.blocking_send(line).is_err() {
                break;
            }
        }
    });
    let mut tasks = tokio::task::JoinSet::new();
    while let Some(line) = receiver.recv().await {
        let request = match line {
            None => Err(rpc_error(Value::Null, -32600, "请求行超过 1 MiB 上限")),
            Some(line) if line.iter().all(u8::is_ascii_whitespace) => continue,
            Some(line) => serde_json::from_slice::<Value>(&line)
                .map_err(|_| rpc_error(Value::Null, -32700, "JSON 解析失败")),
        };
        let pending = request.as_ref().ok().and_then(|request| server.register_call(request));
        let server = server.clone();
        tasks.spawn(async move {
            let response = match request {
                Ok(request) => server.respond(request, pending).await,
                Err(error) => Some(error),
            };
            if let Some(response) = response {
                write_message(&response);
            }
        });
        while tasks.try_join_next().is_some() {}
    }
    // stdin 关闭后把在途的调用做完再退出。
    while tasks.join_next().await.is_some() {}
    Ok(())
}

/// 主程序入口：客户端以 `--codex-plus-image-mcp --state-dir <目录> --agent <id>` 拉起的 stdio 进程。
pub fn run_mcp(args: &[OsString]) -> anyhow::Result<()> {
    let args = parse_args(args)?;
    // 独立 stdio 入口还没起线程：网关状态、端口都按所属管理器的状态目录读。
    unsafe { std::env::set_var(crate::paths::STATE_DIR_ENV, &args.state_dir) };
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .context("无法启动生图 MCP 运行时")?;
    runtime.block_on(async move { serve(ImageMcpServer::new(args.agent)?).await })
}
