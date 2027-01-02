//! OpenCode 的模型网关：OpenCode Go（按月订阅的开源编码模型）与 OpenCode Zen（按量计费）。
//!
//! 两者都在 opencode.ai 下，用 OpenCode 控制台里的 Key。同一个网关里每个模型只在一种协议上提供：
//! GPT / Grok / Muse 走 Responses，Claude、MiniMax 与部分 Qwen 走 Anthropic Messages，Gemini 走
//! Google 的 generateContent，其余走 Chat Completions；问错协议会被拒（Model does not support this
//! protocol）。每个模型用哪种协议、发到哪个地址，以 models.dev 目录里该模型的 SDK 包与地址为准
//! （与 OpenCode 自己的取法一致），目录读不到时按模型名推断。
//!
//! 网关还要求每个请求带 `x-opencode-session`（缺了回 400），会话 id 按对话保持不变，
//! 上游按它路由和缓存。

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::settings::{RelayHeaderKeyValue, RelayProfile, RelayProtocol};

const HOST: &str = "opencode.ai";
/// models.dev 里两个网关的目录 id。
const GO_CATALOG: &str = "opencode-go";
const ZEN_CATALOG: &str = "opencode";
/// 推断时用的推理 API 根地址。
const GO_ROOT: &str = "https://opencode.ai/inference/go";
const ZEN_ROOT: &str = "https://opencode.ai/inference";

/// 地址属于哪个 OpenCode 网关。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Plan {
    /// OpenCode Go：订阅额度。
    Go,
    /// OpenCode Zen：工作区的按量额度。
    Zen,
}

impl Plan {
    fn catalog_id(self) -> &'static str {
        match self {
            Plan::Go => GO_CATALOG,
            Plan::Zen => ZEN_CATALOG,
        }
    }

    fn root(self) -> &'static str {
        match self {
            Plan::Go => GO_ROOT,
            Plan::Zen => ZEN_ROOT,
        }
    }
}

/// `https://opencode.ai/zen/go/v1`、`/inference/go/...` 是 Go；`/zen/...`、`/inference/...` 是 Zen；
/// 其它地址（包括 `/inference/custom` 这种用户自带厂商的）返回 None。
pub fn plan_of(base_url: &str) -> Option<Plan> {
    let rest = base_url.trim().trim_end_matches('#');
    let rest = rest.split_once("://").map_or(rest, |(_, rest)| rest);
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    let host = host
        .split(':')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    if host != HOST && !host.ends_with(".opencode.ai") {
        return None;
    }
    let mut segments = path.split('/').filter(|segment| !segment.is_empty());
    match segments.next() {
        Some("zen" | "inference") => {}
        _ => return None,
    }
    match segments.next() {
        Some("go") => Some(Plan::Go),
        Some("custom") => None,
        _ => Some(Plan::Zen),
    }
}

fn source_base_url(relay: &RelayProfile) -> &str {
    if relay.upstream_base_url.trim().is_empty() {
        &relay.base_url
    } else {
        &relay.upstream_base_url
    }
}

pub(crate) fn is_go_relay(relay: &RelayProfile) -> bool {
    plan_of(source_base_url(relay)) == Some(Plan::Go)
}

/// OpenCode Go 上的 HY4 Flash。只匹配已知模型 ID，避免影响其他腾讯模型。
pub(crate) fn is_hy4_flash_model(model: &str) -> bool {
    let (slug, _) = crate::model_suffix::parse_model_suffix(model);
    let slug = slug.trim().to_ascii_lowercase();
    let upstream = slug.rsplit('/').next().unwrap_or(slug.as_str());
    slug == "hy4-flash-free"
        || upstream == "hy4-flash"
        || slug.starts_with("hy4-flash-")
        || upstream.starts_with("hy4-flash-")
}

fn hy4_reasoning_levels() -> Vec<Value> {
    vec![
        json!({
            "effort": "none",
            "description": "Fast responses without reasoning"
        }),
        json!({
            "effort": "high",
            "description": "Greater reasoning depth for complex problems"
        }),
    ]
}

fn hy4_level_supported(level: &Value) -> bool {
    level
        .get("effort")
        .and_then(Value::as_str)
        .is_some_and(|effort| matches!(effort.trim().to_ascii_lowercase().as_str(), "none" | "high"))
}

fn hy4_default_for_levels(levels: &[Value]) -> &'static str {
    if levels.iter().any(|level| {
        level
            .get("effort")
            .and_then(Value::as_str)
            .is_some_and(|effort| effort.eq_ignore_ascii_case("high"))
    }) {
        "high"
    } else {
        "none"
    }
}

fn normalize_hy4_reasoning_fields(entry: &mut Value) -> bool {
    let Some(object) = entry.as_object_mut() else {
        return false;
    };
    if object
        .get("codex_plus_reasoning_parameters")
        .and_then(Value::as_str)
        == Some("omit")
    {
        return false;
    }
    let mut changed = false;
    let needs_levels = object
        .get("supported_reasoning_levels")
        .and_then(Value::as_array)
        .is_none_or(|levels| levels.is_empty() || levels.iter().any(|level| !hy4_level_supported(level)));
    if needs_levels {
        object.insert(
            "supported_reasoning_levels".into(),
            Value::Array(hy4_reasoning_levels()),
        );
        changed = true;
    }
    let levels = object
        .get("supported_reasoning_levels")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let current_default = object
        .get("default_reasoning_level")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let default_is_supported = levels.iter().any(|level| {
        level
            .get("effort")
            .and_then(Value::as_str)
            .is_some_and(|effort| effort.eq_ignore_ascii_case(current_default))
    });
    if !default_is_supported {
        object.insert(
            "default_reasoning_level".into(),
            json!(hy4_default_for_levels(&levels)),
        );
        changed = true;
    }
    changed
}

const HY4_FALLBACK_INSTRUCTIONS: &str = "You are Codex, a coding agent.";

fn replace_borrowed_gpt_instructions(entry: &mut Value) {
    let is_borrowed = |value: Option<&Value>| {
        value
            .and_then(Value::as_str)
            .is_none_or(|text| text.trim().is_empty() || text.contains("based on GPT-5"))
    };
    if is_borrowed(entry.get("base_instructions")) {
        entry["base_instructions"] = json!(HY4_FALLBACK_INSTRUCTIONS);
    }
    let Some(messages) = entry.get_mut("model_messages") else {
        return;
    };
    let Some(messages) = messages.as_object_mut() else {
        return;
    };
    if is_borrowed(messages.get("instructions_template")) {
        messages.insert(
            "instructions_template".into(),
            json!(HY4_FALLBACK_INSTRUCTIONS),
        );
    }
}

pub(crate) fn has_opencode_go_hy4_identity(entry: &Value) -> bool {
    entry
        .get("slug")
        .and_then(Value::as_str)
        .is_some_and(is_hy4_flash_model)
        && entry.get("base_instructions").and_then(Value::as_str)
            == Some(HY4_FALLBACK_INSTRUCTIONS)
}

/// OpenCode Go 的 DeepSeek 旧元数据可能带上游已不支持的 `medium`。
/// 只有发现不受支持的档位时才换成内置能力表，并保留客户端专用的 `persistent` 模式。
pub(crate) fn normalize_deepseek_reasoning_metadata(relay: &mut RelayProfile) {
    if plan_of(source_base_url(relay)) != Some(Plan::Go) {
        return;
    }
    let Ok(mut metadata) = serde_json::from_str::<Value>(&relay.model_metadata) else {
        return;
    };
    let Some(models) = metadata.as_object_mut() else {
        return;
    };
    let mut changed = false;
    for (model, entry) in models.iter_mut() {
        let (slug, _) = crate::model_suffix::parse_model_suffix(model);
        if !slug.to_ascii_lowercase().starts_with("deepseek") {
            continue;
        }
        let Some(canonical) = crate::model_suffix::model_ui_metadata(&slug) else {
            continue;
        };
        let canonical_levels: Vec<Value> = canonical["supportedReasoningEfforts"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|level| {
                let effort = level["reasoningEffort"].as_str()?.trim();
                (!effort.is_empty()).then(|| {
                    serde_json::json!({
                        "effort": effort,
                        "description": level["description"].as_str().unwrap_or("")
                    })
                })
            })
            .collect();
        if canonical_levels.is_empty() {
            continue;
        }
        let Some(entry) = entry.as_object_mut() else {
            continue;
        };
        let supported = |effort: &str| {
            canonical_levels.iter().any(|level| {
                level["effort"]
                    .as_str()
                    .is_some_and(|known| known.eq_ignore_ascii_case(effort))
            })
        };
        let current_levels = entry
            .get("supported_reasoning_levels")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let has_persistent = current_levels.iter().any(|level| {
            level
                .get("effort")
                .and_then(Value::as_str)
                .is_some_and(|effort| effort.eq_ignore_ascii_case("persistent"))
        });
        let has_unsupported_level = entry
            .get("supported_reasoning_levels")
            .and_then(Value::as_array)
            .is_none_or(|levels| {
                levels.is_empty()
                    || levels.iter().any(|level| {
                        level
                            .get("effort")
                            .and_then(Value::as_str)
                            .is_none_or(|effort| !supported(effort))
                    })
            });
        if has_unsupported_level {
            let mut normalized_levels = canonical_levels.clone();
            if has_persistent
                && !normalized_levels.iter().any(|level| {
                    level
                        .get("effort")
                        .and_then(Value::as_str)
                        .is_some_and(|effort| effort.eq_ignore_ascii_case("persistent"))
                })
            {
                normalized_levels.push(json!({
                    "effort": "persistent",
                    "description": "Keep working on long-running tasks"
                }));
            }
            entry.insert(
                "supported_reasoning_levels".into(),
                Value::Array(normalized_levels),
            );
            changed = true;
        }
        let Some(canonical_default) = canonical["defaultReasoningEffort"]
            .as_str()
            .filter(|default| supported(default))
        else {
            continue;
        };
        let current_default = entry
            .get("default_reasoning_level")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if !supported(current_default) {
            entry.insert("default_reasoning_level".into(), canonical_default.into());
            changed = true;
        }
    }
    if changed {
        if let Ok(text) = serde_json::to_string(&metadata) {
            relay.model_metadata = text;
        }
    }
}

/// OpenCode Go 的 HY4 目录已经只提供 `none/high`，但用户本地保存的旧目录可能还写着
/// `low/medium/xhigh`。读取网关状态时纠正这些档位；有效子集保持不变。
pub(crate) fn normalize_hy4_reasoning_metadata(relay: &mut RelayProfile) {
    if !is_go_relay(relay) {
        return;
    }
    let Ok(mut metadata) = serde_json::from_str::<Value>(&relay.model_metadata) else {
        return;
    };
    let Some(models) = metadata.as_object_mut() else {
        return;
    };
    let mut changed = false;
    for (model, entry) in models.iter_mut() {
        if !is_hy4_flash_model(model) {
            continue;
        }
        changed |= normalize_hy4_reasoning_fields(entry);
    }
    if changed && let Ok(text) = serde_json::to_string(&metadata) {
        relay.model_metadata = text;
    }
}

/// 目录构建链不掌握供应商上下文，因此由网关成员目录在元数据覆盖后补这一步。
/// 这里修正 OpenCode Go 的 HY4 身份与推理能力，不把未知模型伪装成精确内置元数据。
pub(crate) fn apply_hy4_catalog_metadata(relay: &RelayProfile, catalog: &mut Value) {
    if !is_go_relay(relay) {
        return;
    }
    let Some(models) = catalog.get_mut("models").and_then(Value::as_array_mut) else {
        return;
    };
    for model in models {
        let Some(slug) = model.get("slug").and_then(Value::as_str) else {
            continue;
        };
        if is_hy4_flash_model(slug) {
            normalize_hy4_reasoning_fields(model);
            replace_borrowed_gpt_instructions(model);
        }
    }
}

pub(crate) fn apply_hy4_catalog_json_metadata(
    relay: &RelayProfile,
    catalog_json: &str,
) -> anyhow::Result<String> {
    if !is_go_relay(relay) {
        return Ok(catalog_json.to_string());
    }
    let mut catalog: Value = serde_json::from_str(catalog_json)?;
    apply_hy4_catalog_metadata(relay, &mut catalog);
    Ok(serde_json::to_string_pretty(&catalog)?)
}

/// 一个模型在 OpenCode 网关上的去处。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Route {
    pub protocol: RelayProtocol,
    pub base_url: String,
}

/// 目录里的一个模型。`route` 为 None 表示网关不支持它的协议（Gemini）。
#[derive(Debug, Clone, PartialEq)]
pub struct CatalogEntry {
    pub id: String,
    pub route: Option<Route>,
    pub deprecated: bool,
    /// models.dev 将输入、输出成本均标为零，或模型 ID 以 `-free` 结尾。
    pub free: bool,
}

/// SDK 包 → 协议：`@ai-sdk/openai` 用 Responses，`@ai-sdk/anthropic` 用 Messages，
/// `@ai-sdk/google` 是 Gemini 的接口（不支持），其余都是 OpenAI 兼容的 Chat。
fn protocol_of_npm(npm: &str) -> Option<RelayProtocol> {
    match npm {
        "@ai-sdk/openai" => Some(RelayProtocol::Responses),
        "@ai-sdk/anthropic" => Some(RelayProtocol::AnthropicMessages),
        "@ai-sdk/google" | "@ai-sdk/google-vertex" => None,
        _ => Some(RelayProtocol::ChatCompletions),
    }
}

/// 从 models.dev 的完整目录里取出某个网关的模型。
pub fn parse_catalog(root: &Value, plan: Plan) -> Vec<CatalogEntry> {
    let Some(provider) = root.get(plan.catalog_id()) else {
        return Vec::new();
    };
    let default_npm = provider
        .get("npm")
        .and_then(Value::as_str)
        .unwrap_or("@ai-sdk/openai-compatible");
    let default_api = provider
        .get("api")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let mut entries: Vec<CatalogEntry> = provider
        .get("models")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .map(|(key, model)| {
            let id = model
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or(key)
                .to_string();
            let npm = model
                .pointer("/provider/npm")
                .and_then(Value::as_str)
                .unwrap_or(default_npm);
            let api = model
                .pointer("/provider/api")
                .and_then(Value::as_str)
                .unwrap_or(default_api);
            let route = protocol_of_npm(npm)
                .filter(|_| api.starts_with("https://"))
                .map(|protocol| Route {
                    protocol,
                    base_url: api.trim_end_matches('/').to_string(),
                });
            let cost = |field: &str| {
                model
                    .pointer(&format!("/cost/{field}"))
                    .and_then(Value::as_f64)
            };
            let free = id.ends_with("-free")
                || (cost("input") == Some(0.0) && cost("output") == Some(0.0));
            CatalogEntry {
                deprecated: model.get("status").and_then(Value::as_str) == Some("deprecated"),
                free,
                route,
                id,
            }
        })
        .collect();
    entries.sort_by(|left, right| left.id.cmp(&right.id));
    entries
}

/// 目录读不到时按模型名推断（OpenCode 的取法：GPT / Grok / Muse 用 Responses，Claude 用 Messages，
/// Gemini 走不了，其余用 Chat）。MiniMax、部分 Qwen 在 Go 上其实走 Messages，只能靠目录。
pub fn guess_route(plan: Plan, model: &str) -> Option<Route> {
    let name = model.to_ascii_lowercase();
    let root = plan.root();
    let (protocol, path) = if name.starts_with("gemini") {
        return None;
    } else if name.starts_with("claude") {
        (RelayProtocol::AnthropicMessages, "anthropic/v1")
    } else if name.starts_with("gpt") || name.starts_with("grok") || name.starts_with("muse") {
        (RelayProtocol::Responses, "openai/v1")
    } else {
        (RelayProtocol::ChatCompletions, "openai/v1")
    };
    Some(Route {
        protocol,
        base_url: format!("{root}/{path}"),
    })
}

/* —————————————— 目录缓存 —————————————— */

type Routes = HashMap<String, CatalogEntry>;

#[derive(Default)]
struct Cache {
    /// 按网关缓存 models.dev 的模型目录条目。
    go: Option<Routes>,
    zen: Option<Routes>,
    /// 磁盘缓存的修改时间，变了就重读。
    stamp: Option<std::time::SystemTime>,
    refreshing: bool,
}

fn route_cache() -> &'static Mutex<Cache> {
    static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

fn routes_of(entries: Vec<CatalogEntry>) -> Routes {
    entries
        .into_iter()
        .map(|entry| (entry.id.clone(), entry))
        .collect()
}

/// 从磁盘上的 models.dev 缓存（价格表共用的那份）里查某个模型条目。
fn cached_entry(plan: Plan, model: &str) -> Option<CatalogEntry> {
    let path = crate::model_pricing::cache_path();
    let stamp = std::fs::metadata(&path)
        .and_then(|meta| meta.modified())
        .ok();
    let mut cache = route_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if stamp.is_some() && cache.stamp != stamp {
        if let Some(root) = std::fs::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        {
            cache.go = Some(routes_of(parse_catalog(&root, Plan::Go)));
            cache.zen = Some(routes_of(parse_catalog(&root, Plan::Zen)));
        }
        cache.stamp = stamp;
    }
    let missing = stamp.is_none();
    if missing && !cache.refreshing {
        // 还没有缓存：后台下载一份，这一次先按模型名推断。
        cache.refreshing = true;
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async {
                let _ = crate::model_pricing::load_catalog(false).await;
                route_cache()
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .refreshing = false;
            });
        }
    }
    let routes = match plan {
        Plan::Go => cache.go.as_ref(),
        Plan::Zen => cache.zen.as_ref(),
    }?;
    routes.get(model).cloned()
}

/// 某个模型的去处：先查目录，目录里没有就推断。Err 表示这个模型在网关里走不了。
pub fn route_for(plan: Plan, model: &str) -> Result<Route, String> {
    let route = match cached_entry(plan, model) {
        Some(entry) => entry.route,
        None => guess_route(plan, model),
    };
    route.ok_or_else(|| format!("OpenCode 的 {model} 只走 Google Gemini 接口，本地服务暂不支持"))
}

/// 判断是否为 OpenCode Zen 免费模型的「仅限 OpenCode 官方客户端」429 拒绝（#3939）。
///
/// 上游对非官方客户端调用 Zen 免费模型固定返回 `429 FreeUsageLimitError`（提示
/// `Free models work in OpenCode`）；这不是用户的额度耗尽或瞬时限流，不应触发退避重试或误伤付费 Key 冷却。
pub(crate) fn is_zen_free_client_restriction(status: u16, body: &[u8]) -> bool {
    if status != 429 {
        return false;
    }
    let text = String::from_utf8_lossy(&body[..body.len().min(16 * 1024)]).to_ascii_lowercase();
    text.contains("freeusagelimiterror")
        || text.contains("free models work in opencode")
        || (text.contains("free usage limit") && text.contains("opencode.ai"))
}

/// 为 OpenCode Zen 免费模型 429 补充清晰提示，同时保留原始错误信息。
pub(crate) fn format_zen_free_restriction_body(model: &str, original_body: &[u8]) -> Vec<u8> {
    let original = serde_json::from_slice::<Value>(original_body)
        .ok()
        .and_then(|value| {
            let error = value.get("error").unwrap_or(&value);
            error
                .as_str()
                .or_else(|| error.get("message").and_then(Value::as_str))
                .or_else(|| value.get("message").and_then(Value::as_str))
                .map(str::to_string)
        })
        .unwrap_or_else(|| String::from_utf8_lossy(original_body).trim().to_string());
    let detail = if original.is_empty() {
        String::new()
    } else {
        format!("（上游返回：{original}）")
    };
    let message = format!(
        "OpenCode Zen 免费模型「{model}」仅限 OpenCode 官方客户端使用，第三方客户端会被上游以 429 FreeUsageLimitError 拒绝；请改用 OpenCode Zen 付费模型或 OpenCode Go 套餐模型。{detail}"
    );
    serde_json::to_vec(&json!({
        "error": {
            "type": "FreeUsageLimitError",
            "code": "opencode_zen_free_client_only",
            "message": message,
        }
    }))
    .unwrap_or_else(|_| original_body.to_vec())
}

/// 「从上游获取模型」：网关能用的模型（排除已下线、Gemini 与仅限 OpenCode 客户端的 Zen 免费模型）。
/// 读不到目录时返回 Err。
pub async fn catalog_models(plan: Plan) -> anyhow::Result<Vec<String>> {
    crate::model_pricing::load_catalog(false).await?;
    let text = std::fs::read_to_string(crate::model_pricing::cache_path())?;
    let root: Value = serde_json::from_str(&text)?;
    Ok(models_for_plan(&root, plan))
}

pub fn usable_models(entries: &[CatalogEntry]) -> Vec<String> {
    usable_models_for_plan(entries, Plan::Go)
}

fn usable_models_for_plan(entries: &[CatalogEntry], plan: Plan) -> Vec<String> {
    entries
        .iter()
        .filter(|entry| {
            !entry.deprecated
                && entry.route.is_some()
                && (plan != Plan::Zen || !entry.free)
        })
        .map(|entry| entry.id.clone())
        .collect()
}

fn models_for_plan(root: &Value, plan: Plan) -> Vec<String> {
    // OpenCode Zen 免费模型仅开放给 OpenCode 官方客户端（非官方客户端返回 429 FreeUsageLimitError），
    // 因此 Zen 列表默认排除免费模型，Go 列表也不再混入 Zen 免费模型（#3939）。
    let mut models = usable_models_for_plan(&parse_catalog(root, plan), plan);
    models.sort();
    models.dedup();
    models
}

/* —————————————— 会话 id —————————————— */

const BASE62: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";

/// OpenCode 生成会话 id 的格式：`ses_` + 12 位十六进制（毫秒时间 × 0x1000 + 计数，按位取反让新的排前面）
/// + 14 位 base62 随机字符。
fn new_session_id() -> String {
    static COUNTER: OnceLock<Mutex<(u64, u64)>> = OnceLock::new();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|value| value.as_millis() as u64)
        .unwrap_or_default();
    let count = {
        let mut state = COUNTER
            .get_or_init(Default::default)
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.0 != now {
            *state = (now, 0);
        }
        state.1 += 1;
        state.1
    };
    let current = !(now.wrapping_mul(0x1000).wrapping_add(count)) & 0xffff_ffff_ffff;
    let random = uuid::Uuid::new_v4();
    let tail: String = random
        .as_bytes()
        .iter()
        .take(14)
        .map(|byte| BASE62[*byte as usize % BASE62.len()] as char)
        .collect();
    format!("ses_{current:012x}{tail}")
}

/// 基于会话种子确定性派生 OpenCode `ses_` 格式 ID：同一对话跨重启、跨进程、超千会话始终一致，
/// 避免内存映射清空或重启后 `x-opencode-session` 漂移导致上游缓存失效（#3933）。
fn deterministic_session_id(seed: &str) -> String {
    let digest = Sha256::digest(format!("codexpp:opencode-session:v1:{seed}").as_bytes());
    let mut hex_part = String::with_capacity(12);
    for byte in &digest[..6] {
        hex_part.push_str(&format!("{byte:02x}"));
    }
    let tail: String = digest[6..20]
        .iter()
        .map(|byte| BASE62[*byte as usize % BASE62.len()] as char)
        .collect();
    format!("ses_{hex_part}{tail}")
}

/// 同一个对话（`seed`）每一轮用同一个确定性会话 id；没有 seed 时每次新给一个。
pub fn session_id(seed: Option<&str>) -> String {
    let Some(seed) = seed.map(str::trim).filter(|seed| !seed.is_empty()) else {
        return new_session_id();
    };
    if seed.starts_with("ses_") {
        return seed.to_string();
    }
    deterministic_session_id(seed)
}

fn is_explicit_custom_session(value: &str) -> bool {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed.starts_with("ses_") {
        return false;
    }
    // 未展开的模板占位符（如 `{client_header:x-conversation-id}`）不能当作字面量发给上游。
    !(trimmed.starts_with('{') && trimmed.ends_with('}'))
}

fn responses_compatible_base_url(source: &str, plan: Plan, route_base_url: &str) -> String {
    let trimmed = source.trim().trim_end_matches('#').trim_end_matches('/');
    let rest = trimmed.split_once("://").map_or(trimmed, |(_, rest)| rest);
    let path = rest.split_once('/').map_or("", |(_, path)| path);
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let is_non_openai_endpoint = segments
        .iter()
        .any(|s| s.eq_ignore_ascii_case("anthropic") || s.eq_ignore_ascii_case("google"));
    if !is_non_openai_endpoint
        && segments
            .last()
            .is_some_and(|last| last.eq_ignore_ascii_case("v1") || last.eq_ignore_ascii_case("responses"))
    {
        return trimmed.to_string();
    }
    if !is_non_openai_endpoint
        && segments.first().is_some_and(|s| s.eq_ignore_ascii_case("zen"))
        && let Some(default_base) = base_url_of(plan.catalog_id())
    {
        return default_base.to_string();
    }
    route_base_url.to_string()
}

fn anthropic_compatible_base_url(source: &str, plan: Plan) -> String {
    let trimmed = source.trim().trim_end_matches('#').trim_end_matches('/');
    let rest = trimmed.split_once("://").map_or(trimmed, |(_, rest)| rest);
    let path = rest.split_once('/').map_or("", |(_, path)| path);
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    if segments
        .iter()
        .any(|segment| segment.eq_ignore_ascii_case("anthropic"))
    {
        return trimmed.to_string();
    }
    format!("{}/anthropic/v1", plan.root())
}

/// 若 `base_url` 属于 OpenCode Go/Zen，按目标协议推导对应的 OpenCode 接口地址（#3973）。
pub(crate) fn base_url_for_protocol(base_url: &str, protocol: RelayProtocol) -> Option<String> {
    let plan = plan_of(base_url)?;
    Some(match protocol {
        RelayProtocol::AnthropicMessages => anthropic_compatible_base_url(base_url, plan),
        RelayProtocol::Responses => {
            responses_compatible_base_url(base_url, plan, &format!("{}/openai/v1", plan.root()))
        }
        RelayProtocol::ChatCompletions => {
            let trimmed = base_url.trim().trim_end_matches('#').trim_end_matches('/');
            let rest = trimmed.split_once("://").map_or(trimmed, |(_, rest)| rest);
            let path = rest.split_once('/').map_or("", |(_, path)| path);
            let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
            if segments
                .iter()
                .any(|segment| segment.eq_ignore_ascii_case("anthropic") || segment.eq_ignore_ascii_case("google"))
            {
                format!("{}/openai/v1", plan.root())
            } else {
                trimmed.to_string()
            }
        }
        RelayProtocol::Gemini => base_url.trim().trim_end_matches('#').trim_end_matches('/').to_string(),
    })
}

/// 发往 OpenCode 网关前：按模型换成它所在的协议和地址，并带上会话头。不是 OpenCode 的地址原样返回。
pub fn prepare(relay: &mut RelayProfile, model: &str, seed: Option<&str>) -> Result<(), String> {
    let source = source_base_url(relay).to_string();
    let Some(plan) = plan_of(&source) else {
        return Ok(());
    };
    let configured_protocol = relay.protocol_for_model(model);
    let route = route_for(plan, model)?;
    // 用户为 OpenCode Go / Zen 的 OpenAI 兼容模型显式配置了 Responses 或 AnthropicMessages 协议时，
    // 尊重其协议选择与对应入口地址（例如 deepseek-v4.1-flash 在 `/anthropic/v1/messages` 支持 base64 识图，#3973；
    // Responses 保留以维持上游提示词缓存命中率，#3933）；
    // Anthropic 专属模型（Claude / MiniMax / 部分 Qwen）仍须切到 AnthropicMessages。
    if configured_protocol == RelayProtocol::Responses
        && route.protocol == RelayProtocol::ChatCompletions
    {
        relay.protocol = RelayProtocol::Responses;
        relay.base_url = responses_compatible_base_url(&source, plan, &route.base_url);
    } else if configured_protocol == RelayProtocol::AnthropicMessages
        && route.protocol == RelayProtocol::ChatCompletions
    {
        relay.protocol = RelayProtocol::AnthropicMessages;
        relay.base_url = anthropic_compatible_base_url(&source, plan);
    } else {
        relay.protocol = route.protocol;
        relay.base_url = route.base_url;
    }
    relay.upstream_base_url.clear();
    // 清理旧的逐模型协议覆盖，避免 protocol_proxy 按陈旧 model_protocols 改回与新 base_url 冲突的协议（#3933）。
    relay.model_protocols.clear();
    let custom_session = relay
        .custom_headers
        .iter()
        .find(|header| header.key.eq_ignore_ascii_case("x-opencode-session"))
        .map(|header| header.value.trim().to_string())
        .filter(|value| is_explicit_custom_session(value));
    let id = custom_session.unwrap_or_else(|| session_id(seed));
    relay.custom_headers.retain(|header| {
        !header.key.eq_ignore_ascii_case("x-opencode-session")
            && !header.key.eq_ignore_ascii_case("x-opencode-session-id")
    });
    for key in ["x-opencode-session", "x-opencode-session-id"] {
        relay.custom_headers.push(RelayHeaderKeyValue {
            key: key.to_string(),
            value: id.clone(),
        });
    }
    Ok(())
}

/* —————————————— 从 OpenCode 导入 Key —————————————— */

/// OpenCode 自己保存的 Key（`opencode auth login` 写的 auth.json）。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StoredKey {
    /// OpenCode 里的供应商 id：`opencode-go` / `opencode`。
    pub id: String,
    pub name: String,
}

/// auth.json 的位置：`$XDG_DATA_HOME/opencode`，否则 `~/.local/share/opencode`（Windows 上也一样）。
pub fn auth_path() -> std::path::PathBuf {
    if let Some(dir) = std::env::var_os("XDG_DATA_HOME").filter(|dir| !dir.is_empty()) {
        return std::path::PathBuf::from(dir)
            .join("opencode")
            .join("auth.json");
    }
    crate::user_dirs::BaseDirs::new()
        .map(|dirs| dirs.home_dir().to_path_buf())
        .unwrap_or_default()
        .join(".local")
        .join("share")
        .join("opencode")
        .join("auth.json")
}

/// 能导入的 OpenCode Go / Zen Key（只认 `type: api`；登录类的不是 Key）。
pub fn stored_keys(auth: &Value) -> Vec<(StoredKey, String)> {
    [(GO_CATALOG, "OpenCode Go"), (ZEN_CATALOG, "OpenCode Zen")]
        .into_iter()
        .filter_map(|(id, name)| {
            let entry = auth.get(id)?;
            if entry.get("type").and_then(Value::as_str) != Some("api") {
                return None;
            }
            let key = entry.get("key").and_then(Value::as_str)?.trim();
            (!key.is_empty()).then(|| {
                (
                    StoredKey {
                        id: id.to_string(),
                        name: name.to_string(),
                    },
                    key.to_string(),
                )
            })
        })
        .collect()
}

pub fn load_stored_keys() -> Vec<(StoredKey, String)> {
    std::fs::read_to_string(auth_path())
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}')).ok())
        .map(|auth| stored_keys(&auth))
        .unwrap_or_default()
}

/// 两个网关在「添加供应商」里用的地址。
pub fn base_url_of(id: &str) -> Option<&'static str> {
    match id {
        GO_CATALOG => Some("https://opencode.ai/zen/go/v1"),
        ZEN_CATALOG => Some("https://opencode.ai/zen/v1"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn deepseek_go_normalization_preserves_persistent_client_mode() {
        let mut relay = RelayProfile {
            base_url: "https://opencode.ai/zen/go/v1".into(),
            model_metadata: json!({
                "deepseek-v4.1-flash": {
                    "default_reasoning_level": "high",
                    "supported_reasoning_levels": [
                        {"effort": "low"},
                        {"effort": "high"},
                        {"effort": "max"},
                        {"effort": "persistent"}
                    ]
                }
            })
            .to_string(),
            ..RelayProfile::default()
        };

        normalize_deepseek_reasoning_metadata(&mut relay);

        let metadata: Value = serde_json::from_str(&relay.model_metadata).unwrap();
        let levels = metadata["deepseek-v4.1-flash"]["supported_reasoning_levels"]
            .as_array()
            .unwrap()
            .iter()
            .map(|level| level["effort"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(levels, ["low", "high", "max", "persistent"]);
        assert_eq!(
            metadata["deepseek-v4.1-flash"]["default_reasoning_level"],
            "high"
        );
    }

    fn catalog() -> Value {
        json!({
            "opencode-go": {
                "npm": "@ai-sdk/openai-compatible",
                "api": "https://opencode.ai/inference/go/openai/v1",
                "models": {
                    "glm-5.3": { "id": "glm-5.3", "provider": { "api": "https://opencode.ai/inference/go/openai/v1" }, "cost": { "input": 1.4, "output": 4 } },
                    "minimax-m3": { "id": "minimax-m3", "provider": { "npm": "@ai-sdk/anthropic", "api": "https://opencode.ai/inference/go/anthropic/v1" }, "cost": { "input": 0.3, "output": 1.2 } },
                    "gpt-6-luna": { "id": "gpt-6-luna", "provider": { "npm": "@ai-sdk/openai", "api": "https://opencode.ai/inference/go/openai/v1" }, "cost": { "input": 0.1, "output": 0.4 } },
                    "gemini-4-argon": { "id": "gemini-4-argon", "provider": { "npm": "@ai-sdk/google", "api": "https://opencode.ai/inference/go/google/v1beta" }, "cost": { "input": 2, "output": 8 } },
                    "beam-free": { "id": "beam-free", "cost": { "input": 0, "output": 0 } },
                    "space-bunny": { "id": "space-bunny", "status": "deprecated", "cost": { "input": 0.15, "output": 0.6 } }
                }
            }
        })
    }

    #[test]
    fn plans_are_told_by_the_address() {
        assert_eq!(plan_of("https://opencode.ai/zen/go/v1"), Some(Plan::Go));
        assert_eq!(
            plan_of("https://opencode.ai/inference/go/anthropic/v1"),
            Some(Plan::Go)
        );
        assert_eq!(plan_of("https://opencode.ai/zen/v1"), Some(Plan::Zen));
        assert_eq!(
            plan_of("https://opencode.ai/inference/openai/v1#"),
            Some(Plan::Zen)
        );
        assert_eq!(plan_of("https://opencode.ai/inference/custom/v1"), None);
        assert_eq!(plan_of("https://opencode.ai/docs"), None);
        assert_eq!(plan_of("https://api.deepseek.com/v1"), None);
    }

    #[test]
    fn each_model_goes_to_the_protocol_the_catalog_names() {
        let entries = parse_catalog(&catalog(), Plan::Go);
        let route = |id: &str| {
            entries
                .iter()
                .find(|entry| entry.id == id)
                .unwrap()
                .route
                .clone()
        };
        assert_eq!(
            route("minimax-m3"),
            Some(Route {
                protocol: RelayProtocol::AnthropicMessages,
                base_url: "https://opencode.ai/inference/go/anthropic/v1".into()
            })
        );
        assert_eq!(
            route("gpt-6-luna").unwrap().protocol,
            RelayProtocol::Responses
        );
        assert_eq!(
            route("glm-5.3").unwrap().protocol,
            RelayProtocol::ChatCompletions
        );
        assert_eq!(route("gemini-4-argon"), None);
        assert_eq!(
            usable_models(&entries),
            vec!["beam-free", "glm-5.3", "gpt-6-luna", "minimax-m3"]
        );

        assert_eq!(
            guess_route(Plan::Zen, "claude-sonnet-5").unwrap().base_url,
            "https://opencode.ai/inference/anthropic/v1"
        );
        assert_eq!(
            guess_route(Plan::Go, "grok-4.7").unwrap().protocol,
            RelayProtocol::Responses
        );
        assert_eq!(
            guess_route(Plan::Go, "kimi-k3").unwrap().protocol,
            RelayProtocol::ChatCompletions
        );
        assert!(guess_route(Plan::Go, "gemini-4-argon").is_none());
    }

    #[test]
    fn zen_free_models_are_filtered_from_zen_and_not_merged_into_go() {
        let root = json!({
            "opencode-go": {
                "npm": "@ai-sdk/openai",
                "api": "https://opencode.ai/inference/go/openai/v1",
                "models": {
                    "go-free": {"id": "go-free", "cost": {"input": 0, "output": 0}},
                    "shared-free": {"id": "shared-free", "cost": {"input": 0, "output": 0}},
                    "old-free": {"id": "old-free", "status": "deprecated", "cost": {"input": 0, "output": 0}},
                    "go-paid": {"id": "go-paid", "cost": {"input": 1, "output": 2}},
                    "go-gemini": {"id": "go-gemini", "provider": {"npm": "@ai-sdk/google"}}
                }
            },
            "opencode": {
                "npm": "@ai-sdk/openai",
                "api": "https://opencode.ai/inference/openai/v1",
                "models": {
                    "big-pickle": {"id": "big-pickle", "cost": {"input": 0, "output": 0}},
                    "zen-free": {"id": "zen-free", "cost": {"input": 0, "output": 0}},
                    "subq-savant-1.4-free": {"id": "subq-savant-1.4-free", "cost": {"input": 0, "output": 0}},
                    "zen-paid": {"id": "zen-paid", "cost": {"input": 1, "output": 2}},
                    "zen-old-free": {"id": "zen-old-free", "status": "deprecated", "cost": {"input": 0, "output": 0}}
                }
            }
        });

        // #3939：Go 仅保留 Go 自身可用模型，不再并入 Zen 免费模型；Zen 过滤仅限官方客户端的免费模型。
        assert_eq!(
            models_for_plan(&root, Plan::Go),
            vec!["go-free", "go-paid", "shared-free"]
        );
        assert_eq!(models_for_plan(&root, Plan::Zen), vec!["zen-paid"]);
    }

    #[test]
    fn detects_zen_free_client_restriction_errors() {
        let body = br#"{"type":"error","error":{"type":"FreeUsageLimitError","message":"Free usage limit reached. Free models work in OpenCode (https://opencode.ai); subscribe to OpenCode Go to keep going"}}"#;
        assert!(is_zen_free_client_restriction(429, body));
        assert!(!is_zen_free_client_restriction(400, body));
        assert!(!is_zen_free_client_restriction(
            429,
            br#"{"error":{"type":"rate_limit_error","message":"Too many requests"}}"#
        ));
        let formatted = format_zen_free_restriction_body("big-pickle", body);
        let parsed: Value = serde_json::from_slice(&formatted).unwrap();
        assert_eq!(parsed["error"]["code"], "opencode_zen_free_client_only");
        assert!(
            parsed["error"]["message"]
                .as_str()
                .unwrap()
                .contains("仅限 OpenCode 官方客户端")
        );
    }

    #[test]
    fn prepare_switches_protocol_clears_stale_model_protocols_and_keeps_explicit_session() {
        let mut relay = RelayProfile {
            base_url: "https://opencode.ai/zen/go/v1".into(),
            protocol: RelayProtocol::ChatCompletions,
            model_protocols: [("claude-haiku-5-5".into(), RelayProtocol::ChatCompletions)]
                .into_iter()
                .collect(),
            ..RelayProfile::default()
        };
        prepare(&mut relay, "claude-haiku-5-5", Some("conv-1")).unwrap();
        assert_eq!(relay.protocol, RelayProtocol::AnthropicMessages);
        assert!(relay.model_protocols.is_empty());
        assert!(
            relay
                .base_url
                .starts_with("https://opencode.ai/inference/go/")
        );
        let session = relay
            .custom_headers
            .iter()
            .find(|header| header.key == "x-opencode-session")
            .unwrap()
            .value
            .clone();
        assert!(
            session.starts_with("ses_") && session.len() == 4 + 12 + 14,
            "{session}"
        );
        // 确定性派生：同一个对话种子始终产出同一个 ses_ ID（跨重启一致）。
        assert_eq!(session_id(Some("conv-1")), session);
        assert_eq!(deterministic_session_id("conv-1"), session);
        assert_ne!(session_id(Some("conv-2")), session);

        let mut again = relay.clone();
        prepare(&mut again, "claude-haiku-5-5", Some("conv-1")).unwrap();
        assert_eq!(
            again
                .custom_headers
                .iter()
                .filter(|header| header.key == "x-opencode-session")
                .count(),
            1
        );

        // 显式自定义 x-opencode-session（非模板占位符、非 ses_）在聚合模式下予以保留；
        // 未展开占位符 `{client_header:...}` 则替换为稳定的 ses_ 会话 ID。
        let mut explicit = RelayProfile {
            base_url: "https://opencode.ai/zen/go/v1".into(),
            custom_headers: vec![RelayHeaderKeyValue {
                key: "x-opencode-session".into(),
                value: "my-fixed-session".into(),
            }],
            ..RelayProfile::default()
        };
        prepare(&mut explicit, "deepseek-v4.1-flash", Some("conv-1")).unwrap();
        assert_eq!(
            explicit
                .custom_headers
                .iter()
                .find(|h| h.key == "x-opencode-session")
                .map(|h| h.value.as_str()),
            Some("my-fixed-session")
        );

        let mut placeholder = RelayProfile {
            base_url: "https://opencode.ai/zen/go/v1".into(),
            custom_headers: vec![RelayHeaderKeyValue {
                key: "x-opencode-session".into(),
                value: "{client_header:x-conversation-id}".into(),
            }],
            ..RelayProfile::default()
        };
        prepare(&mut placeholder, "deepseek-v4.1-flash", Some("conv-1")).unwrap();
        assert_eq!(
            placeholder
                .custom_headers
                .iter()
                .find(|h| h.key == "x-opencode-session")
                .map(|h| h.value.as_str()),
            Some(session.as_str())
        );

        let mut other = RelayProfile {
            base_url: "https://api.deepseek.com/v1".into(),
            ..RelayProfile::default()
        };
        prepare(&mut other, "deepseek-v4", None).unwrap();
        assert!(other.custom_headers.is_empty());
    }

    #[test]
    fn stored_keys_are_read_from_opencode_auth() {
        let auth = json!({
            "opencode-go": { "type": "api", "key": " sk-go " },
            "opencode": { "type": "oauth", "access": "x" },
            "openai": { "type": "api", "key": "sk-openai" }
        });
        let keys = stored_keys(&auth);
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0].0.name, "OpenCode Go");
        assert_eq!(keys[0].1, "sk-go");
        assert_eq!(
            base_url_of("opencode-go"),
            Some("https://opencode.ai/zen/go/v1")
        );
    }

    #[test]
    fn prepare_preserves_responses_for_openai_compatible_models_and_keeps_anthropic_required() {
        // #3933：用户为 OpenCode Go 配置 Responses 协议时，OpenAI 兼容模型保留 Responses 与兼容地址，
        // 避免聚合模式强行降级为 ChatCompletions 导致前缀缓存命中率骤降。
        let mut go_responses = RelayProfile {
            base_url: "https://opencode.ai/zen/go/v1".into(),
            protocol: RelayProtocol::Responses,
            ..RelayProfile::default()
        };
        prepare(&mut go_responses, "deepseek-v4.1-flash", Some("conv-go")).unwrap();
        assert_eq!(go_responses.protocol, RelayProtocol::Responses);
        assert_eq!(go_responses.base_url, "https://opencode.ai/zen/go/v1");
        assert!(go_responses.model_protocols.is_empty());

        // 不带 /v1 的 /zen/go 地址归一为 /zen/go/v1。
        let mut go_short = RelayProfile {
            base_url: "https://opencode.ai/zen/go".into(),
            protocol: RelayProtocol::Responses,
            ..RelayProfile::default()
        };
        prepare(&mut go_short, "deepseek-v4.1-flash", Some("conv-go")).unwrap();
        assert_eq!(go_short.protocol, RelayProtocol::Responses);
        assert_eq!(go_short.base_url, "https://opencode.ai/zen/go/v1");

        // 已是 /inference/go/anthropic/v1 的旧地址不能直接拼 /responses，回退到 OpenAI 兼容入口。
        let mut go_from_anthropic = RelayProfile {
            base_url: "https://opencode.ai/inference/go/anthropic/v1".into(),
            protocol: RelayProtocol::Responses,
            ..RelayProfile::default()
        };
        prepare(&mut go_from_anthropic, "deepseek-v4.1-flash", Some("conv-go")).unwrap();
        assert_eq!(go_from_anthropic.protocol, RelayProtocol::Responses);
        assert_eq!(
            go_from_anthropic.base_url,
            "https://opencode.ai/inference/go/openai/v1"
        );

        // 逐模型 model_protocols 指定 Responses 时同样保留 Responses。
        let mut per_model_responses = RelayProfile {
            base_url: "https://opencode.ai/zen/go/v1".into(),
            protocol: RelayProtocol::ChatCompletions,
            model_protocols: [("deepseek-v4.1-flash".into(), RelayProtocol::Responses)]
                .into_iter()
                .collect(),
            ..RelayProfile::default()
        };
        prepare(&mut per_model_responses, "deepseek-v4.1-flash", Some("conv-go")).unwrap();
        assert_eq!(per_model_responses.protocol, RelayProtocol::Responses);
        assert_eq!(per_model_responses.base_url, "https://opencode.ai/zen/go/v1");

        // 逐模型显式指定 ChatCompletions 或供应商默认就是 ChatCompletions 时，照常走 ChatCompletions。
        let mut per_model_chat = RelayProfile {
            base_url: "https://opencode.ai/zen/go/v1".into(),
            protocol: RelayProtocol::Responses,
            model_protocols: [("deepseek-v4.1-flash".into(), RelayProtocol::ChatCompletions)]
                .into_iter()
                .collect(),
            ..RelayProfile::default()
        };
        prepare(&mut per_model_chat, "deepseek-v4.1-flash", Some("conv-go")).unwrap();
        assert_eq!(per_model_chat.protocol, RelayProtocol::ChatCompletions);
        assert_eq!(
            per_model_chat.base_url,
            "https://opencode.ai/inference/go/openai/v1"
        );

        // Anthropic 专属模型（如 Claude）即便供应商配了 Responses，仍必须切到 AnthropicMessages。
        let mut anthropic_only = RelayProfile {
            base_url: "https://opencode.ai/zen/go/v1".into(),
            protocol: RelayProtocol::Responses,
            ..RelayProfile::default()
        };
        prepare(&mut anthropic_only, "claude-haiku-5-5", Some("conv-go")).unwrap();
        assert_eq!(anthropic_only.protocol, RelayProtocol::AnthropicMessages);
        assert_eq!(
            anthropic_only.base_url,
            "https://opencode.ai/inference/go/anthropic/v1"
        );

        // #3973：OpenCode Go 的 Chat 默认模型（如 deepseek-v4.1-flash）显式指定 AnthropicMessages 时，
        // 必须保留 AnthropicMessages 并对齐到 `/inference/go/anthropic/v1`，不得强行切回 ChatCompletions。
        let mut go_anthropic = RelayProfile {
            base_url: "https://opencode.ai/zen/go/v1".into(),
            protocol: RelayProtocol::AnthropicMessages,
            ..RelayProfile::default()
        };
        prepare(&mut go_anthropic, "deepseek-v4.1-flash", Some("conv-go")).unwrap();
        assert_eq!(go_anthropic.protocol, RelayProtocol::AnthropicMessages);
        assert_eq!(
            go_anthropic.base_url,
            "https://opencode.ai/inference/go/anthropic/v1"
        );

        assert_eq!(
            base_url_for_protocol(
                "https://opencode.ai/zen/go/v1",
                RelayProtocol::AnthropicMessages
            )
            .as_deref(),
            Some("https://opencode.ai/inference/go/anthropic/v1")
        );
    }
}
