//! 生图：Agent 发来的 `/images/generations`、`/images/edits` 发给哪家。
//!
//! 生图模型不参与聊天，不进 Agent 的模型列表，在「工具与提示词 → MCP → 生图工具」里按 Agent 单独选：
//! - 自动（默认）：池里的 ChatGPT 订阅账号优先（后端自己选生图模型，订阅里就能用），
//!   其次是模型列表里有生图模型的供应商，按池里的顺序每家试一次：这家有请求里写的模型
//!   （如 Codex 的 `gpt-image-2`）就用它，没有才用这家的第一个生图模型；
//! - 指定 `<供应商 id>/<模型>`：只发给这一家，请求里的模型名换成它；
//! - `off`：关闭，生图请求直接报错。

use serde::{Deserialize, Serialize};

use crate::gateway::store::GatewaySettings;
use crate::settings::RelayProfile;
use crate::tools::ToolId;

/// 关闭生图时存的值。
pub const IMAGE_OFF: &str = "off";

fn enabled_by_default() -> bool {
    true
}

/// 生图自定义扩展参数（#3620）：支持新增、删除、启停与值，转发给生图上游时注入。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImageExtraParam {
    pub key: String,
    #[serde(default)]
    pub value: String,
    #[serde(default = "enabled_by_default")]
    pub enabled: bool,
}

/// 生图全局设置（#3620）：默认尺寸/比例、自定义扩展参数与 MCP 默认保存目录。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ImageGenerationConfig {
    /// 默认尺寸或分辨率档位（如 `1024x1024`、`1536x1024`、`2K`、`4K`）；留空表示第三方回落 `1024x1024`。
    #[serde(skip_serializing_if = "String::is_empty")]
    pub default_size: String,
    /// 默认画面比例（如 `1:1`、`16:9`、`9:16`、`4:3`、`3:4`）；留空不主动注入。
    #[serde(skip_serializing_if = "String::is_empty")]
    pub default_aspect_ratio: String,
    /// 用户自定义扩展参数，启用的条目转发时注入 JSON 请求体。
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub extra_params: Vec<ImageExtraParam>,
    /// MCP 生图默认保存目录；留空回落 `~/Pictures/Codex++`。
    #[serde(skip_serializing_if = "String::is_empty")]
    pub output_dir: String,
}

impl ImageGenerationConfig {
    pub fn is_empty(&self) -> bool {
        self.default_size.trim().is_empty()
            && self.default_aspect_ratio.trim().is_empty()
            && self.extra_params.is_empty()
            && self.output_dir.trim().is_empty()
    }

    pub fn normalized(mut self) -> Self {
        self.default_size = self.default_size.trim().to_string();
        self.default_aspect_ratio = self.default_aspect_ratio.trim().to_string();
        self.output_dir = self.output_dir.trim().to_string();
        self.extra_params = self
            .extra_params
            .into_iter()
            .filter_map(|mut item| {
                let key = item.key.trim().to_string();
                if key.is_empty()
                    || key.len() > 128
                    || key.eq_ignore_ascii_case("model")
                    || key.eq_ignore_ascii_case("prompt")
                {
                    return None;
                }
                item.key = key;
                item.value = item.value.trim().to_string();
                Some(item)
            })
            .collect();
        self
    }
}

/// 生图模型的名字特征。只用来把它们挑出来：不进聊天模型列表、列在生图模型的选项里。
/// 名字里带 `image` / `imagine` 的（gpt-image-2、grok-imagine-image、qwen-image）都算。
const IMAGE_MODEL_MARKS: &[&str] = &[
    "image",
    "imagine",
    "dall-e",
    "imagen",
    "flux",
    "seedream",
    "cogview",
    "wanx",
    "kolors",
    "stable-diffusion",
    "sdxl",
    "midjourney",
    // Gemini 的生图模型（gemini-nano-banana-2.1，#3325），名字里没有 image。
    "nano-banana",
];

/// 按名字判断是不是生图模型（不分大小写，忽略供应商前缀）。
pub fn is_image_model(model: &str) -> bool {
    let model = model.trim().to_ascii_lowercase();
    let name = model.rsplit('/').next().unwrap_or(&model);
    IMAGE_MODEL_MARKS.iter().any(|mark| name.contains(mark))
}

/// ChatGPT 订阅账号：走 ChatGPT 后端的生图接口，模型由后端自己选。
fn is_chatgpt_account(relay: &RelayProfile) -> bool {
    crate::official_login::member_uses_official_login_transport(relay)
}

/// 界面上「生图模型」下拉的一项。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImageOption {
    /// 存进 `image_model` 的值：`<供应商 id>/<模型>`。
    pub id: String,
    pub provider_id: String,
    pub provider_name: String,
    pub model: String,
    /// ChatGPT 订阅账号：后端自己选模型，名字只是个标签。
    pub vendor_picks: bool,
}

/// ChatGPT 订阅账号那一项显示的模型名：后端的模型目录里没有生图模型，这是 Codex CLI 生图时用的名字。
/// 后端自己选模型，写什么都一样。
pub(super) const CHATGPT_IMAGE_LABEL: &str = "gpt-image-2";

/// 一家供应商能画图的模型：ChatGPT 账号是内置的一项，其余按名字从模型列表里挑。
pub fn provider_image_models(relay: &RelayProfile) -> Vec<String> {
    if is_chatgpt_account(relay) {
        return vec![CHATGPT_IMAGE_LABEL.to_string()];
    }
    crate::gateway::route::relay_models(relay)
        .into_iter()
        .filter(|model| is_image_model(model))
        .collect()
}

/// 能画图的选项：打开着的 ChatGPT 订阅账号各一项，再加上各家模型列表里的生图模型。
pub fn options(gateway: &GatewaySettings) -> Vec<ImageOption> {
    let mut options = Vec::new();
    for provider in gateway.providers.iter().filter(|provider| provider.enabled) {
        let relay = &provider.relay;
        if is_chatgpt_account(relay) {
            options.push(ImageOption {
                id: format!("{}/{CHATGPT_IMAGE_LABEL}", relay.id),
                provider_id: relay.id.clone(),
                provider_name: relay.name.clone(),
                model: CHATGPT_IMAGE_LABEL.to_string(),
                vendor_picks: true,
            });
            continue;
        }
        for model in crate::gateway::route::relay_models(relay) {
            if is_image_model(&model) {
                options.push(ImageOption {
                    id: format!("{}/{model}", relay.id),
                    provider_id: relay.id.clone(),
                    provider_name: relay.name.clone(),
                    model,
                    vendor_picks: false,
                });
            }
        }
    }
    options
}

/// 一个生图上游：发给哪家、请求里的模型名换成什么（None 表示保留 Agent 自己写的）。
#[derive(Debug, Clone)]
pub struct ImageTarget {
    pub relay: RelayProfile,
    pub model: Option<String>,
}

/// 按这个 Agent 的设置排出这次生图要依次尝试的上游。`requested` 是请求里写的模型名。
/// 返回错误表示关闭了或没有能画图的供应商，错误信息说明原因。
pub fn targets(
    gateway: &GatewaySettings,
    agent: &ToolId,
    requested: Option<&str>,
) -> Result<Vec<ImageTarget>, String> {
    let wanted = gateway.image_model_for(agent).trim();
    if wanted.eq_ignore_ascii_case(IMAGE_OFF) {
        return Err(
            "Codex++ 本地服务里这个 Agent 的生图已关闭：在「工具与提示词 → MCP → 生图工具」中启用".to_string(),
        );
    }
    let target = |option: &ImageOption| {
        gateway
            .provider(&option.provider_id)
            .map(|provider| ImageTarget {
                relay: provider.relay.clone(),
                model: (!option.vendor_picks).then(|| option.model.clone()),
            })
    };
    let mut all = options(gateway);
    if wanted.is_empty() {
        if let Some(binding) = gateway.binding(agent) {
            let pool = super::route::binding_pool_relays(gateway, binding);
            all.retain(|option| pool.iter().any(|relay| relay.id == option.provider_id));
        }
        // ChatGPT 账号在前；其余每家只试一次（同一家换个模型多半也是同样的错）。
        let mut targets: Vec<ImageTarget> = all
            .iter()
            .filter(|option| option.vendor_picks)
            .filter_map(target)
            .collect();
        let mut seen: Vec<&str> = Vec::new();
        for option in all.iter().filter(|option| !option.vendor_picks) {
            if seen.contains(&option.provider_id.as_str()) {
                continue;
            }
            seen.push(&option.provider_id);
            let asked = requested.map(str::trim).and_then(|requested| {
                all.iter().find(|candidate| {
                    candidate.provider_id == option.provider_id
                        && candidate.model.eq_ignore_ascii_case(requested)
                })
            });
            targets.extend(target(asked.unwrap_or(option)));
        }
        if targets.is_empty() {
            return Err(
                "Codex++ 本地服务的共享供应商里没有能生图的模型：登录一个 ChatGPT 账号，或给供应商加上生图模型（如 gpt-image-1）"
                    .to_string(),
            );
        }
        return Ok(targets);
    }
    if let Some(option) = all
        .iter()
        .find(|option| option.id.eq_ignore_ascii_case(wanted))
    {
        return Ok(target(option).into_iter().collect());
    }
    Err(format!(
        "生图模型 {wanted} 已不可用或所在的供应商已删除或关闭：在「工具与提示词 → MCP → 生图工具」里换一个"
    ))
}

/// 请求里写的模型名：JSON 的 `model` 字段，或 multipart 里 `model` 那一段的值。
pub fn requested_model(body: &[u8], content_type: &str) -> Option<String> {
    if content_type
        .to_ascii_lowercase()
        .starts_with("multipart/form-data")
    {
        let model = multipart_model_range(body, content_type)?;
        return std::str::from_utf8(&body[model])
            .ok()
            .map(str::trim)
            .filter(|model| !model.is_empty())
            .map(str::to_string);
    }
    serde_json::from_slice::<serde_json::Value>(body)
        .ok()?
        .get("model")?
        .as_str()
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .map(str::to_string)
}

/// 自动时这次会先用哪一项（界面上显示「自动 · xxx」）。
pub fn auto_choice(gateway: &GatewaySettings) -> Option<ImageOption> {
    let all = options(gateway);
    all.iter()
        .find(|option| option.vendor_picks)
        .or(all.first())
        .cloned()
}

/// OpenAI `gpt-image-*` 专属可选参数：Codex 内置生图工具会默认附带，
/// 但许多第三方非 OpenAI 生图模型/队列会 400 拒收（#3503）。
const OPENAI_GPT_IMAGE_ONLY_FIELDS: &[&str] = &[
    "background",
    "quality",
    "output_format",
    "output_compression",
    "moderation",
];

/// 第三方生图接口普遍接受的最小通用字段集，用于上游 400 参数拒收时的兜底重试。
const UNIVERSAL_IMAGE_FIELDS: &[&str] = &[
    "model",
    "prompt",
    "size",
    "n",
    "response_format",
    "ratio",
    "aspect_ratio",
];

/// 判断目标上游与模型是否属于 OpenAI 原生生图家族（保留全部 `gpt-image-*` 扩展参数）。
fn is_openai_image_target(relay: &RelayProfile, model: Option<&str>) -> bool {
    if is_chatgpt_account(relay) {
        return true;
    }
    let Some(model) = model else {
        return false;
    };
    let lower = model.trim().to_ascii_lowercase();
    let name = lower.rsplit('/').next().unwrap_or(&lower);
    name.starts_with("gpt-image")
        || name.starts_with("chatgpt-image")
        || name.starts_with("dall-e")
}

// Grok 官方接口用 resolution + aspect_ratio，不能把 OpenAI 的 size 发过去（#3786）。
// 只匹配实际的官方地址与 Imagine 图片模型，兼容中转仍按其原协议处理。
fn is_grok_image_target(relay: &RelayProfile, model: Option<&str>) -> bool {
    let base = if relay.upstream_base_url.trim().is_empty() {
        relay.base_url.trim()
    } else {
        relay.upstream_base_url.trim()
    };
    let official = matches!(base.trim_end_matches('/'),
        super::accounts::GROK_PROXY_BASE | "https://api.x.ai/v1" | "https://api.x.ai");
    official && model.is_some_and(|model| {
        let name = model.trim().rsplit('/').next().unwrap_or_default();
        name == "grok-imagine-image" || name.starts_with("grok-imagine-image-")
    })
}

fn grok_image_size(map: &mut serde_json::Map<String, serde_json::Value>, default_size: &str) {
    use serde_json::Value;
    let size = map.remove("size");
    let value = size.as_ref().and_then(Value::as_str).map(str::trim)
        .filter(|s| is_portable_image_size(s)).unwrap_or(default_size);
    if let Some(ratio) = map.remove("ratio") {
        map.entry("aspect_ratio").or_insert(ratio);
    }
    let dimensions = value.split_once(['x', 'X', '*']).and_then(|(w, h)| {
        Some((w.parse::<u32>().ok()?, h.parse::<u32>().ok()?))
    }).filter(|(w, h)| *w > 0 && *h > 0);
    let resolution = if let Some((w, h)) = dimensions {
        // 只映射官方支持的精确宽高比；其他比例由上游选择，不发送无效值。
        const RATIOS: &[(&str, u64, u64)] = &[
            ("1:1", 1, 1), ("16:9", 16, 9), ("9:16", 9, 16), ("4:3", 4, 3), ("3:4", 3, 4),
            ("3:2", 3, 2), ("2:3", 2, 3), ("2:1", 2, 1), ("1:2", 1, 2), ("19.5:9", 39, 18),
            ("9:19.5", 18, 39), ("20:9", 20, 9), ("9:20", 9, 20), ("21:9", 21, 9), ("5:2", 5, 2),
        ];
        if let Some((ratio, _, _)) = RATIOS.iter().find(|(_, x, y)| u64::from(w) * y == u64::from(h) * x) {
            map.entry("aspect_ratio").or_insert_with(|| Value::from(*ratio));
        }
        if w.max(h) >= 2048 { "2k" } else { "1k" }
    } else if let Some(k) = value.strip_suffix(['k', 'K']).and_then(|k| k.parse::<u32>().ok()) {
        if k >= 2 { "2k" } else { "1k" }
    } else {
        // auto 或缺省时交给上游默认值，不强制正方形。
        return;
    };
    map.entry("resolution").or_insert_with(|| Value::from(resolution));
}

/// 组装发往生图上游的请求体（不带自定义全局生图配置时的兼容入口）。
pub fn prepare_request_body(
    body: &[u8],
    content_type: &str,
    relay: &RelayProfile,
    model: Option<&str>,
) -> Vec<u8> {
    prepare_request_body_with_config(
        body,
        content_type,
        relay,
        model,
        &ImageGenerationConfig::default(),
    )
}

/// 组装发往生图上游的请求体（#3503 / #3568 / #3620）：
/// - 替换 `model` 字段（若目标显式指定了模型名）；
/// - 非 OpenAI 生图目标剥离 `gpt-image-*` 专属字段，避免 400 拒收；
/// - 应用用户配置的默认尺寸（不再把第三方 `size=auto` 写死成 `1024x1024`）、默认比例和启用的自定义扩展参数；
/// - 单次请求里显式指定的合法尺寸 / 比例 / 字段优先于全局默认值。
pub fn prepare_request_body_with_config(
    body: &[u8],
    content_type: &str,
    relay: &RelayProfile,
    model: Option<&str>,
    config: &ImageGenerationConfig,
) -> Vec<u8> {
    if content_type
        .to_ascii_lowercase()
        .starts_with("multipart/form-data")
    {
        return match model {
            Some(model) => rewrite_model(body, content_type, model),
            None => body.to_vec(),
        };
    }
    let Ok(mut value) = serde_json::from_slice::<serde_json::Value>(body) else {
        return body.to_vec();
    };
    let Some(map) = value.as_object_mut() else {
        return body.to_vec();
    };
    if let Some(model) = model {
        map.insert(
            "model".to_string(),
            serde_json::Value::String(model.to_string()),
        );
    }
    let effective_model = model.or_else(|| map.get("model").and_then(serde_json::Value::as_str));
    let is_openai = is_openai_image_target(relay, effective_model);
    let is_grok = !is_openai && is_grok_image_target(relay, effective_model);
    if !is_openai {
        for field in OPENAI_GPT_IMAGE_ONLY_FIELDS {
            map.remove(*field);
        }
        if is_grok {
            grok_image_size(map, "");
        } else {
            normalize_third_party_size(map, config.default_size.trim());
        }
    } else if !config.default_size.trim().is_empty() {
        apply_default_size_if_auto_or_missing(map, config.default_size.trim());
    }
    let default_ratio = config.default_aspect_ratio.trim();
    if !is_openai
        && !default_ratio.is_empty()
        && !map.contains_key("aspect_ratio")
        && !map.contains_key("ratio")
    {
        map.insert(
            "aspect_ratio".to_string(),
            serde_json::Value::String(default_ratio.to_string()),
        );
    }
    for param in &config.extra_params {
        if !param.enabled {
            continue;
        }
        let key = param.key.trim();
        if key.is_empty()
            || key.eq_ignore_ascii_case("model")
            || key.eq_ignore_ascii_case("prompt")
        {
            continue;
        }
        // 单次请求已显式给出该字段时不覆盖；但 `size: "auto"` 视为未指定，允许自定义参数接管。
        let existing_is_auto = key == "size"
            && map
                .get("size")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|s| s.trim().eq_ignore_ascii_case("auto"));
        if !map.contains_key(key) || existing_is_auto {
            map.insert(key.to_string(), parse_extra_param_value(&param.value));
        }
    }
    if is_grok {
        // 扩展参数也可能带 size；不得重新引入该字段或盖过本次请求的参数。
        grok_image_size(map, config.default_size.trim());
        if let Some(value) = map.get_mut("resolution")
            && let Some(text) = value.as_str()
            && (text.eq_ignore_ascii_case("1k") || text.eq_ignore_ascii_case("2k"))
        {
            *value = serde_json::Value::String(text.to_ascii_lowercase());
        }
    }
    serde_json::to_vec(&value).unwrap_or_else(|_| body.to_vec())
}

/// 解析自定义扩展参数的值：优先识别 JSON 布尔 / 数字 / 数组 / 对象，其余按纯字符串透传。
fn parse_extra_param_value(raw: &str) -> serde_json::Value {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return serde_json::Value::String(String::new());
    }
    if matches!(trimmed, "true" | "false" | "null")
        || trimmed.starts_with('{')
        || trimmed.starts_with('[')
        || trimmed.starts_with('"')
        || trimmed
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_digit() || b == b'-')
    {
        if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(trimmed) {
            return parsed;
        }
    }
    serde_json::Value::String(trimmed.to_string())
}

/// 第三方生图默认尺寸：几乎所有接口都认的 `宽x高` 写法。
const THIRD_PARTY_DEFAULT_SIZE: &str = "1024x1024";

/// OpenAI 目标在用户显式配置了默认尺寸时：仅当请求没写 size 或写的是 `auto` 时填入。
fn apply_default_size_if_auto_or_missing(
    map: &mut serde_json::Map<String, serde_json::Value>,
    configured_default: &str,
) {
    let should_fill = match map.get("size") {
        None => true,
        Some(value) => value
            .as_str()
            .is_some_and(|s| s.trim().is_empty() || s.trim().eq_ignore_ascii_case("auto")),
    };
    if should_fill {
        map.insert(
            "size".to_string(),
            serde_json::Value::String(configured_default.to_string()),
        );
    }
}

/// Codex 内置生图工具缺省时发 `size: "auto"`，这是 OpenAI 独有的取值，第三方普遍拒收
/// （如「size has invalid value "auto"; must be one of: 1K, 2K, 3K, 4K, or WIDTHxHEIGHT」，#3568）。
/// 合法的 `宽x高` 与 `1K`~`8K` 档位原样透传（用户显式要的尺寸）；其余值（auto、空串、非字符串）
/// 改写成用户配置的默认尺寸（未配置时回落 `1024x1024`）；没带 size 且用户配了默认尺寸时也自动补上（#3620）。
fn normalize_third_party_size(
    map: &mut serde_json::Map<String, serde_json::Value>,
    configured_default: &str,
) {
    let Some(size) = map.get("size") else {
        if !configured_default.is_empty() {
            map.insert(
                "size".to_string(),
                serde_json::Value::String(configured_default.to_string()),
            );
        }
        return;
    };
    if size.as_str().is_some_and(is_portable_image_size) {
        return;
    }
    let replacement = if configured_default.is_empty() {
        THIRD_PARTY_DEFAULT_SIZE
    } else {
        configured_default
    };
    map.insert(
        "size".to_string(),
        serde_json::Value::String(replacement.to_string()),
    );
}

fn is_portable_image_size(size: &str) -> bool {
    let size = size.trim();
    let digits = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
    if let Some((width, height)) = size.split_once(['x', 'X', '*']) {
        return digits(width) && digits(height);
    }
    size.strip_suffix(['K', 'k']).is_some_and(digits)
}

/// 判断上游错误是否像「拒绝了某个不支持的可选参数」（如 `background is not supported` / `unknown parameter`）。
pub fn looks_like_unsupported_param_error(status: u16, body: &[u8]) -> bool {
    if !matches!(status, 400 | 422) {
        return false;
    }
    let text = String::from_utf8_lossy(body).to_ascii_lowercase();
    let param_rejected = text.contains("is not supported")
        || text.contains("unsupported parameter")
        || text.contains("unknown parameter")
        || text.contains("unrecognized")
        || text.contains("extra inputs are not permitted")
        || text.contains("\"extra_forbidden\"")
        || text.contains("not allowed");
    if !param_rejected {
        return false;
    }
    // 排除与请求参数无关的 400（例如模型本身不支持、余额不足等）。
    !text.contains("insufficient") && !text.contains("quota") && !text.contains("balance")
}

/// 生成请求保留通用字段，带源图或遮罩的编辑请求只剥离已知的可选参数。
pub fn strip_optional_json_fields(body: &[u8], content_type: &str) -> Option<Vec<u8>> {
    strip_optional_fields_for_target(body, content_type, None, None)
}

/// 只从报错指向的字段或消息里找参数，不把上游回显的请求内容当作拒收依据。
fn rejected_edit_parameter(body: &[u8]) -> String {
    use serde_json::Value;
    let Ok(value) = serde_json::from_slice::<Value>(body) else {
        return String::from_utf8_lossy(body).to_ascii_lowercase();
    };
    if let Some(param) = value
        .pointer("/error/param")
        .or_else(|| value.get("param"))
        .and_then(Value::as_str)
        .filter(|name| !name.trim().is_empty())
    {
        return param.to_ascii_lowercase();
    }
    if let Some(details) = value["detail"].as_array() {
        return details
            .iter()
            .filter(|entry| entry["type"] == "extra_forbidden")
            .filter_map(|entry| entry["loc"].as_array()?.last()?.as_str())
            .collect::<Vec<_>>()
            .join(" ")
            .to_ascii_lowercase();
    }
    value
        .pointer("/error/message")
        .and_then(Value::as_str)
        .or_else(|| value["message"].as_str())
        .or_else(|| value["error"].as_str())
        .or_else(|| value["detail"].as_str())
        .or_else(|| value.as_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
}

pub(super) fn strip_optional_fields_for_target(
    body: &[u8],
    content_type: &str,
    relay: Option<&RelayProfile>,
    edit_error: Option<&[u8]>,
) -> Option<Vec<u8>> {
    if content_type
        .to_ascii_lowercase()
        .starts_with("multipart/form-data")
    {
        return None;
    }
    let mut value = serde_json::from_slice::<serde_json::Value>(body).ok()?;
    let map = value.as_object_mut()?;
    let before = map.len();
    if edit_error.is_some()
        || ["image", "images", "mask"]
            .iter()
            .any(|key| map.contains_key(*key))
    {
        // 编辑请求的图片、遮罩及供应商自定义引用必须一起保留，只退掉被点名的可选参数。
        let error = edit_error.map(rejected_edit_parameter);
        for &field in OPENAI_GPT_IMAGE_ONLY_FIELDS
            .iter()
            .chain(&["style", "input_fidelity"])
        {
            if error.as_ref().is_none_or(|text| {
                text.split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                    .any(|word| word == field)
            }) {
                map.remove(field);
            }
        }
    } else {
        let grok = relay.is_some_and(|relay| {
            is_grok_image_target(relay, map.get("model").and_then(|v| v.as_str()))
        });
        map.retain(|key, _| {
            UNIVERSAL_IMAGE_FIELDS.contains(&key.as_str()) || (grok && key == "resolution")
        });
    }
    if map.len() == before {
        return None;
    }
    serde_json::to_vec(&value).ok()
}

/// 请求里的模型名换成选中的生图模型。JSON 改 `model` 字段；multipart（edits）
/// 改 `model` 那一段的值，没有这一段就不动（上游按自己的默认模型画）。
pub fn rewrite_model(body: &[u8], content_type: &str, model: &str) -> Vec<u8> {
    if content_type
        .to_ascii_lowercase()
        .starts_with("multipart/form-data")
    {
        let Some(range) = multipart_model_range(body, content_type) else {
            return body.to_vec();
        };
        let mut out = Vec::with_capacity(body.len() + model.len());
        out.extend_from_slice(&body[..range.start]);
        out.extend_from_slice(model.as_bytes());
        out.extend_from_slice(&body[range.end..]);
        return out;
    }
    match serde_json::from_slice::<serde_json::Value>(body) {
        Ok(mut value) if value.is_object() => {
            value["model"] = serde_json::Value::String(model.to_string());
            serde_json::to_vec(&value).unwrap_or_else(|_| body.to_vec())
        }
        _ => body.to_vec(),
    }
}

fn multipart_model_range(body: &[u8], content_type: &str) -> Option<std::ops::Range<usize>> {
    let mut boundaries = multipart_parameters(content_type)
        .filter_map(|(key, value)| key.eq_ignore_ascii_case("boundary").then_some(value));
    let boundary = boundaries.next()?;
    if boundaries.next().is_some()
        || !(1..=70).contains(&boundary.len())
        || boundary.contains(['\r', '\n', '"'])
    {
        return None;
    }
    let marker = format!("\r\n--{boundary}");
    let mut offset = body
        .starts_with(&marker.as_bytes()[2..])
        .then_some(marker.len() - 2)?;
    while body[offset..].starts_with(b"\r\n") {
        let start = offset + 2;
        // 只认完整边界行。上传内容里可能出现同名字段或边界前缀。
        let end = body[start..]
            .windows(marker.len())
            .enumerate()
            .find_map(|(index, bytes)| {
                if bytes != marker.as_bytes() {
                    return None;
                }
                let tail = &body[start + index + marker.len()..];
                (tail.starts_with(b"\r\n") || tail == b"--" || tail.starts_with(b"--\r\n"))
                    .then_some(start + index)
            })?;
        let part = &body[start..end];
        let headers_end = part.windows(4).position(|bytes| bytes == b"\r\n\r\n")?;
        let headers = std::str::from_utf8(&part[..headers_end]).ok()?;
        let mut dispositions = headers.lines().filter_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.trim()
                .eq_ignore_ascii_case("content-disposition")
                .then_some(value)
        });
        if let Some(disposition) = dispositions.next()
            && dispositions.next().is_none()
            && is_model_disposition(disposition)
        {
            return Some(start + headers_end + 4..end);
        }
        offset = end + marker.len();
    }
    None
}

/// 参数分隔符只能出现在引号外，避免把文件名或扩展参数里的一段文字当成独立字段。
fn multipart_parameters(header: &str) -> impl Iterator<Item = (&str, &str)> {
    let mut quoted = false;
    let mut escaped = false;
    header
        .split(move |ch| {
            if escaped {
                escaped = false;
            } else if quoted && ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                quoted = !quoted;
            } else if ch == ';' && !quoted {
                return true;
            }
            false
        })
        .skip(1)
        .filter_map(|param| {
            let (name, value) = param.split_once('=')?;
            let value = value.trim();
            let unquoted = value
                .strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
                .unwrap_or(value);
            Some((name.trim(), unquoted))
        })
}

fn is_model_disposition(disposition: &str) -> bool {
    if !disposition
        .split(';')
        .next()
        .is_some_and(|kind| kind.trim().eq_ignore_ascii_case("form-data"))
    {
        return false;
    }
    let mut name = None;
    for (key, value) in multipart_parameters(disposition) {
        if key.eq_ignore_ascii_case("filename") || key.eq_ignore_ascii_case("filename*") {
            return false;
        }
        if key.eq_ignore_ascii_case("name") && name.replace(value).is_some() {
            return false;
        }
    }
    name == Some("model")
}

/// 单次生图响应最多内联下载的图片张数上限，避免超大 `data[]` 触发放大攻击。
const MAX_INLINE_IMAGE_URLS: usize = 16;
/// 单张内联下载图片的最大字节数（32 MiB），防止无界 `response.bytes()` 导致 OOM。
const MAX_INLINE_IMAGE_BYTES: usize = 32 * 1024 * 1024;

/// 规范化 IPv4/IPv6（含 IPv4-mapped IPv6）并拦截本机、私网、链路本地、CGNAT、ULA 等非公网地址。
fn is_blocked_image_ip(ip: std::net::IpAddr) -> bool {
    match ip.to_canonical() {
        std::net::IpAddr::V4(v4) => {
            v4.is_loopback()
                || v4.is_unspecified()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_multicast()
                || v4.is_broadcast()
                || v4.is_documentation()
                || v4.octets()[0] == 0
                || (v4.octets()[0] == 100 && (64..=127).contains(&v4.octets()[1]))
        }
        std::net::IpAddr::V6(v6) => {
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (v6.segments()[0] & 0xfe00) == 0xfc00
                || (v6.segments()[0] & 0xffc0) == 0xfe80
        }
    }
}

fn is_blocked_image_host(host: &str) -> bool {
    let normalized = host
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if normalized.is_empty()
        || normalized == "localhost"
        || normalized.ends_with(".localhost")
        || normalized.ends_with(".local")
        || normalized.ends_with(".internal")
    {
        return true;
    }
    normalized
        .parse::<std::net::IpAddr>()
        .is_ok_and(is_blocked_image_ip)
}

fn validate_image_url(raw: &str) -> Option<reqwest::Url> {
    let url = reqwest::Url::parse(raw.trim()).ok()?;
    if url.scheme() != "https" || !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    let host = url.host_str()?;
    if is_blocked_image_host(host) {
        return None;
    }
    Some(url)
}

fn has_env_proxy() -> bool {
    ["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"]
        .into_iter()
        .any(|name| {
            std::env::var(name)
                .ok()
                .is_some_and(|val| !val.trim().is_empty())
        })
}

/// 构造生图 URL 内联下载专用 client：禁用重定向（防 302 跳转至内网/非 HTTPS），沿用该供应商的代理与 CA 设置。
pub(crate) fn image_download_client_for_relay(
    relay: &RelayProfile,
) -> anyhow::Result<reqwest::Client> {
    let ua = if relay.user_agent.trim().is_empty() {
        format!("CodexPlusPlus/{}", env!("CARGO_PKG_VERSION"))
    } else {
        relay.user_agent.trim().to_string()
    };
    let mut builder = reqwest::Client::builder()
        .user_agent(ua)
        .connect_timeout(std::time::Duration::from_secs(15))
        .timeout(std::time::Duration::from_secs(120))
        .redirect(reqwest::redirect::Policy::none());
    if let Some(proxy) = crate::relay_proxy::proxy_for_relay(relay) {
        if crate::relay_proxy::is_direct_proxy(&proxy) {
            builder = builder.no_proxy();
        } else {
            builder = builder.proxy(
                reqwest::Proxy::all(proxy.as_str())?
                    .no_proxy(reqwest::NoProxy::from_string(
                        &crate::relay_proxy::proxy_no_proxy_for_relay(relay, false),
                    )),
            );
        }
    }
    Ok(crate::http_client::apply_configured_ca_certificate(builder)?.build()?)
}

/// 生图返回里只给了链接（`url`）、没给图片数据（`b64_json`）的，把图下载下来补成 `b64_json`。
/// Codex 只认 `b64_json`（缺了会报 missing field `b64_json`），而不少中转站默认返回链接。
/// `data:` 链接直接取出里面的数据；仅允许 `https://` 非私网目标并限制张数与体积，下载失败的那张原样保留。
pub async fn inline_image_urls(body: Vec<u8>, client: &reqwest::Client) -> Vec<u8> {
    let Ok(mut value) = serde_json::from_slice::<serde_json::Value>(&body) else {
        return body;
    };
    let Some(items) = value
        .get_mut("data")
        .and_then(serde_json::Value::as_array_mut)
    else {
        return body;
    };
    let mut changed = false;
    let mut inlined = 0usize;
    for item in items.iter_mut() {
        if inlined >= MAX_INLINE_IMAGE_URLS {
            break;
        }
        let has_data = item
            .get("b64_json")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|data| !data.is_empty());
        let Some(url) = item.get("url").and_then(serde_json::Value::as_str) else {
            continue;
        };
        if has_data {
            continue;
        }
        inlined += 1;
        let data = if let Some(rest) = url.strip_prefix("data:") {
            rest.split_once(";base64,")
                .filter(|(_, data)| data.len() <= MAX_INLINE_IMAGE_BYTES.saturating_mul(4) / 3 + 4)
                .map(|(_, data)| data.to_string())
        } else {
            download_base64(client, url).await
        };
        if let Some(data) = data {
            item["b64_json"] = serde_json::Value::String(data);
            changed = true;
        }
    }
    if !changed {
        return body;
    }
    serde_json::to_vec(&value).unwrap_or(body)
}

/// 有些上游用 2xx 返回错误或空结果。保留原始错误体，不把这类结果当成成功的图片。
fn image_response_error(value: &serde_json::Value) -> Option<String> {
    if let Some(error) = value.get("error").filter(|error| !error.is_null()) {
        let message = error.get("message").and_then(serde_json::Value::as_str)
            .or_else(|| error.as_str())
            .unwrap_or("上游返回生图错误");
        return Some(message.chars().take(460).collect());
    }
    if value.get("data").and_then(serde_json::Value::as_array).is_some_and(Vec::is_empty) {
        return Some("上游没有返回图片（data 为空）".into());
    }
    None
}

/// OpenAI Images API 兼容补齐（#3907）：Codex 内置 `image_gen` 解码器要求顶层整数 `created`（Unix 秒），
/// 而 Grok Imagine 等上游的 2xx JSON 响应只返回 `data` / `usage`、缺少 `created` 或为 `null`。
/// 仅对包含数组 `data` 的 JSON 对象生效；已有非 null `created` 或非 JSON 内容原样返回。
pub fn ensure_openai_image_created(mut body: Vec<u8>) -> Vec<u8> {
    normalize_image_response(&mut body);
    body
}

/// 生图正文可能含数十 MiB 的 base64。用一次解析完成业务判错和 created 兼容处理。
pub(crate) fn normalize_image_response(body: &mut Vec<u8>) -> Option<String> {
    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    normalize_image_response_at(body, now_secs)
}

fn normalize_image_response_at(body: &mut Vec<u8>, now_secs: u64) -> Option<String> {
    let mut value = serde_json::from_slice::<serde_json::Value>(body).ok()?;
    if let Some(message) = image_response_error(&value) {
        return Some(message);
    }
    let map = value.as_object_mut()?;
    if map.get("data").is_some_and(serde_json::Value::is_array)
        && matches!(map.get("created"), None | Some(serde_json::Value::Null))
    {
        map.insert("created".to_string(), serde_json::Value::from(now_secs));
        *body = serde_json::to_vec(&value).ok()?;
    }
    None
}

async fn read_capped_base64(mut response: reqwest::Response, max_bytes: usize) -> Option<String> {
    use base64::Engine;
    if !response.status().is_success() {
        return None;
    }
    if response
        .content_length()
        .is_some_and(|len| len > max_bytes as u64)
    {
        return None;
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if chunk.len() > max_bytes.saturating_sub(bytes.len()) {
            return None;
        }
        bytes.extend_from_slice(&chunk);
    }
    Some(base64::engine::general_purpose::STANDARD.encode(bytes))
}

async fn download_base64(client: &reqwest::Client, url: &str) -> Option<String> {
    let parsed = validate_image_url(url)?;
    let host = parsed.host_str()?;
    let trimmed_host = host.trim_start_matches('[').trim_end_matches(']');
    if trimmed_host.parse::<std::net::IpAddr>().is_err() {
        let port = parsed.port_or_known_default().unwrap_or(443);
        match tokio::net::lookup_host((trimmed_host, port)).await {
            Ok(addrs) => {
                let mut any = false;
                for addr in addrs {
                    any = true;
                    if is_blocked_image_ip(addr.ip()) {
                        return None;
                    }
                }
                if !any && !has_env_proxy() {
                    return None;
                }
            }
            Err(_) => {
                if !has_env_proxy() {
                    return None;
                }
            }
        }
    }
    let response = client
        .get(parsed)
        .timeout(std::time::Duration::from_secs(120))
        .send()
        .await
        .ok()?;
    // 纵深防御：即使调用方传入了允许重定向的 client，也拒绝跳转到非 https 或内网目标。
    if validate_image_url(response.url().as_str()).is_none() {
        return None;
    }
    read_capped_base64(response, MAX_INLINE_IMAGE_BYTES).await
}

/// 这个上游答复是否该换下一家再试：鉴权失败、限流、上游出错。
pub fn should_try_next(status: u16) -> bool {
    matches!(status, 401 | 403 | 404 | 429) || status >= 500
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gateway::store::GatewayProvider;

    fn provider(id: &str, models: &str) -> GatewayProvider {
        GatewayProvider {
            linked_codex_relay: None,
            owner: String::new(),
            enabled: true,
            source: String::new(),
            price: None,
            model_prices: Default::default(),
            proxy: String::new(), proxy_profile_id: String::new(),
            key_rpm: None,
            key_concurrency: None,
            upstream_new: Vec::new(),
            upstream_gone: Vec::new(),
            models_checked_at_ms: 0,
            newapi_access: None,
            subscription_policy: None,
            upstream_meta: Default::default(),
            upstream_reasoning: None,
            auto_compact: Default::default(),
            model_windows: Default::default(),
            context_window: None,
            max_output_tokens: None,
            model_max_output_tokens: Default::default(),
            relay: RelayProfile {
                id: id.to_string(),
                name: id.to_string(),
                base_url: format!("https://{id}.test/v1"),
                api_key: format!("sk-{id}"),
                model: models.lines().next().unwrap_or_default().to_string(),
                model_list: models.to_string(),
                ..RelayProfile::default()
            },
            extra: Default::default(),
            credentials: Default::default(),
        }
    }

    #[test]
    fn image_models_are_told_apart_by_name() {
        for model in [
            "gpt-image-1",
            "openai/dall-e-3",
            "imagen-4.0",
            "FLUX.1-dev",
            "doubao-seedream-4-0",
        ] {
            assert!(is_image_model(model), "{model}");
        }
        for model in ["gpt-5.5", "deepseek-v4-pro", "kimi-k3", "claude-opus-5-5"] {
            assert!(!is_image_model(model), "{model}");
        }
    }

    #[test]
    fn auto_tries_every_provider_with_an_image_model_in_pool_order() {
        let gateway = GatewaySettings {
            providers: vec![
                provider("ds", "deepseek-v4-pro"),
                provider("oa", "gpt-5.5\ngpt-image-1"),
                provider("sf", "flux-1-schnell"),
            ],
            ..GatewaySettings::default()
        };
        let picked: Vec<(String, Option<String>)> = targets(&gateway, &ToolId::Codex, None)
            .unwrap()
            .into_iter()
            .map(|target| (target.relay.id, target.model))
            .collect();
        assert_eq!(
            picked,
            [
                ("oa".to_string(), Some("gpt-image-1".to_string())),
                ("sf".to_string(), Some("flux-1-schnell".to_string())),
            ]
        );
        assert_eq!(auto_choice(&gateway).unwrap().id, "oa/gpt-image-1");
    }

    #[test]
    fn picked_off_or_missing_models_explain_themselves() {
        let mut gateway = GatewaySettings {
            providers: vec![provider("ds", "deepseek-v4-pro")],
            ..GatewaySettings::default()
        };
        let codex = ToolId::Codex;
        let pick = |gateway: &mut GatewaySettings, value: &str| {
            gateway
                .image_models
                .insert("codex".to_string(), value.to_string());
        };
        assert!(
            targets(&gateway, &codex, None)
                .unwrap_err()
                .contains("没有能生图的模型")
        );
        pick(&mut gateway, IMAGE_OFF);
        assert!(
            targets(&gateway, &codex, None)
                .unwrap_err()
                .contains("已关闭")
        );
        // 关的是 Codex 的，别的 Agent 不受影响（仍是自动，池里没有就报没有）。
        assert!(
            targets(&gateway, &ToolId::Grok, None)
                .unwrap_err()
                .contains("没有能生图的模型")
        );
        pick(&mut gateway, "gone/gpt-image-1");
        assert!(
            targets(&gateway, &codex, None)
                .unwrap_err()
                .contains("已删除或关闭")
        );
        // 旧绑定不得把未声明的模型发给同名重建的纯文本供应商。
        pick(&mut gateway, "ds/my-painter");
        assert!(targets(&gateway, &codex, None).is_err());
        pick(&mut gateway, "ds/gpt-image-1");
        assert!(targets(&gateway, &codex, None).is_err());
    }

    #[test]
    fn auto_respects_agent_pool_and_removed_explicit_choices_stay_disabled() {
        let mut gateway = GatewaySettings {
            providers: vec![provider("x", "gpt-image-1"), provider("y", "gpt-image-1")],
            ..Default::default()
        };
        gateway.bindings.entry("grok".to_string()).or_default().pool_exclude.push("x".into());
        let picked = targets(&gateway, &ToolId::Grok, None).unwrap();
        assert_eq!(picked.len(), 1);
        assert_eq!(picked[0].relay.id, "y");
        assert_eq!(targets(&gateway, &ToolId::Codex, None).unwrap()[0].relay.id, "x");
        gateway.image_models.insert("grok".into(), "x/gpt-image-1".into());
        gateway.image_models.insert("claude".into(), "y/gpt-image-1".into());
        assert_eq!(targets(&gateway, &ToolId::Grok, None).unwrap()[0].relay.id, "x");
        assert!(crate::gateway::apply::forget_provider_in(&mut gateway, "x"));
        gateway.providers.push(provider("x", "gpt-image-1"));
        assert_eq!(gateway.image_model_for(&ToolId::Grok), IMAGE_OFF);
        assert!(targets(&gateway, &ToolId::Grok, None).is_err());
        assert_eq!(gateway.image_model_for(&ToolId::Claude), "y/gpt-image-1");
    }

    #[test]
    fn image_error_and_empty_results_never_get_a_created_timestamp() {
        for value in [
            serde_json::json!({"error":{"message":"mock busy"},"data":[{}]}),
            serde_json::json!({"data":[]}),
        ] {
            let body = serde_json::to_vec(&value).unwrap();
            let mut answer = body.clone();
            assert!(normalize_image_response_at(&mut answer, 123).is_some());
            assert_eq!(answer, body);
        }
    }

    #[test]
    fn auto_tries_each_provider_once_and_keeps_the_model_asked_for() {
        let gateway = GatewaySettings {
            providers: vec![
                provider(
                    "jo",
                    "gpt-6.1-sol\ngpt-image-2-4k\ngpt-image-2\ngpt-image-2.5-flare",
                ),
                provider("sf", "flux-1-schnell\nflux-1-dev"),
            ],
            ..GatewaySettings::default()
        };
        let picked: Vec<(String, Option<String>)> =
            targets(&gateway, &ToolId::Codex, Some("GPT-Image-2"))
                .unwrap()
                .into_iter()
                .map(|target| (target.relay.id, target.model))
                .collect();
        assert_eq!(
            picked,
            [
                ("jo".to_string(), Some("gpt-image-2".to_string())),
                ("sf".to_string(), Some("flux-1-schnell".to_string())),
            ],
            "每家一次；有请求里写的就用它，没有用这家的第一个"
        );
    }

    #[test]
    fn requested_model_is_read_from_json_and_multipart() {
        assert_eq!(
            requested_model(br#"{"model":"gpt-image-2"}"#, "application/json").as_deref(),
            Some("gpt-image-2")
        );
        let multipart = b"--b\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\ngpt-image-2\r\n--b--\r\n";
        assert_eq!(
            requested_model(multipart, "multipart/form-data; boundary=b").as_deref(),
            Some("gpt-image-2")
        );
        assert_eq!(requested_model(b"{}", "application/json"), None);
    }

    #[tokio::test]
    async fn url_only_images_get_their_data_inlined() {
        use base64::Engine;
        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = server.local_addr().unwrap();
        let accept_task = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            for _ in 0..3 {
                let Ok((mut stream, _)) = server.accept().await else {
                    break;
                };
                let mut buffer = [0u8; 1024];
                let n = stream.read(&mut buffer).await.unwrap_or(0);
                let head = String::from_utf8_lossy(&buffer[..n]);
                if head.starts_with("GET /small.png ") {
                    let _ = stream
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n4\r\nPNG!\r\n0\r\n\r\n",
                        )
                        .await;
                } else if head.starts_with("GET /big.png ") {
                    let _ = stream
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\na\r\n0123456789\r\n0\r\n\r\n",
                        )
                        .await;
                } else if head.starts_with("GET /redir ") {
                    let _ = stream
                        .write_all(
                            b"HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1/secret\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .await;
                }
            }
        });

        // 1. data: 链接与已有 b64_json 正常处理，而 http:// 或内网/回环 URL 必须被拦截不内联。
        let body = serde_json::json!({ "data": [
            { "url": format!("http://{address}/small.png") },
            { "url": "https://127.0.0.1/cat.png" },
            { "url": "https://[::ffff:169.254.169.254]/latest/meta-data" },
            { "url": "data:image/png;base64,QUJD" },
            { "b64_json": "already", "url": "http://unused" }
        ]});
        let no_redir_client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let out = inline_image_urls(serde_json::to_vec(&body).unwrap(), &no_redir_client).await;
        let value: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert!(value["data"][0].get("b64_json").is_none(), "http:// 回环地址必须被拒绝");
        assert!(value["data"][1].get("b64_json").is_none(), "https://127.0.0.1 必须被拒绝");
        assert!(value["data"][2].get("b64_json").is_none(), "IPv4-mapped link-local 必须被拒绝");
        assert_eq!(value["data"][3]["b64_json"], "QUJD");
        assert_eq!(value["data"][4]["b64_json"], "already");
        // 不是 JSON 的原样返回。
        assert_eq!(
            inline_image_urls(b"oops".to_vec(), &no_redir_client).await,
            b"oops"
        );

        // 2. 流式限长读取与禁止重定向验证。
        let resp_ok = no_redir_client
            .get(format!("http://{address}/small.png"))
            .send()
            .await
            .unwrap();
        assert_eq!(
            read_capped_base64(resp_ok, 8).await.as_deref(),
            Some(base64::engine::general_purpose::STANDARD.encode(b"PNG!").as_str())
        );
        let resp_big = no_redir_client
            .get(format!("http://{address}/big.png"))
            .send()
            .await
            .unwrap();
        assert_eq!(read_capped_base64(resp_big, 8).await, None, "超过字节上限必须丢弃");
        let resp_redir = no_redir_client
            .get(format!("http://{address}/redir"))
            .send()
            .await
            .unwrap();
        assert_eq!(read_capped_base64(resp_redir, 8).await, None, "302 重定向不得视为成功下载");

        // 3. data[] 超过 MAX_INLINE_IMAGE_URLS 张时截断处理。
        let many: Vec<_> = (0..MAX_INLINE_IMAGE_URLS + 2)
            .map(|_| serde_json::json!({ "url": "data:image/png;base64,QUJD" }))
            .collect();
        let capped_out = inline_image_urls(
            serde_json::to_vec(&serde_json::json!({ "data": many })).unwrap(),
            &no_redir_client,
        )
        .await;
        let capped_val: serde_json::Value = serde_json::from_slice(&capped_out).unwrap();
        let inlined_count = capped_val["data"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|item| item.get("b64_json").is_some())
            .count();
        assert_eq!(inlined_count, MAX_INLINE_IMAGE_URLS);

        accept_task.await.unwrap();
    }

    #[test]
    fn validate_image_url_allows_public_https_and_blocks_ssrf_targets() {
        assert!(validate_image_url("https://cdn.example.com/img.png").is_some());
        for blocked in [
            "http://cdn.example.com/img.png",
            "file:///etc/passwd",
            "https://user:pass@cdn.example.com/img.png",
            "https://localhost/img.png",
            "https://foo.localhost/img.png",
            "https://127.0.0.1/img.png",
            "https://10.0.0.1/img.png",
            "https://169.254.169.254/latest/meta-data",
            "https://100.64.0.1/img.png",
            "https://[::1]/img.png",
            "https://[::ffff:127.0.0.1]/img.png",
            "https://[::ffff:169.254.169.254]/img.png",
            "https://[::ffff:10.0.0.1]/img.png",
            "https://[fe80::1]/img.png",
            "https://[fc00::1]/img.png",
        ] {
            assert!(
                validate_image_url(blocked).is_none(),
                "SSRF URL should be rejected: {blocked}"
            );
        }
    }

    #[test]
    fn model_is_rewritten_in_json_and_multipart_bodies() {
        let json = rewrite_model(
            br#"{"model":"gpt-image-2","prompt":"cat"}"#,
            "application/json",
            "flux-1",
        );
        let value: serde_json::Value = serde_json::from_slice(&json).unwrap();
        assert_eq!(value["model"], "flux-1");
        assert_eq!(value["prompt"], "cat");

        let multipart = b"--b\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\ngpt-image-2\r\n--b\r\nContent-Disposition: form-data; name=\"prompt\"\r\n\r\ncat\r\n--b--\r\n";
        let out = rewrite_model(multipart, "multipart/form-data; boundary=b", "flux-1");
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("name=\"model\"\r\n\r\nflux-1\r\n--b"));
        assert!(text.contains("cat"));
    }

    #[test]
    fn prepare_request_body_strips_openai_fields_for_non_openai_models() {
        let mut third_party = RelayProfile::default();
        third_party.id = "agnes-ai".into();
        third_party.base_url = "https://example.com/v1".into();

        let body = serde_json::to_vec(&serde_json::json!({
            "model": "gpt-image-2",
            "prompt": "a cute cat",
            "size": "1024x1024",
            "ratio": "1:1",
            "background": "transparent",
            "quality": "high",
            "output_format": "png",
            "output_compression": 80,
            "moderation": "auto"
        }))
        .unwrap();

        let rewritten = prepare_request_body(
            &body,
            "application/json",
            &third_party,
            Some("agnes-image-2.5-flash"),
        );
        let value: serde_json::Value = serde_json::from_slice(&rewritten).unwrap();
        assert_eq!(value["model"], "agnes-image-2.5-flash");
        assert_eq!(value["prompt"], "a cute cat");
        assert_eq!(value["size"], "1024x1024");
        assert_eq!(value["ratio"], "1:1");
        assert!(value.get("background").is_none());
        assert!(value.get("quality").is_none());
        assert!(value.get("output_format").is_none());
        assert!(value.get("output_compression").is_none());
        assert!(value.get("moderation").is_none());

        // OpenAI 原生生图模型保留这些参数。
        let kept = prepare_request_body(
            &body,
            "application/json",
            &third_party,
            Some("gpt-image-1"),
        );
        let kept_value: serde_json::Value = serde_json::from_slice(&kept).unwrap();
        assert_eq!(kept_value["model"], "gpt-image-1");
        assert_eq!(kept_value["background"], "transparent");
        assert_eq!(kept_value["quality"], "high");
    }

    #[test]
    fn grok_imagine_maps_size_only_for_official_targets() {
        use serde_json::{Value, json};
        let model = "grok-imagine-image-2.0";
        let mut relay = provider("custom", model).relay;
        let prepare = |relay: &RelayProfile, model: &str, body: Value, config: &ImageGenerationConfig| {
            let result = prepare_request_body_with_config(
                &serde_json::to_vec(&body).unwrap(), "application/json", relay, Some(model), config,
            );
            serde_json::from_slice::<Value>(&result).unwrap()
        };
        let defaults = ImageGenerationConfig::default();
        let input = json!({"prompt":"test", "size":"1536x1024", "quality":"high"});
        let unchanged = prepare(&relay, model, input.clone(), &defaults);
        assert_eq!(unchanged["size"], "1536x1024");
        assert!(unchanged.get("resolution").is_none());
        relay.base_url = super::super::accounts::GROK_PROXY_BASE.into();
        relay.auth_contents = json!({"codex_plus_account":"grok"}).to_string();
        let prepared = prepare(&relay, model, input.clone(), &defaults);
        assert_eq!(prepared, json!({"model": model, "prompt":"test", "resolution":"1k", "aspect_ratio":"3:2"}));
        let config = ImageGenerationConfig {
            default_size: "2K".into(), default_aspect_ratio: "16:9".into(), ..Default::default()
        };
        let auto = prepare(&relay, model, json!({"size":"auto"}), &config);
        assert_eq!(auto["resolution"], "2k");
        assert_eq!(auto["aspect_ratio"], "16:9");
        assert!(auto.get("size").is_none());
        let explicit = prepare(&relay, model, json!({"size":"2048x1024", "aspect_ratio":"9:16", "resolution":"1k"}), &config);
        assert_eq!(explicit["resolution"], "1k");
        assert_eq!(explicit["aspect_ratio"], "9:16");
        let image = prepare(&relay, model, json!({"size":"1024x1536"}), &config);
        assert_eq!(image["aspect_ratio"], "2:3");
        let auto = prepare(&relay, model, json!({"size":"auto"}), &defaults);
        assert!(auto.get("size").is_none() && auto.get("aspect_ratio").is_none());
        assert_eq!(prepare(&relay, "gpt-image-2", input.clone(), &defaults)["size"], "1536x1024");
        let extra = br#"{"model":"grok-imagine-image-2.0","prompt":"cat","resolution":"2k","style":"vivid"}"#;
        let retry = strip_optional_fields_for_target(extra, "application/json", Some(&relay), None)
            .unwrap();
        let stripped: Value = serde_json::from_slice(&retry).unwrap();
        assert_eq!(stripped["resolution"], "2k");
        assert!(stripped.get("style").is_none());
        assert!(
            strip_optional_fields_for_target(&retry, "application/json", Some(&relay), None)
                .is_none()
        );
        relay.auth_contents.clear();
        relay.base_url = "https://api.x.ai/v1/".into();
        let api = prepare(&relay, model, json!({"size":"2048x1024"}), &defaults);
        assert_eq!(api["resolution"], "2k");
        assert_eq!(api["aspect_ratio"], "2:1");
        relay.base_url = "https://api.x.ai.example.com/v1".into();
        assert_eq!(prepare(&relay, model, input, &defaults)["size"], "1536x1024");
    }

    #[test]
    fn third_party_size_auto_becomes_a_portable_default() {
        let mut third_party = RelayProfile::default();
        third_party.id = "third".into();
        third_party.base_url = "https://example.com/v1".into();
        let size_of = |size: serde_json::Value, model: &str| {
            let body = serde_json::to_vec(&serde_json::json!({"prompt": "cat", "size": size})).unwrap();
            let out = prepare_request_body(&body, "application/json", &third_party, Some(model));
            serde_json::from_slice::<serde_json::Value>(&out).unwrap()["size"].clone()
        };
        assert_eq!(size_of("auto".into(), "seedream-4"), "1024x1024");
        assert_eq!(size_of("".into(), "seedream-4"), "1024x1024");
        assert_eq!(size_of(serde_json::Value::Null, "seedream-4"), "1024x1024");
        // 用户显式指定的合法尺寸原样透传。
        assert_eq!(size_of("2K".into(), "seedream-4"), "2K");
        assert_eq!(size_of("1536x1024".into(), "seedream-4"), "1536x1024");
        // OpenAI 生图模型认 auto，不改。
        assert_eq!(size_of("auto".into(), "gpt-image-1"), "auto");
        // 没带 size 的不补。
        let body = br#"{"prompt":"cat"}"#;
        let out = prepare_request_body(body, "application/json", &third_party, Some("seedream-4"));
        assert!(serde_json::from_slice::<serde_json::Value>(&out).unwrap().get("size").is_none());
    }

    #[test]
    fn image_edits_keep_inputs_and_only_retry_rejected_options() {
        use serde_json::{Value, json};
        for input in [
            json!({"image":"source"}),
            json!({"images":[{"file_id":"source"}]}),
        ] {
            let mut edit = json!({
                "model":"img","prompt":"change","mask":{"file_id":"mask"},
                "quality":"high","background":"auto","vendor_ref":"asset"
            });
            edit.as_object_mut()
                .unwrap()
                .extend(input.as_object().unwrap().clone());
            let body = serde_json::to_vec(&edit).unwrap();
            let retry = strip_optional_fields_for_target(
                &body, "application/json", None,
                Some(br#"{"error":{"param":"quality","message":"Unknown parameter; background supported"}}"#),
            ).unwrap();
            edit.as_object_mut().unwrap().remove("quality");
            assert_eq!(serde_json::from_slice::<Value>(&retry).unwrap(), edit);
            let rejected = br#"{"detail":[{"type":"extra_forbidden","loc":["body","quality"],"input":"background"}]}"#;
            assert!(looks_like_unsupported_param_error(422, rejected));
            let retry =
                strip_optional_fields_for_target(&body, "application/json", None, Some(rejected))
                    .unwrap();
            assert_eq!(serde_json::from_slice::<Value>(&retry).unwrap(), edit);
            let echo =
                br#"{"error":{"message":"Unknown parameter: mask"},"request":{"quality":"high"}}"#;
            assert!(
                strip_optional_fields_for_target(&body, "application/json", None, Some(echo))
                    .is_none()
            );
            assert!(
                strip_optional_fields_for_target(
                    &body,
                    "application/json",
                    None,
                    Some(b"mask is not supported")
                )
                .is_none()
            );
            let generic = strip_optional_json_fields(&body, "application/json").unwrap();
            edit.as_object_mut().unwrap().remove("background");
            assert_eq!(serde_json::from_slice::<Value>(&generic).unwrap(), edit);
        }
    }

    #[test]
    fn multipart_model_ignores_file_name_and_binary_payload() {
        let content_type = "multipart/form-data; boundary=\"sample\"";
        let file = b"--sample\r\nContent-Disposition: form-data; name=\"image\"; filename=\"model\"\r\n\r\n\xffBYTES\r\n--sample-x\r\nname=\"model\"\r\n\r\npayload";
        let model = b"\r\n--sample\r\ncontent-disposition: form-data; NAME = \"model\"\r\n\r\n";
        let end = b"\r\n--sample--\r\n";
        let input = [file.as_slice(), model, b"old", end].concat();
        assert_eq!(
            requested_model(&input, content_type).as_deref(),
            Some("old")
        );
        assert_eq!(
            rewrite_model(&input, content_type, "new-model"),
            [file.as_slice(), model, b"new-model", end].concat()
        );
        let file_only = [file.as_slice(), end].concat();
        assert_eq!(requested_model(&file_only, content_type), None);
        assert_eq!(rewrite_model(&file_only, content_type, "new"), file_only);
        assert_eq!(
            requested_model(&input, "multipart/form-data; boundary=wrong"),
            None
        );
        for disposition in [
            r#"form-data; name="image"; name="model""#,
            r#"form-data; name="model"; filename*=utf-8''data.png"#,
            r#"form-data; comment="text; name=model; end""#,
        ] {
            let body = format!(
                "--sample\r\nContent-Disposition: {disposition}\r\n\r\nBYTES\r\n--sample--"
            );
            assert_eq!(requested_model(body.as_bytes(), content_type), None);
            assert_eq!(
                rewrite_model(body.as_bytes(), content_type, "new"),
                body.as_bytes()
            );
        }
    }

    #[test]
    fn unsupported_param_detection_and_minimal_fallback_work() {
        assert!(looks_like_unsupported_param_error(
            400,
            br#"{"error":{"message":"background is not supported by text image queue","type":"invalid_request"}}"#
        ));
        assert!(looks_like_unsupported_param_error(
            400,
            br#"{"error":{"message":"Unknown parameter: 'style'"}}"#
        ));
        assert!(!looks_like_unsupported_param_error(
            400,
            br#"{"error":{"message":"insufficient quota, model is not supported for free tier"}}"#
        ));
        assert!(!looks_like_unsupported_param_error(
            500,
            br#"{"error":{"message":"background is not supported"}}"#
        ));

        let with_extra = br#"{"model":"flux-1","prompt":"cat","size":"1024x1024","style":"vivid","user":"u1"}"#;
        let stripped = strip_optional_json_fields(with_extra, "application/json").unwrap();
        let value: serde_json::Value = serde_json::from_slice(&stripped).unwrap();
        assert_eq!(value["model"], "flux-1");
        assert_eq!(value["prompt"], "cat");
        assert_eq!(value["size"], "1024x1024");
        assert!(value.get("style").is_none());
        assert!(value.get("user").is_none());
        // 再次调用无多余字段可删，返回 None 避免重复请求。
        assert!(strip_optional_json_fields(&stripped, "application/json").is_none());
    }

    #[test]
    fn custom_image_config_overrides_default_size_ratio_and_extra_params() {
        let mut third_party = RelayProfile::default();
        third_party.id = "third".into();
        third_party.base_url = "https://example.com/v1".into();

        let config = ImageGenerationConfig {
            default_size: "2K".into(),
            default_aspect_ratio: "16:9".into(),
            extra_params: vec![
                ImageExtraParam {
                    key: "watermark".into(),
                    value: "false".into(),
                    enabled: true,
                },
                ImageExtraParam {
                    key: "steps".into(),
                    value: "30".into(),
                    enabled: true,
                },
                ImageExtraParam {
                    key: "disabled_param".into(),
                    value: "ignored".into(),
                    enabled: false,
                },
                ImageExtraParam {
                    key: "model".into(),
                    value: "hijack".into(),
                    enabled: true,
                },
            ],
            output_dir: String::new(),
        };

        // size=auto 改为用户配置的 2K，自动注入 aspect_ratio 与启用的自定义参数。
        let body = serde_json::to_vec(&serde_json::json!({
            "prompt": "a cyberpunk city",
            "size": "auto"
        }))
        .unwrap();
        let out = prepare_request_body_with_config(
            &body,
            "application/json",
            &third_party,
            Some("seedream-4"),
            &config,
        );
        let value: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(value["model"], "seedream-4");
        assert_eq!(value["size"], "2K");
        assert_eq!(value["aspect_ratio"], "16:9");
        assert_eq!(value["watermark"], false);
        assert_eq!(value["steps"], 30);
        assert!(value.get("disabled_param").is_none());

        // 单次请求显式传入尺寸与比例时优先保留单次请求值。
        let explicit = serde_json::to_vec(&serde_json::json!({
            "prompt": "portrait",
            "size": "1536x1024",
            "aspect_ratio": "3:4"
        }))
        .unwrap();
        let out_explicit = prepare_request_body_with_config(
            &explicit,
            "application/json",
            &third_party,
            Some("seedream-4"),
            &config,
        );
        let explicit_val: serde_json::Value = serde_json::from_slice(&out_explicit).unwrap();
        assert_eq!(explicit_val["size"], "1536x1024");
        assert_eq!(explicit_val["aspect_ratio"], "3:4");
    }

    #[test]
    fn ensure_openai_image_created_backfills_missing_or_null_only_for_image_payloads() {
        fn ensure_openai_image_created_at(mut body: Vec<u8>, now_secs: u64) -> Vec<u8> {
            normalize_image_response_at(&mut body, now_secs);
            body
        }
        let missing = br#"{"data":[{"b64_json":"QUJD"}],"usage":{"total_tokens":7}}"#.to_vec();
        let normalized = ensure_openai_image_created_at(missing, 1_760_000_000);
        let value: serde_json::Value = serde_json::from_slice(&normalized).unwrap();
        assert_eq!(value["created"], 1_760_000_000);
        assert_eq!(value["data"][0]["b64_json"], "QUJD");
        assert_eq!(value["usage"]["total_tokens"], 7);

        let null_created = br#"{"created":null,"data":[{"b64_json":"QUJD"}]}"#.to_vec();
        let normalized = ensure_openai_image_created_at(null_created, 1_760_000_001);
        let value: serde_json::Value = serde_json::from_slice(&normalized).unwrap();
        assert_eq!(value["created"], 1_760_000_001);

        let existing = br#"{"created":1700000123,"data":[{"b64_json":"QUJD"}]}"#.to_vec();
        assert_eq!(
            ensure_openai_image_created_at(existing.clone(), 1_760_000_002),
            existing,
            "已有合法 created 时应原样保留，不改动响应"
        );

        let error_json = br#"{"error":{"message":"bad request"}}"#.to_vec();
        assert_eq!(
            ensure_openai_image_created_at(error_json.clone(), 1_760_000_003),
            error_json,
            "不含 data 数组的 JSON 原样保留"
        );

        let raw = b"plain-text".to_vec();
        assert_eq!(
            ensure_openai_image_created_at(raw.clone(), 1_760_000_004),
            raw
        );
    }
}
