/// VLM (Vision Language Model) analysis for send-as-is models.
/// Batches images into groups, sends each batch as one API call.
/// Includes image-description cache, retry, concurrency limits,
/// round-depth control, dynamic context-window overflow protection,
/// and two-phase (sync + background) analysis with X-governed injection.
use serde_json::Value;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use crate::gateway::key_pool;
use crate::model_suffix::lookup_model_map;

const BATCH_SIZE: usize = 5;
/// 黄金窗口：Phase 1 同步补全的最近 N 轮 user 消息。
const GOLDEN_WINDOW_DEPTH: usize = 10;
/// Phase 2 后台可推进的最大深度（user 消息轮数）。
const ANALYZE_DEPTH_LIMIT: usize = 50;
/// 每条描述的平均 token 预算（~200 chars → estimate_tokens = 200/2 = 100）。
const AVG_DESC_BUDGET: u64 = 100;
/// per-batch 最大重试次数（共 3 次尝试）。
const MAX_RETRIES: u32 = 2;
/// 全局 VLM 并发上限（跨请求）。
const MAX_GLOBAL_VLM_CONCURRENCY: usize = 5;
/// analyze_all 总超时。
const ANALYZE_ALL_TIMEOUT: Duration = Duration::from_secs(120);
/// VLM 返回的错误文本截断长度。
const ERROR_BODY_TRUNCATE: usize = 256;
/// VLM HTTP 响应体最大字节数（4 MiB），防止异常上游响应撑爆内存。
const VLM_MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
/// 非 2xx 错误响应最多读取的字节数（足够脱敏并截断出 ERROR_BODY_TRUNCATE 字符）。
const VLM_MAX_ERROR_BODY_BYTES: usize = 64 * 1024;
/// Phase 2 后台分析最大并发任务数。
const MAX_PHASE2_CONCURRENT_TASKS: usize = 2;
/// Phase 2 后台在途去重 URL 上限，防止高频请求堆积大量克隆的 base64 任务。
const MAX_PHASE2_INFLIGHT_URLS: usize = 100;
/// 上下文窗口安全余量（0.9 = 留 10% 给上游 tokenizer 差异）。
const CONTEXT_SAFETY_MARGIN: f64 = 0.9;

// ── Global state ──────────────────────────────────────────────────────

/// 缓存容量上限。
const MAX_CACHE_CAPACITY: usize = 500;
/// 缓存 TTL（24 小时）。
const CACHE_TTL: Duration = Duration::from_secs(24 * 3600);

/// 缓存条目：(描述文本, 写入时间)。
type CacheEntry = (String, Instant);

// ── Global state ──────────────────────────────────────────────────────

/// 图片描述缓存：key=URL 的 SHA256 前 16 字节 hex，value=(描述, 写入时间)。
static VLM_CACHE: LazyLock<Mutex<HashMap<String, CacheEntry>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// 全局 VLM 信号量，限制跨请求并发数。
static VLM_SEMAPHORE: LazyLock<tokio::sync::Semaphore> =
    LazyLock::new(|| tokio::sync::Semaphore::new(MAX_GLOBAL_VLM_CONCURRENCY));

/// Phase 2 后台分析在途 URL 哈希集合（去重）与并发上限信号量。
static PHASE2_INFLIGHT: LazyLock<Mutex<HashSet<String>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));
static PHASE2_SEMAPHORE: LazyLock<Arc<tokio::sync::Semaphore>> =
    LazyLock::new(|| Arc::new(tokio::sync::Semaphore::new(MAX_PHASE2_CONCURRENT_TASKS)));

struct Phase2InflightGuard(Vec<String>);

impl Drop for Phase2InflightGuard {
    fn drop(&mut self) {
        if self.0.is_empty() {
            return;
        }
        let mut inflight = PHASE2_INFLIGHT.lock().unwrap_or_else(|e| e.into_inner());
        for key in &self.0 {
            inflight.remove(key);
        }
    }
}

fn vlm_semaphore() -> &'static tokio::sync::Semaphore {
    &VLM_SEMAPHORE
}

/// 查缓存（自动清理过期条目）。
fn cache_get(key: &str) -> Option<String> {
    let mut cache = VLM_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let entry = cache.get(key)?;
    if entry.1.elapsed() > CACHE_TTL {
        cache.remove(key);
        return None;
    }
    Some(entry.0.clone())
}

/// 写缓存（达到容量上限时清理所有过期条目，若仍满则删除 1/4 旧条目）。
fn cache_insert(key: String, value: String) {
    let mut cache = VLM_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    insert_cache_entry(&mut cache, key, value);
}

fn insert_cache_entry(cache: &mut HashMap<String, CacheEntry>, key: String, value: String) {
    if cache.len() >= MAX_CACHE_CAPACITY {
        // 先清理过期条目
        cache.retain(|_, (_, ts)| ts.elapsed() <= CACHE_TTL);
        // 若仍满，删除最旧的 1/4
        if cache.len() >= MAX_CACHE_CAPACITY {
            let remove_count = MAX_CACHE_CAPACITY / 4;
            let mut entries: Vec<_> = cache.iter().map(|(k, (_, ts))| (k.clone(), *ts)).collect();
            entries.sort_by_key(|(_, ts)| *ts);
            for (k, _) in entries.iter().take(remove_count) {
                cache.remove(k);
            }
        }
    }
    cache.insert(key, (value, Instant::now()));
}

/// 判断 key 是否在缓存中且未过期。
#[allow(dead_code)]
fn cache_contains(key: &str) -> bool {
    let cache = VLM_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    cache
        .get(key)
        .map(|(_, ts)| ts.elapsed() <= CACHE_TTL)
        .unwrap_or(false)
}

// ── Configuration ─────────────────────────────────────────────────────

/// VLM 辅助请求协议（#3973）。
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub enum VlmProtocol {
    /// 自动：复用已配置供应商时跟随其协议，自定义连接默认走 OpenAI Chat Completions。
    #[default]
    Auto,
    /// OpenAI Chat Completions (`/chat/completions`)。
    ChatCompletions,
    /// Anthropic Messages (`/v1/messages` 或 `/messages`)。
    AnthropicMessages,
    /// OpenAI Responses API (`/responses`)。
    Responses,
}

impl VlmProtocol {
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "chatcompletions" | "chat_completions" | "chat-completions" | "chat" | "openai" => {
                Self::ChatCompletions
            }
            "anthropicmessages" | "anthropic_messages" | "anthropic-messages" | "anthropic"
            | "messages" => Self::AnthropicMessages,
            "responses" | "openai_responses" | "openai-responses" => Self::Responses,
            _ => Self::Auto,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::ChatCompletions => "chatCompletions",
            Self::AnthropicMessages => "anthropicMessages",
            Self::Responses => "responses",
        }
    }

    /// 实际发出请求时使用的协议：`Auto` 回落 `ChatCompletions`。
    pub fn effective(self) -> Self {
        match self {
            Self::Auto => Self::ChatCompletions,
            other => other,
        }
    }

    pub fn from_relay_protocol(protocol: crate::settings::RelayProtocol) -> Option<Self> {
        match protocol {
            crate::settings::RelayProtocol::ChatCompletions => Some(Self::ChatCompletions),
            crate::settings::RelayProtocol::AnthropicMessages => Some(Self::AnthropicMessages),
            crate::settings::RelayProtocol::Responses => Some(Self::Responses),
            crate::settings::RelayProtocol::Gemini => None,
        }
    }

    fn to_relay_protocol(self) -> crate::settings::RelayProtocol {
        match self.effective() {
            Self::AnthropicMessages => crate::settings::RelayProtocol::AnthropicMessages,
            Self::Responses => crate::settings::RelayProtocol::Responses,
            Self::ChatCompletions | Self::Auto => crate::settings::RelayProtocol::ChatCompletions,
        }
    }
}

/// VLM 辅助请求图片编码方式（#3973）。
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub enum VlmImageEncoding {
    /// 自动：Chat/Responses 保留原样（data URL / HTTP URL）；Anthropic 将 data URL 转为 base64 块、HTTP URL 转为 url 块。
    #[default]
    Auto,
    /// Data URL (`data:<mime>;base64,...`)；远端 HTTP(S) 图片自动下载转 data URL（Anthropic 下解为 base64 源）。
    DataUrl,
    /// Base64 图片块：Anthropic 始终发送 `source.type = "base64"`（远端 HTTP 图先下载编码）；Chat/Responses 发送 base64 data URL。
    Base64,
    /// 仅发送 HTTP(S) 图片 URL；遇到本地 base64 data URL 时明确提示图片编码不兼容，避免盲发触发上游 400。
    HttpUrl,
}

impl VlmImageEncoding {
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "dataurl" | "data_url" | "data-url" => Self::DataUrl,
            "base64" | "anthropic_base64" | "anthropic-base64" | "anthropicbase64" => Self::Base64,
            "httpurl" | "http_url" | "http-url" | "url" => Self::HttpUrl,
            _ => Self::Auto,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::DataUrl => "dataUrl",
            Self::Base64 => "base64",
            Self::HttpUrl => "httpUrl",
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct VlmConfig {
    pub api_key: String,
    /// 仅复用共享池凭据时设置，供排队、下载图片和重试后重新检查 Key 状态。
    pub gateway_key: Option<key_pool::KeyRef>,
    pub gateway_limits: key_pool::KeyLimits,
    pub model: String,
    pub base_url: String,
    /// 可选：复用已配置供应商 ID（共享供应商或直连供应商）。
    pub provider_id: String,
    /// VLM 辅助请求协议（默认 Auto -> ChatCompletions）。
    pub protocol: VlmProtocol,
    /// VLM 辅助请求图片编码方式（默认 Auto）。
    pub image_encoding: VlmImageEncoding,
    /// 复用的供应商是否免鉴权。
    pub no_auth: bool,
    /// Anthropic 认证头类型（`x-api-key` 或 `authorization`）。
    pub anthropic_auth_header: String,
    /// Anthropic `max_tokens`（0 时采用适合图片描述的默认值 2048）。
    pub anthropic_max_tokens: u64,
    /// Anthropic 是否伪装 Claude Code 请求头。
    pub anthropic_impersonate_claude_code: bool,
    /// 附加自定义请求头（复用供应商时继承；命中 OpenCode 时自动补 `x-opencode-session`）。
    pub custom_headers: Vec<crate::settings::RelayHeaderKeyValue>,
    /// 自定义 User-Agent。
    pub user_agent: String,
    /// 独立代理地址（复用供应商时继承）。
    pub proxy: Option<String>,
    pub proxy_no_proxy: Option<String>,
    /// 供应商解析阶段发现的配置问题（有未缓存图片时才触发 MissingConfiguration，不影响纯文本请求）。
    pub resolution_error: Option<String>,
}

impl VlmConfig {
    fn credential_error(&self) -> Option<String> {
        if let Some(error) = &self.resolution_error {
            return Some(error.clone());
        }
        let key = self.gateway_key.as_ref()?;
        key_pool::retry_blocked(key, &self.model, Instant::now())
            .map(|_| format!("VLM 引用的供应商「{}」所选凭据当前不可用", self.provider_id))
    }

    /// 每次实际发送（含重试）独立计费，持有并发名额到响应体读完。
    fn acquire_gateway_slot(&self) -> Result<Option<key_pool::KeySlot>, String> {
        let Some(key) = &self.gateway_key else {
            return Ok(None);
        };
        key_pool::try_acquire_for(
            key,
            &self.model,
            self.gateway_limits,
            key_pool::DispatchPolicy::default(),
            Instant::now(),
        )
        .map(Some)
        .map_err(|error| {
            let reason = match error {
                key_pool::AcquireError::Full => "已达到本地并发或每分钟请求数上限",
                key_pool::AcquireError::Blocked => "所选凭据当前不可用",
            };
            format!("VLM 引用的供应商「{}」{reason}", self.provider_id)
        })
    }

    fn has_custom_auth_header(&self) -> bool {
        self.custom_headers.iter().any(|header| {
            let key = header.key.trim();
            (key.eq_ignore_ascii_case("authorization") || key.eq_ignore_ascii_case("x-api-key"))
                && !header.value.trim().is_empty()
        })
    }

    /// 配置是否足以发起 VLM 请求。
    pub fn is_complete(&self) -> bool {
        if self.credential_error().is_some() {
            return false;
        }
        if self.model.trim().is_empty() || self.base_url.trim().is_empty() {
            return false;
        }
        self.no_auth || !self.api_key.trim().is_empty() || self.has_custom_auth_header()
    }

    fn effective_protocol(&self) -> VlmProtocol {
        self.protocol.effective()
    }
}

/// VLM 配置输入参数（表单测试与运行时共用同一套解析规则）。
#[derive(Clone, Debug, Default)]
pub struct VlmConfigInput<'a> {
    pub provider_id: &'a str,
    pub protocol: &'a str,
    pub image_encoding: &'a str,
    pub api_key: &'a str,
    pub model: &'a str,
    pub base_url: &'a str,
}

/// 从目标供应商的 `RelayProfile` 解析最终可用的 `VlmConfig`。
/// 若配置了 `vlm_provider_id`，依次从共享供应商池与直连供应商列表继承协议、地址、Key、请求头与代理。
pub fn resolve_vlm_config_for_relay(
    relay: &crate::settings::RelayProfile,
    settings: Option<&crate::settings::BackendSettings>,
) -> VlmConfig {
    let gateway = (!relay.vlm_provider_id.trim().is_empty())
        .then(|| crate::gateway::store::GatewayStore::default().load().ok())
        .flatten();
    let loaded_settings = (!relay.vlm_provider_id.trim().is_empty() && settings.is_none())
        .then(|| crate::settings::SettingsStore::default().load().ok())
        .flatten();
    resolve_vlm_config_with_sources(
        VlmConfigInput {
            provider_id: &relay.vlm_provider_id,
            protocol: &relay.vlm_protocol,
            image_encoding: &relay.vlm_image_encoding,
            api_key: &relay.vlm_api_key,
            model: &relay.vlm_model,
            base_url: &relay.vlm_base_url,
        },
        settings.or(loaded_settings.as_ref()),
        gateway.as_ref(),
    )
}

/// 供 `test_vlm` 命令调用：按表单当前值 + 当前已保存的共享/直连供应商解析最终 `VlmConfig`。
pub fn resolve_vlm_config_from_input(input: VlmConfigInput<'_>) -> VlmConfig {
    let needs_lookup = !input.provider_id.trim().is_empty();
    let gateway = needs_lookup
        .then(|| crate::gateway::store::GatewayStore::default().load().ok())
        .flatten();
    let settings = needs_lookup
        .then(|| crate::settings::SettingsStore::default().load().ok())
        .flatten();
    resolve_vlm_config_with_sources(input, settings.as_ref(), gateway.as_ref())
}

/// 纯函数解析入口（便于单元测试直接注入 `BackendSettings` 与 `GatewaySettings`）。
pub fn resolve_vlm_config_with_sources(
    input: VlmConfigInput<'_>,
    settings: Option<&crate::settings::BackendSettings>,
    gateway: Option<&crate::gateway::store::GatewaySettings>,
) -> VlmConfig {
    let provider_id = input.provider_id.trim();
    let requested_protocol = VlmProtocol::parse(input.protocol);
    let image_encoding = VlmImageEncoding::parse(input.image_encoding);

    let mut config = if !provider_id.is_empty() {
        let gw_provider = gateway.and_then(|gw| gw.provider(provider_id));
        let direct_profile = settings.and_then(|s| {
            s.relay_profiles
                .iter()
                .find(|profile| profile.id == provider_id)
        });
        let Some(source_relay) = gw_provider
            .map(|provider| &provider.relay)
            .or(direct_profile)
        else {
            return VlmConfig {
                provider_id: provider_id.to_string(),
                protocol: requested_protocol,
                image_encoding,
                model: input.model.trim().to_string(),
                base_url: input.base_url.trim().to_string(),
                api_key: input.api_key.trim().to_string(),
                resolution_error: Some(format!(
                    "未找到 VLM 引用的供应商「{provider_id}」，请重新选择供应商或改用自定义连接"
                )),
                ..Default::default()
            };
        };

        let model = {
            let explicit = input.model.trim();
            if !explicit.is_empty() {
                explicit.to_string()
            } else if !source_relay.model.trim().is_empty() {
                source_relay.model.trim().to_string()
            } else {
                crate::gateway::route::relay_models(source_relay)
                    .into_iter()
                    .next()
                    .unwrap_or_default()
            }
        };

        let source_base_url = if source_relay.upstream_base_url.trim().is_empty() {
            source_relay.base_url.trim()
        } else {
            source_relay.upstream_base_url.trim()
        };
        let explicit_base_url = input.base_url.trim();
        let uses_custom_base_url = !explicit_base_url.is_empty()
            && !same_vlm_endpoint(explicit_base_url, source_base_url);

        let mut resolution_error = None;
        let resolved_protocol = if requested_protocol != VlmProtocol::Auto {
            requested_protocol
        } else {
            let source_protocol = source_relay.protocol_for_model(&model);
            let opencode_base = if source_relay.upstream_base_url.trim().is_empty() {
                source_relay.base_url.trim()
            } else {
                source_relay.upstream_base_url.trim()
            };
            let inferred_relay_protocol =
                if let Some(plan) = crate::gateway::opencode::plan_of(opencode_base) {
                    if matches!(
                        source_protocol,
                        crate::settings::RelayProtocol::AnthropicMessages
                            | crate::settings::RelayProtocol::Responses
                    ) {
                        source_protocol
                    } else {
                        crate::gateway::opencode::route_for(plan, &model)
                            .map(|route| route.protocol)
                            .unwrap_or(source_protocol)
                    }
                } else {
                    source_protocol
                };
            match VlmProtocol::from_relay_protocol(inferred_relay_protocol) {
                Some(proto) => proto,
                None => {
                    resolution_error = Some(format!(
                        "VLM 引用的供应商「{}」使用 Gemini 协议，暂不支持直接作为 VLM 上游；请显式指定 VLM 协议或改选 OpenAI/Anthropic 供应商",
                        source_relay.name
                    ));
                    VlmProtocol::ChatCompletions
                }
            }
        };

        let base_url = {
            let explicit = explicit_base_url;
            if !explicit.is_empty() {
                explicit.to_string()
            } else if !source_relay.upstream_base_url.trim().is_empty() {
                source_relay.upstream_base_url.trim().to_string()
            } else {
                source_relay.base_url.trim().to_string()
            }
        };

        let mut gateway_key = None;
        let mut gateway_limits = key_pool::KeyLimits::default();
        let api_key = {
            let explicit = input.api_key.trim();
            // 显式填写已登记的 Key 表示指定这一把，仍受它的停用、模型和限额策略约束。
            let selects_shared_key = explicit.is_empty()
                || source_relay.api_key.trim() == explicit
                || source_relay
                    .api_keys
                    .iter()
                    .any(|key| key.api_key.trim() == explicit);
            if gw_provider.is_some_and(|provider| !provider.enabled) {
                resolution_error = Some(format!("VLM 引用的供应商「{provider_id}」已停用"));
                String::new()
            } else if !uses_custom_base_url
                && let Some(provider) = gw_provider
                && let Some(gw) = gateway
                && selects_shared_key
            {
                gateway_limits = provider.key_limits();
                let now = Instant::now();
                let order = key_pool::order_credentials(
                    source_relay,
                    &model,
                    &provider.credentials,
                    gw.key_policy.mode,
                    None,
                    now,
                    false,
                );
                // 保留供应商的凭据排序，优先选择有名额的 Key。全部占满时在实际发送前再次判断。
                let selected = order.available.into_iter()
                    .filter(|candidate| explicit.is_empty() || candidate.relay.api_key.trim() == explicit)
                    .min_by_key(|candidate| {
                        key_pool::limit_state(&candidate.key, gateway_limits, now)
                            != key_pool::KeyLimitState::Free
                    });
                if let Some(candidate) = selected {
                    gateway_key = Some(candidate.key);
                    first_relay_api_key(&candidate.relay)
                } else {
                    resolution_error = Some(format!(
                        "VLM 引用的供应商「{provider_id}」当前没有可用凭据，请检查 Key 状态和模型限制"
                    ));
                    String::new()
                }
            } else if !explicit.is_empty() {
                explicit.to_string()
            } else if uses_custom_base_url {
                String::new()
            } else {
                first_relay_api_key(source_relay)
            }
        };

        let proxy = gw_provider
            .filter(|_| !uses_custom_base_url)
            .and_then(|provider| {
                provider
                    .relay
                    .gateway_proxy
                    .as_deref()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .or_else(|| {
                        let p = provider.proxy.trim();
                        (!p.is_empty()).then_some(p)
                    })
                    .map(str::to_string)
            })
            .or_else(|| {
                (!uses_custom_base_url)
                    .then(|| crate::relay_proxy::proxy_for_relay(source_relay))
                    .flatten()
            });

        VlmConfig {
            api_key,
            gateway_key,
            gateway_limits,
            model,
            base_url,
            provider_id: provider_id.to_string(),
            protocol: resolved_protocol,
            image_encoding,
            no_auth: source_relay.uses_no_auth(),
            anthropic_auth_header: if uses_custom_base_url {
                String::new()
            } else {
                source_relay.anthropic_auth_header().to_string()
            },
            anthropic_max_tokens: source_relay.anthropic_max_tokens,
            anthropic_impersonate_claude_code: source_relay.anthropic_impersonate_claude_code,
            custom_headers: if uses_custom_base_url {
                Vec::new()
            } else {
                source_relay.custom_headers.clone()
            },
            user_agent: if uses_custom_base_url {
                String::new()
            } else {
                source_relay.user_agent.clone()
            },
            proxy,
            proxy_no_proxy: source_relay.gateway_proxy_no_proxy.clone().filter(|_| !uses_custom_base_url),
            resolution_error,
        }
    } else {
        VlmConfig {
            api_key: input.api_key.trim().to_string(),
            model: input.model.trim().to_string(),
            base_url: input.base_url.trim().to_string(),
            provider_id: String::new(),
            protocol: requested_protocol.effective(),
            image_encoding,
            ..Default::default()
        }
    };

    // OpenCode Go / Zen 专用适配：按最终协议自动对齐入口路径并补齐必需的 `x-opencode-session` 头（#3973）。
    if crate::gateway::opencode::plan_of(&config.base_url).is_some() {
        let relay_proto = config.effective_protocol().to_relay_protocol();
        if let Some(aligned) =
            crate::gateway::opencode::base_url_for_protocol(&config.base_url, relay_proto)
        {
            config.base_url = aligned;
        }
        let has_session = config.custom_headers.iter().any(|header| {
            header.key.trim().eq_ignore_ascii_case("x-opencode-session")
                && !header.value.trim().is_empty()
        });
        if !has_session {
            let sid = crate::gateway::opencode::session_id(Some("codexpp-vlm"));
            config.custom_headers.retain(|header| {
                !header.key.trim().eq_ignore_ascii_case("x-opencode-session")
                    && !header.key.trim().eq_ignore_ascii_case("x-opencode-session-id")
            });
            for key in ["x-opencode-session", "x-opencode-session-id"] {
                config.custom_headers.push(crate::settings::RelayHeaderKeyValue {
                    key: key.to_string(),
                    value: sid.clone(),
                });
            }
        }
    }

    config
}

fn same_vlm_endpoint(left: &str, right: &str) -> bool {
    left.trim().trim_end_matches('/').eq_ignore_ascii_case(right.trim().trim_end_matches('/'))
}

fn first_relay_api_key(relay: &crate::settings::RelayProfile) -> String {
    if !relay.api_key.trim().is_empty() {
        return relay.api_key.trim().to_string();
    }
    relay
        .api_keys
        .iter()
        .find_map(|entry| {
            let key = entry.api_key.trim();
            (!key.is_empty()).then(|| key.to_string())
        })
        .unwrap_or_default()
}

// ── Public helpers ────────────────────────────────────────────────────

/// 图片处理模式（per-model）。
#[derive(Clone, Copy, PartialEq, Eq, Debug, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ImageHandling {
    /// 图片原样保留，不做任何处理（默认）。
    #[serde(rename = "send-as-is")]
    SendAsIs,
    /// 剥离图片块，替换为占位符，不调 VLM。
    #[serde(rename = "strip")]
    Strip,
    /// VLM 分析管线（两阶段：同步当前+黄金窗口，后台补深层）。
    #[serde(rename = "vlm")]
    Vlm,
}

/// 逐项解析，单个未知模式不能让其它模型的图片处理设置一起失效。
fn image_modes(raw: &str) -> std::collections::BTreeMap<String, ImageHandling> {
    let Ok(Value::Object(map)) = serde_json::from_str(raw) else {
        return Default::default();
    };
    map.into_iter()
        .filter(|(model, _)| !model.trim().is_empty())
        .filter_map(|(model, value)| Some((model, serde_json::from_value(value).ok()?)))
        .collect()
}

pub(crate) fn has_image_preprocessing(raw: &str) -> bool {
    image_modes(raw)
        .values()
        .any(|mode| *mode != ImageHandling::SendAsIs)
}

/// 解析 model_vlm JSON，返回该模型的图片处理模式。
///
/// 未命中任何一级回退时返回 `SendAsIs`（默认行为不变，per-profile 单值配置也
/// 不进这张 map，不受影响）。
pub fn image_handling_mode(model: &str, model_vlm_json: &str) -> ImageHandling {
    lookup_model_map(&image_modes(model_vlm_json), model)
        .copied()
        .unwrap_or(ImageHandling::SendAsIs)
}

/// 图片块所在的字段名。
///
/// Chat Completions（以及 Responses 的普通消息）落在 `content`；
/// Responses 协议下函数和自定义工具的结果都写入 `output[]`。
/// 两边都要扫到，否则 strip / VLM 对 tool 返回的图片会整个空转。
fn content_key(msg: &Value) -> Option<&'static str> {
    if matches!(
        msg["type"].as_str(),
        Some("function_call_output" | "custom_tool_call_output" | "computer_call_output")
    ) {
        Some("output")
    } else if msg.get("content").is_some() {
        Some("content")
    } else if msg.get("output").is_some() {
        Some("output")
    } else {
        None
    }
}

fn extract_part_image_url(part: &Value) -> Option<String> {
    let kind = part.get("type").and_then(Value::as_str).unwrap_or("");
    match kind {
        "image_url" | "input_image" => part
            .pointer("/image_url/url")
            .or_else(|| part.pointer("/image_url"))
            .or_else(|| part.get("url"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|url| !url.is_empty())
            .map(str::to_string),
        "image" => {
            let source = part.get("source")?;
            match source.get("type").and_then(Value::as_str) {
                Some("base64") => {
                    let media = source
                        .get("media_type")
                        .and_then(Value::as_str)
                        .filter(|value| !value.trim().is_empty())
                        .unwrap_or("image/png");
                    let data = source
                        .get("data")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|value| !value.is_empty())?;
                    Some(format!("data:{media};base64,{data}"))
                }
                Some("url") => source
                    .get("url")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_string),
                _ => None,
            }
        }
        _ => None,
    }
}

fn is_image_block(part: &Value) -> bool {
    matches!(
        part.get("type").and_then(Value::as_str),
        Some("image_url" | "input_image" | "image")
    )
}

/// 只进入 Anthropic 定义的嵌套内容，避免将工具参数、文档元数据等当成消息。
fn nested_image_content_path(part: &Value) -> Option<&'static str> {
    match part.get("type").and_then(Value::as_str) {
        Some("tool_result") => Some("/content"),
        Some("document") if part["source"]["type"] == "content" => Some("/source/content"),
        _ => None,
    }
}

fn collect_image_parts<'a>(content: &'a Value, images: &mut Vec<&'a Value>) {
    let parts = content
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_else(|| std::slice::from_ref(content));
    for part in parts {
        if is_image_block(part) {
            images.push(part);
        } else if let Some(path) = nested_image_content_path(part)
            && let Some(nested) = part.pointer(path)
        {
            collect_image_parts(nested, images);
        }
    }
}

fn message_image_parts(msg: &Value) -> Vec<&Value> {
    if is_image_block(msg) {
        return vec![msg];
    }
    let mut images = Vec::new();
    if let Some(key) = content_key(msg)
        && let Some(parts) = msg.get(key)
    {
        collect_image_parts(parts, &mut images);
    }
    images
}

/// 筛选历史窗口或改写消息前先检查整段输入，避免丢失文件引用和工具续接关系。
fn validate_image_inputs(
    messages: &[Value],
    mode: ImageHandling,
) -> Result<(), VlmPreprocessError> {
    for msg in messages {
        // computer_call_output 的 output 只能是截图对象，无法用文本替代并保留 call_id 配对。
        let output = &msg["output"];
        if msg["type"] == "computer_call_output"
            && (output["type"] == "computer_screenshot"
                || !output["image_url"].is_null()
                || !output["file_id"].is_null())
        {
            return Err(VlmPreprocessError::ImageFormatRejected(
                "本地无法将 Responses computer_call_output 的 computer_screenshot 截图（image_url 或 file_id）替换成文本。请使用支持截图的模型并选择原样发送。".into(),
            ));
        }
        if mode == ImageHandling::Vlm
            && message_image_parts(msg)
                .into_iter()
                .any(|part| extract_part_image_url(part).is_none())
        {
            return Err(VlmPreprocessError::ImageFormatRejected(
                "本地无法读取图片内容（缺少有效网址、file_id 或 image.source.type=file）供 VLM 分析。请提供图片的 base64 数据或 HTTP(S) 网址。".into(),
            ));
        }
    }
    Ok(())
}

/// Responses 也可能把图片直接放在 input[]。按独立的 user 消息处理，保留与其它输入的顺序。
fn wrap_bare_images(messages: &mut [Value]) {
    for item in messages.iter_mut().filter(|item| is_image_block(item)) {
        let image = item.take();
        *item = json!({"role": "user"});
        item["content"] = Value::Array(vec![image]);
    }
}

fn text_block_type(responses: bool) -> &'static str {
    // Responses 的工具结果也属于模型输入。
    if responses { "input_text" } else { "text" }
}

fn strip_images_in_parts(content: &mut Value, block_type: &str, replace_with_placeholder: bool) {
    // 单对象和数组用同一套规则，只有可能含图的块才需要转成可追加文本的数组。
    if is_image_block(content) || nested_image_content_path(content).is_some() {
        *content = Value::Array(vec![content.take()]);
    }
    let Some(parts) = content.as_array_mut() else {
        return;
    };
    let mut new_parts: Vec<Value> = Vec::with_capacity(parts.len());
    for mut part in parts.drain(..) {
        if is_image_block(&part) {
            if replace_with_placeholder {
                new_parts.push(serde_json::json!({"type": block_type, "text": "[图片已省略]"}));
            }
            continue;
        }
        if let Some(path) = nested_image_content_path(&part)
            && let Some(nested) = part.pointer_mut(path)
        {
            // 描述按消息汇总注入，文档内保留块位置，避免纯图文档变空或引用索引错位。
            let keep_positions = replace_with_placeholder || path == "/source/content";
            strip_images_in_parts(nested, "text", keep_positions);
        }
        new_parts.push(part);
    }
    *parts = new_parts;
}

/// 纯剥离模式：删除所有消息中的图片块，替换为 "[图片已省略]"。
/// 不调 VLM，不入缓存，不注入描述。无法保留工具续接时返回错误，调用方应停止转发。
pub fn strip_images_only(messages: &mut [Value]) -> Result<(), VlmPreprocessError> {
    // 兼容只传消息数组的调用方。转发链路直接按请求字段区分协议。
    let responses = messages.iter().any(|msg| {
        is_image_block(msg)
            || msg.get("output").is_some()
            || message_image_parts(msg).iter().any(|part| part["type"] == "input_image")
    });
    strip_images_for_protocol(messages, responses)
}

fn strip_images_for_protocol(
    messages: &mut [Value],
    responses: bool,
) -> Result<(), VlmPreprocessError> {
    validate_image_inputs(messages, ImageHandling::Strip)?;
    if responses {
        wrap_bare_images(messages);
    }
    for msg in messages {
        let Some(key) = content_key(msg) else {
            continue;
        };
        if let Some(content) = msg.get_mut(key) {
            strip_images_in_parts(content, text_block_type(responses), true);
        }
    }
    Ok(())
}

/// 协议代理和 Anthropic 原生直通共用图片处理，仅改写消息，保留原生请求参数。
pub(crate) async fn preprocess_images(
    body: &mut Value,
    relay: &crate::settings::RelayProfile,
    settings: Option<&crate::settings::BackendSettings>,
    model: &str,
    thread_id: Option<&str>,
    mode: ImageHandling,
) -> Result<(), VlmPreprocessError> {
    let config = match mode {
        ImageHandling::SendAsIs => return Ok(()),
        ImageHandling::Strip => None,
        ImageHandling::Vlm => Some(resolve_vlm_config_for_relay(relay, settings)),
    };
    for field in ["messages", "input"] {
        let Some(messages) = body.get_mut(field).and_then(Value::as_array_mut) else {
            continue;
        };
        let responses = field == "input";
        if let Some(config) = &config {
            strip_image_blocks_with_context(
                messages,
                config,
                &relay.model_windows,
                &relay.context_window,
                model,
                thread_id,
                responses,
            )
            .await?;
        } else {
            strip_images_for_protocol(messages, responses)?;
        }
    }
    Ok(())
}

// ── URL hashing ───────────────────────────────────────────────────────

fn url_hash(url: &str) -> String {
    let hash = Sha256::digest(url.as_bytes());
    hash[..16].iter().map(|b| format!("{b:02x}")).collect()
}

/// 多图批次组合缓存键：仅在单批含多张图片时使用，避免把多图联合描述污染写入单图键。
fn batch_hash(urls: &[String]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"batch:");
    for url in urls {
        hasher.update((url.len() as u64).to_le_bytes());
        hasher.update(url.as_bytes());
    }
    let hash = hasher.finalize();
    hash[..16].iter().map(|b| format!("{b:02x}")).collect()
}

// ── URL collection ────────────────────────────────────────────────────

/// 收集单条消息中的全部图片 URL（不修改消息）。
fn collect_urls(msg: &Value) -> Vec<String> {
    message_image_parts(msg)
        .into_iter()
        .filter_map(extract_part_image_url)
        .collect()
}

fn is_vlm_message_role(msg: &Value) -> bool {
    if matches!(
        msg.get("role").and_then(Value::as_str),
        Some("user") | Some("tool")
    ) {
        return true;
    }
    // Responses 协议的 tool 输出条目没有 role，只有 type。
    matches!(
        msg.get("type").and_then(Value::as_str),
        Some("function_call_output") | Some("custom_tool_call_output")
    )
}

/// 收集最近 `depth_limit` 轮对话（user/tool 消息，无论是否带图）中的带图消息（最新优先），
/// 返回 `(message_index, Vec<url>)`。
fn collect_recent_image_messages(
    messages: &[Value],
    depth_limit: usize,
) -> Vec<(usize, Vec<String>)> {
    // 1. 取最近 depth_limit 条 user/tool 消息（全部，不限是否带图）
    let message_indices: Vec<usize> = messages
        .iter()
        .enumerate()
        .filter(|(_, message)| is_vlm_message_role(message))
        .map(|(i, _)| i)
        .rev()
        .take(depth_limit)
        .collect();
    // 2. 在其中找出带图消息（已按最新优先排序）
    message_indices
        .into_iter()
        .map(|i| (i, collect_urls(&messages[i])))
        .filter(|(_, urls)| !urls.is_empty())
        .collect()
}

// ── Image stripping ───────────────────────────────────────────────────

/// 删除所有消息中的全部 image 块。
fn strip_all_images(messages: &mut [Value]) {
    for msg in messages.iter_mut() {
        let Some(content) = content_key(msg).and_then(|key| msg.get_mut(key)) else {
            continue;
        };
        strip_images_in_parts(content, "text", false);
    }
}

// ── Context window ────────────────────────────────────────────────────

/// 从 relay 配置解析模型上下文窗口上限（token 数）。
/// 三级 fallback：model_windows JSON → context_window 全局 → 272_000 硬兜底。
/// map 查表走与 `image_handling_mode` 同一套 key 归一化（剥后缀 + 大小写回退），
/// 否则按模型配好的窗口会被请求体里的 `[1M]` 后缀整条错过（issue #2345）。
fn resolve_context_window(
    model_windows_json: &str,
    context_window_str: &str,
    request_model: &str,
) -> u64 {
    if let Ok(map) =
        serde_json::from_str::<std::collections::BTreeMap<String, String>>(model_windows_json)
    {
        if let Some(w) = lookup_context_window(&map, request_model) {
            return w;
        }
    }
    if let Ok(w) = context_window_str.parse::<u64>() {
        if w > 0 {
            return w;
        }
    }
    272_000
}

/// 完整名优先，短名回退，最后才把配置 key 的 provider 前缀剥掉。
/// 多个 provider 剥头后撞名时不猜，避免把 A 供应商的窗口套到 B 供应商上。
fn lookup_context_window(
    map: &std::collections::BTreeMap<String, String>,
    request_model: &str,
) -> Option<u64> {
    for candidate in [request_model, &provider_short_name(request_model)] {
        if let Some(token) = lookup_model_map(map, candidate)
            && let Some(window) = crate::model_suffix::parse_window_token(&token)
        {
            return Some(window);
        }
    }

    let request_short_name = provider_short_name(request_model);
    let normalized_matches: Vec<_> = map
        .iter()
        .filter(|(key, _)| provider_short_name(key).eq_ignore_ascii_case(&request_short_name))
        .collect();

    if let Some(provider) = request_model.split_once('/').map(|(provider, _)| provider) {
        let same_provider: Vec<_> = normalized_matches
            .iter()
            .filter(|(key, _)| {
                key.split_once('/')
                    .map(|(key_provider, _)| key_provider.eq_ignore_ascii_case(provider))
                    .unwrap_or(false)
            })
            .collect();
        if same_provider.len() == 1
            && let Some(window) = crate::model_suffix::parse_window_token(same_provider[0].1)
        {
            return Some(window);
        }
    }

    if normalized_matches.len() == 1
        && let Some(window) = crate::model_suffix::parse_window_token(normalized_matches[0].1)
    {
        return Some(window);
    }
    None
}

fn provider_short_name(raw: &str) -> String {
    let normalized = crate::model_suffix::normalize_model_key(raw);
    normalized
        .rsplit('/')
        .next()
        .unwrap_or(&normalized)
        .to_string()
}

const MESSAGE_OVERHEAD_TOKENS: usize = 8;

/// 只估算模型会看到的语义文本，不把 JSON key、id、图片块和转义开销整包算进去。
fn estimate_tokens(messages: &[Value]) -> usize {
    let mut ascii_chars = 0usize;
    let mut non_ascii_chars = 0usize;
    for message in messages {
        collect_semantic_text(message, "", &mut ascii_chars, &mut non_ascii_chars);
    }
    let text_tokens = ascii_chars.div_ceil(3) + non_ascii_chars;
    text_tokens.saturating_add(messages.len().saturating_mul(MESSAGE_OVERHEAD_TOKENS))
}

fn collect_semantic_text(
    value: &Value,
    key: &str,
    ascii_chars: &mut usize,
    non_ascii_chars: &mut usize,
) {
    match value {
        Value::String(text) if is_semantic_text_key(key) => {
            for character in text.chars() {
                if character.is_ascii() {
                    *ascii_chars = ascii_chars.saturating_add(1);
                } else {
                    *non_ascii_chars = non_ascii_chars.saturating_add(1);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_semantic_text(item, key, ascii_chars, non_ascii_chars);
            }
        }
        Value::Object(map) => {
            for (child_key, child) in map {
                collect_semantic_text(child, child_key, ascii_chars, non_ascii_chars);
            }
        }
        _ => {}
    }
}

fn is_semantic_text_key(key: &str) -> bool {
    matches!(key, "content" | "text" | "output" | "arguments" | "name")
}

#[derive(Debug, Clone, Copy)]
struct ContextTokenEstimate {
    tokens: u64,
    method: &'static str,
    actual_context_used: Option<u64>,
    estimated_new_tokens: Option<usize>,
}

fn resolve_context_token_estimate(
    messages: &[Value],
    request_model: &str,
    thread_id: Option<&str>,
) -> ContextTokenEstimate {
    let anchor = crate::context_usage::anchor_for(thread_id, request_model);
    if let Some(anchor) = anchor.as_ref().filter(|anchor| {
        messages.len() >= anchor.covered_message_count
            && messages
                .get(anchor.boundary_message_index)
                .is_some_and(|message| {
                    crate::context_usage::message_matches_anchor(message, anchor)
                })
    }) {
        let new_tokens = estimate_tokens(&messages[anchor.covered_message_count..]);
        ContextTokenEstimate {
            tokens: anchor.context_used.saturating_add(new_tokens as u64),
            method: "actual_usage_plus_delta",
            actual_context_used: Some(anchor.context_used),
            estimated_new_tokens: Some(new_tokens),
        }
    } else {
        ContextTokenEstimate {
            tokens: estimate_tokens(messages) as u64,
            method: "semantic_text_v1",
            actual_context_used: None,
            estimated_new_tokens: None,
        }
    }
}

// ── VLM API call ──────────────────────────────────────────────────────

/// VLM HTTP 请求超时：测试中用短超时以便 wiremock 触发超时路径。
/// 本地 VLM（如 Ollama 上的 qwen3-vl）在 CPU 上推理一张大图可能超过 30 秒，
/// 超时值要给本地部署留余量；整体仍受 ANALYZE_ALL_TIMEOUT 约束。
#[cfg(not(test))]
const VLM_REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);
#[cfg(test)]
const VLM_REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// VLM 单条描述提示词：真实识图链路与「测试 VLM」共用（同源契约，spec §5.1）。
const VLM_DESCRIBE_PROMPT: &str = "请描述图片内容。如包含文字，请精确提取图片中的文字。";
/// Anthropic Messages VLM 的默认 max_tokens（视觉描述通常在数百 token 内）。
const VLM_ANTHROPIC_DEFAULT_MAX_TOKENS: u64 = 2048;
/// 将远端 HTTP(S) 图片转成 base64 / data URL 时的最大下载字节数（20 MiB）。
const VLM_MAX_REMOTE_IMAGE_BYTES: usize = 20 * 1024 * 1024;

/// 准备发往 VLM 上游的单张图片。
#[derive(Clone, Debug, PartialEq, Eq)]
enum PreparedVlmImage {
    /// OpenAI Chat Completions / Responses 使用的 URL（`data:...` 或 `http(s)://...`）。
    Url(String),
    /// Anthropic Messages `source.type = "base64"`。
    AnthropicBase64 { media_type: String, data: String },
    /// Anthropic Messages `source.type = "url"`。
    AnthropicUrl(String),
}

pub(crate) fn is_http_url(url: &str) -> bool {
    let trimmed = url.trim();
    ["http://", "https://"].iter().any(|scheme| {
        trimmed
            .get(..scheme.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(scheme))
    })
}

pub(crate) fn parse_image_data_url_parts(url: &str) -> Option<(String, String)> {
    let (scheme, rest) = url.trim().split_at_checked("data:".len())?;
    if !scheme.eq_ignore_ascii_case("data:") {
        return None;
    }
    let (meta, raw_data) = rest.split_once(',')?;
    if !meta.to_ascii_lowercase().contains("base64") {
        return None;
    }
    let media_type = meta.split(';').next().unwrap_or("").trim();
    let media_type = if media_type.is_empty()
        || media_type.eq_ignore_ascii_case("application/octet-stream")
    {
        "image/png"
    } else {
        media_type
    };
    let data: String = raw_data
        .chars()
        .filter(|ch| !ch.is_ascii_whitespace())
        .collect();
    if data.is_empty() {
        return None;
    }
    Some((media_type.to_string(), data))
}

/// 当前 image 特性只含 PNG/JPEG。GIF 按块边界检查帧和数据子块，避免把调色板中的逗号误认成图像。
fn validate_gif_frames(bytes: &[u8]) -> Option<()> {
    let palette_size = |flags: u8| {
        if flags & 0x80 == 0 {
            0
        } else {
            3usize << ((flags & 7) + 1)
        }
    };
    let screen = bytes.get(6..13)?;
    if screen[..2] == [0, 0] || screen[2..4] == [0, 0] {
        return None;
    }
    let mut blocks = bytes.get(13 + palette_size(screen[4])..)?;
    let mut has_frame = false;
    loop {
        let (&kind, rest) = blocks.split_first()?;
        blocks = match kind {
            0x3b => return has_frame.then_some(()),
            0x21 => rest.get(1..)?, // 扩展标签后也是以长度开头的数据子块。
            0x2c => {
                let frame = rest.get(..9)?;
                if frame[4..6] == [0, 0] || frame[6..8] == [0, 0] {
                    return None;
                }
                let data = rest.get(9 + palette_size(frame[8])..)?;
                let (&lzw_size, subblocks) = data.split_first()?;
                if !(2..=8).contains(&lzw_size) || *subblocks.first()? == 0 {
                    return None;
                }
                has_frame = true;
                subblocks
            }
            _ => return None,
        };
        loop {
            let (&size, rest) = blocks.split_first()?;
            blocks = rest.get(usize::from(size)..)?;
            if size == 0 {
                break;
            }
        }
    }
}

/// WebP 的 VP8X 仅声明扩展格式，还需检查静态图片或 ANMF 帧里的 VP8/VP8L 图像数据。
fn validate_webp_chunks(mut chunks: &[u8], in_frame: bool) -> Option<()> {
    let mut has_image = false;
    while !chunks.is_empty() {
        let kind = chunks.get(..4)?;
        let size = u32::from_le_bytes(chunks.get(4..8)?.try_into().ok()?) as usize;
        let (data, rest) = chunks.get(8..)?.split_at_checked(size)?;
        chunks = rest.get(size % 2..)?; // RIFF 按偶数字节对齐。
        match kind {
            b"VP8 " if data.len() > 10 && data[3..6] == [0x9d, 0x01, 0x2a] => has_image = true,
            b"VP8L" if data.len() > 5 && data[0] == 0x2f => has_image = true,
            b"ANMF" if !in_frame => {
                validate_webp_chunks(data.get(16..)?, true)?;
                has_image = true;
            }
            b"VP8 " | b"VP8L" | b"ANMF" => return None,
            _ => {}
        }
    }
    has_image.then_some(())
}

/// 以下载到的内容为准，避免将 HTTP 200 的登录页或伪造的 Content-Type 发给 VLM。
pub(crate) fn remote_image_media_type(bytes: &[u8]) -> Option<&'static str> {
    use image::ImageFormat;
    let format = image::guess_format(bytes).ok()?;
    match format {
        ImageFormat::Png | ImageFormat::Jpeg => {
            let mut reader = image::ImageReader::with_format(std::io::Cursor::new(bytes), format);
            let mut limits = image::Limits::default();
            limits.max_alloc = Some(256 * 1024 * 1024);
            reader.limits(limits);
            reader.decode().ok()?;
        }
        ImageFormat::Gif => validate_gif_frames(bytes)?,
        ImageFormat::WebP => {
            let riff_size = u32::from_le_bytes(bytes.get(4..8)?.try_into().ok()?) as usize;
            validate_webp_chunks(bytes.get(12..riff_size.checked_add(8)?)?, false)?;
        }
        _ => return None,
    }
    Some(format.to_mime_type())
}

async fn fetch_http_image_as_base64(
    url: &str,
    client: &reqwest::Client,
) -> Result<(String, String), VlmCallError> {
    use base64::Engine as _;
    let resp = client
        .get(url)
        .timeout(VLM_REQUEST_TIMEOUT)
        .send()
        .await
        .map_err(|e| VlmCallError::Other(format!("下载图片 URL 失败：{}", e.without_url())))?;
    if !resp.status().is_success() {
        return Err(VlmCallError::Other(format!(
            "下载图片 URL 失败（HTTP {}）",
            resp.status().as_u16()
        )));
    }
    let bytes = read_bounded_response_bytes(resp, VLM_MAX_REMOTE_IMAGE_BYTES)
        .await
        .map_err(|err| match err {
            BoundedReadError::TooLarge(limit) => VlmCallError::InvalidImage(format!(
                "远程图片超过 {} MiB 下载上限",
                limit / (1024 * 1024)
            )),
            BoundedReadError::Request(err) => {
                VlmCallError::Other(format!("request failed: {}", err.without_url()))
            }
        })?;
    tokio::task::spawn_blocking(move || {
        let media_type = remote_image_media_type(&bytes).ok_or_else(|| {
            VlmCallError::InvalidImage(
                "下载的图片内容无效，请提供可直接访问的 PNG、JPEG、GIF 或 WebP 图片。".into(),
            )
        })?;
        let encoded = base64::engine::general_purpose::STANDARD.encode(&bytes);
        Ok((media_type.to_string(), encoded))
    })
    .await
    .map_err(|_| VlmCallError::Other("校验远程图片失败".into()))?
}

async fn prepare_vlm_images(
    urls: &[String],
    protocol: VlmProtocol,
    encoding: VlmImageEncoding,
    client: &reqwest::Client,
) -> Result<Vec<PreparedVlmImage>, VlmCallError> {
    let protocol = protocol.effective();
    let mut prepared = Vec::with_capacity(urls.len());
    for raw in urls {
        let url = raw.trim();
        let item = match (protocol, encoding) {
            (_, VlmImageEncoding::HttpUrl) => {
                if !is_http_url(url) {
                    return Err(VlmCallError::ImageFormatRejected(
                        "当前 VLM 图片编码设为 HTTP(S) 图片 URL，无法直接发送本地 base64 data URL 图片；请将 VLM 协议切换为 Anthropic Messages（base64）或将图片编码改为自动 / Data URL"
                            .to_string(),
                    ));
                }
                match protocol {
                    VlmProtocol::AnthropicMessages => PreparedVlmImage::AnthropicUrl(url.to_string()),
                    _ => PreparedVlmImage::Url(url.to_string()),
                }
            }
            (VlmProtocol::AnthropicMessages, VlmImageEncoding::Auto) => {
                if let Some((media_type, data)) = parse_image_data_url_parts(url) {
                    PreparedVlmImage::AnthropicBase64 { media_type, data }
                } else if is_http_url(url) {
                    PreparedVlmImage::AnthropicUrl(url.to_string())
                } else {
                    return Err(VlmCallError::ImageFormatRejected(
                        "Anthropic Messages 协议仅支持 base64 data URL 或 HTTP(S) 图片 URL".to_string(),
                    ));
                }
            }
            (VlmProtocol::AnthropicMessages, VlmImageEncoding::DataUrl | VlmImageEncoding::Base64) => {
                if let Some((media_type, data)) = parse_image_data_url_parts(url) {
                    PreparedVlmImage::AnthropicBase64 { media_type, data }
                } else if is_http_url(url) {
                    let (media_type, data) = fetch_http_image_as_base64(url, client).await?;
                    PreparedVlmImage::AnthropicBase64 { media_type, data }
                } else {
                    return Err(VlmCallError::ImageFormatRejected(
                        "无法将当前图片编码为 Anthropic base64 图片块".to_string(),
                    ));
                }
            }
            (_, VlmImageEncoding::DataUrl | VlmImageEncoding::Base64) => {
                if let Some((media_type, data)) = parse_image_data_url_parts(url) {
                    PreparedVlmImage::Url(format!("data:{media_type};base64,{data}"))
                } else if is_http_url(url) {
                    let (media_type, data) = fetch_http_image_as_base64(url, client).await?;
                    PreparedVlmImage::Url(format!("data:{media_type};base64,{data}"))
                } else {
                    PreparedVlmImage::Url(url.to_string())
                }
            }
            (_, VlmImageEncoding::Auto) => PreparedVlmImage::Url(url.to_string()),
        };
        prepared.push(item);
    }
    Ok(prepared)
}

/// 构造 VLM 请求体（按协议生成 Chat Completions / Anthropic Messages / Responses 形态）。
/// 真实链路（call_vlm_batch）与测试入口（test_vlm_once）共用，保证同源契约。
fn build_vlm_request_body_for_protocol(
    images: &[PreparedVlmImage],
    model: &str,
    protocol: VlmProtocol,
    anthropic_max_tokens: u64,
) -> Value {
    match protocol.effective() {
        VlmProtocol::AnthropicMessages => {
            let mut blocks: Vec<Value> = images
                .iter()
                .map(|image| match image {
                    PreparedVlmImage::AnthropicBase64 { media_type, data } => json!({
                        "type": "image",
                        "source": {
                            "type": "base64",
                            "media_type": media_type,
                            "data": data,
                        }
                    }),
                    PreparedVlmImage::AnthropicUrl(url) | PreparedVlmImage::Url(url) => json!({
                        "type": "image",
                        "source": {
                            "type": "url",
                            "url": url,
                        }
                    }),
                })
                .collect();
            blocks.push(json!({
                "type": "text",
                "text": VLM_DESCRIBE_PROMPT,
            }));
            let max_tokens = if anthropic_max_tokens > 0 {
                anthropic_max_tokens
            } else {
                VLM_ANTHROPIC_DEFAULT_MAX_TOKENS
            };
            json!({
                "model": model,
                "max_tokens": max_tokens,
                "messages": [{"role": "user", "content": blocks}],
                "stream": false,
            })
        }
        VlmProtocol::Responses => {
            let mut parts: Vec<Value> = images
                .iter()
                .map(|image| {
                    let url = match image {
                        PreparedVlmImage::Url(url) | PreparedVlmImage::AnthropicUrl(url) => {
                            url.clone()
                        }
                        PreparedVlmImage::AnthropicBase64 { media_type, data } => {
                            format!("data:{media_type};base64,{data}")
                        }
                    };
                    json!({"type": "input_image", "image_url": url})
                })
                .collect();
            parts.push(json!({
                "type": "input_text",
                "text": VLM_DESCRIBE_PROMPT,
            }));
            json!({
                "model": model,
                "input": [{"role": "user", "content": parts}],
                "stream": false,
            })
        }
        VlmProtocol::ChatCompletions | VlmProtocol::Auto => {
            let mut parts: Vec<Value> = images
                .iter()
                .map(|image| {
                    let url = match image {
                        PreparedVlmImage::Url(url) | PreparedVlmImage::AnthropicUrl(url) => {
                            url.clone()
                        }
                        PreparedVlmImage::AnthropicBase64 { media_type, data } => {
                            format!("data:{media_type};base64,{data}")
                        }
                    };
                    json!({"type": "image_url", "image_url": {"url": url}})
                })
                .collect();
            parts.push(json!({
                "type": "text",
                "text": VLM_DESCRIBE_PROMPT,
            }));
            json!({
                "model": model,
                "messages": [{"role": "user", "content": parts}],
                "stream": false,
            })
        }
    }
}

/// 兼容旧单测 helper：构造默认 Chat Completions 请求体。
#[cfg(test)]
fn build_vlm_request_body(urls: &[String], model: &str) -> Value {
    let images: Vec<PreparedVlmImage> = urls
        .iter()
        .map(|url| PreparedVlmImage::Url(url.clone()))
        .collect();
    build_vlm_request_body_for_protocol(&images, model, VlmProtocol::ChatCompletions, 0)
}

/// 按协议构造 VLM 端点 URL。真实链路与「测试 VLM」共用（同源契约）。
pub(crate) fn vlm_endpoint_for_protocol(base_url: &str, protocol: VlmProtocol) -> String {
    let trimmed = base_url.trim();
    match protocol.effective() {
        VlmProtocol::AnthropicMessages => crate::anthropic_bridge::anthropic_messages_url(trimmed),
        VlmProtocol::Responses => {
            let base = trimmed.trim_end_matches('#').trim_end_matches('/');
            if base.to_ascii_lowercase().ends_with("/responses") {
                base.to_string()
            } else {
                format!("{base}/responses")
            }
        }
        VlmProtocol::ChatCompletions | VlmProtocol::Auto => {
            let base = trimmed.trim_end_matches('#').trim_end_matches('/');
            if base.to_ascii_lowercase().ends_with("/chat/completions") {
                base.to_string()
            } else {
                format!("{base}/chat/completions")
            }
        }
    }
}

/// 为 VLM 请求注入协议感知的认证头与自定义请求头。
fn apply_vlm_request_headers(
    builder: reqwest::RequestBuilder,
    config: &VlmConfig,
) -> reqwest::RequestBuilder {
    let protocol = config.effective_protocol();
    let mut builder = builder;
    let api_key = config.api_key.trim();
    let has_custom_authorization = crate::relay_headers::has_authorization(&config.custom_headers);
    let has_custom_x_api_key = config.custom_headers.iter().any(|header| {
        header.key.trim().eq_ignore_ascii_case("x-api-key") && !header.value.trim().is_empty()
    });
    match protocol {
        VlmProtocol::AnthropicMessages => {
            if !config.no_auth && !api_key.is_empty() {
                let wants_bearer = config
                    .anthropic_auth_header
                    .trim()
                    .eq_ignore_ascii_case(crate::anthropic_bridge::ANTHROPIC_AUTH_HEADER_BEARER);
                if wants_bearer {
                    if !has_custom_authorization {
                        builder = builder.bearer_auth(api_key);
                    }
                } else if !has_custom_x_api_key {
                    builder = builder.header("x-api-key", api_key);
                }
            }
            let has_custom_version = config.custom_headers.iter().any(|header| {
                header
                    .key
                    .trim()
                    .eq_ignore_ascii_case("anthropic-version")
            });
            if !has_custom_version {
                builder = builder.header(
                    "anthropic-version",
                    crate::anthropic_bridge::ANTHROPIC_VERSION,
                );
            }
            if config.anthropic_impersonate_claude_code {
                let has_custom_beta = config
                    .custom_headers
                    .iter()
                    .any(|header| header.key.trim().eq_ignore_ascii_case("anthropic-beta"));
                if !has_custom_beta {
                    builder =
                        builder.header("anthropic-beta", crate::anthropic_bridge::CLAUDE_CODE_BETA);
                }
                builder = builder.header("x-app", "cli");
            }
        }
        VlmProtocol::ChatCompletions | VlmProtocol::Responses | VlmProtocol::Auto => {
            if !config.no_auth && !has_custom_authorization && !api_key.is_empty() {
                builder = builder.bearer_auth(api_key);
            }
        }
    }
    crate::relay_headers::apply_headers(builder, &config.custom_headers)
}

/// 仅使用正常完成的可见回答。有些兼容服务省略终止字段，但显式的非成功终态不能缓存。
fn extract_vlm_response_text(data: &Value, protocol: VlmProtocol) -> Option<String> {
    if !data["error"].is_null()
        || data["type"] == "error"
        || data
            .get("status")
            .is_some_and(|status| status != "completed")
    {
        return None;
    }
    let content = match protocol.effective() {
        VlmProtocol::Responses => return crate::protocol_proxy::completed_response_text(data),
        VlmProtocol::AnthropicMessages => {
            if data.get("stop_reason").is_some_and(|reason| {
                !matches!(reason.as_str(), Some("end_turn" | "stop_sequence"))
            }) {
                return None;
            }
            &data["content"]
        }
        VlmProtocol::ChatCompletions | VlmProtocol::Auto => {
            let choice = &data["choices"][0];
            if choice
                .get("finish_reason")
                .is_some_and(|reason| reason != "stop")
                || !choice["error"].is_null()
                || !choice["message"]["refusal"].is_null()
            {
                return None;
            }
            &choice["message"]["content"]
        }
    };
    match content {
        Value::String(text) if !text.trim().is_empty() => Some(text.clone()),
        Value::Array(parts) => {
            let texts: Vec<_> = parts
                .iter()
                .filter(|part| {
                    matches!(part["type"].as_str(), Some("text" | "output_text") | None)
                        && part["thought"] != true
                })
                .filter_map(|part| part["text"].as_str())
                .filter(|text| !text.trim().is_empty())
                .collect();
            (!texts.is_empty()).then(|| texts.join("\n"))
        }
        _ => None,
    }
}

/// 展示副本里省略超长 base64，兼容 Chat / Anthropic / Responses 三种请求体形态。
fn redact_vlm_request_for_display(body: &Value) -> Value {
    let mut display = body.clone();
    if let Some(parts) = display.pointer_mut("/messages/0/content").and_then(Value::as_array_mut) {
        for part in parts.iter_mut() {
            if part["type"] == "image_url"
                && let Some(url) = part["image_url"]["url"].as_str()
                && !is_http_url(url)
            {
                let head: String = url.chars().take(64).collect();
                part["image_url"]["url"] =
                    serde_json::json!(format!("{head}…（图片 base64 已省略）"));
            } else if part["type"] == "image"
                && part.pointer("/source/type").and_then(Value::as_str) == Some("base64")
                && let Some(data) = part.pointer("/source/data").and_then(Value::as_str)
            {
                let head: String = data.chars().take(64).collect();
                part["source"]["data"] =
                    serde_json::json!(format!("{head}…（图片 base64 已省略）"));
            }
        }
    }
    if let Some(parts) = display.pointer_mut("/input/0/content").and_then(Value::as_array_mut) {
        for part in parts.iter_mut() {
            if part["type"] == "input_image"
                && let Some(url) = part["image_url"].as_str()
                && !is_http_url(url)
            {
                let head: String = url.chars().take(64).collect();
                part["image_url"] =
                    serde_json::json!(format!("{head}…（图片 base64 已省略）"));
            }
        }
    }
    display
}

/// 区分 VLM 上游失败类型：拒绝图片编码/格式 vs 模型不支持视觉输入 vs 其他错误（#3973）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VlmHttpErrorKind {
    ImageFormatRejected,
    VisionUnsupported,
    Other,
}

pub fn classify_vlm_http_error(
    http_code: u16,
    body_text: &str,
    sent_data_url: bool,
) -> VlmHttpErrorKind {
    let lower = body_text.to_ascii_lowercase();
    let format_rejected = lower.contains("unsupported image_url format")
        || lower.contains("unsupported image format")
        || lower.contains("invalid image format")
        || lower.contains("invalid image_url")
        || lower.contains("image_url format")
        || lower.contains("unsupported media_type")
        || lower.contains("unsupported media type")
        || lower.contains("invalid media_type")
        || lower.contains("invalid media type")
        || (lower.contains("image_url")
            && (lower.contains("must be")
                || lower.contains("only http")
                || lower.contains("expected http")
                || lower.contains("format")))
        || ((lower.contains("data url") || lower.contains("data uri") || lower.contains("data:image"))
            && (lower.contains("not supported")
                || lower.contains("unsupported")
                || lower.contains("invalid")
                || lower.contains("not allowed")))
        || (lower.contains("base64")
            && (lower.contains("not supported")
                || lower.contains("unsupported")
                || lower.contains("invalid")
                || lower.contains("format")
                || lower.contains("not allowed")))
        || (sent_data_url
            && (lower.contains("malformed json") || lower.contains("invalid json"))
            && matches!(http_code, 400 | 413 | 422 | 500 | 502));
    if format_rejected {
        return VlmHttpErrorKind::ImageFormatRejected;
    }

    let vision_unsupported = lower.contains("does not support image")
        || lower.contains("doesn't support image")
        || lower.contains("do not support image")
        || lower.contains("does not support vision")
        || lower.contains("doesn't support vision")
        || lower.contains("not support vision")
        || lower.contains("does not support multimodal")
        || lower.contains("doesn't support multimodal")
        || lower.contains("multimodal is not supported")
        || lower.contains("no endpoints found that support image input")
        || lower.contains("image input is not supported")
        || lower.contains("image inputs are not supported")
        || lower.contains("images are not supported")
        || lower.contains("vision is not supported")
        || lower.contains("cannot process image")
        || lower.contains("cannot read image")
        || lower.contains("unsupported content type: image")
        || lower.contains("does not accept image")
        || body_text.contains("不支持图片")
        || body_text.contains("不支持图像")
        || body_text.contains("不支持视觉")
        || body_text.contains("不支持多模态");
    if vision_unsupported {
        return VlmHttpErrorKind::VisionUnsupported;
    }
    VlmHttpErrorKind::Other
}

#[derive(Debug, Clone)]
enum VlmCallError {
    InvalidImage(String),
    ImageFormatRejected(String),
    VisionUnsupported(String),
    Other(String),
}

impl VlmCallError {
    fn message(&self) -> &str {
        match self {
            Self::InvalidImage(msg)
            | Self::ImageFormatRejected(msg)
            | Self::VisionUnsupported(msg)
            | Self::Other(msg) => msg,
        }
    }

    fn is_retryable(&self) -> bool {
        match self {
            Self::InvalidImage(_) | Self::ImageFormatRejected(_) | Self::VisionUnsupported(_) => {
                false
            }
            Self::Other(msg) => is_retryable(msg),
        }
    }
}

/// 原始报文展示截断上限（字符数）：防止 HTML 错误页/超大响应撑爆界面。
const RAW_SNIPPET_LIMIT: usize = 4000;

fn raw_snippet(text: &str) -> String {
    if text.chars().count() <= RAW_SNIPPET_LIMIT {
        text.to_string()
    } else {
        let head: String = text.chars().take(RAW_SNIPPET_LIMIT).collect();
        format!("{head}\n…（已截断）")
    }
}

/// 脱敏占位符：读者可辨识此处发生过脱敏，且无法从占位符还原原文。
const REDACTED_PLACEHOLDER: &str = "***";

/// 排障文本凭据脱敏（加固 spec §4.2）：① 已配置 Key 的精确字符串（Key 为空时
/// 跳过——对空串做替换会毁掉整个文本）；② 授权头形态：`Authorization: <值>`、
/// `x-api-key: <值>` 掩到行/结构分隔符、独立词 `Bearer <令牌>` 掩单个词，匹配不区分大小写。
/// description（OCR 结果）为功能本体，不经过本函数。
pub fn redact_secrets(text: &str, api_key: &str) -> String {
    let out = if api_key.is_empty() {
        text.to_string()
    } else {
        text.replace(api_key, REDACTED_PLACEHOLDER)
    };
    let out = mask_header_values(&out, "authorization");
    let out = mask_header_values(&out, "x-api-key");
    mask_bearer_tokens(&out)
}

/// 掩码值段的词边界：空白、引号、逗号、花/尖括号。
fn is_word_delimiter(b: u8) -> bool {
    matches!(
        b,
        b' ' | b'\t' | b'\n' | b'\r' | b',' | b'"' | b'\'' | b'}' | b'{' | b'<' | b'>'
    )
}

/// 掩码 `<header_name>: <值>`。头名后允许 JSON 引号（`"authorization":`、`"x-api-key":`）；
/// 值可含空格（`Bearer sk-x` 是一个头值），掩到行/结构分隔符为止。
fn mask_header_values(text: &str, header_lower: &str) -> String {
    let lower = text.to_ascii_lowercase();
    let bytes = text.as_bytes();
    let mut result = String::with_capacity(text.len());
    let mut i = 0;
    while let Some(rel) = lower[i..].find(header_lower) {
        let at = i + rel;
        let mut j = at + header_lower.len();
        while j < bytes.len() && bytes[j] == b'"' {
            j += 1;
        }
        if j >= bytes.len() || bytes[j] != b':' {
            // 不是头形态（如普通文案 "authorization failed"）：原样保留
            result.push_str(&text[i..j]);
            i = j;
            continue;
        }
        j += 1; // 冒号
        while j < bytes.len() && matches!(bytes[j], b' ' | b'\t') {
            j += 1;
        }
        result.push_str(&text[i..j]);
        // JSON 字符串值掩到闭引号；裸值可含空格（`Bearer sk-x` 是一个头值），
        // 空白不截断，掩到行/结构分隔符为止。空值不掩（j == value_start）。
        let value_start;
        if j < bytes.len() && bytes[j] == b'"' {
            result.push('"');
            j += 1;
            value_start = j;
            while j < bytes.len() && bytes[j] != b'"' {
                j += 1;
            }
        } else {
            value_start = j;
            while j < bytes.len()
                && (matches!(bytes[j], b' ' | b'\t') || !is_word_delimiter(bytes[j]))
            {
                j += 1;
            }
        }
        if j > value_start {
            result.push_str(REDACTED_PLACEHOLDER);
        }
        i = j; // 闭引号/分隔符留给下一轮原样输出
    }
    result.push_str(&text[i..]);
    result
}

/// 掩码独立词 `Bearer <令牌>`：bearer 前一字符不是字母数字/下划线、后随空白
/// 才算命中，掩码其后的单个词。
fn mask_bearer_tokens(text: &str) -> String {
    const WORD: &str = "bearer";
    let lower = text.to_ascii_lowercase();
    let bytes = text.as_bytes();
    let mut result = String::with_capacity(text.len());
    let mut i = 0;
    while let Some(rel) = lower[i..].find(WORD) {
        let at = i + rel;
        let after = at + WORD.len();
        // 前一字符是字母数字或 `_` 视为词内（如 token_bearer），不算独立词
        let prev_in_word = at > 0
            && ((bytes[at - 1] as char).is_ascii_alphanumeric() || bytes[at - 1] == b'_');
        let next_is_ws = after < bytes.len() && matches!(bytes[after], b' ' | b'\t');
        result.push_str(&text[i..after]);
        if prev_in_word || !next_is_ws {
            i = after;
            continue;
        }
        let mut j = after;
        while j < bytes.len() && matches!(bytes[j], b' ' | b'\t') {
            j += 1;
        }
        // bearer 与令牌之间的空白原样保留
        result.push_str(&text[after..j]);
        let value_start = j;
        while j < bytes.len() && !is_word_delimiter(bytes[j]) {
            j += 1;
        }
        if j > value_start {
            result.push_str(REDACTED_PLACEHOLDER);
        }
        i = j;
    }
    result.push_str(&text[i..]);
    result
}

/// 单次 VLM 测试调用的结构化结果（spec §4/§5）。
/// raw_request/raw_response 供排障折叠区展示；raw_request 是展示副本，图片
/// base64 截断为 64 字符前缀 + 占位符（真实请求体可含数 MB base64），构造上
/// 不含 API Key（Key 在请求头）。raw_response/error 携带上游可控内容，构造时
/// 经 redact_secrets 机器脱敏（加固 spec §4.5：请求侧天然不含 + 响应侧脱敏）。
/// description（OCR 结果）为功能本体，从原始响应解析、逐字可见、不脱敏。
#[derive(Debug, Clone, serde::Serialize)]
pub struct VlCallOutcome {
    pub status: String,
    pub http_code: Option<u16>,
    pub duration_ms: u64,
    pub error: Option<String>,
    pub text: Option<String>,
    pub raw_request: Option<String>,
    pub raw_response: Option<String>,
}

/// 「测试 VLM」输入图片上限：与前端 VLM_TEST_MAX_IMAGE_BYTES（App.tsx）同口径。
pub const VLM_TEST_MAX_IMAGE_BYTES: usize = 10 * 1024 * 1024;

/// 校验测试入口的 image_data_url（加固 spec §4.1）。仅由 test_vlm 命令调用，
/// 真实识图链路不经过（其 URL 来自会话消息，本就不限类型与大小——同源契约）。
/// 口径：data:image/* + base64 段 + 解码后字节 ≤ 10MB。量解码后字节而非字符
/// 串长度：base64 膨胀约 4/3，量字符串会把前端合法放行的图误拒。
pub fn validate_image_data_url(url: &str) -> Result<(), String> {
    use base64::Engine as _;
    let Some((meta, payload)) = url.split_once(',') else {
        return Err("image_data_url 不是合法的 data URL（缺少元数据段）".to_string());
    };
    if !meta.starts_with("data:image/") {
        return Err(format!("仅支持图片文件（data:image/*），收到：{meta}"));
    }
    if !meta.ends_with(";base64") {
        return Err("仅支持 base64 编码的 data URL".to_string());
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(payload)
        .map_err(|e| format!("图片 base64 解码失败：{e}"))?;
    if bytes.len() > VLM_TEST_MAX_IMAGE_BYTES {
        return Err(format!("图片超过 10MB 上限（解码后 {} 字节）", bytes.len()));
    }
    Ok(())
}

/// 校验测试入口的图片输入：支持本地 `data:image/*;base64,...` 以及（允许 HTTP URL 时）`http(s)://...`。
pub fn validate_vlm_test_image(url: &str, allow_http_url: bool) -> Result<(), String> {
    let trimmed = url.trim();
    if allow_http_url && is_http_url(trimmed) {
        reqwest::Url::parse(trimmed)
            .map_err(|e| format!("图片 URL 格式无效：{e}"))?;
        return Ok(());
    }
    validate_image_data_url(trimmed)
}

/// 「测试 VLM」单图调用：与真实识图链路共用提示词、协议端点、图片编码与请求体构造（spec §5.1 / #3973）。
/// 先读响应体再判 HTTP 码：非 2xx 按上游错误精准区分 `image_format_error`、`vision_unsupported` 或 `http_error`，
/// HTML 错误页不误判为 `json_error`（spec §5.3）。
pub async fn test_vlm_once(
    config: &VlmConfig,
    image_data_url: &str,
    client: &reqwest::Client,
) -> VlCallOutcome {
    let _permit = vlm_semaphore()
        .acquire()
        .await
        .expect("vlm semaphore closed");
    let client_error = |reason| VlCallOutcome {
        status: "client_error".to_string(),
        http_code: None,
        duration_ms: 0,
        error: Some(reason),
        text: None,
        raw_request: None,
        raw_response: None,
    };
    if let Some(reason) = config.credential_error() {
        return client_error(reason);
    }
    let protocol = config.effective_protocol();
    let endpoint = vlm_endpoint_for_protocol(&config.base_url, protocol);
    let prepared = match prepare_vlm_images(
        &[image_data_url.to_string()],
        protocol,
        config.image_encoding,
        client,
    )
    .await
    {
        Ok(images) => images,
        Err(VlmCallError::InvalidImage(msg)) => {
            return VlCallOutcome {
                status: "invalid_image".to_string(),
                ..client_error(msg)
            };
        }
        Err(VlmCallError::ImageFormatRejected(msg)) => {
            return VlCallOutcome {
                status: "image_format_error".to_string(),
                http_code: None,
                duration_ms: 0,
                error: Some(msg),
                text: None,
                raw_request: None,
                raw_response: None,
            };
        }
        Err(VlmCallError::VisionUnsupported(msg)) => {
            return VlCallOutcome {
                status: "vision_unsupported".to_string(),
                http_code: None,
                duration_ms: 0,
                error: Some(msg),
                text: None,
                raw_request: None,
                raw_response: None,
            };
        }
        Err(VlmCallError::Other(msg)) => {
            return VlCallOutcome {
                status: "send_error".to_string(),
                http_code: None,
                duration_ms: 0,
                error: Some(redact_secrets(&msg, &config.api_key)),
                text: None,
                raw_request: None,
                raw_response: None,
            };
        }
    };
    let sent_data_url = prepared
        .iter()
        .any(|image| matches!(image, PreparedVlmImage::Url(url) if !is_http_url(url)));
    let body = build_vlm_request_body_for_protocol(
        &prepared,
        &config.model,
        protocol,
        config.anthropic_max_tokens,
    );
    let display = redact_vlm_request_for_display(&body);
    let raw_request = serde_json::to_string_pretty(&display).ok();
    let _slot = match config.acquire_gateway_slot() {
        Ok(slot) => slot,
        Err(reason) => return client_error(reason),
    };
    let started = std::time::Instant::now();
    let request_builder = apply_vlm_request_headers(client.post(&endpoint), config);
    let response = match request_builder
        .json(&body)
        .timeout(VLM_REQUEST_TIMEOUT)
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            let s = if e.is_timeout() {
                "timeout"
            } else {
                "send_error"
            };
            return VlCallOutcome {
                status: s.to_string(),
                http_code: None,
                duration_ms: started.elapsed().as_millis() as u64,
                error: Some(redact_secrets(&e.to_string(), &config.api_key)),
                text: None,
                raw_request,
                raw_response: None,
            };
        }
    };
    let http_code = response.status().as_u16();
    let (body_bytes, body_exceeded) =
        read_bounded_response_prefix(response, VLM_MAX_RESPONSE_BYTES).await;
    let body_text = String::from_utf8_lossy(&body_bytes).into_owned();
    // 加固 spec §4.2：脱敏只应用于 raw_response/error 展示字段；description
    // （OCR 结果）从原始 body 解析、逐字可见（spec §3/§5）。脱敏副本在截断前
    // 生成——先截断会把跨界 Key 截成半截，精确替换就匹配不到了。
    let redacted_body = redact_secrets(&body_text, &config.api_key);
    let raw_response = Some(raw_snippet(&redacted_body));
    let finish = |status: &str, error: Option<String>, text: Option<String>| VlCallOutcome {
        status: status.to_string(),
        http_code: Some(http_code),
        duration_ms: started.elapsed().as_millis() as u64,
        error,
        text,
        raw_request: raw_request.clone(),
        raw_response: raw_response.clone(),
    };
    if !(200..300).contains(&http_code) {
        let snippet: String = redacted_body.chars().take(ERROR_BODY_TRUNCATE).collect();
        let (status, error) = match classify_vlm_http_error(http_code, &redacted_body, sent_data_url)
        {
            VlmHttpErrorKind::ImageFormatRejected => (
                "image_format_error",
                format!(
                    "VLM 上游拒绝了图片编码/格式（HTTP {http_code}，建议切换 VLM 协议或图片编码方式）：{snippet}"
                ),
            ),
            VlmHttpErrorKind::VisionUnsupported => (
                "vision_unsupported",
                format!("所选 VLM 模型不支持图片输入（HTTP {http_code}）：{snippet}"),
            ),
            VlmHttpErrorKind::Other => ("http_error", format!("VLM API {http_code}: {snippet}")),
        };
        return finish(status, Some(error), None);
    }
    if body_exceeded {
        return finish(
            "json_error",
            Some(format!(
                "VLM response body exceeded {VLM_MAX_RESPONSE_BYTES} bytes limit"
            )),
            None,
        );
    }
    let response_body: Value = match serde_json::from_str(&body_text) {
        Ok(v) => v,
        Err(e) => {
            let snippet: String = redacted_body.chars().take(ERROR_BODY_TRUNCATE).collect();
            return finish(
                "json_error",
                Some(format!("JSON parse failed: {e} | body: {snippet}")),
                None,
            );
        }
    };
    match extract_vlm_response_text(&response_body, protocol) {
        Some(t) => finish("ok", None, Some(t)),
        None => finish("no_text", Some("no content".to_string()), None),
    }
}

/// 流式读取最多 `max_bytes` 字节响应体；返回 `(已读字节, 是否超过上限)`。
async fn read_bounded_response_prefix(
    mut resp: reqwest::Response,
    max_bytes: usize,
) -> (Vec<u8>, bool) {
    let mut buf = Vec::new();
    let mut exceeded = false;
    while let Ok(Some(chunk)) = resp.chunk().await {
        let remaining = max_bytes.saturating_sub(buf.len());
        if chunk.len() > remaining {
            buf.extend_from_slice(&chunk[..remaining]);
            exceeded = true;
            break;
        }
        buf.extend_from_slice(&chunk);
    }
    (buf, exceeded)
}

#[derive(Debug, thiserror::Error)]
enum BoundedReadError {
    #[error("VLM response body exceeded {0} bytes limit")]
    TooLarge(usize),
    #[error("request failed: {0}")]
    Request(#[from] reqwest::Error),
}

/// 流式读取完整响应体，超过 `max_bytes` 时立即中止并返回错误。
async fn read_bounded_response_bytes(
    mut resp: reqwest::Response,
    max_bytes: usize,
) -> Result<Vec<u8>, BoundedReadError> {
    if let Some(len) = resp.content_length()
        && len > max_bytes as u64
    {
        return Err(BoundedReadError::TooLarge(max_bytes));
    }
    let mut buf = Vec::new();
    while let Some(chunk) = resp.chunk().await? {
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return Err(BoundedReadError::TooLarge(max_bytes));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

/// 单 batch VLM 调用（支持多协议、多图片编码、独立代理、流式响应体上限与错误脱敏截断）。
async fn call_vlm_batch(urls: &[String], config: &VlmConfig) -> Result<String, VlmCallError> {
    if let Some(reason) = config.credential_error() {
        return Err(VlmCallError::Other(reason));
    }
    let protocol = config.effective_protocol();
    let user_agent = if protocol == VlmProtocol::AnthropicMessages
        && config.anthropic_impersonate_claude_code
    {
        crate::anthropic_bridge::CLAUDE_CODE_USER_AGENT
    } else {
        config.user_agent.as_str()
    };
    let client = crate::http_client::vlm_http_client_for(
        std::time::Duration::from_secs(5),
        VLM_REQUEST_TIMEOUT,
        user_agent,
        crate::http_client::RelayProxy::Address {
            url: config.proxy.as_deref(),
            no_proxy: config.proxy_no_proxy.as_deref(),
        },
    )
    .map_err(|e| VlmCallError::Other(redact_secrets(&format!("client: {e}"), &config.api_key)))?;
    let prepared = prepare_vlm_images(urls, protocol, config.image_encoding, &client).await?;
    let sent_data_url = prepared
        .iter()
        .any(|image| matches!(image, PreparedVlmImage::Url(url) if !is_http_url(url)));
    let url = vlm_endpoint_for_protocol(&config.base_url, protocol);
    let body = build_vlm_request_body_for_protocol(
        &prepared,
        &config.model,
        protocol,
        config.anthropic_max_tokens,
    );
    let _slot = config.acquire_gateway_slot().map_err(VlmCallError::Other)?;
    let request_builder = apply_vlm_request_headers(client.post(&url), config);
    let resp = request_builder
        .json(&body)
        .send()
        .await
        .map_err(|e| {
            VlmCallError::Other(redact_secrets(&format!("request failed: {e}"), &config.api_key))
        })?;
    if !resp.status().is_success() {
        let status = resp.status();
        let http_code = status.as_u16();
        let (bytes, _) = read_bounded_response_prefix(resp, VLM_MAX_ERROR_BODY_BYTES).await;
        let body_text = String::from_utf8_lossy(&bytes);
        let redacted = redact_secrets(&body_text, &config.api_key);
        let truncated: String = redacted.chars().take(ERROR_BODY_TRUNCATE).collect();
        return Err(
            match classify_vlm_http_error(http_code, &redacted, sent_data_url) {
                VlmHttpErrorKind::ImageFormatRejected => VlmCallError::ImageFormatRejected(
                    format!("VLM 上游拒绝了图片格式，请调整 VLM 协议或图片编码方式。VLM API {status}: {truncated}"),
                ),
                VlmHttpErrorKind::VisionUnsupported => VlmCallError::VisionUnsupported(
                    format!("VLM API {status}: {truncated}"),
                ),
                VlmHttpErrorKind::Other => {
                    VlmCallError::Other(format!("VLM API {status}: {truncated}"))
                }
            },
        );
    }
    let bytes = read_bounded_response_bytes(resp, VLM_MAX_RESPONSE_BYTES)
        .await
        .map_err(|e| VlmCallError::Other(redact_secrets(&e.to_string(), &config.api_key)))?;
    let data: Value = serde_json::from_slice(&bytes)
        .map_err(|e| VlmCallError::Other(redact_secrets(&format!("parse failed: {e}"), &config.api_key)))?;
    extract_vlm_response_text(&data, protocol)
        .ok_or_else(|| VlmCallError::Other("no content".to_string()))
}

/// 判断错误是否可重试（网络/服务端/限流），4xx 不重试。
fn is_retryable(err: &str) -> bool {
    let lower = err.to_lowercase();
    lower.contains("timeout")
        || lower.contains("request failed")
        || lower.contains("vlm api 502")
        || lower.contains("vlm api 503")
        || lower.contains("vlm api 504")
        || lower.contains("vlm api 429")
}

/// 带重试的单 batch 调用。
async fn call_vlm_batch_with_retry(
    urls: &[String],
    config: &VlmConfig,
) -> Result<String, VlmCallError> {
    let mut last_err = VlmCallError::Other(String::new());
    for attempt in 0..=MAX_RETRIES {
        match call_vlm_batch(urls, config).await {
            Ok(text) => return Ok(text),
            Err(e) => {
                let retryable = e.is_retryable();
                last_err = e;
                if !retryable || attempt == MAX_RETRIES {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(500 * 2_u64.pow(attempt))).await;
            }
        }
    }
    Err(last_err)
}

/// 单请求内最大并发 batch 数。
const PER_REQUEST_CONCURRENCY: usize = 3;

// ── Batch analysis ────────────────────────────────────────────────────

async fn analyze_batches(
    batches: Vec<&[String]>,
    config: &VlmConfig,
) -> Result<Vec<Option<String>>, VlmCallError> {
    if batches.is_empty() {
        return Ok(Vec::new());
    }

    if let Some(key) = &config.gateway_key {
        crate::gateway::pipeline::yield_slot_for_vision(key);
    }
    let batch_count = batches.len();
    let concurrency = config.gateway_limits.concurrency
        .map_or(PER_REQUEST_CONCURRENCY, |limit| (limit as usize).clamp(1, PER_REQUEST_CONCURRENCY));
    let local_sem = std::sync::Arc::new(tokio::sync::Semaphore::new(concurrency));
    // 预分配按 batch index 写入，解决 JoinSet 完成顺序 ≠ batch 顺序的排序问题。
    let outcomes: std::sync::Arc<std::sync::Mutex<Vec<Option<Result<String, VlmCallError>>>>> =
        std::sync::Arc::new(std::sync::Mutex::new(
            (0..batch_count).map(|_| None).collect(),
        ));

    let work = {
        let outcomes = outcomes.clone();
        let local_sem = local_sem.clone();
        async move {
            let mut set = tokio::task::JoinSet::new();
            for (batch_idx, batch) in batches.into_iter().enumerate() {
                let batch = batch.to_vec();
                let config = config.clone();
                let gs = vlm_semaphore();
                let ls = local_sem.clone();
                let outcomes = outcomes.clone();
                set.spawn(async move {
                    let _l = ls.acquire().await;
                    let _g = gs.acquire().await;
                    let result = call_vlm_batch_with_retry(&batch, &config).await;
                    outcomes.lock().unwrap_or_else(|e| e.into_inner())[batch_idx] = Some(result);
                });
            }
            while (set.join_next().await).is_some() {}
        }
    };

    tokio::select! {
        _ = work => {},
        _ = tokio::time::sleep(ANALYZE_ALL_TIMEOUT) => {
            // work future 被 drop → JoinSet 被 drop → 剩余 task 被取消
            // outcomes 中已完成的 task 保留在对应 batch_idx，未完成的保持 None
        }
    }

    let outcomes: Vec<Option<Result<String, VlmCallError>>> =
        std::mem::take(&mut *outcomes.lock().unwrap_or_else(|e| e.into_inner()));

    // 按 batch 原始顺序收集结果（None 视为失败），同时保留一条底层错误
    // 供 fail-closed 日志与前端错误分类定位（格式拒绝 / 模型不支持视觉 / 超时 / 上游报错）。
    let mut success_count = 0usize;
    let mut last_error: Option<VlmCallError> = None;
    let mut results: Vec<Option<String>> = Vec::with_capacity(batch_count);
    for outcome in &outcomes {
        match outcome {
            Some(Ok(text)) => {
                success_count += 1;
                results.push(Some(text.clone()));
            }
            Some(Err(e)) => {
                last_error = Some(e.clone());
                results.push(None);
            }
            None => results.push(None),
        }
    }

    if success_count == 0 {
        let mut detail = "all VLM calls failed (fail-closed: images preserved)".to_string();
        if let Some(err) = last_error {
            let redacted = redact_secrets(err.message(), &config.api_key);
            return Err(match err {
                VlmCallError::InvalidImage(_) => VlmCallError::InvalidImage(redacted),
                VlmCallError::ImageFormatRejected(_) => VlmCallError::ImageFormatRejected(redacted),
                VlmCallError::VisionUnsupported(_) => VlmCallError::VisionUnsupported(redacted),
                VlmCallError::Other(_) => {
                    detail.push_str(": ");
                    detail.push_str(&redacted);
                    VlmCallError::Other(detail)
                }
            });
        }
        return Err(VlmCallError::Other(detail));
    }

    Ok(results)
}

/// 并发分析全部图片 batch（带全局信号量、JoinSet 并发、总超时、fail-closed）。
/// 超时时保留已完成 batch 的结果，未完成的丢弃。
/// 返回 `Vec<Option<String>>`：`Some(text)` 为成功 batch 的描述，`None` 为失败 batch。
/// 全部失败返回 Err。
pub async fn analyze_all(
    urls: &[String],
    config: &VlmConfig,
) -> Result<Vec<Option<String>>, String> {
    analyze_batches(urls.chunks(BATCH_SIZE).collect(), config)
        .await
        .map_err(|err| err.message().to_string())
}

// ── Phase 2 后台分析 ────────────────────────────────────────────────────

/// 后台分析图片并写入缓存（不注入到消息中）。
/// 失败静默跳过，缓存保持未命中状态供后续请求重试。
async fn background_analyze_and_cache(urls: &[String], config: &VlmConfig) {
    if urls.is_empty() {
        return;
    }
    match analyze_all(urls, config).await {
        Ok(batch_results) => {
            let mut url_offset = 0usize;
            for batch_opt in &batch_results {
                let batch_end = (url_offset + BATCH_SIZE).min(urls.len());
                let batch_slice = &urls[url_offset..batch_end];
                if let Some(text) = batch_opt {
                    if batch_slice.len() == 1 {
                        cache_insert(url_hash(&batch_slice[0]), text.clone());
                    } else if batch_slice.len() > 1 {
                        cache_insert(batch_hash(batch_slice), text.clone());
                    }
                }
                url_offset = batch_end;
            }
        }
        Err(_) => {
            // 后台失败 → 静默跳过，缓存保持未命中。
        }
    }
}

// ── Description injection ─────────────────────────────────────────────

/// 向指定 user/tool 消息末尾注入分析文本。
/// `responses` 为 true 时生成 Responses API 的 `input_text` 块,
/// 否则生成 Chat Completions 的 `text` 块。
fn inject_text_into_message(msg: &mut Value, text: &str, responses: bool) {
    let Some(key) = content_key(msg) else {
        return;
    };
    let block_type = text_block_type(responses);
    let make_block = |t: &str| serde_json::json!({"type": block_type, "text": t});
    match msg.get_mut(key) {
        Some(Value::Array(parts)) => {
            parts.push(make_block(text));
        }
        Some(Value::String(existing)) => {
            let old = existing.clone();
            *msg.get_mut(key).unwrap() = serde_json::json!([make_block(&old), make_block(text),]);
        }
        _ => {}
    }
}

/// 注入分析结果到**最后一条** user 消息（兼容旧接口，供 analyze_all 返回值注入）。
pub fn inject_analysis(messages: &mut [Value], result: &Result<String, String>, responses: bool) {
    let text = match result {
        Ok(c) => c.clone(),
        Err(_) => "用户发送了图片，但是 Router VLM 调用失败。请在回复中包含 \"Router VLM 调用失败，未能识别图片内容\""
            .to_string(),
    };
    for msg in messages.iter_mut().rev() {
        if msg.get("role").and_then(Value::as_str) == Some("user") {
            inject_text_into_message(msg, &text, responses);
            break;
        }
    }
}

// ── Main entry: strip + analyze + inject with cache ───────────────────

/// 已完成的图片预处理结果；失败通过 Result 返回，调用方必须停止发送。
#[derive(Debug, Default)]
pub struct VlmPreprocessReport {
    pub descriptions_injected: usize,
}

#[derive(Debug, Clone)]
pub enum VlmPreprocessError {
    MissingConfiguration(Option<String>),
    ImageFormatRejected(String),
    VisionUnsupported(String),
    AnalysisFailed(Option<String>),
}

impl std::fmt::Display for VlmPreprocessError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingConfiguration(Some(detail)) if !detail.trim().is_empty() => {
                write!(
                    formatter,
                    "VLM 配置不完整，无法分析本轮图片：{detail}"
                )
            }
            Self::MissingConfiguration(_) => formatter.write_str(
                "VLM 配置不完整，无法分析本轮图片；请补充配置或显式选择剥离图片",
            ),
            Self::ImageFormatRejected(detail) => write!(
                formatter,
                "图片来源或编码格式不兼容，已停止向主模型发送请求。{detail}"
            ),
            Self::VisionUnsupported(detail) => write!(
                formatter,
                "当前配置的 VLM 模型不支持图片输入，已停止向主模型发送请求；请更换支持视觉能力的 VLM 模型。详情：{detail}"
            ),
            Self::AnalysisFailed(Some(detail)) if !detail.trim().is_empty() => write!(
                formatter,
                "VLM 未能分析本轮图片，已停止向主模型发送请求；请检查视觉服务后重试。详情：{detail}"
            ),
            Self::AnalysisFailed(_) => formatter.write_str(
                "VLM 未能分析本轮图片，已停止向主模型发送请求；请检查视觉服务后重试",
            ),
        }
    }
}

impl std::error::Error for VlmPreprocessError {}

impl VlmPreprocessError {
    pub(crate) fn is_client_rejection(&self) -> bool {
        matches!(
            self,
            Self::MissingConfiguration(_)
                | Self::ImageFormatRejected(_)
                | Self::VisionUnsupported(_)
        )
    }

    pub(crate) fn response_body(&self) -> Value {
        json!({"error":{"type":"vlm_preprocessing_error", "code": match self {
            Self::MissingConfiguration(_) => "vlm_configuration_missing",
            Self::ImageFormatRejected(_) => "vlm_image_format_rejected",
            Self::VisionUnsupported(_) => "vlm_vision_unsupported",
            Self::AnalysisFailed(_) => "vlm_preprocessing_failed",
        }, "message":self.to_string()}})
    }
}
/// 对 messages 做图片剥离、VLM 分析、描述注入（带缓存、并发控制、上下文溢出保护）。
///
/// # 参数
/// - `messages`: 需原地修改的消息数组
/// - `vlm_config`: VLM API 配置
/// - `model_windows_json`: relay.model_windows 的 JSON 字符串
/// - `context_window_str`: relay.context_window 的字符串
/// - `request_model`: 请求中的 model 字段值
pub async fn strip_image_blocks(
    messages: &mut [Value],
    vlm_config: &VlmConfig,
    model_windows_json: &str,
    context_window_str: &str,
    request_model: &str,
    responses: bool,
) -> Result<VlmPreprocessReport, VlmPreprocessError> {
    strip_image_blocks_with_context(
        messages,
        vlm_config,
        model_windows_json,
        context_window_str,
        request_model,
        None,
        responses,
    )
    .await
}

pub(crate) async fn strip_image_blocks_with_context(
    messages: &mut [Value],
    vlm_config: &VlmConfig,
    model_windows_json: &str,
    context_window_str: &str,
    request_model: &str,
    thread_id: Option<&str>,
    responses: bool,
) -> Result<VlmPreprocessReport, VlmPreprocessError> {
    validate_image_inputs(messages, ImageHandling::Vlm)?;
    if responses {
        wrap_bare_images(messages);
    }
    // 0. 先确认有没有图片。纯文本请求直接返回，不产生误导性的 overflow 日志。
    let all_image_msgs = collect_recent_image_messages(messages, ANALYZE_DEPTH_LIMIT);
    // 必须先读取上一轮锚点，再把本轮请求写成 Pending；否则会覆盖可复用的 Anchor。
    let token_estimate = if all_image_msgs.is_empty() {
        None
    } else {
        Some(resolve_context_token_estimate(
            messages,
            request_model,
            thread_id,
        ))
    };
    // 即使本轮没有图片，也要登记请求边界；usage 回来后下一轮仍可复用真实 token。
    crate::context_usage::remember_request_boundary(thread_id, request_model, messages);
    // 已按最新优先收集，直接复用本轮图片，避免再次复制嵌套文档的大段 base64。
    let Some(((current_idx, current_urls), history)) = all_image_msgs.split_first() else {
        // 最近窗口没有图片不代表整段历史都没有：长对话里图片消息会被挤出
        // 50 条分析窗口，漏发到纯文本上游（glm-5.3 等）会直接 400 且无法重试恢复。
        // 这里必须沿用旧逻辑的全量兜底清理，只跳过 VLM 分析与描述注入。
        strip_all_images(messages);
        return Ok(VlmPreprocessReport::default());
    };

    // 1. 上下文溢出保护：优先使用上游真实 usage，只估算锚点之后的新增消息。
    let context_window =
        resolve_context_window(model_windows_json, context_window_str, request_model);
    // 留 10% 安全余量给上游 tokenizer 差异。
    let effective_window = (context_window as f64 * CONTEXT_SAFETY_MARGIN) as u64;
    let token_estimate = token_estimate.expect("image request must have a token estimate");
    let current_tokens = token_estimate.tokens;
    let available = effective_window.saturating_sub(current_tokens as u64);
    // 连最短的省略提示都容不下时，沿用溢出提示，避免静默删图。
    if available < 8 {
        // 上下文已满：剥离图片释放空间，注入占位符告知模型图片被跳过（而非静默丢弃）。
        let image_count = current_urls.len();
        strip_all_images(messages);
        let notice = match available {
            0 => format!("\n[系统：上下文已满，当前轮次 {image_count} 张图片已省略]"),
            1 => "略".to_string(),
            2 => "图略".to_string(),
            3..=5 => "[图略]".to_string(),
            _ => "[图片已省略]".to_string(),
        };
        inject_text_into_message(&mut messages[*current_idx], &notice, responses);
        let mut detail = json!({
                "context_window": context_window,
                "effective_threshold": effective_window,
                "estimated_tokens": current_tokens,
                "estimate_method": token_estimate.method,
                "skipped_images": image_count,
        });
        if let Some(actual) = token_estimate.actual_context_used {
            detail["actual_context_used"] = json!(actual);
        }
        if let Some(new_tokens) = token_estimate.estimated_new_tokens {
            detail["estimated_new_tokens"] = json!(new_tokens);
        }
        let _ = crate::diagnostic_log::append_diagnostic_log("vlm_context_overflow", detail);
        return Ok(VlmPreprocessReport::default());
    }

    // 2. 计算注入预算 X = available / AVG_DESC_BUDGET。
    let x_budget = (available / AVG_DESC_BUDGET) as usize;

    // 3. 确定黄金窗口边界（最近 GOLDEN_WINDOW_DEPTH 条 user/tool 消息中最早一条的 index）。
    let golden_user_cutoff = {
        let message_indices: Vec<usize> = messages
            .iter()
            .enumerate()
            .filter(|(_, message)| is_vlm_message_role(message))
            .map(|(i, _)| i)
            .rev()
            .take(GOLDEN_WINDOW_DEPTH)
            .collect();
        message_indices.last().copied().unwrap_or(0)
    };
    let golden_total: usize = all_image_msgs
        .iter()
        .filter(|(idx, _)| *idx >= golden_user_cutoff)
        .map(|(_, urls)| urls.len())
        .sum(); // N
    let deep_total: usize = all_image_msgs
        .iter()
        .filter(|(idx, _)| *idx < golden_user_cutoff)
        .map(|(_, urls)| urls.len())
        .sum(); // M

    // 4. 记录本轮预算与历史图片数量。
    let _ = crate::diagnostic_log::append_diagnostic_log(
        "vlm_strip_entry",
        json!({
            "image_rounds": all_image_msgs.len(),
            "golden_total": golden_total,   // N
            "deep_total": deep_total,       // M
            "x_budget": x_budget,           // X
        }),
    );

    // 5. Phase 1 同步分析 + 注入。
    let mut descriptions: std::collections::BTreeMap<usize, String> =
        std::collections::BTreeMap::new();
    let mut historical_injected: usize; // 黄金窗口 + 深层缓存命中合计，≤ X（延后赋值）

    // 以单图命中为分界，只合并连续的未命中项。跨越命中位置的联合描述不能拆开还原。
    async fn analyze_and_inject(
        urls: &[String],
        config: &VlmConfig,
        descriptions: &mut std::collections::BTreeMap<usize, String>,
        msg_idx: usize,
        current: bool,
    ) -> Result<(), VlmCallError> {
        let keys: Vec<_> = urls.iter().map(|url| url_hash(url)).collect();
        let mut captions: Vec<_> = keys.iter().map(|key| cache_get(key)).collect();
        let mut pending = Vec::new();
        let mut positions = Vec::new();
        let mut index = 0;
        while index < urls.len() {
            if captions[index].is_some() {
                index += 1;
                continue;
            }
            let len = captions[index..]
                .iter()
                .take(BATCH_SIZE)
                .take_while(|hit| hit.is_none())
                .count();
            let batch = &urls[index..index + len];
            let key = if len == 1 {
                keys[index].clone()
            } else {
                let key = batch_hash(batch);
                captions[index] = cache_get(&key);
                key
            };
            if captions[index].is_none() {
                pending.push(batch);
                positions.push((index, key));
            }
            index += len;
        }
        let result = if !pending.is_empty() && !config.is_complete() {
            Err(VlmCallError::Other("缺少 VLM 配置".to_owned()))
        } else {
            analyze_batches(pending, config).await
        };
        let fetched = match result {
            Ok(results) => results,
            Err(error) if current => return Err(error),
            // 历史新图分析失败仍应保留该轮已命中的描述。
            Err(_) => Vec::new(),
        };
        for ((index, key), result) in positions.into_iter().zip(fetched) {
            captions[index] = Some(match result {
                Some(text) => {
                    cache_insert(key, text.clone());
                    text
                }
                None => "[部分图片无法识别]".to_owned(),
            });
        }
        for text in captions.into_iter().flatten() {
            let description = descriptions.entry(msg_idx).or_default();
            description.push_str("\n[图片描述] ");
            description.push_str(&text);
        }
        Ok(())
    }

    // 5a. 当前轮：不限量 VLM 同步分析，不计入 X 预算。
    {
        if let Err(vlm_err) =
            analyze_and_inject(current_urls, vlm_config, &mut descriptions, *current_idx, true).await
        {
            if !vlm_config.is_complete() {
                return Err(VlmPreprocessError::MissingConfiguration(vlm_config.credential_error()));
            }
            // 当前轮 VLM 全部失败 → fail-closed。底层错误（图片格式拒绝 / 模型不支持视觉 /
            // 超时 / HTTP 状态 / 上游报错）脱敏截断后写入诊断日志，供「日志与诊断」页排查。
            let detail = redact_secrets(vlm_err.message(), &vlm_config.api_key);
            let detail: String = detail.chars().take(500).collect();
            let category = match &vlm_err {
                VlmCallError::InvalidImage(_) => "invalid_image",
                VlmCallError::ImageFormatRejected(_) => "image_format_rejected",
                VlmCallError::VisionUnsupported(_) => "vision_unsupported",
                VlmCallError::Other(_) => "analysis_failed",
            };
            let _ = crate::diagnostic_log::append_diagnostic_log(
                "vlm_current_round_fail_closed",
                json!({
                    "round_url_count": current_urls.len(),
                    "is_current": true,
                    "protocol": vlm_config.effective_protocol().as_str(),
                    "image_encoding": vlm_config.image_encoding.as_str(),
                    "category": category,
                    "error": detail,
                }),
            );
            return Err(match vlm_err {
                VlmCallError::InvalidImage(_) | VlmCallError::ImageFormatRejected(_) => {
                    VlmPreprocessError::ImageFormatRejected(detail)
                }
                VlmCallError::VisionUnsupported(_) => VlmPreprocessError::VisionUnsupported(detail),
                VlmCallError::Other(_) => VlmPreprocessError::AnalysisFailed(Some(detail)),
            });
        }
    }

    // 5b. 黄金窗口：Phase 1 同步处理，计入 X 预算。
    let cap = if x_budget <= 10 {
        golden_total.min(x_budget)
    } else {
        golden_total.min(GOLDEN_WINDOW_DEPTH)
    };
    let mut golden_injected: usize = 0;

    for (msg_idx, urls) in history {
        if *msg_idx < golden_user_cutoff {
            continue;
        }
        if golden_injected >= cap {
            break;
        }
        let count = urls.len().min(cap - golden_injected);
        golden_injected += count;
        let _ = analyze_and_inject(&urls[..count], vlm_config, &mut descriptions, *msg_idx, false).await;
    }
    historical_injected = golden_injected;

    // 5c. 深层缓存命中注入（计入 X 预算余量）。
    // 从近到远填充：越靠近当前轮的消息相关性越高，优先注入。
    if historical_injected < x_budget {
        let mut remaining = x_budget - historical_injected;
        for (msg_idx, urls) in history {
            if *msg_idx >= golden_user_cutoff {
                continue;
            }
            if remaining == 0 {
                break;
            }
            for url in urls {
                if remaining == 0 {
                    break;
                }
                let key = url_hash(url);
                if let Some(cached) = cache_get(&key) {
                    descriptions
                        .entry(*msg_idx)
                        .or_default()
                        .push_str(&format!("\n[图片描述] {cached}"));
                    remaining -= 1;
                    historical_injected += 1;
                }
            }
        }
    }

    // 6. Phase 2 后台准备：在 strip 之前收集未缓存的 URL 列表（带并发上限与在途去重）。
    // Phase 2 仅当 X > 10 时触发，分析 50 轮深度内未缓存的图片，写入缓存供后续请求使用。
    let bg_config_opt = if x_budget > 10 && vlm_config.is_complete() {
        let bg_target = x_budget
            .saturating_sub(golden_injected)
            .min(MAX_PHASE2_INFLIGHT_URLS);
        if bg_target > 0
            && let Ok(permit) = PHASE2_SEMAPHORE.clone().try_acquire_owned()
        {
            let mut candidates: Vec<(String, &str)> = Vec::new();
            let mut seen_local: HashSet<String> = HashSet::new();
            // 6a. 黄金窗口中未被 Phase 1 覆盖的未缓存 URL（N > cap 场景）。
            for (msg_idx, urls) in history {
                if *msg_idx < golden_user_cutoff {
                    continue;
                }
                if candidates.len() >= bg_target {
                    break;
                }
                for url in urls {
                    if candidates.len() >= bg_target {
                        break;
                    }
                    let key = url_hash(url);
                    if !cache_contains(&key) && seen_local.insert(key.clone()) {
                        candidates.push((key, url.as_str()));
                    }
                }
            }
            // 6b. 深层历史中未缓存的 URL（N ≤ X 场景，推进到 50 轮边界）。
            if candidates.len() < bg_target {
                for (msg_idx, urls) in history {
                    if *msg_idx >= golden_user_cutoff {
                        continue;
                    }
                    if candidates.len() >= bg_target {
                        break;
                    }
                    for url in urls {
                        if candidates.len() >= bg_target {
                            break;
                        }
                        let key = url_hash(url);
                        if !cache_contains(&key) && seen_local.insert(key.clone()) {
                            candidates.push((key, url.as_str()));
                        }
                    }
                }
            }
            let mut claimed_keys = Vec::new();
            let mut bg_urls: Vec<String> = Vec::new();
            {
                let mut inflight = PHASE2_INFLIGHT.lock().unwrap_or_else(|e| e.into_inner());
                for (key, url) in candidates {
                    if inflight.len() >= MAX_PHASE2_INFLIGHT_URLS {
                        break;
                    }
                    if inflight.insert(key.clone()) {
                        claimed_keys.push(key);
                        bg_urls.push(url.to_string());
                    }
                }
            }
            if !bg_urls.is_empty() {
                Some((
                    vlm_config.clone(),
                    bg_urls,
                    permit,
                    Phase2InflightGuard(claimed_keys),
                ))
            } else {
                None
            }
        } else {
            None
        }
    } else {
        None
    };

    // 7. 从最新消息开始分配预算。按两个 ASCII 字符或一个非 ASCII 字符一 token 保守估算。
    let mut remaining = (available as usize).saturating_mul(2);
    let cost = |ch: char| if ch.is_ascii() { 1 } else { 2 };
    for (&idx, desc) in descriptions.iter_mut().rev() {
        let needed = desc.chars().map(cost).sum::<usize>();
        if needed <= remaining {
            remaining -= needed;
            continue;
        }
        let suffix = if idx == *current_idx { "\n[图片描述已截断]" } else { "\n[历史图片描述已省略]" };
        let suffix_cost = suffix.chars().map(cost).sum::<usize>();
        if remaining >= suffix_cost {
            remaining -= suffix_cost;
            let end = desc.char_indices().find_map(|(offset, ch)| {
                if cost(ch) > remaining {
                    Some(offset)
                } else {
                    remaining -= cost(ch);
                    None
                }
            });
            desc.truncate(end.unwrap_or(desc.len()));
            desc.push_str(suffix);
        } else if idx == *current_idx {
            *desc = "[图片已省略]".to_owned();
        } else {
            desc.clear();
        }
        remaining = 0;
    }
    descriptions.retain(|_, desc| !desc.is_empty());

    // 8. 删除所有 image 块。
    strip_all_images(messages);

    let _ = crate::diagnostic_log::append_diagnostic_log(
        "vlm_strip_done",
        json!({
            "descriptions_injected": descriptions.len(),
            "historical_injected": historical_injected,
            "x_budget": x_budget,
        }),
    );

    // 9. 注入描述文本。
    for (msg_idx, desc) in &descriptions {
        if *msg_idx < messages.len() {
            inject_text_into_message(&mut messages[*msg_idx], desc, responses);
        }
    }

    // 10. Phase 2 后台：异步分析未缓存图片写入缓存（X > 10 时触发）。
    if let Some((bg_config, bg_urls, permit, inflight_guard)) = bg_config_opt {
        tokio::spawn(async move {
            let _permit = permit;
            let _inflight_guard = inflight_guard;
            let _ = background_analyze_and_cache(&bg_urls, &bg_config).await;
            let _ = crate::diagnostic_log::append_diagnostic_log(
                "vlm_phase2_done",
                json!({
                    "urls_analyzed": bg_urls.len(),
                }),
            );
        });
    }
    Ok(VlmPreprocessReport { descriptions_injected: descriptions.len() })
}

// ── Tests ─────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    // ── image_handling_mode ───────────────────────────────────────

    #[test]
    fn handling_mode_vlm_when_string_value() {
        assert_eq!(
            image_handling_mode("gpt-4", r#"{"gpt-4":"vlm"}"#),
            ImageHandling::Vlm
        );
    }

    #[test]
    fn handling_mode_strip_when_string_value() {
        assert_eq!(
            image_handling_mode("gpt-4", r#"{"gpt-4":"strip"}"#),
            ImageHandling::Strip
        );
    }

    #[test]
    fn handling_mode_defaults_to_send_as_is_when_model_not_in_json() {
        assert_eq!(
            image_handling_mode("claude-3", r#"{"gpt-4":"vlm"}"#),
            ImageHandling::SendAsIs
        );
    }

    #[test]
    fn handling_mode_defaults_to_send_as_is_for_empty_json() {
        assert_eq!(image_handling_mode("gpt-4", "{}"), ImageHandling::SendAsIs);
    }

    #[test]
    fn handling_mode_defaults_to_send_as_is_for_invalid_json() {
        assert_eq!(
            image_handling_mode("gpt-4", "not-json"),
            ImageHandling::SendAsIs
        );
    }

    #[test]
    fn handling_mode_defaults_to_send_as_is_for_empty_string() {
        assert_eq!(image_handling_mode("gpt-4", ""), ImageHandling::SendAsIs);
    }

    // ── image_handling_mode：key 归一化与三级回退（issue #2345）─────

    #[test]
    fn handling_mode_matches_suffixless_key_when_request_has_window_suffix() {
        // 前端落盘的 key 是剥掉后缀的 slug，而上游请求体里的 model 可能带 `[1M]`。
        assert_eq!(
            image_handling_mode("deepseek-v4-pro[1M]", r#"{"deepseek-v4-pro":"vlm"}"#),
            ImageHandling::Vlm
        );
        assert_eq!(
            image_handling_mode("deepseek-v4-pro[256K]", r#"{"deepseek-v4-pro":"strip"}"#),
            ImageHandling::Strip
        );
    }

    #[test]
    fn handling_mode_matches_request_without_suffix_against_legacy_suffixed_key() {
        // 历史数据：旧版本把行名原样（带后缀）写成 map key，不能因为剥后缀就丢掉。
        assert_eq!(
            image_handling_mode("deepseek-v4-pro", r#"{"deepseek-v4-pro[1M]":"vlm"}"#),
            ImageHandling::Vlm
        );
        // 两侧都带后缀时也应命中。
        assert_eq!(
            image_handling_mode("deepseek-v4-pro[1M]", r#"{"deepseek-v4-pro[1M]":"vlm"}"#),
            ImageHandling::Vlm
        );
    }

    #[test]
    fn handling_mode_matches_ignoring_case() {
        // 供应商 slug 大小写不统一（GLM-5.3 vs glm-5.3），上游对大小写宽容。
        assert_eq!(
            image_handling_mode("GLM-5.3", r#"{"glm-5.3":"vlm"}"#),
            ImageHandling::Vlm
        );
        assert_eq!(
            image_handling_mode("glm-5.3", r#"{"GLM-5.3":"vlm"}"#),
            ImageHandling::Vlm
        );
        // 带后缀 + 大小写差异同时存在时，两级回退要串起来。
        assert_eq!(
            image_handling_mode("GLM-5.3[1M]", r#"{"glm-5.3":"vlm"}"#),
            ImageHandling::Vlm
        );
    }

    #[test]
    fn handling_mode_keeps_exact_match_priority_over_case_insensitive() {
        // 精确命中优先于大小写回退：两个 key 同时存在时不得被回退分支抢走。
        let map = r#"{"GLM-5.3":"strip","glm-5.3":"vlm"}"#;
        assert_eq!(image_handling_mode("GLM-5.3", map), ImageHandling::Strip);
        assert_eq!(image_handling_mode("glm-5.3", map), ImageHandling::Vlm);
    }

    #[test]
    fn handling_mode_does_not_strip_invalid_suffix() {
        // 括号内不是合法窗口 token 时整串保留（与前端 MODEL_SUFFIX_PATTERN 同口径），
        // 因此 `gpt-4[abc]` 不该命中 `gpt-4`。
        assert_eq!(
            image_handling_mode("gpt-4[abc]", r#"{"gpt-4":"vlm"}"#),
            ImageHandling::SendAsIs
        );
        assert_eq!(
            image_handling_mode("gpt-4[0]", r#"{"gpt-4":"vlm"}"#),
            ImageHandling::SendAsIs
        );
        // 但这类字面量 key 本身仍可被逐字命中。
        assert_eq!(
            image_handling_mode("gpt-4[abc]", r#"{"gpt-4[abc]":"vlm"}"#),
            ImageHandling::Vlm
        );
    }

    #[test]
    fn handling_mode_defaults_when_neither_slug_nor_case_matches() {
        assert_eq!(
            image_handling_mode("deepseek-v4-pro[1M]", r#"{"gpt-4":"vlm"}"#),
            ImageHandling::SendAsIs
        );
    }

    #[test]
    fn resolve_context_window_matches_suffixed_request_model() {
        // 与 image_handling_mode 同一套 key 归一化：带后缀的请求也要读到按模型配的窗口。
        assert_eq!(
            resolve_context_window(
                r#"{"deepseek-v4-pro":"256000"}"#,
                "200000",
                "deepseek-v4-pro[1M]"
            ),
            256_000
        );
        // 大小写回退。
        assert_eq!(
            resolve_context_window(r#"{"glm-5.3":"128000"}"#, "200000", "GLM-5.3"),
            128_000
        );
        // 历史带后缀 key。
        assert_eq!(
            resolve_context_window(
                r#"{"deepseek-v4-pro[1M]":"256000"}"#,
                "200000",
                "deepseek-v4-pro"
            ),
            256_000
        );
        // modelWindows 里的 key 也可能带 provider 前缀；不能只剥请求模型的前缀。
        assert_eq!(
            resolve_context_window(
                r#"{"z-ai/glm-5.3":"1M"}"#,
                "",
                "z-ai/glm-5.3"
            ),
            1_000_000
        );
        // 反向兼容：map 用短名、请求模型带前缀时也要能命中。
        assert_eq!(
            resolve_context_window(r#"{"glm-5.3":"1M"}"#, "", "z-ai/glm-5.3"),
            1_000_000
        );
        // 双边归一化：请求短名、配置完整名也能命中。
        assert_eq!(
            resolve_context_window(r#"{"z-ai/glm-5.3":"1M"}"#, "", "glm-5.3"),
            1_000_000
        );
        // 多个 provider 剥头后撞名时不能随机选一个。
        assert_eq!(
            resolve_context_window(
                r#"{"z-ai/glm-5.3":"1M","other/glm-5.3":"256k"}"#,
                "200000",
                "glm-5.3"
            ),
            200_000
        );
    }

    #[test]
    fn resolve_context_window_still_falls_back_when_model_absent() {
        assert_eq!(
            resolve_context_window(r#"{"gpt-4":"100000"}"#, "200000", "other[1M]"),
            200_000
        );
    }

    // ── build_vlm_request_body（测试 VLM 同源契约）─────────────────

    #[test]
    fn build_vlm_request_body_shape_and_prompt() {
        let body =
            build_vlm_request_body(&["data:image/png;base64,QUJD".to_string()], "qwen-vl-max");
        assert_eq!(body["model"], "qwen-vl-max");
        assert_eq!(body["stream"], false);
        assert_eq!(body["messages"].as_array().map(Vec::len), Some(1));
        assert_eq!(body["messages"][0]["role"], "user");
        let content = &body["messages"][0]["content"];
        assert_eq!(content.as_array().map(Vec::len), Some(2));
        assert_eq!(content[0]["type"], "image_url");
        assert_eq!(content[0]["image_url"]["url"], "data:image/png;base64,QUJD");
        assert_eq!(content[1]["type"], "text");
        // 提示词必须与真实链路 call_vlm_batch 所用完全一致（同源，spec §5.1）
        assert_eq!(
            content[1]["text"],
            "请描述图片内容。如包含文字，请精确提取图片中的文字。"
        );
    }

    // ── strip_images_only ─────────────────────────────────────────

    #[test]
    fn strip_images_only_removes_image_url_block() {
        let mut messages = vec![serde_json::json!({
            "role": "user",
            "content": [
                {"type": "text", "text": "hello"},
                {"type": "image_url", "image_url": {"url": "https://example.com/a.png"}},
            ]
        })];
        strip_images_only(&mut messages).unwrap();
        let parts = messages[0]["content"].as_array().unwrap();
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0]["type"], "text");
        assert_eq!(parts[0]["text"], "hello");
        assert_eq!(parts[1]["type"], "text");
        assert_eq!(parts[1]["text"], "[图片已省略]");
    }

    #[test]
    fn strip_images_only_removes_input_image_block() {
        let mut messages = vec![serde_json::json!({
            "role": "user",
            "content": [
                {"type": "input_image", "image_url": "data:image/png;base64,abc"},
            ]
        })];
        strip_images_only(&mut messages).unwrap();
        let parts = messages[0]["content"].as_array().unwrap();
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0]["type"], "input_text");
        assert_eq!(parts[0]["text"], "[图片已省略]");
    }

    #[test]
    fn strip_images_only_does_not_affect_send_as_is_messages() {
        let mut messages = vec![serde_json::json!({
            "role": "user",
            "content": [
                {"type": "text", "text": "hello"},
                {"type": "text", "text": "world"},
            ]
        })];
        strip_images_only(&mut messages).unwrap();
        let parts = messages[0]["content"].as_array().unwrap();
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0]["text"], "hello");
        assert_eq!(parts[1]["text"], "world");
    }

    #[test]
    fn collect_urls_extracts_image_url_from_chat_format() {
        let msg = serde_json::json!({
            "role": "user",
            "content": [
                {"type": "text", "text": "hello"},
                {"type": "image_url", "image_url": {"url": "https://example.com/img.png"}},
            ]
        });
        let urls = collect_urls(&msg);
        assert_eq!(urls, vec!["https://example.com/img.png"]);
    }

    #[test]
    fn collect_urls_handles_input_image_blocks() {
        let msg = serde_json::json!({
            "role": "user",
            "content": [
                {"type": "input_image", "image_url": {"url": "data:image/png;base64,abc"}},
                {"type": "text", "text": "desc"},
            ]
        });
        let urls = collect_urls(&msg);
        assert_eq!(urls, vec!["data:image/png;base64,abc"]);
    }

    #[test]
    fn collect_urls_returns_empty_when_no_images() {
        let msg = serde_json::json!({
            "role": "user",
            "content": [{"type": "text", "text": "hello"}]
        });
        let urls = collect_urls(&msg);
        assert!(urls.is_empty());
    }

    #[test]
    fn strip_all_images_removes_all_image_blocks() {
        let mut messages = vec![
            serde_json::json!({
                "role": "user",
                "content": [
                    {"type": "text", "text": "old image"},
                    {"type": "image_url", "image_url": {"url": "https://old.com/img.png"}},
                ]
            }),
            serde_json::json!({
                "role": "user",
                "content": [
                    {"type": "text", "text": "new image"},
                    {"type": "image_url", "image_url": {"url": "https://new.com/img.png"}},
                ]
            }),
        ];
        strip_all_images(&mut messages);
        assert_eq!(messages[0]["content"].as_array().unwrap().len(), 1);
        assert_eq!(messages[0]["content"][0]["type"], "text");
        assert_eq!(messages[1]["content"].as_array().unwrap().len(), 1);
        assert_eq!(messages[1]["content"][0]["type"], "text");
    }

    #[test]
    fn inject_analysis_adds_text_to_last_user_message() {
        let mut messages = vec![
            serde_json::json!({"role": "assistant", "content": [{"type": "text", "text": "ok"}]}),
            serde_json::json!({"role": "user", "content": [{"type": "text", "text": "hi"}]}),
        ];
        inject_analysis(&mut messages, &Ok("image description".to_string()), false);
        let parts = messages[1]["content"].as_array().unwrap();
        assert_eq!(parts.last().unwrap()["type"], "text");
        assert_eq!(parts.last().unwrap()["text"], "image description");
    }

    #[test]
    fn inject_analysis_adds_placeholder_on_error() {
        let mut messages = vec![serde_json::json!({
            "role": "user",
            "content": [{"type": "text", "text": "hi"}]
        })];
        inject_analysis(&mut messages, &Err("failed".to_string()), false);
        let parts = messages[0]["content"].as_array().unwrap();
        let last = parts.last().unwrap();
        assert_eq!(last["type"], "text");
        assert!(last["text"].as_str().unwrap().contains("Router VLM"));
    }

    #[test]
    fn inject_analysis_handles_string_content_by_wrapping_in_array() {
        let mut messages = vec![serde_json::json!({
            "role": "user",
            "content": "a plain string message"
        })];
        inject_analysis(&mut messages, &Ok("vlm result".to_string()), false);
        let parts = messages[0]["content"].as_array().unwrap();
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0]["text"], "a plain string message");
        assert_eq!(parts[1]["text"], "vlm result");
    }

    #[test]
    fn inject_analysis_uses_input_text_block_for_responses_protocol() {
        let mut messages = vec![serde_json::json!({
            "role": "user",
            "content": [{"type": "text", "text": "hi"}]
        })];
        inject_analysis(&mut messages, &Ok("image description".to_string()), true);
        let parts = messages[0]["content"].as_array().unwrap();
        let last = parts.last().unwrap();
        // Responses API 要求 input_text 块,不能用 chat 的 text 块(DeepSeek 会拒)。
        assert_eq!(last["type"], "input_text");
        assert_eq!(last["text"], "image description");
        // 原有块不受影响。
        assert_eq!(parts[0]["type"], "text");
    }

    #[test]
    fn inject_text_into_message_keeps_chat_text_block_when_not_responses() {
        let mut messages = vec![serde_json::json!({
            "role": "user",
            "content": [{"type": "text", "text": "hi"}]
        })];
        inject_analysis(&mut messages, &Ok("desc".to_string()), false);
        let parts = messages[0]["content"].as_array().unwrap();
        assert_eq!(parts.last().unwrap()["type"], "text");
    }

    #[test]
    fn url_hash_produces_consistent_output() {
        let h1 = url_hash("https://example.com/img.png");
        let h2 = url_hash("https://example.com/img.png");
        assert_eq!(h1, h2);
    }

    #[test]
    fn url_hash_differs_for_different_urls() {
        let h1 = url_hash("https://a.com/1.png");
        let h2 = url_hash("https://a.com/2.png");
        assert_ne!(h1, h2);
    }

    #[test]
    fn collect_recent_image_messages_respects_depth_limit() {
        let msgs: Vec<Value> = (0..5)
            .map(|i| {
                serde_json::json!({
                    "role": "user",
                    "content": [
                        {"type": "image_url", "image_url": {"url": format!("https://x.com/{i}.png")}},
                    ]
                })
            })
            .collect();
        let result = collect_recent_image_messages(&msgs, 2);
        assert_eq!(result.len(), 2);
        assert_eq!(result[0].0, 4); // newest
        assert_eq!(result[1].0, 3);
    }

    #[test]
    fn resolve_context_window_uses_model_windows_first() {
        let w = resolve_context_window(r#"{"gpt-4":"100000"}"#, "200000", "gpt-4");
        assert_eq!(w, 100000);
    }

    #[test]
    fn resolve_context_window_falls_back_to_global() {
        let w = resolve_context_window("{}", "200000", "gpt-4");
        assert_eq!(w, 200000);
    }

    #[test]
    fn resolve_context_window_falls_back_to_hard_default() {
        let w = resolve_context_window("{}", "0", "unknown");
        assert_eq!(w, 272_000);
    }

    #[test]
    fn resolve_context_window_strips_provider_prefix() {
        let w = resolve_context_window(r#"{"gpt-4":"100000"}"#, "200000", "openai/gpt-4");
        assert_eq!(w, 100000);
    }

    #[test]
    fn estimate_tokens_is_proportional_to_input_size() {
        let small: Vec<Value> = vec![serde_json::json!({"role":"user","content":"hi"})];
        let large: Vec<Value> = vec![
            serde_json::json!({"role":"user","content":"hi"}),
            serde_json::json!({"role":"assistant","content":"a very long response with lots of text"}),
            serde_json::json!({"role":"user","content":"another message"}),
        ];
        let s = estimate_tokens(&small);
        let l = estimate_tokens(&large);
        assert!(s > 0);
        assert!(l > s, "larger input should produce larger estimate");
    }

    #[test]
    fn estimate_tokens_ignores_transport_only_fields_and_images() {
        let text_only = vec![serde_json::json!({
            "role": "user",
            "content": [{"type": "text", "text": "hello world"}]
        })];
        let with_transport_noise = vec![serde_json::json!({
            "role": "user",
            "tool_call_id": "call-12345678901234567890",
            "content": [
                {"type": "text", "text": "hello world"},
                {"type": "image_url", "image_url": {"url": "[image omitted]"}}
            ]
        })];

        assert_eq!(estimate_tokens(&text_only), estimate_tokens(&with_transport_noise));
    }

    #[test]
    fn estimate_tokens_counts_cjk_more_conservatively_than_ascii() {
        let ascii = vec![serde_json::json!({
            "role": "user",
            "content": "abcdefghij"
        })];
        let cjk = vec![serde_json::json!({
            "role": "user",
            "content": "一二三四五六七八九十"
        })];

        // 10 个 ASCII 约 4 token；10 个中文字符按 10 token 估算。
        assert_eq!(estimate_tokens(&ascii), 4 + MESSAGE_OVERHEAD_TOKENS);
        assert_eq!(estimate_tokens(&cjk), 10 + MESSAGE_OVERHEAD_TOKENS);
    }

    // ── is_retryable ──────────────────────────────────────────────

    #[test]
    fn is_retryable_detects_timeout() {
        assert!(is_retryable("request failed: timeout"));
        assert!(is_retryable("connection TIMEOUT"));
    }

    #[test]
    fn is_retryable_detects_5xx_and_429() {
        assert!(is_retryable("VLM API 502 Bad Gateway: ..."));
        assert!(is_retryable("VLM API 503 Service Unavailable"));
        assert!(is_retryable("VLM API 504 Gateway Timeout"));
        assert!(is_retryable("VLM API 429 Too Many Requests"));
    }

    #[test]
    fn is_retryable_rejects_4xx() {
        assert!(!is_retryable("VLM API 401 Unauthorized"));
        assert!(!is_retryable("VLM API 400 Bad Request"));
        assert!(!is_retryable("VLM API 404 Not Found"));
    }

    #[test]
    fn is_retryable_rejects_other_errors() {
        assert!(!is_retryable("parse failed: invalid json"));
        assert!(!is_retryable("no content"));
    }

    // ── collect_recent_image_messages ─────────────────────────────

    #[test]
    fn collect_recent_image_messages_skips_assistant() {
        let msgs: Vec<Value> = vec![
            serde_json::json!({
                "role": "assistant",
                "content": [{"type": "image_url", "image_url": {"url": "https://a.com/img.png"}}]
            }),
            serde_json::json!({
                "role": "user",
                "content": [{"type": "image_url", "image_url": {"url": "https://u.com/img.png"}}]
            }),
        ];
        let result = collect_recent_image_messages(&msgs, 10);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].0, 1); // only user message
    }

    #[test]
    fn collect_recent_image_messages_includes_tool_messages() {
        let msgs: Vec<Value> = vec![
            serde_json::json!({
                "role": "user",
                "content": [{"type": "text", "text": "open the page"}]
            }),
            serde_json::json!({
                "role": "tool",
                "content": [{
                    "type": "image_url",
                    "image_url": {"url": "https://tool.example.com/screenshot.png"}
                }]
            }),
        ];

        let result = collect_recent_image_messages(&msgs, 10);

        assert_eq!(result.len(), 1);
        assert_eq!(result[0].0, 1);
        assert_eq!(result[0].1, vec!["https://tool.example.com/screenshot.png"]);
    }

    #[test]
    fn collect_recent_image_messages_skips_messages_without_images() {
        let msgs: Vec<Value> = vec![
            serde_json::json!({"role": "user", "content": [{"type": "text", "text": "hi"}]}),
            serde_json::json!({"role": "user", "content": [{"type": "image_url", "image_url": {"url": "https://x.com/img.png"}}]}),
        ];
        let result = collect_recent_image_messages(&msgs, 10);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].0, 1);
    }

    // ── cache eviction ────────────────────────────────────────────

    #[test]
    fn cache_insert_evicts_oldest_when_full() {
        // 只测驱逐顺序，避免其他识图请求预填或同时使用全局缓存。
        let mut cache = HashMap::new();
        // 填满缓存（500 条）后继续插入会触发驱逐。
        for i in 0..MAX_CACHE_CAPACITY {
            insert_cache_entry(
                &mut cache,
                format!("evict-test-{i:04x}"),
                format!("desc-{i}"),
            );
        }
        // 确认第 0 条仍在
        assert!(cache.contains_key("evict-test-0000"));
        // 插入第 501 条 → 触发驱逐（删最旧的 125 条）
        insert_cache_entry(
            &mut cache,
            "evict-test-overflow".to_string(),
            "overflow-desc".to_string(),
        );
        // 最旧的应已被驱逐
        assert!(!cache.contains_key("evict-test-0000"));
        // 新插入的存在
        assert!(cache.contains_key("evict-test-overflow"));
        assert_eq!(cache.len(), MAX_CACHE_CAPACITY - MAX_CACHE_CAPACITY / 4 + 1);
    }

    // ── strip_image_blocks (tokio::test) ──────────────────────────

    #[tokio::test]
    async fn single_image_objects_follow_the_same_strip_and_vlm_policy_as_arrays() {
        let url = "https://single-image.invalid/picture";
        cache_insert(url_hash(url), "single caption".to_owned());
        let image = json!({"type":"input_image","image_url":url});
        for (key, message) in [
            ("content", json!({"role":"user","content":image})),
            (
                "output",
                json!({"type":"function_call_output","call_id":"c","output":image}),
            ),
            (
                "output",
                json!({"type":"custom_tool_call_output","call_id":"d","output":image}),
            ),
        ] {
            let mut stripped = vec![message.clone()];
            strip_images_only(&mut stripped).unwrap();
            assert_eq!(
                stripped[0][key],
                json!([{"type":"input_text","text":"[图片已省略]"}])
            );
            let mut described = vec![message];
            strip_image_blocks(
                &mut described,
                &VlmConfig::default(),
                "{}",
                "2048",
                "m",
                true,
            )
            .await
            .unwrap();
            assert_eq!(
                described[0][key],
                json!([{"type":"input_text","text":"\n[图片描述] single caption"}])
            );
        }
        let mut nested = vec![
            json!({"role":"user","content":{"type":"tool_result","content":{
                "type":"image","source":{"type":"url","url":url}
            }}}),
        ];
        strip_images_only(&mut nested).unwrap();
        assert!(!nested[0].to_string().contains(url));
    }

    #[test]
    fn vlm_requires_visible_nonblank_text_and_a_successful_terminal_state() {
        let partial = json!({"type":"output_text","text":"partial"});
        for (protocol, result) in [
            (
                VlmProtocol::Responses,
                json!({"status":"incomplete","output_text":"partial"}),
            ),
            (
                VlmProtocol::Responses,
                json!({"status":"failed","output_text":"partial"}),
            ),
            (
                VlmProtocol::Responses,
                json!({"status":"completed","output_text":"  "}),
            ),
            (
                VlmProtocol::Responses,
                json!({"output":[{"type":"reasoning","content":[partial]}]}),
            ),
            (
                VlmProtocol::Responses,
                json!({"status":"completed","output_text":"hidden","output":[
                    {"type":"reasoning","content":[partial]},
                    {"type":"message","phase":"commentary","content":[partial]}
                ]}),
            ),
            (
                VlmProtocol::ChatCompletions,
                json!({"status":"failed","choices":[{"finish_reason":"stop","message":{"content":"partial"}}]}),
            ),
            (
                VlmProtocol::ChatCompletions,
                json!({"choices":[{"finish_reason":"length","message":{"content":"partial"}}]}),
            ),
            (
                VlmProtocol::ChatCompletions,
                json!({"choices":[{"finish_reason":"content_filter","message":{"content":"partial"}}]}),
            ),
            (
                VlmProtocol::ChatCompletions,
                json!({"choices":[{"finish_reason":"stop","message":{"content":"  "}}]}),
            ),
            (
                VlmProtocol::AnthropicMessages,
                json!({"stop_reason":"max_tokens","content":[{"type":"text","text":"partial"}]}),
            ),
            (
                VlmProtocol::AnthropicMessages,
                json!({"stop_reason":"refusal","content":[{"type":"text","text":"partial"}]}),
            ),
            (
                VlmProtocol::AnthropicMessages,
                json!({"stop_reason":"end_turn","content":[{"type":"text","text":"  "}]}),
            ),
        ] {
            assert_eq!(extract_vlm_response_text(&result, protocol), None);
        }
        let mixed = json!({"status":"completed","output":[
            {"type":"reasoning","content":[partial]},
            {"type":"message","content":[{"type":"output_text","text":"final"}]}
        ]});
        assert_eq!(
            extract_vlm_response_text(&mixed, VlmProtocol::Responses).as_deref(),
            Some("final")
        );
    }

    #[tokio::test]
    async fn vlm_partial_response_is_not_cached_or_injected() {
        for (protocol, response) in [
            (
                VlmProtocol::ChatCompletions,
                json!({"choices":[{"finish_reason":"length","message":{"content":"partial"}}]}),
            ),
            (
                VlmProtocol::Responses,
                json!({"status":"incomplete","output_text":"partial"}),
            ),
            (
                VlmProtocol::AnthropicMessages,
                json!({"stop_reason":"max_tokens","content":[{"type":"text","text":"partial"}]}),
            ),
        ] {
            let mock = MockServer::start().await;
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(200).set_body_json(response))
                .expect(2)
                .mount(&mock)
                .await;
            let config = VlmConfig {
                protocol,
                ..test_vlm_config(mock.uri())
            };
            let url = format!("https://vlm-partial.invalid/{}", protocol.as_str());
            let image = json!({"type":"input_image","image_url":url});
            for _ in 0..2 {
                let mut messages = vec![json!({"role":"user","content":image})];
                let error = strip_image_blocks(&mut messages, &config, "{}", "2048", "m", true)
                    .await
                    .unwrap_err();
                assert!(matches!(error, VlmPreprocessError::AnalysisFailed(_)));
                assert_eq!(messages[0]["content"], image);
                assert!(!cache_contains(&url_hash(&url)));
            }
        }
    }

    #[tokio::test]
    async fn vlm_cached_batches_keep_their_place_without_contacting_a_provider() {
        let urls: Vec<_> = (1..=5)
            .map(|n| format!("https://vlm-batch.invalid/{n}"))
            .collect();
        cache_insert(batch_hash(&urls[..2]), "first pair".to_owned());
        cache_insert(url_hash(&urls[2]), "middle".to_owned());
        cache_insert(batch_hash(&urls[3..]), "last pair".to_owned());
        let images: Vec<_> = urls
            .iter()
            .map(|url| json!({"type":"input_image","image_url":url}))
            .collect();
        let mut messages = vec![json!({"role":"user","content":images})];
        strip_image_blocks(
            &mut messages,
            &VlmConfig::default(),
            "{}",
            "2048",
            "m",
            true,
        )
        .await
        .unwrap();
        assert_eq!(
            messages[0]["content"][0]["text"],
            "\n[图片描述] first pair\n[图片描述] middle\n[图片描述] last pair"
        );
    }

    #[tokio::test]
    async fn vlm_keeps_mixed_cache_hits_between_fresh_images() {
        let mock = MockServer::start().await;
        let config = test_vlm_config(mock.uri());
        let image = |color: &str| json!({"type":"input_image","image_url":format!("https://vlm-order.invalid/{color}")});
        let (red, blue, green) = (image("red"), image("blue"), image("green"));
        cache_insert(
            url_hash(blue["image_url"].as_str().unwrap()),
            "BLUE".to_string(),
        );
        for (item, text) in [(&red, "RED"), (&green, "GREEN")] {
            Mock::given(method("POST"))
                .and(wiremock::matchers::body_partial_json(
                    json!({"messages":[{"content":[
                        {"image_url":{"url":item["image_url"]}},{"type":"text"}
                    ]}]}),
                ))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(json!({"choices":[{"message":{"content":text}}]})),
                )
                .expect(1)
                .mount(&mock)
                .await;
        }
        for images in [json!([red, blue, green]), json!([green, blue, red])] {
            let mut messages = vec![json!({"role":"user","content":images})];
            strip_image_blocks(&mut messages, &config, "{}", "2048", "m", true)
                .await
                .unwrap();
            let text = messages[0]["content"][0]["text"].as_str().unwrap();
            let first_red = images[0] == red;
            assert_eq!(
                text.find("RED").unwrap() < text.find("BLUE").unwrap(),
                first_red
            );
            assert_eq!(
                text.find("BLUE").unwrap() < text.find("GREEN").unwrap(),
                first_red
            );
        }
    }

    #[tokio::test]
    async fn vlm_truncation_budgets_the_suffix_and_keeps_the_current_caption() {
        let url = "https://vlm-budget.invalid/long";
        cache_insert(url_hash(url), format!("RED MARKER {}", "文a".repeat(4000)));
        for window in ["2048", "4096"] {
            let mut messages = vec![json!({"role":"user","content":[
                {"type":"input_text","text":"inspect"}, {"type":"input_image","image_url":url}
            ]})];
            let report = strip_image_blocks(
                &mut messages,
                &VlmConfig::default(),
                "{}",
                window,
                "m",
                true,
            )
            .await
            .unwrap();
            assert_eq!(report.descriptions_injected, 1);
            let text = messages[0]["content"][1]["text"].as_str().unwrap();
            assert!(text.contains("RED MARKER") && text.ends_with("[图片描述已截断]"));
            assert!(estimate_tokens(&messages) <= window.parse::<usize>().unwrap() * 9 / 10);
        }
    }

    #[tokio::test]
    async fn strip_image_blocks_all_cache_hits_no_vlm_call() {
        // 预填充缓存
        cache_insert(
            url_hash("https://test.example.com/cached.png"),
            "缓存的图片描述".to_string(),
        );

        let mut messages = vec![serde_json::json!({
            "role": "user",
            "content": [
                {"type": "text", "text": "看这张图"},
                {"type": "image_url", "image_url": {"url": "https://test.example.com/cached.png"}},
            ]
        })];

        let vlm_config = VlmConfig {
            api_key: String::new(),
            model: String::new(),
            base_url: String::new(),
            ..Default::default()
        };

        strip_image_blocks(&mut messages, &vlm_config, "{}", "272000", "gpt-4", false).await.unwrap();

        // 图片已被删除
        let parts = messages[0]["content"].as_array().unwrap();
        let has_image = parts
            .iter()
            .any(|p| p.get("type").and_then(Value::as_str) == Some("image_url"));
        assert!(!has_image, "image should be stripped");

        // 缓存描述已注入
        let last_text = parts.last().unwrap()["text"].as_str().unwrap();
        assert!(
            last_text.contains("缓存的图片描述"),
            "cached description not found in: {last_text}"
        );
    }

    #[tokio::test]
    async fn strip_image_blocks_context_overflow_strips_images() {
        // 上下文已满（available <= 1）时，剥离图片释放空间，注入占位符告知模型图片被跳过。
        let mut messages = vec![serde_json::json!({
            "role": "user",
            "content": [
                {"type": "text", "text": "hi"},
                {"type": "image_url", "image_url": {"url": "https://test.example.com/img.png"}},
            ]
        })];

        let vlm_config = VlmConfig {
            api_key: String::new(),
            model: String::new(),
            base_url: String::new(),
            ..Default::default()
        };

        strip_image_blocks(
            &mut messages,
            &vlm_config,
            "{}",
            "1", // 上下文窗口 = 1 token → 必然溢出
            "gpt-4",
            false,
        )
        .await.unwrap();

        // 图片已被剥离（防止图片叠加纯文本导致溢出更严重）
        let parts = messages[0]["content"].as_array().unwrap();
        let has_image = parts
            .iter()
            .any(|p| p.get("type").and_then(Value::as_str) == Some("image_url"));
        assert!(
            !has_image,
            "image should be stripped on overflow to free space"
        );
        // 注入跳过占位符
        let texts: Vec<&str> = parts.iter().filter_map(|p| p["text"].as_str()).collect();
        let joined = texts.join(" ");
        assert!(
            joined.contains("上下文已满"),
            "should contain overflow placeholder: {joined}"
        );
        assert!(
            joined.contains("1 张图片"),
            "should mention image count: {joined}"
        );
    }

    #[tokio::test]
    async fn strip_image_blocks_uses_actual_usage_plus_delta() {
        let thread_id = "vlm-actual-usage-plus-delta-test";
        let model = "fixture-vlm-model";
        let base_message = serde_json::json!({
            "role": "user",
            "content": "a".repeat(3000)
        });
        let base_messages = vec![base_message.clone()];
        crate::context_usage::remember_request_boundary(Some(thread_id), model, &base_messages);
        crate::context_usage::record_usage(
            Some(thread_id),
            model,
            &serde_json::json!({"total_tokens": 800}),
        );

        cache_insert(
            url_hash("https://actual-usage.example.com/current.png"),
            "actual usage cached description".to_string(),
        );
        let mut messages = vec![
            base_message,
            serde_json::json!({"role": "assistant", "content": "ok"}),
            serde_json::json!({
                "role": "user",
                "content": [
                    {"type": "text", "text": "current"},
                    {"type": "image_url", "image_url": {"url": "https://actual-usage.example.com/current.png"}}
                ]
            }),
        ];
        let vlm_config = VlmConfig {
            api_key: String::new(),
            model: String::new(),
            base_url: String::new(),
            ..Default::default()
        };

        strip_image_blocks_with_context(
            &mut messages,
            &vlm_config,
            "{}",
            "1000",
            model,
            Some(thread_id),
            false,
        )
        .await
        .unwrap();

        let current_text = messages[2]["content"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|part| part["text"].as_str())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            current_text.contains("actual usage cached description"),
            "cached description should be injected when actual usage plus delta fits"
        );
    }

    #[tokio::test]
    async fn strip_image_blocks_no_images_in_messages() {
        let mut messages = vec![serde_json::json!({
            "role": "user",
            "content": [{"type": "text", "text": "just text"}]
        })];

        let vlm_config = VlmConfig {
            api_key: String::new(),
            model: String::new(),
            base_url: String::new(),
            ..Default::default()
        };

        strip_image_blocks(&mut messages, &vlm_config, "{}", "272000", "gpt-4", false).await.unwrap();

        // 消息应保持不变
        let parts = messages[0]["content"].as_array().unwrap();
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0]["text"], "just text");
    }

    #[tokio::test]
    async fn strip_image_blocks_still_strips_images_outside_recent_window() {
        // 回归（issue：glm-5.3 纯文本上游对 image_url 直接 400）：
        // 图片消息滑出最近 50 条 user/tool 分析窗口后，不允许原样发给上游。
        let mut messages = vec![serde_json::json!({
            "role": "user",
            "content": [
                {"type": "text", "text": "old screenshot"},
                {"type": "image_url", "image_url": {"url": "https://out-of-window.example.com/old.png"}},
            ]
        })];
        for i in 0..(ANALYZE_DEPTH_LIMIT + 5) {
            messages.push(serde_json::json!({
                "role": "user",
                "content": [{"type": "text", "text": format!("round {i}")}]
            }));
            messages.push(serde_json::json!({
                "role": "assistant",
                "content": format!("reply {i}")
            }));
        }

        let vlm_config = VlmConfig {
            api_key: String::new(),
            model: String::new(),
            base_url: String::new(),
            ..Default::default()
        };
        strip_image_blocks_with_context(
            &mut messages,
            &vlm_config,
            "{}",
            "1000000",
            "fixture-out-of-window-model",
            None,
            false,
        )
        .await
        .unwrap();

        let has_image = messages.iter().any(|message| {
            message
                .get("content")
                .and_then(Value::as_array)
                .is_some_and(|parts| {
                    parts
                        .iter()
                        .any(|part| part.get("type").and_then(Value::as_str) == Some("image_url"))
                })
        });
        assert!(
            !has_image,
            "images outside the recent window must still be stripped"
        );
    }

    #[tokio::test]
    async fn strip_image_blocks_unanalyzed_gets_placeholder() {
        // 历史消息有大量图片但 VLM 服务不可达 → fail-closed → 图片保留但不注入占位符
        // 注：VLM 服务不可达时 analyze_all 会返回 Err → strip_image_blocks 会 early return
        // 所以这里验证的是：当 VLM 完全不可用时，图片不被删除。
        let mut messages = vec![serde_json::json!({
            "role": "user",
            "content": [
                {"type": "text", "text": "test"},
                {"type": "image_url", "image_url": {"url": "https://nonexistent.example.com/img.png"}},
            ]
        })];

        let vlm_config = VlmConfig {
            api_key: "invalid-key".to_string(),
            model: "invalid-model".to_string(),
            base_url: "https://127.0.0.1:1".to_string(), // 故意不可达
            ..Default::default()
        };

        strip_image_blocks(&mut messages, &vlm_config, "{}", "272000", "gpt-4", false).await.unwrap_err();

        // fail-closed：图片保留
        let parts = messages[0]["content"].as_array().unwrap();
        let has_image = parts
            .iter()
            .any(|p| p.get("type").and_then(Value::as_str) == Some("image_url"));
        assert!(
            has_image,
            "image should be preserved when VLM is unreachable (fail-closed)"
        );
    }

    /// 混合缓存命中/未命中 + VLM 不可达 → fail-closed。
    /// 前 8 张在缓存中，后 7 张不在，VLM 不可达时全部图片保留。
    #[tokio::test]
    async fn strip_image_blocks_mixed_cache_vlm_unreachable_fail_closed() {
        let mut messages: Vec<Value> = Vec::new();
        // 当前轮消息（1 张图）
        messages.push(serde_json::json!({
            "role": "user",
            "content": [
                {"type": "text", "text": "current"},
                {"type": "image_url", "image_url": {"url": "https://test.example.com/limit/current.png"}},
            ]
        }));
        // 历史消息（15 张图，模拟一条大消息）
        let mut history_parts: Vec<Value> =
            vec![serde_json::json!({"type": "text", "text": "history"})];
        for i in 0..15 {
            history_parts.push(serde_json::json!({
                "type": "image_url",
                "image_url": {"url": format!("https://test.example.com/limit/hist-{i}.png")}
            }));
        }
        // 预填充前 8 张的缓存
        for i in 0..8 {
            cache_insert(
                url_hash(&format!("https://test.example.com/limit/hist-{i}.png")),
                format!("hist-desc-{i}"),
            );
        }
        messages.push(serde_json::json!({
            "role": "user",
            "content": history_parts
        }));

        let vlm_config = VlmConfig {
            api_key: "unused".to_string(),
            model: "unused".to_string(),
            base_url: "https://127.0.0.1:1".to_string(), // VLM 不可达，触发 fail-closed 路径
            ..Default::default()
        };

        strip_image_blocks(&mut messages, &vlm_config, "{}", "900000", "gpt-4", false).await.unwrap_err();

        // VLM 不可达 → analyze_all 返回 Err → strip_image_blocks early return
        // → fail-closed：全部图片保留，不注入任何描述。
        let hist_parts = messages[1]["content"].as_array().unwrap();
        let image_count = hist_parts
            .iter()
            .filter(|p| p.get("type").and_then(Value::as_str) == Some("image_url"))
            .count();
        assert_eq!(
            image_count, 15,
            "images preserved (fail-closed when VLM unreachable)"
        );
    }

    // ── multi-round history test ─────────────────────────────────

    /// 25 轮对话（每轮 15 张图），全部预填充缓存。context_window=900000 → X=8093。
    /// 验证 plan_v2 X-governed 注入：
    /// - 当前轮（round 24）：不限量，15 张全注入
    /// - 黄金窗口（rounds 15-23）：cap=min(N,10)=10，仅 round 23 的前 10 张注入
    /// - 深层（rounds 0-14）：缓存命中注入，15×15=225 张全注入（远小于 X 余量）
    /// - 截断未触发（描述总字符数远小于 available×2）
    #[tokio::test]
    async fn strip_image_blocks_multi_round_depth_and_per_round_limit() {
        const ROUNDS: usize = 25;
        const IMGS_PER_ROUND: usize = 15;

        // 预填充缓存：全部 25×15=375 张图片
        for round in 0..ROUNDS {
            for img in 0..IMGS_PER_ROUND {
                cache_insert(
                    url_hash(&format!("https://multi.example.com/r{round}-i{img}.png")),
                    format!("round{round}-img{img}-desc"),
                );
            }
        }

        let mut messages: Vec<Value> = (0..ROUNDS)
            .map(|round| {
                let mut parts: Vec<Value> = vec![
                    serde_json::json!({"type": "text", "text": format!("round {round}")})
                ];
                for img in 0..IMGS_PER_ROUND {
                    parts.push(serde_json::json!({
                        "type": "image_url",
                        "image_url": {"url": format!("https://multi.example.com/r{round}-i{img}.png")}
                    }));
                }
                serde_json::json!({"role": "user", "content": parts})
            })
            .collect();

        let vlm_config = VlmConfig {
            api_key: String::new(),
            model: String::new(),
            base_url: String::new(),
            ..Default::default()
        };

        strip_image_blocks(&mut messages, &vlm_config, "{}", "900000", "gpt-4", false).await.unwrap();

        // 所有图片已删除
        for msg in &messages {
            if let Some(parts) = msg["content"].as_array() {
                let has_image = parts
                    .iter()
                    .any(|p| p.get("type").and_then(Value::as_str) == Some("image_url"));
                assert!(!has_image, "all images should be stripped");
            }
        }

        let collect_text = |idx: usize| -> String {
            messages[idx]["content"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|p| p["text"].as_str())
                .collect::<Vec<_>>()
                .join(" ")
        };

        // Round 24（当前轮）：不限量，全部 15 张图片描述注入
        let current = collect_text(24);
        for img in 0..IMGS_PER_ROUND {
            assert!(
                current.contains(&format!("round24-img{img}-desc")),
                "current round missing desc for img {img}"
            );
        }

        // Rounds 15-23（黄金窗口）：cap=min(135,10)=10，仅 round 23 的前 10 张注入
        // round 23 最先处理（最新优先），10 张后达到 cap，rounds 22-15 无注入
        for round in 15..=22 {
            let text = collect_text(round);
            for img in 0..IMGS_PER_ROUND {
                assert!(
                    !text.contains(&format!("round{round}-img{img}-desc")),
                    "round {round} img {img}: golden cap exhausted, should NOT be injected"
                );
            }
        }
        // round 23: 前 10 张注入
        let r23_text = collect_text(23);
        for img in 0..10 {
            assert!(
                r23_text.contains(&format!("round23-img{img}-desc")),
                "round 23 img {img}: within golden cap, should be injected"
            );
        }
        for img in 10..IMGS_PER_ROUND {
            assert!(
                !r23_text.contains(&format!("round23-img{img}-desc")),
                "round 23 img {img}: beyond golden cap, should NOT be injected"
            );
        }

        // Rounds 0-14（深层）：全部缓存命中注入（225 张 < X 余量 8083）
        for round in 0..=14 {
            let text = collect_text(round);
            for img in 0..IMGS_PER_ROUND {
                assert!(
                    text.contains(&format!("round{round}-img{img}-desc")),
                    "round {round} img {img}: deep cache hit, should be injected"
                );
            }
        }
    }

    /// X ≤ 10 场景：context_window=800 → X=6。黄金窗口有 12 张缓存图。
    /// 验证：golden capped at min(N, X)=6，深层 0 张，后台不触发。
    #[tokio::test]
    async fn strip_image_blocks_tight_window_x_lte_10_golden_capped() {
        // 预填充缓存：12 张历史 + 1 张当前
        for i in 0..12 {
            cache_insert(
                url_hash(&format!("https://tight.example.com/hist-{i}.png")),
                format!("hist-desc-{i}"),
            );
        }
        cache_insert(
            url_hash("https://tight.example.com/curr.png"),
            "curr-desc".to_string(),
        );

        let mut history_parts = vec![serde_json::json!({"type": "text", "text": "history"})];
        for i in 0..12 {
            history_parts.push(serde_json::json!({
                "type": "image_url",
                "image_url": {"url": format!("https://tight.example.com/hist-{i}.png")}
            }));
        }

        let mut messages = vec![
            serde_json::json!({"role": "user", "content": history_parts}),
            serde_json::json!({
                "role": "user",
                "content": [
                    {"type": "text", "text": "current"},
                    {"type": "image_url", "image_url": {"url": "https://tight.example.com/curr.png"}},
                ]
            }),
        ];

        let vlm_config = VlmConfig {
            api_key: String::new(),
            model: String::new(),
            base_url: String::new(),
            ..Default::default()
        };

        strip_image_blocks(&mut messages, &vlm_config, "{}", "800", "gpt-4", false).await.unwrap();

        // 所有图片已删除
        for msg in &messages {
            let parts = msg["content"].as_array().unwrap();
            assert!(
                !parts
                    .iter()
                    .any(|p| p.get("type").and_then(Value::as_str) == Some("image_url"))
            );
        }

        let collect_text = |idx: usize| -> String {
            messages[idx]["content"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|p| p["text"].as_str())
                .collect::<Vec<_>>()
                .join(" ")
        };

        // 当前轮：1 张缓存命中 → 注入（不计入 X）
        let curr_text = collect_text(1);
        assert!(
            curr_text.contains("curr-desc"),
            "current round cached desc should be injected"
        );

        // 黄金窗口（X=6 ≤ 10）：cap = min(12, 6) = 6
        // 图片按 content 顺序处理（img0→img11），前 6 张注入
        let hist_text = collect_text(0);
        for i in 0..6 {
            assert!(
                hist_text.contains(&format!("hist-desc-{i}")),
                "history img {i}: within X cap, should be injected"
            );
        }
        for i in 6..12 {
            assert!(
                !hist_text.contains(&format!("hist-desc-{i}")),
                "history img {i}: beyond X cap, should NOT be injected"
            );
        }
    }

    // ── wiremock integration tests ───────────────────────────────

    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// 真实 HTTP：mock VLM 返回 200，验证 analyze_all 拿到描述。
    #[tokio::test]
    async fn analyze_all_success_with_mock_vlm() {
        let mock_server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "choices": [{"message": {"content": "mock: a beautiful sunset"}}]
            })))
            .mount(&mock_server)
            .await;

        let config = VlmConfig {
            api_key: "test-key".into(),
            model: "test-model".into(),
            base_url: mock_server.uri(),
            ..Default::default()
        };

        let result = analyze_all(&["https://example.com/img.png".to_string()], &config).await;

        let descriptions = result.expect("should succeed");
        assert_eq!(descriptions.len(), 1);
        assert_eq!(descriptions[0].as_deref(), Some("mock: a beautiful sunset"));
    }

    /// 全部失败：mock VLM 返回 500 → fail-closed。
    #[tokio::test]
    async fn analyze_all_all_fail_with_mock_vlm() {
        let mock_server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(500).set_body_string("internal error"))
            .mount(&mock_server)
            .await;

        let config = VlmConfig {
            api_key: "test-key".into(),
            model: "test-model".into(),
            base_url: mock_server.uri(),
            ..Default::default()
        };

        let result = analyze_all(&["https://example.com/img.png".to_string()], &config).await;

        assert!(result.is_err(), "all 500 should return Err (fail-closed)");
    }

    /// 全部失败时 Err 要带上底层错误详情（HTTP 状态/上游报错），
    /// 供诊断日志定位超时、模型名错误等具体原因（issue #2954）。
    #[tokio::test]
    async fn analyze_all_error_includes_upstream_detail() {
        let mock_server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(500).set_body_string("model not found"))
            .mount(&mock_server)
            .await;

        let config = VlmConfig {
            api_key: "test-key".into(),
            model: "test-model".into(),
            base_url: mock_server.uri(),
            ..Default::default()
        };

        let err = analyze_all(&["https://example.com/img.png".to_string()], &config)
            .await
            .expect_err("all 500 should return Err");
        assert!(
            err.contains("VLM API 500") && err.contains("model not found"),
            "error should carry upstream detail, got: {err}"
        );
    }

    /// 部分失败：仅 1 次 200，其余 500 → Ok + Some/None 混合。
    #[tokio::test]
    async fn analyze_all_partial_failure_with_mock_vlm() {
        let mock_server = MockServer::start().await;

        // 第一次请求返回 200（up_to_n_times 限制匹配次数）
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "choices": [{"message": {"content": "mock: first success"}}]
            })))
            .up_to_n_times(1)
            .mount(&mock_server)
            .await;

        // 后续请求返回 500
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(500).set_body_string("internal error"))
            .mount(&mock_server)
            .await;

        let config = VlmConfig {
            api_key: "test-key".into(),
            model: "test-model".into(),
            base_url: mock_server.uri(),
            ..Default::default()
        };

        // BATCH_SIZE=5，6 个 URL → 2 个 batch
        let urls: Vec<String> = (0..6)
            .map(|i| format!("https://example.com/partial/img-{i}.png"))
            .collect();
        let result = analyze_all(&urls, &config).await;

        let descriptions = result.expect("partial failure should return Ok");
        assert_eq!(descriptions.len(), 2);
        // 并发 batch 顺序非确定性，用计数代替下标检查避免竞态条件
        let some_count = descriptions.iter().filter(|d| d.is_some()).count();
        let none_count = descriptions.iter().filter(|d| d.is_none()).count();
        assert_eq!(some_count, 1, "one batch should succeed");
        assert_eq!(none_count, 1, "one batch should fail");
    }

    /// strip_image_blocks 端到端：mock VLM 可用时正常注入描述。
    #[tokio::test]
    async fn strip_image_blocks_with_mock_vlm_injects_descriptions() {
        let mock_server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "choices": [{"message": {"content": "mock: E2E network call"}}]
            })))
            .mount(&mock_server)
            .await;

        let config = VlmConfig {
            api_key: "test-key".into(),
            model: "test-model".into(),
            base_url: mock_server.uri(),
            ..Default::default()
        };

        let mut messages = vec![serde_json::json!({
            "role": "user",
            "content": [
                {"type": "text", "text": "describe this"},
                {"type": "image_url", "image_url": {"url": "https://wiremock-e2e.example.com/img.png"}},
            ]
        })];

        strip_image_blocks(&mut messages, &config, "{}", "272000", "gpt-4", false).await.unwrap();

        let parts = messages[0]["content"].as_array().unwrap();
        let has_image = parts
            .iter()
            .any(|p| p.get("type").and_then(Value::as_str) == Some("image_url"));
        assert!(!has_image, "image should be stripped");

        let last_text = parts.last().unwrap()["text"].as_str().unwrap();
        assert!(
            last_text.contains("mock: E2E network call"),
            "VLM result not injected: {last_text}"
        );
    }

    /// strip_image_blocks 端到端（Responses 协议）：input_image 被剥离，
    /// VLM 描述以 `input_text` 块注入，且不产生 Chat 格式的 `text` 块。
    #[tokio::test]
    async fn strip_image_blocks_injects_input_text_for_responses_protocol() {
        let mock_server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "choices": [{"message": {"content": "mock: responses E2E"}}]
            })))
            .mount(&mock_server)
            .await;

        let config = VlmConfig {
            api_key: "test-key".into(),
            model: "test-model".into(),
            base_url: mock_server.uri(),
            ..Default::default()
        };

        // Responses API 格式：input_text / input_image 内容块。
        let mut messages = vec![serde_json::json!({
            "role": "user",
            "content": [
                {"type": "input_text", "text": "describe this image"},
                {"type": "input_image", "image_url": "data:image/png;base64,iVBORw0KGgo="},
            ]
        })];

        strip_image_blocks(&mut messages, &config, "{}", "272000", "gpt-4", true).await.unwrap();

        let parts = messages[0]["content"].as_array().unwrap();

        // 1) 图片块被移除。
        assert!(
            parts
                .iter()
                .all(|p| p.get("type").and_then(Value::as_str) != Some("input_image")),
            "input_image block should be stripped"
        );

        // 2) VLM 描述以 input_text 块注入。
        let injected = parts.iter().find(|p| {
            p.get("type").and_then(Value::as_str) == Some("input_text")
                && p.get("text")
                    .and_then(Value::as_str)
                    .is_some_and(|t| t.contains("mock: responses E2E"))
        });
        assert!(
            injected.is_some(),
            "VLM description should be injected as input_text"
        );

        // 3) 不产生 Chat 格式的 text 块（Responses 上游会拒绝 text 块）。
        assert!(
            parts
                .iter()
                .all(|p| p.get("type").and_then(Value::as_str) != Some("text")),
            "no chat-style text block should be injected for responses protocol"
        );
    }

    #[tokio::test]
    async fn strip_image_blocks_with_mock_vlm_processes_tool_images() {
        let mock_server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "choices": [{"message": {"content": "mock: tool screenshot"}}]
            })))
            .mount(&mock_server)
            .await;

        let config = VlmConfig {
            api_key: "test-key".into(),
            model: "test-model".into(),
            base_url: mock_server.uri(),
            ..Default::default()
        };

        let mut messages = vec![
            serde_json::json!({
                "role": "user",
                "content": "inspect the browser result"
            }),
            serde_json::json!({
                "role": "tool",
                "tool_call_id": "call_browser",
                "content": [
                    {"type": "text", "text": "Browser screenshot:"},
                    {"type": "image_url", "image_url": {"url": "https://tool-e2e.example.com/screenshot.png"}}
                ]
            }),
        ];

        strip_image_blocks(&mut messages, &config, "{}", "272000", "gpt-4", false).await.unwrap();

        let parts = messages[1]["content"].as_array().unwrap();
        assert!(
            parts.iter().all(|part| {
                !matches!(
                    part.get("type").and_then(Value::as_str),
                    Some("image_url") | Some("input_image")
                )
            }),
            "tool image should be stripped"
        );
        let tool_text = parts
            .iter()
            .filter_map(|part| part.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            tool_text.contains("mock: tool screenshot"),
            "VLM result should be injected into the tool message: {tool_text}"
        );
        assert_eq!(messages[0]["content"], "inspect the browser result");
    }

    /// 超时 + 重试：mock 延迟 3s > test timeout(2s) → 超时重试后 500 → fail-closed。
    #[tokio::test]
    async fn analyze_all_timeout_and_retry_with_mock_vlm() {
        let mock_server = MockServer::start().await;

        // 第一次请求延迟 3s，触发客户端超时（test timeout=2s）
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({
                        "choices": [{"message": {"content": "this should not arrive"}}]
                    }))
                    .set_delay(Duration::from_secs(3)),
            )
            .up_to_n_times(1)
            .mount(&mock_server)
            .await;

        // 第一次重试 → 500
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(500).set_body_string("retry 500"))
            .up_to_n_times(1)
            .mount(&mock_server)
            .await;

        // 第二次重试 → 500
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(500).set_body_string("retry 500"))
            .mount(&mock_server)
            .await;

        let config = VlmConfig {
            api_key: "test-key".into(),
            model: "test-model".into(),
            base_url: mock_server.uri(),
            ..Default::default()
        };

        let result = analyze_all(&["https://example.com/img.png".to_string()], &config).await;

        assert!(result.is_err(), "timeout + retry exhaust should return Err");
    }

    /// Plain Responses 模式：input_image 类型块 + 直接字符串 image_url。
    /// 验证 strip_image_blocks 正确处理非 CC 格式的图片块。
    #[tokio::test]
    async fn strip_image_blocks_with_responses_format_input_images() {
        let mock_server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "choices": [{"message": {"content": "mock: responses format"}}]
            })))
            .mount(&mock_server)
            .await;

        let config = VlmConfig {
            api_key: "test-key".into(),
            model: "test-model".into(),
            base_url: mock_server.uri(),
            ..Default::default()
        };

        // Responses 格式：input_image 类型，image_url 为直接字符串
        let mut messages = vec![serde_json::json!({
            "role": "user",
            "content": [
                {"type": "text", "text": "describe"},
                {"type": "input_image", "image_url": "https://responses.example.com/img.png"},
            ]
        })];

        strip_image_blocks(&mut messages, &config, "{}", "272000", "gpt-4", false).await.unwrap();

        let parts = messages[0]["content"].as_array().unwrap();
        let has_image = parts.iter().any(|p| {
            p.get("type")
                .and_then(Value::as_str)
                .map_or(false, |t| t == "image_url" || t == "input_image")
        });
        assert!(!has_image, "input_image should be stripped");

        let last_text = parts.last().unwrap()["text"].as_str().unwrap();
        assert!(
            last_text.contains("mock: responses format"),
            "VLM result not injected for input_image: {last_text}"
        );
    }

    /// 聚合重试：首次请求 503 触发重试，第二次 200 成功。
    #[tokio::test]
    async fn analyze_all_retry_then_succeed() {
        let mock_server = MockServer::start().await;

        // 第一次请求 → 503（可重试）
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(503).set_body_string("service unavailable"))
            .up_to_n_times(1)
            .mount(&mock_server)
            .await;

        // 重试 → 200
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "choices": [{"message": {"content": "mock: retry success"}}]
            })))
            .mount(&mock_server)
            .await;

        let config = VlmConfig {
            api_key: "test-key".into(),
            model: "test-model".into(),
            base_url: mock_server.uri(),
            ..Default::default()
        };

        let result = analyze_all(&["https://example.com/img.png".to_string()], &config).await;

        let descriptions = result.expect("should succeed after retry");
        assert_eq!(descriptions.len(), 1);
        assert_eq!(
            descriptions[0].as_deref(),
            Some("mock: retry success"),
            "should get result from successful retry"
        );
    }

    /// 多轮历史图片：当前轮 + 历史轮均有图片，VLM 分析两轮并注入各自描述。
    /// 验证历史轮次的图片描述不会错误注入到当前轮。
    #[tokio::test]
    async fn strip_image_blocks_two_rounds_both_vlm_analyzed() {
        let mock_server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "choices": [{"message": {"content": "mock: analyzed"}}]
            })))
            .mount(&mock_server)
            .await;

        let config = VlmConfig {
            api_key: "test-key".into(),
            model: "test-model".into(),
            base_url: mock_server.uri(),
            ..Default::default()
        };

        let mut messages = vec![
            // 历史轮：1 张图
            serde_json::json!({
                "role": "user",
                "content": [
                    {"type": "text", "text": "historical"},
                    {"type": "image_url", "image_url": {"url": "https://two-round.example.com/hist.png"}},
                ]
            }),
            // 当前轮：1 张图
            serde_json::json!({
                "role": "user",
                "content": [
                    {"type": "text", "text": "current"},
                    {"type": "image_url", "image_url": {"url": "https://two-round.example.com/curr.png"}},
                ]
            }),
        ];

        strip_image_blocks(&mut messages, &config, "{}", "900000", "gpt-4", false).await.unwrap();

        // 两轮图片均应被剥离
        for (i, label) in ["historical", "current"].iter().enumerate() {
            let parts = messages[i]["content"].as_array().unwrap();
            let has_image = parts
                .iter()
                .any(|p| p.get("type").and_then(Value::as_str) == Some("image_url"));
            assert!(!has_image, "{label} round: image should be stripped");
        }

        // 两轮均应注入 VLM 描述
        for (i, label) in ["historical", "current"].iter().enumerate() {
            let text = messages[i]["content"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|p| p["text"].as_str())
                .collect::<Vec<_>>()
                .join(" ");
            assert!(
                text.contains("mock: analyzed"),
                "{label} round: VLM description not injected: {text}"
            );
        }
    }

    // ── redact_secrets（加固 spec §4.2 脱敏）─────────────────────────

    #[test]
    fn redact_secrets_replaces_exact_key_everywhere() {
        assert_eq!(
            redact_secrets("Incorrect API key provided: sk-test-123", "sk-test-123"),
            "Incorrect API key provided: ***"
        );
        assert_eq!(redact_secrets("sk-a and sk-a", "sk-a"), "*** and ***");
    }

    #[test]
    fn redact_secrets_skips_exact_replacement_when_key_empty() {
        // 空串不做精确替换（会把整段文本毁掉），但授权头形态规则照常生效
        assert_eq!(redact_secrets("bearer abc123", ""), "bearer ***");
        assert_eq!(redact_secrets("plain text", ""), "plain text");
    }

    #[test]
    fn redact_secrets_masks_authorization_header_forms() {
        let cases = [
            ("Authorization: Bearer sk-abc", "Authorization: ***"),
            ("authorization: Basic dXNlcjpwYXNz", "authorization: ***"),
            ("\"Authorization\": \"Bearer xyz\"", "\"Authorization\": \"***\""),
            // 空值不掩成占位符
            ("\"Authorization\": \"\"", "\"Authorization\": \"\""),
        ];
        for (input, expected) in cases {
            assert_eq!(redact_secrets(input, "unused-key"), expected, "input: {input}");
        }
    }

    #[test]
    fn redact_secrets_masks_standalone_bearer_words() {
        assert_eq!(
            redact_secrets("header was bearer tok123, then more", "unused"),
            "header was bearer ***, then more"
        );
        // 非独立词 / 后面不是空白：不误伤
        assert_eq!(redact_secrets("unbearer something", "unused"), "unbearer something");
        assert_eq!(redact_secrets("bearerxyz", "unused"), "bearerxyz");
        // 下划线词内（token_bearer）不算独立词
        assert_eq!(redact_secrets("token_bearer abc", "unused"), "token_bearer abc");
    }

    #[test]
    fn redact_secrets_keeps_normal_text_intact() {
        assert_eq!(redact_secrets("HTTP 401 未授权", "sk-test"), "HTTP 401 未授权");
        // authorization 作为普通单词（无冒号）不触发
        assert_eq!(redact_secrets("authorization failed", "sk-test"), "authorization failed");
    }

    // ── validate_image_data_url（加固 spec §4.1 第二道门）────────────

    #[test]
    fn validate_image_data_url_accepts_normal_image() {
        assert!(validate_image_data_url("data:image/png;base64,QUJD").is_ok());
        assert!(validate_image_data_url("data:image/jpeg;base64,/9j/4AAQ").is_ok());
    }

    #[test]
    fn validate_image_data_url_rejects_non_image_and_non_data() {
        assert!(validate_image_data_url("https://example.com/cat.png").is_err());
        assert!(validate_image_data_url("data:text/html;base64,PGh0bWw+").is_err());
        // 非 base64 编码段（正常前端 FileReader 产物恒为 base64）
        assert!(validate_image_data_url("data:image/png,QUJD").is_err());
        assert!(validate_image_data_url("not-a-url").is_err());
    }

    #[test]
    fn validate_image_data_url_enforces_size_limit_on_decoded_bytes() {
        use base64::Engine as _;
        let encode = |n: usize| {
            let payload = base64::engine::general_purpose::STANDARD.encode(vec![b'A'; n]);
            format!("data:image/png;base64,{payload}")
        };
        // 恰好 10MB 放行（与前端 > 判断口径一致）；量的是解码后字节而非字符串长度
        assert!(validate_image_data_url(&encode(VLM_TEST_MAX_IMAGE_BYTES)).is_ok());
        assert!(validate_image_data_url(&encode(VLM_TEST_MAX_IMAGE_BYTES + 1)).is_err());
    }

    #[test]
    fn validate_image_data_url_rejects_broken_base64() {
        assert!(validate_image_data_url("data:image/png;base64,!!!not-base64!!!").is_err());
    }

    // ── test_vlm_once（测试 VLM 命令核心）─────────────────────────

    fn test_vlm_config(base_url: String) -> VlmConfig {
        VlmConfig {
            api_key: "sk-test".to_string(),
            model: "vlm-mock".to_string(),
            base_url,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn test_vlm_once_ok_returns_description_and_same_source_body() {
        let mock_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "choices": [{"message": {"content": "mock: a cat on a sofa"}}],
                // 模拟上游在成功响应里夹带回显凭据（加固 spec §5 边界情况）
                "echo": "sk-test"
            })))
            .mount(&mock_server)
            .await;
        let client = reqwest::Client::new();
        let outcome = test_vlm_once(
            &test_vlm_config(mock_server.uri()),
            "data:image/png;base64,QUJD",
            &client,
        )
        .await;
        assert_eq!(outcome.status, "ok");
        assert_eq!(outcome.http_code, Some(200));
        assert_eq!(outcome.text.as_deref(), Some("mock: a cat on a sofa"));
        assert!(outcome.error.is_none());
        // 同源：测试请求体就是共享原语的产物（含真实链路同款提示词与图片块）
        let raw = outcome.raw_request.as_deref().unwrap();
        assert!(raw.contains("请描述图片内容"));
        assert!(raw.contains("data:image/png;base64,QUJD"));
        assert!(raw.contains("vlm-mock"));
        // 展示副本：图片 base64 截断为前缀 + 占位符，真实 body 照常发送
        assert!(raw.contains("图片 base64 已省略"));
        // spec §5.4：raw_request 不得泄露 API Key
        assert!(!raw.contains("sk-test"));
        assert!(outcome.raw_response.as_deref().unwrap().contains("a cat"));
        // 加固 spec §4.2：raw_response 对已配置 Key 机器脱敏（响应侧回显场景）
        let raw_resp = outcome.raw_response.as_deref().unwrap();
        assert!(!raw_resp.contains("sk-test"));
        assert!(raw_resp.contains("***"));
    }

    #[tokio::test]
    async fn test_vlm_once_redacts_upstream_echoed_credentials() {
        let mock_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(401).set_body_string(
                "{\"error\":{\"message\":\"Incorrect API key provided: sk-test\",\"authorization\":\"Bearer sk-test\"}}",
            ))
            .mount(&mock_server)
            .await;
        let client = reqwest::Client::new();
        let outcome = test_vlm_once(
            &test_vlm_config(mock_server.uri()),
            "data:image/png;base64,QUJD",
            &client,
        )
        .await;
        assert_eq!(outcome.status, "http_error");
        for field in [
            outcome.error.as_deref().unwrap_or(""),
            outcome.raw_response.as_deref().unwrap_or(""),
        ] {
            assert!(!field.contains("sk-test"), "leaked in: {field}");
            assert!(field.contains("***"));
        }
    }

    #[tokio::test]
    async fn test_vlm_once_keeps_description_verbatim_while_redacting_raw_and_error() {
        // 加固 spec §3/§5：图里印着已配置 Key 且成功——description（OCR 结果）
        // 逐字可见；脱敏只应用于 raw_response/error，不吞 description。
        let mock_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "choices": [{
                    "message": {
                        "content": "the image prints the key sk-test on a red badge",
                        // 模拟上游把 Key 回显在 content 之外的结构化字段
                        "reflected_key": "sk-test",
                    }
                }]
            })))
            .mount(&mock_server)
            .await;
        let client = reqwest::Client::new();
        let outcome = test_vlm_once(
            &test_vlm_config(mock_server.uri()),
            "data:image/png;base64,QUJD",
            &client,
        )
        .await;
        assert_eq!(outcome.status, "ok");
        // description 逐字可见：命中精确匹配的那串不被掩
        let desc = outcome.text.as_deref().unwrap();
        assert!(desc.contains("sk-test"), "description must stay verbatim: {desc}");
        assert!(!desc.contains("***"), "description must stay verbatim: {desc}");
        // raw_response 仍整段脱敏
        let raw_resp = outcome.raw_response.as_deref().unwrap();
        assert!(!raw_resp.contains("sk-test"));
        assert!(raw_resp.contains("***"));
    }

    #[tokio::test]
    async fn test_vlm_once_http_error_401() {
        let mock_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(401).set_body_string("{\"error\":\"bad key\"}"))
            .mount(&mock_server)
            .await;
        let client = reqwest::Client::new();
        let outcome = test_vlm_once(
            &test_vlm_config(mock_server.uri()),
            "data:image/png;base64,QUJD",
            &client,
        )
        .await;
        assert_eq!(outcome.status, "http_error");
        assert_eq!(outcome.http_code, Some(401));
        assert!(outcome.error.as_deref().unwrap().contains("401"));
        assert!(outcome.text.is_none());
        assert!(outcome.raw_response.as_deref().unwrap().contains("bad key"));
    }

    #[tokio::test]
    async fn test_vlm_once_http_error_404() {
        let mock_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(404).set_body_string("{\"error\":\"not found\"}"))
            .mount(&mock_server)
            .await;
        let client = reqwest::Client::new();
        let outcome = test_vlm_once(
            &test_vlm_config(mock_server.uri()),
            "data:image/png;base64,QUJD",
            &client,
        )
        .await;
        assert_eq!(outcome.status, "http_error");
        assert_eq!(outcome.http_code, Some(404));
        assert!(outcome.error.as_deref().unwrap().contains("404"));
    }

    #[tokio::test]
    async fn test_vlm_once_http_error_429() {
        let mock_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(
                ResponseTemplate::new(429).set_body_string("{\"error\":\"rate limited\"}"),
            )
            .mount(&mock_server)
            .await;
        let client = reqwest::Client::new();
        let outcome = test_vlm_once(
            &test_vlm_config(mock_server.uri()),
            "data:image/png;base64,QUJD",
            &client,
        )
        .await;
        assert_eq!(outcome.status, "http_error");
        assert_eq!(outcome.http_code, Some(429));
        assert!(outcome.error.as_deref().unwrap().contains("429"));
    }

    /// spec §5.3：非 2xx 的 HTML 错误页必须报 http_error，不得误判为 json_error。
    #[tokio::test]
    async fn test_vlm_once_html_error_page_reports_http_error() {
        let mock_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(
                ResponseTemplate::new(502)
                    .insert_header("content-type", "text/html")
                    .set_body_string("<html><body>Bad Gateway</body></html>"),
            )
            .mount(&mock_server)
            .await;
        let client = reqwest::Client::new();
        let outcome = test_vlm_once(
            &test_vlm_config(mock_server.uri()),
            "data:image/png;base64,QUJD",
            &client,
        )
        .await;
        assert_eq!(outcome.status, "http_error");
        assert_eq!(outcome.http_code, Some(502));
        assert!(outcome.raw_response.as_deref().unwrap().contains("<html>"));
    }

    #[tokio::test]
    async fn test_vlm_once_json_error_on_200_non_json() {
        let mock_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_string("plain text not json"))
            .mount(&mock_server)
            .await;
        let client = reqwest::Client::new();
        let outcome = test_vlm_once(
            &test_vlm_config(mock_server.uri()),
            "data:image/png;base64,QUJD",
            &client,
        )
        .await;
        assert_eq!(outcome.status, "json_error");
        assert_eq!(outcome.http_code, Some(200));
        assert!(
            outcome
                .error
                .as_deref()
                .unwrap()
                .contains("JSON parse failed")
        );
        assert!(
            outcome
                .raw_response
                .as_deref()
                .unwrap()
                .contains("plain text not json")
        );
    }

    #[tokio::test]
    async fn test_vlm_once_no_text_when_content_missing() {
        let mock_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "choices": [{"message": {}}]
            })))
            .mount(&mock_server)
            .await;
        let client = reqwest::Client::new();
        let outcome = test_vlm_once(
            &test_vlm_config(mock_server.uri()),
            "data:image/png;base64,QUJD",
            &client,
        )
        .await;
        assert_eq!(outcome.status, "no_text");
        assert_eq!(outcome.http_code, Some(200));
        assert!(outcome.error.as_deref().unwrap().contains("no content"));
    }

    /// cfg(test) 下 VLM_REQUEST_TIMEOUT=2s，mock 延迟 3s 触发超时路径。
    #[tokio::test]
    async fn test_vlm_once_timeout() {
        let mock_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_delay(std::time::Duration::from_secs(3)))
            .mount(&mock_server)
            .await;
        let client = reqwest::Client::new();
        let outcome = test_vlm_once(
            &test_vlm_config(mock_server.uri()),
            "data:image/png;base64,QUJD",
            &client,
        )
        .await;
        assert_eq!(outcome.status, "timeout");
        assert!(outcome.http_code.is_none());
    }

    /// 对端在建立 TCP 连接后立刻关闭，稳定覆盖传输层 send_error 分支。
    /// 这里不能直接请求未监听端口：macOS 可能把它报成 timeout，HTTP 代理也可能
    /// 返回自己的错误页并把结果变成 http_error，二者都不再是在测客户端传输失败。
    #[tokio::test]
    async fn test_vlm_once_send_error_when_peer_closes_connection() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        // 接受一次连接后立刻丢弃 TCP 流，模拟已建立连接的对端异常关闭。
        let close_peer = tokio::spawn(async move {
            let _ = listener.accept().await.unwrap();
        });
        // 测试必须绕过开发机/CI 的代理设置，否则 loopback 请求可能被代理接管。
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let outcome = test_vlm_once(
            &test_vlm_config(format!("http://{address}")),
            "data:image/png;base64,QUJD",
            &client,
        )
        .await;
        close_peer.await.unwrap();
        assert_eq!(outcome.status, "send_error");
        assert!(outcome.http_code.is_none());
        assert!(outcome.raw_request.is_some());
    }

    // ── Responses 协议下的 tool 输出（issue #1996 的第二处缺口）──────
    //
    // Responses 协议不做消息转换，tool 输出保持 `function_call_output.output[]`
    // 形状 —— 没有 `content` 字段，也没有 `role`。此前 strip / VLM 只扫 `content`
    // 且只认 user/tool 角色，对这类条目整个空转：用户配了 strip 却毫无效果。

    const PNG_URL: &str = "data:image/png;base64,iVBORw0KGgo=";

    fn responses_tool_output_item() -> Value {
        json!({
            "type": "function_call_output",
            "call_id": "call_1",
            "output": [{ "type": "input_image", "image_url": PNG_URL }]
        })
    }

    #[test]
    fn collect_urls_finds_images_in_responses_tool_output() {
        assert_eq!(collect_urls(&responses_tool_output_item()), vec![PNG_URL]);
    }

    #[test]
    fn responses_tool_output_counts_as_vlm_target() {
        assert!(is_vlm_message_role(&responses_tool_output_item()));
        assert!(is_vlm_message_role(&json!({
            "type": "custom_tool_call_output",
            "call_id": "call_1",
            "output": []
        })));
        // 其它条目类型仍然不该被当成 VLM 目标。
        assert!(!is_vlm_message_role(&json!({
            "type": "function_call",
            "call_id": "call_1",
            "name": "shell"
        })));
    }

    #[test]
    fn strip_images_only_strips_responses_tool_output() {
        for kind in ["function_call_output", "custom_tool_call_output"] {
            let mut messages = vec![responses_tool_output_item()];
            messages[0]["type"] = json!(kind);
            strip_images_only(&mut messages).unwrap();
            assert_eq!(
                messages[0]["output"],
                json!([{"type": "input_text", "text": "[图片已省略]"}])
            );
        }
    }

    #[test]
    fn strip_images_only_still_uses_text_type_for_chat_content() {
        let mut messages = vec![json!({
            "role": "user",
            "content": [{ "type": "image_url", "image_url": { "url": PNG_URL } }]
        })];
        strip_images_only(&mut messages).unwrap();

        let parts = messages[0]["content"].as_array().unwrap();
        assert_eq!(parts[0]["type"], "text");
        assert_eq!(parts[0]["text"], "[图片已省略]");
    }

    #[test]
    fn strip_all_images_removes_responses_tool_output_images() {
        let mut messages = vec![json!({
            "type": "function_call_output",
            "call_id": "call_1",
            "output": [
                { "type": "input_text", "text": "captured" },
                { "type": "input_image", "image_url": PNG_URL }
            ]
        })];
        strip_all_images(&mut messages);

        let parts = messages[0]["output"].as_array().unwrap();
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0]["text"], "captured");
    }

    #[test]
    fn inject_text_uses_input_text_for_responses_tool_output() {
        for kind in ["function_call_output", "custom_tool_call_output"] {
            let mut item = responses_tool_output_item();
            item["type"] = json!(kind);
            inject_text_into_message(&mut item, "描述", true);
            assert_eq!(
                item["output"][1],
                json!({"type": "input_text", "text": "描述"})
            );
        }
    }

    #[test]
    fn inject_text_keeps_input_text_for_regular_responses_messages() {
        let mut message = json!({
            "role": "user",
            "content": [{ "type": "input_text", "text": "hi" }]
        });
        inject_text_into_message(&mut message, "描述", true);

        let parts = message["content"].as_array().unwrap();
        assert_eq!(parts.last().unwrap()["type"], "input_text");
    }

    #[tokio::test]
    async fn image_preprocessing_preserves_anthropic_document_structure_and_tool_arguments() {
        let vision = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{"message": {"content": "document caption"}}]
            })))
            .mount(&vision)
            .await;
        let relay = crate::settings::RelayProfile {
            vlm_base_url: vision.uri(),
            vlm_model: "vision".into(),
            vlm_api_key: "fixture".into(),
            ..Default::default()
        };
        let url = format!("https://document.test/{}.png", uuid::Uuid::new_v4());
        let data = "ZG9jdW1lbnQtaW1hZ2U=";
        let original = json!({
            "model": "fixture", "max_tokens": 1024, "stop_sequences": ["END"],
            "messages": [
                {"role": "assistant", "content": [{
                    "type": "tool_use", "id": "t1", "name": "inspect",
                    "input": {"type": "document", "source": {"type": "content", "content": [
                        {"type": "image", "source": {"type": "file", "file_id": "argument"}}
                    ]}}
                }]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "t1", "content": [{
                        "type": "document", "title": "scan", "source": {"type": "content", "content": [
                            {"type": "image", "source": {"type": "url", "url": url}}
                        ]}
                    }]},
                    {"type": "document", "citations": {"enabled": true}, "source": {
                        "type": "content", "content": [
                            {"type": "text", "text": "before"},
                            {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": data}},
                            {"type": "text", "text": "after"}
                        ]
                    }},
                    {"type": "document", "source": {"type": "file", "file_id": "pdf"}}
                ]}
            ]
        });
        for mode in [
            ImageHandling::SendAsIs,
            ImageHandling::Strip,
            ImageHandling::Vlm,
        ] {
            let mut body = original.clone();
            preprocess_images(&mut body, &relay, None, "fixture", None, mode)
                .await
                .unwrap();
            let mut expected = original.clone();
            let parts = &mut expected["messages"][1]["content"];
            if mode != ImageHandling::SendAsIs {
                let placeholder = json!({"type": "text", "text": "[图片已省略]"});
                parts[0]["content"][0]["source"]["content"][0] = placeholder.clone();
                parts[1]["source"]["content"][1] = placeholder;
            }
            if mode == ImageHandling::Vlm {
                parts.as_array_mut().unwrap().push(json!({
                    "type": "text", "text": "\n[图片描述] document caption"
                }));
            }
            assert_eq!(body, expected);
        }
        let requests = vision.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        let sent = requests[0].body_json::<Value>().unwrap();
        let parts = &sent["messages"][0]["content"];
        assert_eq!(parts[0]["image_url"]["url"], url);
        assert_eq!(
            parts[1]["image_url"]["url"],
            format!("data:image/png;base64,{data}")
        );
        assert_eq!(parts[2]["type"], "text");
    }

    #[tokio::test]
    async fn vlm_rejects_file_images_before_mutation_or_download_even_outside_analysis_window() {
        let server = MockServer::start().await;
        let file_id = format!("{}/file-reference", server.uri());
        let config = VlmConfig {
            image_encoding: VlmImageEncoding::Base64,
            ..test_vlm_config(server.uri())
        };
        let input_image = json!({"type": "input_image", "file_id": file_id});
        let anthropic_image =
            json!({"type": "image", "source": {"type": "file", "file_id": file_id}});
        for (responses, message) in [
            (true, input_image.clone()),
            (true, json!({"role": "user", "content": [input_image]})),
            (
                true,
                json!({"type": "function_call_output", "call_id": "c", "output": [input_image]}),
            ),
            (false, json!({"role": "user", "content": [anthropic_image]})),
            (
                false,
                json!({"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "t", "content": [
                        {"type": "document", "source": {"type": "content", "content": [anthropic_image]}}
                    ]}
                ]}),
            ),
        ] {
            let mut messages = vec![message];
            messages.extend(vec![
                json!({"role": "user", "content": "more"});
                ANALYZE_DEPTH_LIMIT
            ]);
            messages.push(json!({"role": "user", "content": [
                {"type": "image_url", "image_url": {"url": format!("{}/valid.png", server.uri())}}
            ]}));
            let original = messages.clone();
            let error =
                strip_image_blocks(&mut messages, &config, "{}", "272000", "fixture", responses)
                    .await
                    .unwrap_err();
            assert!(matches!(error, VlmPreprocessError::ImageFormatRejected(_)));
            assert!(error.to_string().contains("file_id"));
            assert!(!error.to_string().contains(&file_id));
            assert_eq!(messages, original);
            strip_images_for_protocol(&mut messages, responses).unwrap();
            assert!(!messages[0].to_string().contains(&file_id));
            assert!(messages[0].to_string().contains("[图片已省略]"));
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    // ── #3973 协议感知 VLM：Anthropic / Responses / HTTP URL / 供应商复用 / 错误区分 ──

    #[test]
    fn classify_vlm_http_error_distinguishes_image_format_and_vision_unsupported() {
        assert_eq!(
            classify_vlm_http_error(
                400,
                r#"{"error":{"message":"Unsupported image_url format: base64 data URI not allowed"}}"#,
                true,
            ),
            VlmHttpErrorKind::ImageFormatRejected
        );
        assert_eq!(
            classify_vlm_http_error(
                400,
                r#"{"error":{"message":"This model does not support image input"}}"#,
                true,
            ),
            VlmHttpErrorKind::VisionUnsupported
        );
        assert_eq!(
            classify_vlm_http_error(401, r#"{"error":{"message":"invalid api key"}}"#, true),
            VlmHttpErrorKind::Other
        );
    }

    #[test]
    fn redact_secrets_masks_x_api_key_header() {
        assert_eq!(
            redact_secrets("x-api-key: sk-ant-secret", "unused"),
            "x-api-key: ***"
        );
        assert_eq!(
            redact_secrets("\"x-api-key\": \"sk-ant-secret\"", "unused"),
            "\"x-api-key\": \"***\""
        );
    }

    #[test]
    fn validate_vlm_test_image_accepts_data_url_and_http_url() {
        assert!(validate_vlm_test_image("data:image/png;base64,QUJD", true).is_ok());
        assert!(validate_vlm_test_image("https://example.com/a.png", true).is_ok());
        assert!(validate_vlm_test_image("http://127.0.0.1:8080/a.png", true).is_ok());
        assert!(validate_vlm_test_image("https://example.com/a.png", false).is_err());
        assert!(validate_vlm_test_image("ftp://example.com/a.png", true).is_err());
    }

    #[tokio::test]
    async fn test_vlm_once_anthropic_messages_base64_and_redaction() {
        use wiremock::matchers::{body_partial_json, header};

        let mock_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .and(header("x-api-key", "sk-ant-test"))
            .and(header("anthropic-version", "2023-06-01"))
            .and(body_partial_json(json!({
                "model": "deepseek-v4.1-flash",
                "messages": [{
                    "role": "user",
                    "content": [
                        {
                            "type": "image",
                            "source": {
                                "type": "base64",
                                "media_type": "image/png",
                                "data": "QUJD"
                            }
                        },
                        {
                            "type": "text"
                        }
                    ]
                }]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "msg_1",
                "type": "message",
                "role": "assistant",
                "content": [{ "type": "text", "text": "anthropic mock: architecture diagram" }],
                "echo_header": "x-api-key: sk-ant-test"
            })))
            .mount(&mock_server)
            .await;

        let config = VlmConfig {
            api_key: "sk-ant-test".to_string(),
            model: "deepseek-v4.1-flash".to_string(),
            base_url: mock_server.uri(),
            protocol: VlmProtocol::AnthropicMessages,
            image_encoding: VlmImageEncoding::Base64,
            ..Default::default()
        };
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let outcome = test_vlm_once(&config, "data:image/png;base64,QUJD", &client).await;

        assert_eq!(outcome.status, "ok");
        assert_eq!(
            outcome.text.as_deref(),
            Some("anthropic mock: architecture diagram")
        );
        let raw_req = outcome.raw_request.as_deref().unwrap();
        assert!(raw_req.contains("图片 base64 已省略"), "raw_req={raw_req}");
        assert!(!raw_req.contains("sk-ant-test"));
        let raw_resp = outcome.raw_response.as_deref().unwrap();
        assert!(!raw_resp.contains("sk-ant-test"));
    }

    fn tiny_encoded_image(format: image::ImageFormat) -> Vec<u8> {
        let mut bytes = std::io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(1, 1)
            .write_to(&mut bytes, format)
            .unwrap();
        bytes.into_inner()
    }

    #[test]
    fn remote_image_validation_checks_content_for_all_supported_formats() {
        use base64::Engine as _;
        for format in [image::ImageFormat::Png, image::ImageFormat::Jpeg] {
            let bytes = tiny_encoded_image(format);
            assert_eq!(remote_image_media_type(&bytes), Some(format.to_mime_type()));
            assert!(remote_image_media_type(&bytes[..12]).is_none());
        }
        for (encoded, mime) in [
            (
                "R0lGODlhAQABAIAAAAAAAP///ywAAAAAAQABAAACAUwAOw==",
                "image/gif",
            ),
            (
                "R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7",
                "image/gif",
            ),
            (
                "UklGRiIAAABXRUJQVlA4IBYAAAAwAQCdASoBAAEADsD+JaQAA3AAAAAA",
                "image/webp",
            ),
            (
                "UklGRhoAAABXRUJQVlA4TA0AAAAvAAAAEAcQERGIiP4HAA==",
                "image/webp",
            ),
        ] {
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(encoded)
                .unwrap();
            assert_eq!(remote_image_media_type(&bytes), Some(mime));
            for len in 0..bytes.len() {
                assert!(remote_image_media_type(&bytes[..len]).is_none());
            }
        }
        // 伪造的 GIF 仅在调色板中有图像分隔符，伪造的 WebP 只有扩展头、没有图像块。
        let fake_gif = b"GIF89a\x01\0\x01\0\x80\0\0,\0\0\0\0\0<html>;";
        let fake_webp = b"RIFF\x16\0\0\0WEBPVP8X\x0a\0\0\0\0\0\0\0\0\0\0\0\0\0";
        assert!(remote_image_media_type(fake_gif).is_none());
        assert!(remote_image_media_type(fake_webp).is_none());
    }

    #[tokio::test]
    async fn remote_image_limit_applies_to_declared_and_streamed_lengths() {
        for length in [VLM_MAX_REMOTE_IMAGE_BYTES, VLM_MAX_REMOTE_IMAGE_BYTES + 1] {
            let response = http::Response::new(vec![0u8; length]);
            let result =
                read_bounded_response_bytes(response.into(), VLM_MAX_REMOTE_IMAGE_BYTES).await;
            if length == VLM_MAX_REMOTE_IMAGE_BYTES {
                assert_eq!(result.unwrap().len(), length);
            } else {
                assert!(matches!(result, Err(BoundedReadError::TooLarge(_))));
            }
        }
        let chunks = futures_util::stream::iter([
            Ok::<_, std::io::Error>(b"abc".as_slice()),
            Ok(b"def".as_slice()),
        ]);
        let response = http::Response::new(reqwest::Body::wrap_stream(chunks));
        assert!(matches!(
            read_bounded_response_bytes(response.into(), 5).await,
            Err(BoundedReadError::TooLarge(5))
        ));
    }

    #[tokio::test]
    async fn invalid_remote_image_is_never_posted_to_vlm() {
        let source = MockServer::start().await;
        let vision = MockServer::start().await;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        for (route, mime, body) in [
            ("/page", "text/html", "<html>private error</html>"),
            ("/fake.png", "image/png", "<html>private error</html>"),
            ("/empty", "application/octet-stream", ""),
        ] {
            Mock::given(method("GET"))
                .and(path(route))
                .respond_with(ResponseTemplate::new(200).set_body_raw(body, mime))
                .mount(&source)
                .await;
            let url = format!("{}{route}", source.uri());
            for (protocol, image_encoding) in [
                (VlmProtocol::ChatCompletions, VlmImageEncoding::DataUrl),
                (VlmProtocol::Responses, VlmImageEncoding::Base64),
                (VlmProtocol::AnthropicMessages, VlmImageEncoding::Base64),
            ] {
                let config = VlmConfig {
                    protocol,
                    image_encoding,
                    ..test_vlm_config(vision.uri())
                };
                let outcome = test_vlm_once(&config, &url, &client).await;
                assert_eq!(outcome.status, "invalid_image");
                assert!(outcome.http_code.is_none());
                assert!(outcome.raw_request.is_none());
                let error = outcome.error.unwrap();
                assert!(error.contains("图片内容无效"));
                assert!(!error.contains("private error"));
            }
        }
        let mut messages = vec![json!({"role": "user", "content": [
            {"type": "input_image", "image_url": format!("{}/page", source.uri())}
        ]})];
        let config = VlmConfig {
            image_encoding: VlmImageEncoding::DataUrl,
            ..test_vlm_config(vision.uri())
        };
        let error = strip_image_blocks(&mut messages, &config, "{}", "272000", "fixture", true)
            .await
            .unwrap_err();
        assert!(matches!(error, VlmPreprocessError::ImageFormatRejected(_)));
        assert_eq!(source.received_requests().await.unwrap().len(), 10);
        assert!(vision.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn test_vlm_once_anthropic_base64_and_data_url_fetch_remote_http_image() {
        use base64::Engine as _;
        use wiremock::matchers::body_partial_json;

        let mock_server = MockServer::start().await;
        let png_bytes = tiny_encoded_image(image::ImageFormat::Png);
        let expected_b64 = base64::engine::general_purpose::STANDARD.encode(&png_bytes);

        Mock::given(method("GET"))
            .and(path("/sample.png"))
            .respond_with(
                ResponseTemplate::new(200).set_body_raw(png_bytes, "application/octet-stream"),
            )
            .mount(&mock_server)
            .await;

        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .and(body_partial_json(json!({
                "messages": [{
                    "role": "user",
                    "content": [
                        {
                            "type": "image",
                            "source": {
                                "type": "base64",
                                "media_type": "image/png",
                                "data": expected_b64
                            }
                        },
                        { "type": "text" }
                    ]
                }]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "content": [{ "type": "text", "text": "fetched and encoded" }]
            })))
            .mount(&mock_server)
            .await;

        let config = VlmConfig {
            api_key: "sk-ant-test".to_string(),
            model: "deepseek/deepseek-v4.1-flash-eco".to_string(),
            base_url: format!("{}/v1", mock_server.uri()),
            protocol: VlmProtocol::AnthropicMessages,
            image_encoding: VlmImageEncoding::Base64,
            ..Default::default()
        };
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let image_url = format!("{}/sample.png", mock_server.uri());
        for image_encoding in [VlmImageEncoding::Base64, VlmImageEncoding::DataUrl] {
            let config = VlmConfig {
                image_encoding,
                ..config.clone()
            };
            let outcome = test_vlm_once(&config, &image_url, &client).await;
            assert_eq!(outcome.status, "ok", "outcome={outcome:?}");
            assert_eq!(outcome.text.as_deref(), Some("fetched and encoded"));
        }
    }

    #[tokio::test]
    async fn test_vlm_once_http_url_mode_passes_url_and_rejects_local_data_url() {
        use wiremock::matchers::body_partial_json;

        let mock_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .and(body_partial_json(json!({
                "model": "deepseek/deepseek-v4.1-flash-eco",
                "messages": [{
                    "role": "user",
                    "content": [
                        { "type": "image_url", "image_url": { "url": "https://cdn.example.com/pic.png" } },
                        { "type": "text" }
                    ]
                }]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{ "message": { "content": "http url accepted" } }]
            })))
            .mount(&mock_server)
            .await;

        let config = VlmConfig {
            api_key: "sk-og".to_string(),
            model: "deepseek/deepseek-v4.1-flash-eco".to_string(),
            base_url: mock_server.uri(),
            protocol: VlmProtocol::ChatCompletions,
            image_encoding: VlmImageEncoding::HttpUrl,
            ..Default::default()
        };
        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        let ok_outcome = test_vlm_once(&config, "https://cdn.example.com/pic.png", &client).await;
        assert_eq!(ok_outcome.status, "ok");
        assert_eq!(ok_outcome.text.as_deref(), Some("http url accepted"));

        let rejected = test_vlm_once(&config, "data:image/png;base64,QUJD", &client).await;
        assert_eq!(rejected.status, "image_format_error");
        assert!(rejected.http_code.is_none());
        assert!(
            rejected
                .error
                .as_deref()
                .unwrap_or("")
                .contains("HTTP(S) 图片 URL")
        );
    }

    #[tokio::test]
    async fn test_vlm_once_responses_protocol_and_error_classification() {
        use wiremock::matchers::body_partial_json;

        let mock_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/responses"))
            .and(body_partial_json(json!({
                "model": "gpt-4.1-mini",
                "input": [{
                    "role": "user",
                    "content": [
                        { "type": "input_image", "image_url": "data:image/png;base64,QUJD" },
                        { "type": "input_text" }
                    ]
                }]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "output_text": "responses ok"
            })))
            .up_to_n_times(1)
            .mount(&mock_server)
            .await;

        let config = VlmConfig {
            api_key: "sk-resp".to_string(),
            model: "gpt-4.1-mini".to_string(),
            base_url: mock_server.uri(),
            protocol: VlmProtocol::Responses,
            image_encoding: VlmImageEncoding::Auto,
            ..Default::default()
        };
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let outcome = test_vlm_once(&config, "data:image/png;base64,QUJD", &client).await;
        assert_eq!(outcome.status, "ok");
        assert_eq!(outcome.text.as_deref(), Some("responses ok"));

        // 400 图片编码被拒 -> image_format_error（不是 vision_unsupported）
        let format_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(400).set_body_string(
                r#"{"error":{"message":"Unsupported image_url format: base64 data URI is not supported"}}"#,
            ))
            .mount(&format_server)
            .await;
        let format_err = test_vlm_once(
            &test_vlm_config(format_server.uri()),
            "data:image/png;base64,QUJD",
            &client,
        )
        .await;
        assert_eq!(format_err.status, "image_format_error");
        assert_eq!(format_err.http_code, Some(400));

        // 400 模型不支持视觉 -> vision_unsupported
        let vision_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(400).set_body_string(
                r#"{"error":{"message":"This model does not support image input"}}"#,
            ))
            .mount(&vision_server)
            .await;
        let vision_err = test_vlm_once(
            &test_vlm_config(vision_server.uri()),
            "data:image/png;base64,QUJD",
            &client,
        )
        .await;
        assert_eq!(vision_err.status, "vision_unsupported");
        assert_eq!(vision_err.http_code, Some(400));

        // strip_image_blocks 区分 ImageFormatRejected 与 VisionUnsupported
        let mut msgs_format = vec![json!({
            "role": "user",
            "content": [{"type": "image_url", "image_url": {"url": "data:image/png;base64,Zm9ybWF0"}}]
        })];
        let err1 = strip_image_blocks(
            &mut msgs_format,
            &test_vlm_config(format_server.uri()),
            "{}",
            "272000",
            "deepseek-chat",
            false,
        )
        .await
        .unwrap_err();
        assert!(matches!(err1, VlmPreprocessError::ImageFormatRejected(_)));

        let mut msgs_vision = vec![json!({
            "role": "user",
            "content": [{"type": "image_url", "image_url": {"url": "data:image/png;base64,dmlzaW9u"}}]
        })];
        let err2 = strip_image_blocks(
            &mut msgs_vision,
            &test_vlm_config(vision_server.uri()),
            "{}",
            "272000",
            "deepseek-chat",
            false,
        )
        .await
        .unwrap_err();
        assert!(matches!(err2, VlmPreprocessError::VisionUnsupported(_)));
    }

    #[test]
    fn resolve_vlm_config_reuses_opencode_go_provider_and_skips_temp_disabled_key() {
        let mut relay = crate::settings::RelayProfile::default();
        relay.id = "gw-opencode-go-vlm-test".to_string();
        relay.name = "OpenCode Go".to_string();
        relay.base_url = "https://opencode.ai/zen/go/v1".to_string();
        relay.protocol = crate::settings::RelayProtocol::ChatCompletions;
        relay.model = "deepseek-v4.1-flash".to_string();
        relay.api_keys = vec![
            crate::settings::RelayApiKey {
                id: "k1".to_string(),
                name: "Key 1".to_string(),
                api_key: "sk-go-1".to_string(),
            },
            crate::settings::RelayApiKey {
                id: "k2".to_string(),
                name: "Key 2".to_string(),
                api_key: "sk-go-2".to_string(),
            },
        ];

        let mut gw = crate::gateway::store::GatewaySettings::default();
        let mut provider = crate::gateway::store::GatewayProvider::new(relay, "");
        provider.proxy = "http://127.0.0.1:7890".to_string();
        provider.relay.gateway_proxy_no_proxy = Some("internal.test".into());
        gw.providers.push(provider);

        // 临时停用 Key 1，VLM 复用该供应商时应自动跳过 Key 1 选用 Key 2
        crate::gateway::key_pool::set_key_manually_disabled("gw-opencode-go-vlm-test", "k1", true);

        let resolved = resolve_vlm_config_with_sources(
            VlmConfigInput {
                provider_id: "gw-opencode-go-vlm-test",
                protocol: "anthropicMessages",
                image_encoding: "base64",
                api_key: "",
                model: "",
                base_url: "",
            },
            None,
            Some(&gw),
        );

        // 清理测试停用状态，避免影响其他单测
        crate::gateway::key_pool::reset("gw-opencode-go-vlm-test");

        assert!(resolved.is_complete());
        assert_eq!(resolved.protocol, VlmProtocol::AnthropicMessages);
        assert_eq!(resolved.image_encoding, VlmImageEncoding::Base64);
        assert_eq!(resolved.model, "deepseek-v4.1-flash");
        assert_eq!(resolved.api_key, "sk-go-2");
        assert_eq!(resolved.base_url, "https://opencode.ai/inference/go/anthropic/v1");
        assert_eq!(resolved.proxy.as_deref(), Some("http://127.0.0.1:7890"));
        assert_eq!(resolved.proxy_no_proxy.as_deref(), Some("internal.test"));
        assert!(resolved
            .custom_headers
            .iter()
            .any(|h| h.key.eq_ignore_ascii_case("x-opencode-session") && !h.value.is_empty()));
    }

    #[tokio::test]
    async fn shared_vlm_uses_available_keys_and_counts_each_retry_against_limits() {
        use crate::gateway::store::{GatewayProvider, GatewaySettings};
        use crate::settings::{RelayApiKey, RelayMode, RelayProfile, RelayProtocol};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(503))
            .mount(&server)
            .await;
        let id = "shared-vlm-retry-limits";
        let relay = RelayProfile {
            id: id.into(),
            relay_mode: RelayMode::PureApi,
            protocol: RelayProtocol::ChatCompletions,
            model: "vision".into(),
            base_url: server.uri(),
            api_keys: ["a", "b"]
                .map(|key| RelayApiKey {
                    id: key.into(),
                    name: key.into(),
                    api_key: format!("fixture-{key}"),
                })
                .to_vec(),
            ..Default::default()
        };
        let mut provider = GatewayProvider::new(relay, "manual");
        provider.key_concurrency = Some(1);
        provider.key_rpm = Some(2);
        let gateway = GatewaySettings {
            providers: vec![provider],
            ..Default::default()
        };
        let resolve = || resolve_vlm_config_with_sources(
            VlmConfigInput { provider_id: id, ..Default::default() },
            None,
            Some(&gateway),
        );
        let first = resolve();
        let held = key_pool::try_acquire(
            first.gateway_key.as_ref().unwrap(),
            first.gateway_limits,
            Instant::now(),
        )
        .unwrap();
        let image = "data:image/png;base64,QUJD";
        let urls = [image.to_string()];
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        assert_eq!(
            test_vlm_once(&first, image, &client).await.status,
            "client_error"
        );
        let pinned = resolve_vlm_config_with_sources(
            VlmConfigInput {
                provider_id: id,
                api_key: "fixture-a",
                ..Default::default()
            },
            None,
            Some(&gateway),
        );
        assert_eq!(pinned.gateway_key, first.gateway_key);
        assert_eq!(
            test_vlm_once(&pinned, image, &client).await.status,
            "client_error"
        );
        assert!(call_vlm_batch_with_retry(&urls, &first).await.is_err());
        assert!(server.received_requests().await.unwrap().is_empty());
        let second = resolve();
        assert_eq!(second.gateway_key.as_ref().unwrap().key_id, "b");
        assert_eq!(second.api_key, "fixture-b");
        assert!(call_vlm_batch_with_retry(&urls, &second).await.is_err());
        assert!(matches!(
            key_pool::limit_state(
                second.gateway_key.as_ref().unwrap(),
                second.gateway_limits,
                Instant::now()
            ),
            key_pool::KeyLimitState::Full { retry_in: Some(_) }
        ));
        assert_eq!(
            test_vlm_once(&second, image, &client).await.status,
            "client_error"
        );
        assert!(call_vlm_batch(&urls, &second).await.is_err());
        assert_eq!(server.received_requests().await.unwrap().len(), 2);
        drop(held);
        assert_eq!(resolve().gateway_key.unwrap().key_id, "a");
    }

    #[test]
    fn custom_vlm_base_url_does_not_inherit_saved_credentials_or_headers() {
        use crate::gateway::store::{GatewayProvider, GatewaySettings};
        use crate::settings::{RelayHeaderKeyValue, RelayProfile};

        let relay = RelayProfile {
            id: "custom-vlm-target-guard".into(),
            api_key: "saved-secret".into(),
            base_url: "https://trusted.example/v1".into(),
            custom_headers: vec![RelayHeaderKeyValue {
                key: "Authorization".into(),
                value: "Bearer saved-secret".into(),
            }],
            ..Default::default()
        };
        let mut gateway = GatewaySettings::default();
        gateway
            .providers
            .push(GatewayProvider::new(relay, "manual"));

        let resolved = resolve_vlm_config_with_sources(
            VlmConfigInput {
                provider_id: "custom-vlm-target-guard",
                base_url: "https://attacker.example/v1",
                model: "vision",
                ..Default::default()
            },
            None,
            Some(&gateway),
        );

        assert!(!resolved.is_complete());
        assert!(resolved.api_key.is_empty());
        assert!(resolved.custom_headers.is_empty());
        assert!(resolved.proxy.is_none());
    }

    #[tokio::test]
    async fn primary_and_vision_share_one_concurrency_slot_and_pay_separate_rpm() {
        use crate::gateway::store::{
            AgentBinding, GatewayPathTestScope, GatewayProvider, GatewaySettings, GatewayStore,
        };
        use crate::gateway::{pipeline, route};
        use crate::settings::{
            BackendSettings, RelayApiKey, RelayMode, RelayProfile, RelayProtocol,
        };
        use crate::tools::ToolId;

        let temp = tempfile::tempdir().unwrap();
        let _scope = GatewayPathTestScope::new(temp.path());
        for rpm in [1, 2] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "id": "c", "object": "chat.completion", "model": "fixture",
                    "choices": [{"index": 0, "message": {"role": "assistant", "content": "caption"}, "finish_reason": "stop"}]
                })))
                .mount(&server)
                .await;
            let id = format!("shared-vlm-primary-{rpm}");
            let relay = RelayProfile {
                id: id.clone(),
                name: id.clone(),
                relay_mode: RelayMode::PureApi,
                protocol: RelayProtocol::ChatCompletions,
                base_url: format!("{}/v1", server.uri()),
                upstream_base_url: format!("{}/v1", server.uri()),
                model_list: "main\nvision".into(),
                model_vlm: json!({"main":"vlm"}).to_string(),
                vlm_model: "vision".into(),
                vlm_provider_id: id.clone(),
                api_keys: vec![RelayApiKey {
                    id: "fixture".into(),
                    name: "fixture".into(),
                    api_key: "fixture-key".into(),
                }],
                ..Default::default()
            };
            let mut provider = GatewayProvider::new(relay, "manual");
            provider.key_concurrency = Some(1);
            provider.key_rpm = Some(rpm);
            let mut gateway = GatewaySettings {
                providers: vec![provider],
                auto_models: false,
                ..Default::default()
            };
            gateway.bindings.insert(
                "codex".into(),
                AgentBinding {
                    enabled: true,
                    model: "main".into(),
                    ..Default::default()
                },
            );
            let store = GatewayStore::default();
            store.save(&gateway).unwrap();
            let plan =
                route::resolve_plan(&store.load().unwrap(), &ToolId::Codex, "main", None).unwrap();
            let request = pipeline::GatewayRequest {
                responses_body: json!({"model":"main","input":[{"role":"user","content":[
                    {"type":"input_image","image_url":format!("https://image.test/{id}.png")}
                ]}]}),
                anthropic: None,
                user_agent: None,
                session_headers: Default::default(),
                live_request_id: None,
                auto_retry: false,
                is_stream: false,
                upstream_path: "/responses",
                client: None,
                queue_timeout: Duration::from_secs(1),
            };
            let result = pipeline::open(&BackendSettings::default(), &plan, request).await;
            if rpm == 1 {
                let error = result.err().expect("仅够一次识图");
                assert!(error.is::<pipeline::LocalRateLimited>(), "{error:#}");
            } else {
                result.unwrap();
            }
            let calls = server.received_requests().await.unwrap();
            assert_eq!(calls.len(), rpm as usize);
            assert_eq!(calls[0].body_json::<Value>().unwrap()["model"], "vision");
            if rpm == 2 {
                let sent = calls[1].body_json::<Value>().unwrap();
                assert_eq!(sent["model"], "main");
                assert!(sent.to_string().contains("caption"));
                assert!(!sent.to_string().contains("image.test"));
            }
            let candidate = &plan.candidates[0];
            assert!(matches!(
                key_pool::limit_state(&candidate.key, candidate.limits, Instant::now()),
                key_pool::KeyLimitState::Full { retry_in: Some(_) }
            ));
        }
    }

    #[tokio::test]
    async fn shared_vlm_never_sends_with_an_unavailable_credential() {
        use crate::gateway::key_pool::{self, FailureClass};
        use crate::gateway::store::{GatewayProvider, GatewaySettings};
        use crate::settings::{RelayHeaderKeyValue, RelayMode, RelayProfile};

        let server = MockServer::start().await;
        let id = "gw-vlm-credential-guard";
        let relay = RelayProfile {
            id: id.into(),
            relay_mode: RelayMode::PureApi,
            api_key: "fixture-key".into(),
            base_url: server.uri(),
            model: "vision".into(),
            ..Default::default()
        };
        let mut gateway = GatewaySettings::default();
        gateway
            .providers
            .push(GatewayProvider::new(relay, "manual"));
        let resolve = |gw: &GatewaySettings, api_key: &str| {
            resolve_vlm_config_with_sources(
                VlmConfigInput {
                    provider_id: id,
                    api_key,
                    ..Default::default()
                },
                None,
                Some(gw),
            )
        };
        let ready = resolve(&gateway, "");
        assert!(ready.is_complete());
        let key = ready.gateway_key.as_ref().unwrap();
        key_pool::set_key_manually_disabled(id, &key.key_id, true);
        let blocked = resolve(&gateway, "");
        assert!(blocked.api_key.is_empty());
        assert!(
            blocked
                .resolution_error
                .as_deref()
                .unwrap()
                .contains("没有可用凭据")
        );
        let image = "data:image/png;base64,QUJD";
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        // 同时覆盖解析时已经停用，以及解析后等名额、准备图片期间才停用。
        for config in [&blocked, &ready] {
            assert!(!config.is_complete());
            assert!(
                call_vlm_batch_with_retry(&[image.into()], config)
                    .await
                    .is_err()
            );
            assert_eq!(
                test_vlm_once(config, image, &client).await.status,
                "client_error"
            );
        }
        assert!(server.received_requests().await.unwrap().is_empty());
        let custom = resolve(&gateway, "explicit");
        assert!(custom.is_complete());
        assert_eq!(custom.api_key, "explicit");
        assert!(!resolve(&gateway, "fixture-key").is_complete());
        key_pool::set_key_manually_disabled(id, &key.key_id, false);
        key_pool::record_failure(
            key,
            "vision",
            &FailureClass::RateLimited {
                retry_after: Some(Duration::from_secs(60)),
            },
            Instant::now(),
        );
        assert!(!resolve(&gateway, "").is_complete());
        key_pool::reset(id);
        gateway.providers[0].enabled = false;
        assert!(!resolve(&gateway, "").is_complete());
        gateway.providers[0].enabled = true;
        gateway.providers[0].relay.api_key.clear();
        gateway.providers[0].relay.no_auth = true;
        assert!(resolve(&gateway, "").is_complete());
        gateway.providers[0].relay.no_auth = false;
        gateway.providers[0]
            .relay
            .custom_headers
            .push(RelayHeaderKeyValue {
                key: "Authorization".into(),
                value: "Bearer fixture".into(),
            });
        assert!(resolve(&gateway, "").is_complete());
    }

    #[tokio::test]
    async fn strip_image_blocks_handles_anthropic_image_and_tool_result_blocks() {
        let mock_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "content": [{ "type": "text", "text": "anthropic target image desc" }]
            })))
            .mount(&mock_server)
            .await;

        let config = VlmConfig {
            api_key: "sk-ant".to_string(),
            model: "deepseek-v4.1-flash".to_string(),
            base_url: mock_server.uri(),
            protocol: VlmProtocol::AnthropicMessages,
            image_encoding: VlmImageEncoding::Base64,
            ..Default::default()
        };

        let mut messages = vec![json!({
            "role": "user",
            "content": [
                {
                    "type": "tool_result",
                    "tool_use_id": "tu_1",
                    "content": [
                        { "type": "text", "text": "screenshot:" },
                        {
                            "type": "image",
                            "source": {
                                "type": "base64",
                                "media_type": "image/png",
                                "data": "YW50aHJvcGljLWltYWdl"
                            }
                        }
                    ]
                }
            ]
        })];

        strip_image_blocks(&mut messages, &config, "{}", "272000", "deepseek-chat", false)
            .await
            .unwrap();

        let serialized = serde_json::to_string(&messages).unwrap();
        assert!(!serialized.contains("YW50aHJvcGljLWltYWdl"));
        assert!(serialized.contains("anthropic target image desc"));
    }
}
