//! 网关的多 Key 轮换与冷却。
//!
//! 一个供应商配了多个 Key（`RelayProfile.api_keys`）时，网关把每个 Key 展开成一个候选：
//! 某个 Key 被限流（429）或额度耗尽就冷却它、换下一个；Key 失效（401）停用到 Key 本身被改掉；
//! 429、额度耗尽和连续 5xx 按实际 Key、模型和请求用途隔离（#3229、#3871）。
//! 自动审批改发同名模型时也独立计数。用户还可以按供应商给每个 Key 设 RPM / 并发上限
//! （主动限速，见文件后半部分），满了的 Key 先跳过、都满了排队，不等 429 再冷却。
//!
//! 状态只放内存：网关跑在 Codex++ 管理器进程里，重启后从头探测即可，不值得落盘。
//! 默认「会话粘性」：同一会话固定用一个 Key，出错才换，避免按请求轮换打散上游 prompt cache。

use std::collections::{BTreeMap, HashMap};
use std::hash::{Hash, Hasher};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use serde::Serialize;

use crate::gateway::store::{
    CredentialRotation, CredentialSettings, GatewayProvider, GatewayStore, KeyRotationMode, ProviderCredentials,
};
use crate::settings::RelayProfile;

/// 限流没给任何恢复时间（Retry-After / x-ratelimit-reset*）时的首个冷却时长，之后按连续次数翻倍。
///
/// 原来 30 秒起步（#2802）：只有一个 Key 时，一次 429 就让所有会话被网关本地拒绝半分钟，
/// 而 Codex 自己的重试几秒内就用完了，比直连还糟。偶发的 429 多半几秒就恢复，先短冷却、连续再翻倍。
const RATE_LIMIT_BASE_COOLDOWN: Duration = Duration::from_secs(5);
const RATE_LIMIT_MAX_COOLDOWN: Duration = Duration::from_secs(10 * 60);
/// 上游 `Retry-After` / `retry-after-ms` 对普通限流冷却的硬上限（1 小时），防止异常大值永久锁死 Key。
const RATE_LIMIT_RETRY_AFTER_MAX: Duration = Duration::from_secs(60 * 60);
/// 额度耗尽且上游没说何时恢复时的冷却时长。
pub(crate) const QUOTA_DEFAULT_COOLDOWN: Duration = Duration::from_secs(60 * 60);
/// 额度耗尽恢复时间的硬上限（31 天），防止恶意或异常超大 `resets_in_seconds` / `Retry-After` 永久锁死 Key。
const QUOTA_MAX_COOLDOWN: Duration = Duration::from_secs(31 * 24 * 60 * 60);
/// 官方登录的 401：凭据由 Codex 的登录维护、指纹不会变，不能永久停用，冷却一会儿再试。
const OFFICIAL_AUTH_COOLDOWN: Duration = Duration::from_secs(60);
/// 关闭「认证失败时自动停用 Key」（#3386）后，401/403 改为短冷却，落在 COOLING_WAIT_LIMIT 内可自动恢复。
const AUTH_FAILURE_COOLDOWN: Duration = Duration::from_secs(10);
/// 上游「并发上限」类 429（#3963）：不是额度耗尽，也不是频率限流，别的请求一结束就恢复，
/// 所以只短冷却，不按普通限流 5 秒起步指数退避。上游明确给了 `Retry-After` 就照办，但压在上限内。
/// 没有别的候选可换时，由协议代理原地等一等再发，见 `ConcurrencyLimitWait`。
const CONCURRENCY_LIMIT_COOLDOWN: Duration = Duration::from_secs(1);
const CONCURRENCY_LIMIT_RETRY_AFTER_MAX: Duration = Duration::from_secs(20);
/// 连续多少次 5xx/连接失败后熔断供应商，以及熔断时长。
const BREAKER_THRESHOLD: u32 = 3;
const BREAKER_OPEN: Duration = Duration::from_secs(60);
/// 粘性映射的上限，防止长时间运行后无界增长。
const STICKY_LIMIT: usize = 4096;

pub const PRIMARY_KEY_ID: &str = "primary";
pub const OFFICIAL_KEY_ID: &str = "official";

/// 请求用途在模型改写前确定，跟随实际候选直到 HTTP / WS 结束。鉴权、RPM 和并发仍约束物理凭据。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum RequestPurpose {
    #[default]
    General,
    AutoReview,
}

/// 一个候选 Key 的身份。换槽保留指纹，换值或删掉再添加则分配新的指纹。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct KeyRef {
    pub relay_id: String,
    pub key_id: String,
    pub fingerprint: u64,
    pub purpose: RequestPurpose,
}

/// 展开后的一个 Key 候选：`relay.api_key` 已换成这个 Key。
#[derive(Debug, Clone)]
pub struct KeyCandidate {
    pub relay: RelayProfile,
    pub key: KeyRef,
}

/// 上游失败的分类，决定是否换候选、是否冷却。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FailureClass {
    /// 429 限流：冷却这个 Key。
    RateLimited { retry_after: Option<Duration> },
    /// 额度/余额耗尽：冷却更久。
    QuotaExhausted { reset_after: Option<Duration> },
    /// Key 无效：停用到 Key 被改掉。
    AuthInvalid,
    /// 5xx、超时、连接失败：计入供应商熔断。
    ServerError,
    /// 其它 4xx（403/404 等）：换下一个候选，但不冷却。
    Failover,
    /// 请求本身的问题（400/413/422）：换谁都一样，直接返回，避免把所有 Key 都烧一遍。
    ClientError,
}

impl FailureClass {
    pub fn should_failover(&self) -> bool {
        !matches!(self, FailureClass::ClientError)
    }

    pub fn label(&self) -> &'static str {
        match self {
            FailureClass::RateLimited { .. } => "rate_limited",
            FailureClass::QuotaExhausted { .. } => "quota_exhausted",
            FailureClass::AuthInvalid => "auth_invalid",
            FailureClass::ServerError => "server_error",
            FailureClass::Failover => "failover",
            FailureClass::ClientError => "client_error",
        }
    }
}

/// 识别 Multi-Agent 加密载荷归属冲突（#3509）：上游明确要求不得切换账号或重放，
/// 网关与协议代理均应立即原样返回 409，禁止切换候选或自动重试。
pub(crate) fn is_encrypted_agent_owner_conflict(status: u16, body: &[u8]) -> bool {
    if status != 409 {
        return false;
    }
    let text = String::from_utf8_lossy(&body[..body.len().min(16 * 1024)]).to_ascii_lowercase();
    text.contains("encrypted_agent_recovery_owner_conflict")
        || text.contains("encrypted agent items have conflicting compatible owners")
}

/// 明确指向额度 / 订阅配额耗尽的错误关键词（输入须已转小写）。
const QUOTA_HINTS: &[&str] = &[
    "insufficient_quota",
    "usage_limit_reached",
    "usage_limit_exceeded",
    "subscription_sharing_usage_limit_exceeded",
    "usage limit has been reached",
    "exceeded your current quota",
    "quota exceeded",
    "quota_exceeded",
    "billing_hard_limit",
    "insufficient balance",
    "insufficient_balance",
    "credit balance is too low",
];

/// 判断已转小写的错误文本是否明确属于额度 / 订阅配额耗尽（不含普通 5xx / 网关故障）。
pub(crate) fn has_quota_hint(text_lower: &str) -> bool {
    QUOTA_HINTS.iter().any(|hint| text_lower.contains(hint))
}

/// 明确指向「同时进行的请求太多」的错误关键词（输入须已转小写）。只收各家上游的固定写法，
/// 不用单独的 `concurrency` / `concurrent`，避免把普通频率限流的说明文字也算进来。
const CONCURRENCY_HINTS: &[&str] = &[
    "concurrency_limit_exceeded",
    "concurrency limit exceeded",
    "concurrent request limit",
    "too many concurrent requests",
    "max organization concurrency",
    "并发数过高",
    "并发请求数过高",
    "超出并发限制",
];

/// 这次 429 是不是「并发上限」，而不是频率限流或额度耗尽（#3963）。
pub(crate) fn is_concurrency_limited(status: u16, body: &[u8]) -> bool {
    if status != 429 {
        return false;
    }
    let text = String::from_utf8_lossy(&body[..body.len().min(16 * 1024)]).to_ascii_lowercase();
    !has_quota_hint(&text) && CONCURRENCY_HINTS.iter().any(|hint| text.contains(hint))
}

/// 按状态码、响应头和错误体给失败分类。
pub fn classify_failure(
    status: u16,
    headers: &reqwest::header::HeaderMap,
    body: &[u8],
) -> FailureClass {
    let text = String::from_utf8_lossy(&body[..body.len().min(16 * 1024)]).to_ascii_lowercase();
    let quota_hint = has_quota_hint(&text);
    match status {
        // 余额预留取决于本次请求：尝试下一个候选，原 Key 仍可接收较小的请求。
        402 if is_balance_reservation_rejection(body) => FailureClass::Failover,
        402 => FailureClass::QuotaExhausted {
            reset_after: reset_after_from_body(&text)
                .or_else(|| retry_after(headers))
                .map(|wait| wait.min(QUOTA_MAX_COOLDOWN)),
        },
        429 if crate::gateway::opencode::is_zen_free_client_restriction(status, body) => {
            FailureClass::ClientError
        }
        429 if quota_hint => FailureClass::QuotaExhausted {
            reset_after: reset_after_from_body(&text)
                .or_else(|| retry_after(headers))
                .map(|wait| wait.min(QUOTA_MAX_COOLDOWN)),
        },
        429 if CONCURRENCY_HINTS.iter().any(|hint| text.contains(hint)) => FailureClass::RateLimited {
            retry_after: Some(
                retry_after(headers)
                    .map(|wait| wait.min(CONCURRENCY_LIMIT_RETRY_AFTER_MAX))
                    .unwrap_or(CONCURRENCY_LIMIT_COOLDOWN),
            ),
        },
        429 => FailureClass::RateLimited {
            retry_after: retry_after(headers)
                .map(|wait| wait.min(RATE_LIMIT_RETRY_AFTER_MAX))
                .or_else(|| rate_limit_reset(headers)),
        },
        401 => FailureClass::AuthInvalid,
        403 if text.contains("invalid_api_key")
            || text.contains("invalid api key")
            || text.contains("incorrect api key") =>
        {
            FailureClass::AuthInvalid
        }
        403 if quota_hint => FailureClass::QuotaExhausted {
            reset_after: reset_after_from_body(&text).map(|wait| wait.min(QUOTA_MAX_COOLDOWN)),
        },
        // 工具重名只有会拆开 namespace 的上游才拒收，换一家通常能用（#4025）。
        400 if crate::responses_namespaces::is_conflict_rejection(status, body) => {
            FailureClass::Failover
        }
        // 第三方 Responses 上游可能只拒收 compaction_trigger / compaction，普通请求仍可用。
        // 这类能力差异属于候选级失败，不能把模型组锁死在第一个 Responses 成员（#4039）。
        400 | 422 if crate::protocol_proxy::compaction_input_rejected(status, body) => {
            FailureClass::Failover
        }
        // 混合模型组保留 tool_search 时，不接受该客户端工具的 Responses 候选应让位给支持成员（#4037）。
        400 | 422 if crate::protocol_proxy::tool_search_input_rejected(status, body) => {
            FailureClass::Failover
        }
        400 | 410 | 413 | 422 => FailureClass::ClientError,
        409 if text.contains("encrypted_agent_recovery_owner_conflict")
            || text.contains("encrypted agent items have conflicting compatible owners") =>
        {
            FailureClass::ClientError
        }
        408 | 500..=599 => FailureClass::ServerError,
        _ => FailureClass::Failover,
    }
}

fn is_balance_reservation_rejection(body: &[u8]) -> bool {
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(body) else {
        return false;
    };
    let error = value.get("error").filter(|error| error.is_object()).unwrap_or(&value);
    error["code"] == "insufficient_balance"
        && error["estimatedOutputTokens"].as_u64().is_some_and(|tokens| tokens > 0)
}

/// `Retry-After`（秒数或 HTTP 日期）与 `retry-after-ms`。
pub(crate) fn retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    if let Some(ms) = headers
        .get("retry-after-ms")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<f64>().ok())
        .filter(|value| value.is_finite() && *value >= 0.0)
    {
        let max_ms = QUOTA_MAX_COOLDOWN.as_millis() as f64;
        return Some(Duration::from_millis(ms.min(max_ms) as u64));
    }
    crate::protocol_proxy::exec_retry_after_duration(headers, SystemTime::now())
        .map(|wait| wait.min(QUOTA_MAX_COOLDOWN))
}

/// OpenAI 风格的限流重置头（#2802）：`x-ratelimit-reset-requests` / `x-ratelimit-reset-tokens`
/// （`1s`、`6m0s`、`250ms` 这类写法），以及不少中转站用的 `x-ratelimit-reset`（秒数或 Unix 时间戳）。
///
/// 对应的 `x-ratelimit-remaining-*` 为 0 的那一项才是这次超限的原因，取它们里最晚的；
/// 看不出是哪一项时取最早的，宁可早点再试也不多冷却。上限与指数退避的上限一致。
fn rate_limit_reset(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    let header = |name: &str| {
        headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(str::trim)
            .filter(|value| !value.is_empty())
    };
    let mut exhausted: Vec<Duration> = Vec::new();
    let mut any: Vec<Duration> = Vec::new();
    for kind in ["requests", "tokens"] {
        let Some(reset) = header(&format!("x-ratelimit-reset-{kind}")).and_then(parse_reset_value)
        else {
            continue;
        };
        any.push(reset);
        if header(&format!("x-ratelimit-remaining-{kind}"))
            .and_then(|value| value.parse::<f64>().ok())
            .is_some_and(|remaining| remaining <= 0.0)
        {
            exhausted.push(reset);
        }
    }
    if let Some(reset) = header("x-ratelimit-reset").and_then(parse_reset_value) {
        any.push(reset);
    }
    exhausted
        .into_iter()
        .max()
        .or_else(|| any.into_iter().min())
        .map(|reset| reset.min(RATE_LIMIT_MAX_COOLDOWN))
}

/// 重置时间的几种写法：`1h2m3.5s` / `250ms` 这类时长、纯秒数，或 Unix 时间戳（秒或毫秒）。
fn parse_reset_value(value: &str) -> Option<Duration> {
    if let Ok(number) = value.parse::<f64>() {
        if !number.is_finite() || number < 0.0 {
            return None;
        }
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .ok()?
            .as_secs_f64();
        let seconds = if number >= 1e12 {
            // 毫秒时间戳。
            (number / 1000.0 - now).max(0.0)
        } else if number >= 1e9 {
            // 秒时间戳。
            (number - now).max(0.0)
        } else {
            number
        };
        return Duration::try_from_secs_f64(seconds).ok();
    }
    let mut total = 0.0_f64;
    let mut rest = value;
    let mut matched = false;
    while !rest.is_empty() {
        let digits = rest
            .find(|ch: char| !(ch.is_ascii_digit() || ch == '.'))
            .unwrap_or(rest.len());
        if digits == 0 {
            return None;
        }
        let amount = rest[..digits].parse::<f64>().ok()?;
        rest = &rest[digits..];
        let (unit, len) = if rest.starts_with("ms") {
            (0.001, 2)
        } else if rest.starts_with('h') {
            (3600.0, 1)
        } else if rest.starts_with('m') {
            (60.0, 1)
        } else if rest.starts_with('s') {
            (1.0, 1)
        } else {
            return None;
        };
        rest = &rest[len..];
        total += amount * unit;
        matched = true;
    }
    if !matched {
        return None;
    }
    Duration::try_from_secs_f64(total).ok()
}

/// 只取完整 JSON 键名冒号后紧邻的数字（兼容值带引号写法），不跨字段向后搜数字。
/// 中转常把上游错误整段塞进字符串，引号会带一层或多层反斜杠，这里一并认；
/// 同名键出现多次时取第一个有数字的。
fn field_number_digits<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    let unquote = |rest: &'a str| rest.trim_start_matches('\\').strip_prefix('"');
    text.match_indices(key).find_map(|(index, _)| {
        if !text[..index].ends_with('"') {
            return None;
        }
        let rest = unquote(&text[index + key.len()..])?.trim_start();
        let rest = rest.strip_prefix(':')?.trim_start();
        let rest = unquote(rest).unwrap_or(rest);
        let len = rest.bytes().take_while(u8::is_ascii_digit).count();
        (len > 0).then(|| &rest[..len])
    })
}

/// ChatGPT 订阅额度耗尽时错误体里带 `resets_in_seconds`（或 Unix 秒时间戳 `resets_at`）。
fn reset_after_from_body(text: &str) -> Option<Duration> {
    if let Some(secs) = field_number_digits(text, "resets_in_seconds")
        .and_then(|digits| digits.parse::<u64>().ok())
        .filter(|secs| *secs > 0)
    {
        return Some(Duration::from_secs(secs));
    }
    let digits = field_number_digits(text, "resets_at")?;
    if digits.len() < 10 {
        return None;
    }
    parse_reset_value(digits).filter(|dur| !dur.is_zero())
}

#[derive(Debug, Clone, Default)]
struct KeyHealth {
    /// 身份失效影响整个凭据，不能换个模型绕开。
    auth_cooldown_until: Option<Instant>,
    auth_failed_at: Option<Instant>,
    disabled_fingerprint: Option<u64>,
    /// 用户手动临时停用该 Key（仅内存有效，重启自动恢复，不影响持久化配置）。
    manually_disabled: bool,
    models: HashMap<(RequestPurpose, String), ModelHealth>,
    last_failure: Option<String>,
    last_failure_at_ms: Option<u64>,
}

#[derive(Debug, Clone, Default)]
struct ModelHealth {
    last_failure_at: Option<Instant>,
    rate_limit_until: Option<Instant>,
    rate_limit_source: Option<(Instant, u64)>,
    consecutive_rate_limits: u32,
    /// (判定时间, 恢复时间, 从哪个墙钟毫秒起可由额度刷新提前解除)。
    /// 上游给了重置时间就等到那时（可能是单个模型的限额，总额度看不出来）；没给才从判定时起算。
    quota: Option<(Instant, Instant, u64)>,
    consecutive_errors: u32,
    open_until: Option<Instant>,
}

impl ModelHealth {
    fn cooldown_until(&self) -> Option<Instant> {
        self.rate_limit_until.max(self.quota.map(|(_, until, _)| until))
    }
}

impl KeyHealth {
    fn matching(&self, purpose: RequestPurpose, model: &str) -> impl Iterator<Item = &ModelHealth> {
        let model = model.trim();
        self.models.get(&(purpose, model.to_owned())).into_iter().chain(
            (!model.is_empty()).then(|| self.models.get(&(purpose, String::new()))).flatten(),
        )
    }

    fn cooling_for(&self, purpose: RequestPurpose, model: &str, now: Instant) -> Option<Duration> {
        self.matching(purpose, model)
            .filter_map(ModelHealth::cooldown_until)
            .chain(self.auth_cooldown_until)
            .filter(|until| *until > now)
            .max()
            .map(|until| until - now)
    }

    fn breaker_for(&self, purpose: RequestPurpose, model: &str, now: Instant) -> Option<Duration> {
        self.matching(purpose, model)
            .filter_map(|entry| entry.open_until)
            .filter(|until| *until > now)
            .max()
            .map(|until| until - now)
    }

    fn longest_cooling(&self, now: Instant) -> Option<Duration> {
        self.models.values()
            .filter_map(ModelHealth::cooldown_until)
            .chain(self.auth_cooldown_until)
            .filter(|until| *until > now)
            .max()
            .map(|until| until - now)
    }

    fn for_failure(&mut self, purpose: RequestPurpose, model: &str, now: Instant) -> &mut ModelHealth {
        // 原样转发允许任意模型名。优先丢弃过期项，避免历史失败无限增长。
        const MAX_CHANNELS: usize = 512;
        let channel = (purpose, model.trim().to_string());
        if self.models.len() >= MAX_CHANNELS && !self.models.contains_key(&channel) {
            self.models.retain(|_, state| state.cooldown_until().max(state.open_until).is_some_and(|t| t > now));
            if self.models.len() >= MAX_CHANNELS
                && let Some(oldest) = self.models.iter()
                    .min_by_key(|(_, state)| state.cooldown_until().max(state.open_until))
                    .map(|(key, _)| key.clone())
            {
                self.models.remove(&oldest);
            }
        }
        let model = self.models.entry(channel).or_default();
        model.last_failure_at = model.last_failure_at.max(Some(now));
        model
    }
}

/// 429 冷却多久：上游明确给了 Retry-After 就照办（按硬上限封顶）；没给时按连续次数指数退避，上限 10 分钟。
fn rate_limit_backoff(retry_after: Option<Duration>, consecutive: u32) -> Duration {
    retry_after
        .map(|wait| wait.min(RATE_LIMIT_RETRY_AFTER_MAX))
        .unwrap_or_else(|| {
            let exponent = consecutive.saturating_sub(1).min(10);
            RATE_LIMIT_BASE_COOLDOWN
                .saturating_mul(1 << exponent)
                .min(RATE_LIMIT_MAX_COOLDOWN)
        })
}

/// 仅在配置存储的读写锁内同步。路由、排队和迟到的响应都只能查询，不能用旧快照改回当前身份。
struct CredentialIdentity {
    value_hash: u64,
    // 登录账号以稳定身份匹配；同一账号刷新令牌时只解除旧凭据的认证失败。
    auth_hash: Option<u64>,
    // 官方账号直接查共享身份的读数，避免旧请求写回的槽位映射指向另一位登录者。
    usage_key: Option<String>,
    fingerprint: u64,
    position: usize,
}

#[derive(Default)]
struct RegisteredKeys {
    // 单 Key 也记住其命名 id，同值多槽时才能优先保留原来的那一项。
    slots: HashMap<String, CredentialIdentity>,
    account: bool,
    enabled: bool,
    settings: BTreeMap<String, CredentialSettings>,
    limits: KeyLimits,
}

impl RegisteredKeys {
    fn sync_policy(&mut self, provider: &GatewayProvider) {
        let limits = provider.key_limits();
        if self.enabled != provider.enabled
            || self.settings != provider.credentials.settings
            || self.limits != limits
        {
            self.enabled = provider.enabled;
            self.settings.clone_from(&provider.credentials.settings);
            self.limits = limits;
            notify_limits_changed();
        }
    }

    fn runtime_id<'a>(&self, name: &'a str) -> &'a str {
        if !self.account && self.slots.len() == 1 {
            PRIMARY_KEY_ID
        } else {
            name
        }
    }

    fn slot(&self, id: &str) -> Option<&CredentialIdentity> {
        if !self.account && self.slots.len() == 1 {
            return (id == PRIMARY_KEY_ID)
                .then(|| self.slots.values().next())
                .flatten();
        }
        self.slots.get(id)
    }
}

#[derive(Default)]
struct PoolState {
    keys: HashMap<(String, String), KeyHealth>,
    registered: HashMap<String, RegisteredKeys>,
    // 已发布配置的来源和认证失败策略。只缓存路径和开关，不保留整份配置。
    origins: HashMap<String, (GatewayStore, bool)>,
    usage: HashMap<(String, String), Arc<Mutex<KeyUsage>>>,
    /// (relay_id, 会话) → key_id
    sticky: HashMap<(String, String), String>,
    round_robin: HashMap<String, usize>,
}

impl PoolState {
    fn clear_all(&mut self) {
        self.keys.clear();
        self.sticky.clear();
        self.round_robin.clear();
    }

    fn forget_key(&mut self, relay_id: &str, key_id: &str) -> Option<KeyHealth> {
        let slot = (relay_id.to_string(), key_id.to_string());
        self.sticky
            .retain(|(relay, _), pinned| !(relay == relay_id && pinned == key_id));
        self.usage.remove(&slot);
        self.keys.remove(&slot)
    }

    fn runtime_slot(&self, key: &KeyRef) -> Option<(String, String)> {
        let mut id = key.key_id.as_str();
        if let Some(current) = self.registered.get(&key.relay_id)
            && !current
                .slot(id)
                .is_some_and(|value| value.fingerprint == key.fingerprint)
        {
            if current.account {
                return None;
            }
            // 只在旧候选换过槽位时按代次寻找，已删除或替换则整次作废。
            let (name, _) = current
                .slots
                .iter()
                .find(|(_, value)| value.fingerprint == key.fingerprint)?;
            id = current.runtime_id(name);
        }
        Some((key.relay_id.clone(), id.to_owned()))
    }

    /// 已发出的请求按代次结算，即便它的账号已被晋升。排队及重试仍必须通过原槽位校验。
    fn settlement_slot(&self, key: &KeyRef) -> Option<(String, String)> {
        self.runtime_slot(key).or_else(|| {
            let current = self.registered.get(&key.relay_id)?;
            let (id, _) = current.slots.iter().find(|(_, old)| old.fingerprint == key.fingerprint)?;
            Some((key.relay_id.clone(), current.runtime_id(id).to_owned()))
        })
    }

    fn sync_origin(&mut self, id: &str, origin: Option<(&GatewayStore, bool)>) {
        let Some((store, disable)) = origin else { return };
        if !disable && self.origins.get(id).is_some_and(|(_, before)| *before) {
            for ((relay_id, _), health) in &mut self.keys {
                if relay_id == id {
                    health.disabled_fingerprint = None;
                }
            }
            notify_limits_changed();
        }
        self.origins.insert(id.to_owned(), (store.clone(), disable));
    }

    fn health_for(&self, key: &KeyRef) -> Option<&KeyHealth> {
        self.keys.get(&self.runtime_slot(key)?)
    }
}

fn state() -> &'static Mutex<PoolState> {
    static STATE: OnceLock<Mutex<PoolState>> = OnceLock::new();
    STATE.get_or_init(Mutex::default)
}

fn lock() -> std::sync::MutexGuard<'static, PoolState> {
    state()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub(super) fn registered_store(id: &str) -> Option<GatewayStore> {
    lock().origins.get(id).map(|(store, _)| store.clone())
}

fn auth_version(contents: &str) -> u64 {
    // 凭据准备时可能重新序列化 JSON，缩进变化不代表换过登录。
    serde_json::from_str::<serde_json::Value>(contents)
        .map_or_else(|_| fingerprint(contents), |auth| fingerprint(&auth.to_string()))
}

pub fn fingerprint(value: &str) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    value.trim().hash(&mut hasher);
    hasher.finish()
}

/// 单 Key 供应商的指纹。账号类供应商（ChatGPT / Copilot / SuperGrok 登录）落盘时不存 `api_key`，
/// token 在 `auth_contents` 里：一起算进去，刷新或重新登录后指纹变了，401 的停用才会解除。
fn primary_fingerprint(relay: &RelayProfile) -> u64 {
    if relay.uses_no_auth() {
        return fingerprint("");
    }
    if relay.auth_contents.trim().is_empty()
        || (!relay.api_key.trim().is_empty() && super::apply::manages_api_keys(relay))
    {
        fingerprint(&relay.api_key)
    } else {
        fingerprint(&format!("{}\n{}", relay.api_key.trim(), relay.auth_contents.trim()))
    }
}

fn api_key_identity(relay_id: &str, key_id: &str, value_hash: u64) -> u64 {
    let state = lock();
    let Some(current) = state.registered.get(relay_id).filter(|keys| !keys.account) else {
        return value_hash;
    };
    current
        .slots
        .get(key_id)
        .filter(|value| value.value_hash == value_hash)
        .map(|value| value.fingerprint)
        // 仍要展开旧配置供界面查看，但不能让已删除的重复值借用幸存者的身份。
        .unwrap_or_else(|| next_identity(value_hash))
}

/// 账号视图的凭据 id 就是账号 id；第一个账号 / 供应商本身用 `primary`。
fn account_key_id(relay: &RelayProfile, primary: &str) -> String {
    if relay.account_id.is_empty() {
        primary.to_string()
    } else {
        relay.account_id.clone()
    }
}

fn account_hash(relay: &RelayProfile) -> u64 {
    super::credentials::account_fingerprint(relay)
        .map_or_else(|| primary_fingerprint(relay), |identity| fingerprint(&identity))
}

fn account_identity(relay: &RelayProfile, scope: &str, key_id: &str, fallback: u64) -> u64 {
    // 解析官方登录引用可能读配置，须先于 Key 池锁。
    let value_hash = account_hash(relay);
    let state = lock();
    let Some(current) = state.registered.get(scope).filter(|keys| keys.account) else {
        return fallback;
    };
    current.slots.get(key_id)
        .filter(|slot| slot.value_hash == value_hash)
        .map_or_else(|| next_identity(value_hash), |slot| slot.fingerprint)
}

/// 供应商的全部 Key（还没按健康状态过滤）。
///
/// 两个及以上命名 Key 时逐个展开；否则只有 `relay.api_key` 一个。官方登录成员不走 Key。
/// 一家登录了多个账号（`relay.accounts`）时每个账号一个候选，凭据 id 是账号 id（第一个账号照旧）。
pub fn expand_keys(relay: &RelayProfile) -> Vec<KeyCandidate> {
    let scope = relay.gateway_key_scope.as_deref().unwrap_or(&relay.id);
    // 一家里登录了多个账号：每个账号一个候选，第一个账号的候选和只有一个账号时一模一样。
    if relay.account_id.is_empty() && !relay.accounts.is_empty() {
        return relay
            .credential_views()
            .iter()
            .flat_map(expand_keys)
            .collect();
    }
    if crate::official_login::member_uses_official_login_transport(relay) {
        let key_id = account_key_id(relay, OFFICIAL_KEY_ID);
        return vec![KeyCandidate {
            key: KeyRef {
                relay_id: scope.to_owned(),
                fingerprint: account_identity(relay, scope, &key_id, 0),
                key_id,
                purpose: Default::default(),
            },
            relay: relay.clone(),
        }];
    }
    // 切到免鉴权或登录账号后，配置里可能还留着之前填写的命名 Key，不能再展开成可用候选。
    if !relay.account_id.is_empty()
        || relay.uses_no_auth()
        || super::accounts::relay_account_kind(relay).is_some()
    {
        let mut candidate = relay.clone();
        candidate.api_keys.clear();
        candidate.active_api_key_id.clear();
        if relay.uses_no_auth() {
            candidate.api_key.clear();
        }
        let key_id = account_key_id(relay, PRIMARY_KEY_ID);
        return vec![KeyCandidate {
            key: KeyRef {
                relay_id: scope.to_owned(),
                fingerprint: account_identity(relay, scope, &key_id, primary_fingerprint(relay)),
                key_id,
                purpose: Default::default(),
            },
            relay: candidate,
        }];
    }
    let named = relay
        .api_keys
        .iter()
        .filter(|entry| !entry.api_key.trim().is_empty())
        .collect::<Vec<_>>();
    if named.len() < 2 {
        let mut relay = relay.clone();
        if let Some(key) = named.first() {
            relay.api_key = key.api_key.trim().to_owned();
        }
        let fingerprint =
            if !relay.api_key.trim().is_empty() && super::apply::manages_api_keys(&relay) {
                let name = named
                    .first()
                    .map_or(super::apply::DEFAULT_KEY_ID, |key| key.id.as_str());
                api_key_identity(scope, name, fingerprint(&relay.api_key))
            } else {
                account_identity(&relay, scope, PRIMARY_KEY_ID, primary_fingerprint(&relay))
            };
        return vec![KeyCandidate {
            key: KeyRef {
                relay_id: scope.to_owned(),
                key_id: PRIMARY_KEY_ID.to_string(),
                purpose: Default::default(),
                fingerprint,
            },
            relay,
        }];
    }
    // 当前选中的 Key 排第一，其余保持用户书写顺序。
    let mut ordered = named;
    if let Some(position) = ordered
        .iter()
        .position(|entry| entry.id == relay.active_api_key_id)
    {
        let active = ordered.remove(position);
        ordered.insert(0, active);
    }
    ordered
        .into_iter()
        .map(|entry| {
            let mut relay = relay.clone();
            relay.api_key = entry.api_key.trim().to_string();
            KeyCandidate {
                key: KeyRef {
                    relay_id: scope.to_owned(),
                    key_id: entry.id.clone(),
                    purpose: Default::default(),
                    fingerprint: api_key_identity(scope, &entry.id, fingerprint(&entry.api_key)),
                },
                relay,
            }
        })
        .collect()
}

/// 一个供应商可用的 Key 候选，按策略排好序。
///
/// 返回 (可用候选, 最早恢复时间)。可用为空时第二项给出最近一个 Key 何时恢复，供调用方回 429。
pub fn order_keys(
    relay: &RelayProfile,
    mode: KeyRotationMode,
    conversation: Option<&str>,
    now: Instant,
) -> (Vec<KeyCandidate>, Option<Duration>) {
    order_keys_with(relay, mode, conversation, now, true)
}

/// 同 [`order_keys`]；`advance` 为 false 时只按当前轮询进度排、不往前推（预览用）。
pub fn order_keys_with(
    relay: &RelayProfile,
    mode: KeyRotationMode,
    conversation: Option<&str>,
    now: Instant,
    advance: bool,
) -> (Vec<KeyCandidate>, Option<Duration>) {
    let order = order_keys_detailed(relay, "", mode, conversation, now, advance);
    (order.available, order.soonest)
}

/// 供应商是否正处于熔断中（只读，诊断与测试用）。
pub fn breaker_open(relay_id: &str, now: Instant) -> bool {
    lock().keys.iter().any(|((id, _), health)| {
        id == relay_id && health.models.values().any(|model| model.open_until.is_some_and(|t| t > now))
    })
}

pub(super) fn breaker_open_for(key: &KeyRef, model: &str, now: Instant) -> bool {
    lock()
        .health_for(key)
        .is_some_and(|health| health.breaker_for(key.purpose, model, now).is_some())
}

/// 暂时不可用的 Key 为什么不可用。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitReason {
    /// 这个 Key 自己在冷却（429 / 额度耗尽 / 官方登录 401）。
    Cooling,
    /// Key 本身没事，是整个供应商在熔断（连续 5xx / 连接失败）。
    Breaker,
}

/// 冷却或熔断中的一个 Key：多久后恢复、为什么。停用（401）的 Key 不在这里。
#[derive(Debug, Clone)]
pub struct WaitingKey {
    pub candidate: KeyCandidate,
    pub remaining: Duration,
    pub reason: WaitReason,
}

/// [`order_keys_detailed`] 的结果。
#[derive(Debug, Clone, Default)]
pub struct KeyOrder {
    /// 现在可用的 Key，按策略排好序。
    pub available: Vec<KeyCandidate>,
    /// 冷却 / 熔断中的 Key 里最早多久后恢复。
    pub soonest: Option<Duration>,
    /// 冷却 / 熔断中的 Key（按书写顺序），供候选全空时决定是等一等还是放行（#2802）。
    pub waiting: Vec<WaitingKey>,
}

impl KeyOrder {
    pub(super) fn is_empty(&self) -> bool {
        self.available.is_empty() && self.waiting.is_empty()
    }

    pub(super) fn retain(&mut self, mut allowed: impl FnMut(&KeyCandidate) -> bool) {
        self.available.retain(&mut allowed);
        self.waiting.retain(|item| allowed(&item.candidate));
        self.soonest = self.waiting.iter().map(|item| item.remaining).min();
    }
}

/// 同 [`order_keys_with`]，另外交回冷却 / 熔断中的 Key 及其原因。
///
/// `upstream_model` 是这次要发给这家的上游模型：只因别的模型被限流（429）而冷却的 Key 照常可用（#3229）。
/// 为空时只看整个 Key 的冷却（[`order_keys`] / [`order_keys_with`] 就是这样）。
pub fn order_keys_detailed(
    relay: &RelayProfile,
    upstream_model: &str,
    mode: KeyRotationMode,
    conversation: Option<&str>,
    now: Instant,
    advance: bool,
) -> KeyOrder {
    order_credentials(
        relay,
        upstream_model,
        &ProviderCredentials {
            rotation: Some(CredentialRotation::from_key_mode(mode)),
            ..Default::default()
        },
        mode,
        conversation,
        now,
        advance,
    )
}

/// 按这家自己的凭据设置排：停用的、不给这个模型用的、额度用到上限的账号先拿掉，
/// 再按这家的分法（依次 / 轮换 / 按权重 / 额度优先 / 用完再换）排可用的。
/// `global` 是这家没单独设分法时跟的全局 Key 策略。
#[allow(clippy::too_many_arguments)]
pub fn order_credentials(
    relay: &RelayProfile,
    upstream_model: &str,
    credentials: &ProviderCredentials,
    global: KeyRotationMode,
    conversation: Option<&str>,
    now: Instant,
    advance: bool,
) -> KeyOrder {
    order_credentials_for(
        relay, upstream_model, credentials, global, conversation, now, advance, RequestPurpose::General,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn order_credentials_for(
    relay: &RelayProfile,
    upstream_model: &str,
    credentials: &ProviderCredentials,
    global: KeyRotationMode,
    conversation: Option<&str>,
    now: Instant,
    advance: bool,
    purpose: RequestPurpose,
) -> KeyOrder {
    let mut order = matching_credentials(relay, upstream_model, credentials, now, purpose);
    order.retain(|candidate| within_usage_limit(credentials, candidate));
    sort_available(&mut order.available, relay, credentials, global, conversation, advance);
    order
}

pub(super) fn within_usage_limit(credentials: &ProviderCredentials, candidate: &KeyCandidate) -> bool {
    credentials.settings_for(&candidate.key.key_id)
        .and_then(|settings| settings.used_percent_limit)
        .is_none_or(|cap| {
            super::quota::used_percent_for_relay(&candidate.relay)
                .is_none_or(|used| used < f64::from(cap.min(100)))
        })
}

/// 只排除停用、已替换和不支持当前模型的凭据。单账号上限留到订阅策略判定之后，
/// 避免两层上限同时命中时，提前清空候选丢失「禁止回退到 API」的决定。
pub(super) fn matching_credentials(
    relay: &RelayProfile,
    upstream_model: &str,
    credentials: &ProviderCredentials,
    now: Instant,
    purpose: RequestPurpose,
) -> KeyOrder {
    let mut all = expand_keys(relay);
    credentials.sort_by_order(&mut all, |candidate| candidate.key.key_id.as_str());
    all.retain(|candidate| {
        credentials.settings_for(&candidate.key.key_id)
            .is_none_or(|settings| !settings.disabled && settings.allows_model(upstream_model))
    });
    let state = lock();
    let mut available = Vec::new();
    let mut waiting = Vec::new();
    let mut soonest: Option<Duration> = None;
    for mut candidate in all {
        candidate.key.purpose = purpose;
        let Some(slot) = state.runtime_slot(&candidate.key) else {
            continue;
        };
        if let Some(health) = state.keys.get(&slot) {
            if health.manually_disabled
                || health.disabled_fingerprint == Some(candidate.key.fingerprint)
            {
                continue;
            }
            let cooling = health.cooling_for(purpose, upstream_model, now);
            let breaker = health.breaker_for(purpose, upstream_model, now);
            if let Some(remaining) = cooling.or(breaker) {
                soonest = Some(soonest.map_or(remaining, |current| current.min(remaining)));
                waiting.push(WaitingKey {
                    candidate,
                    remaining,
                    reason: if cooling.is_some() { WaitReason::Cooling } else { WaitReason::Breaker },
                });
                continue;
            }
        }
        available.push(candidate);
    }
    KeyOrder { available, soonest, waiting }
}

pub(super) fn sort_available(
    available: &mut Vec<KeyCandidate>,
    relay: &RelayProfile,
    credentials: &ProviderCredentials,
    global: KeyRotationMode,
    conversation: Option<&str>,
    advance: bool,
) {
    if available.len() > 1 {
        let rotation = credentials.rotation_or(global);
        let mut state = lock();
        let scope = relay.gateway_key_scope.as_deref().unwrap_or(&relay.id);
        // 「用完再换」不粘：前面的凭据一恢复，对话就回到它上面。
        let sticky = conversation
            .filter(|value| !value.trim().is_empty() && rotation != CredentialRotation::Drain)
            .and_then(|conversation| {
                state
                    .sticky
                    .get(&(scope.to_owned(), conversation.to_string()))
                    .cloned()
            });
        if let Some(key_id) = sticky
            && let Some(position) = available
                .iter()
                .position(|candidate| candidate.key.key_id == key_id)
        {
            let pinned = available.remove(position);
            available.insert(0, pinned);
        } else {
            match rotation {
                CredentialRotation::InOrder | CredentialRotation::Drain => {}
                CredentialRotation::Rotate => {
                    let offset = rotation_counter(&mut state, scope, advance) % available.len();
                    available.rotate_left(offset);
                }
                CredentialRotation::Weighted => {
                    let weights = available
                        .iter()
                        .map(|candidate| {
                            credentials
                                .settings_for(&candidate.key.key_id)
                                .and_then(|settings| settings.weight)
                                .unwrap_or(1) as usize
                        })
                        .collect::<Vec<_>>();
                    let total = weights.iter().sum::<usize>();
                    if total > 0 {
                        let mut slot = rotation_counter(&mut state, scope, advance) % total;
                        let position = weights
                            .iter()
                            .position(|weight| {
                                if slot < *weight {
                                    return true;
                                }
                                slot -= weight;
                                false
                            })
                            .unwrap_or_default();
                        let picked = available.remove(position);
                        available.insert(0, picked);
                    }
                }
                CredentialRotation::Usage => {
                    // 查询官方账号的额度可能再次读取供应商配置，不能在 Key 池锁内回查。
                    drop(state);
                    // 剩余额度多的在前；查不到额度的排在查得到的后面，彼此保持原顺序。
                    let remaining = |candidate: &KeyCandidate| {
                        crate::gateway::quota::remaining_for_relay(&candidate.relay).unwrap_or(-1.0)
                    };
                    available.sort_by(|left, right| {
                        remaining(right)
                            .partial_cmp(&remaining(left))
                            .unwrap_or(std::cmp::Ordering::Equal)
                    });
                }
            }
        }
    }
}

/// 「轮换」「按权重」用的计数：`advance` 为 false 时只读不推进（预览用）。
fn rotation_counter(state: &mut PoolState, relay_id: &str, advance: bool) -> usize {
    if advance {
        let counter = state.round_robin.entry(relay_id.to_string()).or_default();
        let current = *counter;
        *counter = counter.wrapping_add(1);
        current
    } else {
        state.round_robin.get(relay_id).copied().unwrap_or_default()
    }
}

/// 用 `upstream_model` 请求这个 Key 还要冷却多久；没在冷却返回 None
/// （供应商熔断不算，见 [`WaitReason::Breaker`]）。`upstream_model` 为空时只看整个 Key 的冷却。
pub fn cooling_remaining(key: &KeyRef, upstream_model: &str, now: Instant) -> Option<Duration> {
    lock()
        .health_for(key)
        .and_then(|health| health.cooling_for(key.purpose, upstream_model, now))
}

/// 手动复测只允许恢复这次测试前已存在的普通限流。检查与清理放在同一把锁下，
/// 新的 429、额度耗尽、鉴权失败和其它模型或审批通道都不受影响（#3348）。
pub(super) fn probe_rate_limit(
    key: &KeyRef,
    model: &str,
    started: Instant,
    release: bool,
) -> bool {
    let now = Instant::now();
    let mut state = lock();
    let Some(slot) = state.runtime_slot(key) else {
        return false;
    };
    let Some(entry) = state.keys.get_mut(&slot) else {
        return false;
    };
    if key.purpose != RequestPurpose::General || model.trim().is_empty()
        || entry.manually_disabled
        || entry.disabled_fingerprint.is_some()
        || entry.cooling_for(key.purpose, "", now).is_some()
        || entry.breaker_for(key.purpose, model, now).is_some()
    {
        return false;
    }
    let Some(target) = entry.models.get_mut(&(key.purpose, model.trim().to_owned())) else {
        return false;
    };
    if !target.rate_limit_source.is_some_and(|(since, fp)| since < started && fp == key.fingerprint)
        || !target.rate_limit_until.is_some_and(|until| until > now)
        || target.quota.is_some_and(|(_, until, _)| until > now)
    {
        return false;
    }
    if release {
        target.rate_limit_until = None;
        target.rate_limit_source = None;
        target.consecutive_rate_limits = 0;
        limit_notify().notify_waiters();
    }
    true
}

/// 「请求避震」退避前后各查一次：这个 Key 用 `upstream_model` 现在还该不该再发。
///
/// 这个模型或整个 Key 正在冷却（#3229，常是别的并发请求刚打进去的）、Key 已因登录失效停用、
/// 供应商正处于熔断时返回原因；这时本地不再重试，错误交回网关按原有逻辑冷却 / 换候选 / 回 429。
pub fn retry_blocked(key: &KeyRef, upstream_model: &str, now: Instant) -> Option<&'static str> {
    DispatchPolicy::default().blocked(key, upstream_model, now)
}

/// 发送前沿用路由阶段的拓展策略和半开探测许可。排队后才触发的熔断仍然拦截。
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct DispatchPolicy {
    pub(super) cooldown_off: bool,
    pub(super) breaker_off: bool,
    pub(super) breaker_probe_at: Option<Instant>,
    // 路由队列跟随供应商的最新限速。显式指定上限的独立调用和接管限速的拓展仍用传入值。
    pub(super) use_registered_limits: bool,
}

impl DispatchPolicy {
    fn limits_in(self, state: &PoolState, key: &KeyRef, planned: KeyLimits) -> KeyLimits {
        if self.use_registered_limits && let Some(current) = state.registered.get(&key.relay_id) {
            return current.limits;
        }
        planned
    }

    pub(super) fn limits(self, key: &KeyRef, planned: KeyLimits) -> KeyLimits {
        self.limits_in(&lock(), key, planned)
    }

    pub(crate) fn blocked(self, key: &KeyRef, model: &str, now: Instant) -> Option<&'static str> {
        let state = lock();
        let Some(slot) = state.runtime_slot(key) else {
            return Some("key_removed");
        };
        self.blocked_in(&state, &slot, key, model, now)
    }

    fn blocked_in(
        self,
        state: &PoolState,
        slot: &(String, String),
        key: &KeyRef,
        model: &str,
        now: Instant,
    ) -> Option<&'static str> {
        // 排队、识图或等待重试期间，供应商开关和单 Key 的模型限制也可能被编辑。
        if let Some(current) = state.registered.get(&slot.0) {
            let settings = current.settings.get(&slot.1);
            if !current.enabled || settings.is_some_and(|s| s.disabled || !s.allows_model(model)) {
                return Some("key_disabled");
            }
            if let Some(cap) = settings.and_then(|s| s.used_percent_limit) {
                let usage_key = if current.account {
                    current.slot(&slot.1).and_then(|login| login.usage_key.as_deref())
                } else {
                    Some(slot.0.as_str())
                };
                if usage_key.is_some_and(|key| super::quota::credential_limit_reached(key, cap)) {
                    return Some("credential_quota");
                }
            }
        }
        let health = state.keys.get(slot)?;
        if health.manually_disabled || health.disabled_fingerprint == Some(key.fingerprint) {
            return Some("key_disabled");
        }
        if !self.cooldown_off && health.cooling_for(key.purpose, model, now).is_some() {
            return Some("cooling");
        }
        if !self.breaker_off
            && let Some(remaining) = health.breaker_for(key.purpose, model, now)
            && self
                .breaker_probe_at
                .is_none_or(|at| at + BREAKER_OPEN < now + remaining)
        {
            return Some("breaker_open");
        }
        None
    }
}

/// 记一次失败。返回是否应该换下一个候选。
///
/// 429、额度耗尽和熔断只影响这个用途的上游模型。空模型只覆盖同用途，认证失效影响整个 Key。
pub fn record_failure(
    key: &KeyRef,
    upstream_model: &str,
    class: &FailureClass,
    now: Instant,
) -> bool {
    record_failure_with_policy(key, upstream_model, class, true, now)
}

/// 按网关 Key 策略记一次失败：`disable_on_auth_error` 为 `false` 时，401/403 仅短冷却而不停用 Key（#3386）。
pub fn record_failure_with_policy(
    key: &KeyRef,
    upstream_model: &str,
    class: &FailureClass,
    disable_on_auth_error: bool,
    now: Instant,
) -> bool {
    record_failure_for_login(key, upstream_model, class, disable_on_auth_error, now, None)
}

pub(super) fn record_failure_for_login(
    key: &KeyRef,
    upstream_model: &str,
    class: &FailureClass,
    disable_on_auth_error: bool,
    now: Instant,
    sent_auth: Option<&str>,
) -> bool {
    let auth_failure = matches!(class, FailureClass::AuthInvalid);
    let version = sent_auth.map(auth_version);
    // 管理器和 helper 可能在不同进程。不能持有 Key 池锁读配置，配置发布会反过来获取这把锁。
    if auth_failure && let Some(store) = registered_store(&key.relay_id)
        && store.load().is_err()
    {
        return class.should_failover();
    }
    let mut state = lock();
    let Some(slot) = state.settlement_slot(key) else {
        return class.should_failover();
    };
    if auth_failure && let Some(version) = version
        && let Some(current) = state.registered.get(&slot.0).and_then(|keys| keys.slot(&slot.1))
        && current.auth_hash.is_some_and(|auth| auth != version)
    {
        return class.should_failover();
    }
    let disable_on_auth_error = state.origins.get(&slot.0)
        .map_or(disable_on_auth_error, |(_, disable)| *disable);
    // 官方账号的 401 只短暂冷却。已登记的附加账号也有独立代次，不能再只看零指纹。
    let official = key.key_id == OFFICIAL_KEY_ID || key.fingerprint == 0
        || state.registered.get(&slot.0).is_some_and(|keys| keys.account && keys.slots.contains_key(OFFICIAL_KEY_ID));
    let entry = state.keys.entry(slot).or_default();
    entry.last_failure = Some(class.label().to_string());
    entry.last_failure_at_ms = Some(now_unix_ms());
    if matches!(class, FailureClass::AuthInvalid) {
        entry.auth_failed_at = entry.auth_failed_at.max(Some(now));
    }
    match class {
        FailureClass::RateLimited { retry_after } => {
            let model = entry.for_failure(key.purpose, upstream_model, now);
            model.consecutive_rate_limits = model.consecutive_rate_limits.saturating_add(1);
            let backoff = rate_limit_backoff(*retry_after, model.consecutive_rate_limits);
            let until = now.checked_add(backoff).unwrap_or(now + RATE_LIMIT_MAX_COOLDOWN);
            model.rate_limit_until = model.rate_limit_until.max(Some(until));
            model.rate_limit_source = Some((now, key.fingerprint));
        }
        FailureClass::QuotaExhausted { reset_after } => {
            let model = entry.for_failure(key.purpose, upstream_model, now);
            let capped = reset_after.map(|wait| wait.min(QUOTA_MAX_COOLDOWN));
            let until = capped
                .and_then(|wait| now.checked_add(wait))
                .unwrap_or(now + QUOTA_DEFAULT_COOLDOWN);
            let wait_ms =
                capped.map_or(0, |wait| u64::try_from(wait.as_millis()).unwrap_or(u64::MAX));
            let clearable_ms = now_unix_ms().saturating_add(wait_ms);
            model.quota = Some(match model.quota.filter(|(_, prev, _)| *prev > now) {
                Some((_, prev, prev_clearable)) => (now, prev.max(until), prev_clearable.max(clearable_ms)),
                None => (now, until, clearable_ms),
            });
        }
        FailureClass::AuthInvalid if official => {
            entry.auth_cooldown_until = Some(now + OFFICIAL_AUTH_COOLDOWN);
        }
        FailureClass::AuthInvalid if !disable_on_auth_error => {
            entry.auth_cooldown_until = Some(now + AUTH_FAILURE_COOLDOWN);
        }
        FailureClass::AuthInvalid => {
            entry.disabled_fingerprint = Some(key.fingerprint);
        }
        FailureClass::ServerError => {
            let model = entry.for_failure(key.purpose, upstream_model, now);
            model.consecutive_errors = model.consecutive_errors.saturating_add(1);
            if model.consecutive_errors >= BREAKER_THRESHOLD {
                model.open_until = Some(now + BREAKER_OPEN);
                model.consecutive_errors = 0;
            }
        }
        FailureClass::Failover | FailureClass::ClientError => {}
    }
    limit_notify().notify_waiters();
    class.should_failover()
}

/// 记一次成功：清掉限流计数、关闭熔断，并把会话粘到这个 Key 上。
///
/// 成功只清理同用途、同模型的故障，不替其它通道续期或解除限制。
pub fn record_success(key: &KeyRef, upstream_model: &str, conversation: Option<&str>) {
    record_success_since(key, upstream_model, conversation, Instant::now());
}

/// 并发请求的旧成功不能证明故障后已恢复。只比较影响同一凭据、用途和模型的故障。
/// 返回 false 表示本轮结果过期，调用方也不应重新固定整组会话。
pub(crate) fn record_success_since(
    key: &KeyRef,
    upstream_model: &str,
    conversation: Option<&str>,
    started: Instant,
) -> bool {
    let mut state = lock();
    let Some(slot) = state.settlement_slot(key) else {
        return false;
    };
    if let Some(entry) = state.keys.get_mut(&slot) {
        if entry.manually_disabled || entry.auth_failed_at.is_some_and(|at| at >= started)
            || entry.matching(key.purpose, upstream_model)
                .any(|model| model.last_failure_at.is_some_and(|at| at >= started))
        {
            return false;
        }
        entry.auth_failed_at = None;
        let was_cooling = entry.auth_cooldown_until.take().is_some();
        let was_disabled = entry.disabled_fingerprint.take().is_some();
        let model = entry
            .models
            .remove(&(key.purpose, upstream_model.trim().to_string()));
        let general = entry.models.remove(&(key.purpose, String::new()));
        if was_cooling || was_disabled || model.is_some() || general.is_some() {
            limit_notify().notify_waiters();
        }
    }
    if key.purpose == RequestPurpose::AutoReview {
        return true;
    }
    if let Some(conversation) = conversation.filter(|value| !value.trim().is_empty()) {
        if state.sticky.len() >= STICKY_LIMIT {
            state.sticky.clear();
        }
        state
            .sticky
            .insert((slot.0, conversation.to_string()), slot.1);
    }
    true
}

/// 响应头之后上游断流（#3563）：这次已按成功把会话固定到了这个 Key，撤掉它，
/// 下一次请求按策略重新选 Key。会话已经改固定到别的 Key 时不动。
pub fn unpin_conversation(key: &KeyRef, conversation: &str) {
    let mut state = lock();
    let Some((relay_id, key_id)) = state.settlement_slot(key) else {
        return;
    };
    let slot = (relay_id, conversation.to_string());
    if state.sticky.get(&slot) == Some(&key_id) {
        state.sticky.remove(&slot);
    }
}

pub(super) fn official_health_key(relay: &RelayProfile) -> (String, String) {
    (relay.id.clone(), account_key_id(relay, OFFICIAL_KEY_ID))
}

/// 该凭据在该上游模型上是否存在正在生效的「额度耗尽」冷却（不含普通 429 限流、5xx 熔断或鉴权冷却）。
pub(super) fn has_active_quota_cooldown(
    relay_id: &str,
    key_id: &str,
    upstream_model: &str,
    purpose: RequestPurpose,
    now: Instant,
) -> bool {
    active_quota_cooldown_remaining(relay_id, key_id, upstream_model, purpose, now).is_some()
}

/// 该凭据在该上游模型上正在生效的「额度耗尽」冷却剩余时长（若有多个取最长的）；无冷却返回 None。
pub(super) fn active_quota_cooldown_remaining(
    relay_id: &str,
    key_id: &str,
    upstream_model: &str,
    purpose: RequestPurpose,
    now: Instant,
) -> Option<Duration> {
    lock()
        .keys
        .get(&(relay_id.to_string(), key_id.to_string()))
        .and_then(|health| {
            health
                .matching(purpose, upstream_model)
                .filter_map(|model| model.quota.map(|(_, until, _)| until))
                .filter(|until| *until > now)
                .max()
                .map(|until| until - now)
        })
}

/// 只解除对应账号在本次重置之前的普通模型额度冷却。
pub(super) fn clear_quota_cooldown(key: &(String, String), reset_started_at: Instant) {
    let mut state = lock();
    if let Some(entry) = state.keys.get_mut(key) {
        for ((purpose, _), health) in &mut entry.models {
            if *purpose == RequestPurpose::General
                && health.quota.is_some_and(|(since, _, _)| since <= reset_started_at)
            {
                health.quota = None;
                limit_notify().notify_waiters();
            }
        }
        if entry.last_failure.as_deref() == Some("quota_exhausted")
            && entry.models.values().all(|m| m.quota.is_none())
        {
            entry.last_failure = None;
            entry.last_failure_at_ms = None;
        }
    }
}

/// 权威额度刷新（`wham/usage`）确认官方账号可用时，解除普通通道的额度冷却：上游没给重置时间、按默认 1 小时
/// 冷却的，以及重置时间已过、但系统休眠让 `Instant` 停走而还没结束的。重置时间没到的不动。
/// 不影响普通 429 限流、5xx 熔断、鉴权冷却与自动审批通道。
pub(super) fn clear_quota_cooldown_before_ms(key: &(String, String), observed_at_ms: u64) {
    let mut state = lock();
    if let Some(entry) = state.keys.get_mut(key) {
        for ((purpose, _), health) in &mut entry.models {
            if *purpose == RequestPurpose::General
                && health
                    .quota
                    .is_some_and(|(_, _, clearable_ms)| clearable_ms <= observed_at_ms)
            {
                health.quota = None;
                limit_notify().notify_waiters();
            }
        }
        if entry.last_failure.as_deref() == Some("quota_exhausted")
            && entry.models.values().all(|m| m.quota.is_none())
        {
            entry.last_failure = None;
            entry.last_failure_at_ms = None;
        }
    }
}

/// 清掉某个供应商的全部健康状态（UI 上的「重置」）。
pub fn reset(relay_id: &str) {
    let mut state = lock();
    state.keys.retain(|(relay, _), _| relay != relay_id);
    state.sticky.retain(|(relay, _), _| relay != relay_id);
    state.round_robin.remove(relay_id);
    limit_notify().notify_waiters();
}

/// 清掉全部供应商的内存态 Key 状态（含手动临时停用、冷却、异常停用、熔断与会话粘性）。
pub fn reset_all() {
    lock().clear_all();
    limit_notify().notify_waiters();
}

/// 把界面或配置里的 Key 标识解析成 Key 池运行时的 `key_id`：
/// 多 Key 供应商直接使用原 `id`，单 Key 供应商映射到 `primary`。
pub fn resolve_runtime_key_id(relay: &RelayProfile, key_id: &str) -> Option<String> {
    let key_id = key_id.trim();
    if key_id.is_empty() {
        return None;
    }
    let candidates = expand_keys(relay);
    if candidates
        .iter()
        .any(|candidate| candidate.key.key_id == key_id)
    {
        return Some(key_id.to_string());
    }
    if candidates.len() == 1 && candidates[0].key.key_id == PRIMARY_KEY_ID {
        let keys = crate::gateway::apply::provider_keys(relay);
        if keys.len() == 1 && keys[0].id == key_id {
            return Some(PRIMARY_KEY_ID.to_string());
        }
    }
    None
}

/// 手动临时停用或重新启用单个 Key（仅保存在内存中，重启后自动恢复）。
///
/// 停用后该 Key 立即退出 Key 选择与重试，同时解除固定到它的会话粘性，让请求直接走同供应商其他可用 Key。
pub fn set_key_manually_disabled(relay_id: &str, key_id: &str, disabled: bool) {
    let mut state = lock();
    let slot = (relay_id.to_string(), key_id.to_string());
    if disabled {
        let entry = state.keys.entry(slot).or_default();
        entry.manually_disabled = true;
        state
            .sticky
            .retain(|(relay, _), pinned| !(relay == relay_id && pinned == key_id));
        limit_notify().notify_waiters();
    } else if let Some(entry) = state.keys.get_mut(&slot) {
        entry.manually_disabled = false;
        let clean = entry.auth_cooldown_until.is_none()
            && entry.disabled_fingerprint.is_none()
            && entry.models.is_empty()
            && entry.last_failure.is_none();
        if clean {
            state.keys.remove(&slot);
        }
    }
}

/// 该 Key 当前是否被用户手动临时停用。
pub fn is_key_manually_disabled(relay_id: &str, key_id: &str) -> bool {
    lock()
        .keys
        .get(&(relay_id.to_string(), key_id.to_string()))
        .is_some_and(|health| health.manually_disabled)
}

/// 命名 Key 和旧版单 Key 共用实际凭据值作为迁移依据。
fn api_slots(relay: &RelayProfile) -> Vec<(&str, u64)> {
    super::credentials::api_keys(relay)
        .into_iter()
        .map(|(id, value)| (id, fingerprint(value)))
        .collect()
}

impl RegisteredKeys {
    fn initial(slots: &[(&str, u64)]) -> Self {
        let mut unique = std::collections::HashSet::new();
        let mut current = Self::default();
        for (position, &(id, value_hash)) in slots.iter().enumerate() {
            let fingerprint = if unique.insert(value_hash) {
                value_hash
            } else {
                next_identity(value_hash)
            };
            current.slots.insert(
                id.to_owned(),
                CredentialIdentity {
                    value_hash,
                    auth_hash: None,
                    usage_key: None,
                    fingerprint,
                    position,
                },
            );
        }
        current
    }

    fn matches(&self, slots: &[(&str, u64)]) -> bool {
        !self.account
            && self.slots.len() == slots.len()
            && slots.iter().enumerate().all(|(position, &(id, hash))| {
                self.slots
                    .get(id)
                    .is_some_and(|key| key.value_hash == hash && key.position == position)
            })
    }
}

/// 新加入的凭据用独立代次，防止 A → B → A 后第一次 A 的回调污染新的 A。
fn next_identity(value_hash: u64) -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static GENERATION: AtomicU64 = AtomicU64::new(1);
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    (value_hash, GENERATION.fetch_add(1, Ordering::Relaxed)).hash(&mut hasher);
    hasher.finish().max(1)
}

impl PoolState {
    fn replace_api_keys(&mut self, relay_id: &str, slots: &[(&str, u64)]) {
        let Some(previous) = self.registered.get(relay_id) else {
            self.registered
                .insert(relay_id.to_owned(), RegisteredKeys::initial(slots));
            return;
        };
        if previous.matches(slots) {
            return;
        }
        let mut old_slots = Vec::new();
        if !previous.account {
            old_slots.extend(
                previous
                    .slots
                    .iter()
                    .map(|(id, key)| (id.as_str(), key.value_hash)),
            );
            old_slots.sort_unstable_by_key(|(id, _)| previous.slots[*id].position);
        }
        let mut moved = HashMap::new();
        let mut identities = HashMap::new();
        for (old, new) in super::credentials::match_api_keys(&old_slots, slots) {
            let target = if slots.len() == 1 {
                PRIMARY_KEY_ID
            } else {
                new
            };
            moved.insert(previous.runtime_id(old).to_owned(), target.to_owned());
            identities.insert(new, previous.slots[old].fingerprint);
        }
        let mut current = RegisteredKeys::default();
        for (position, &(id, value_hash)) in slots.iter().enumerate() {
            let fingerprint = identities
                .get(id)
                .copied()
                .unwrap_or_else(|| next_identity(value_hash));
            current.slots.insert(
                id.to_owned(),
                CredentialIdentity {
                    value_hash,
                    auth_hash: None,
                    usage_key: None,
                    fingerprint,
                    position,
                },
            );
        }

        let previous = self.registered.remove(relay_id).expect("已检查原凭据表");
        self.move_slots(relay_id, &previous, &moved);
        self.registered.insert(relay_id.to_owned(), current);
        limit_notify().notify_waiters();
    }

    // 先取完再放回，两个槽位互换时不会相互覆盖。已发请求仍持有同一份计数。
    fn move_slots(&mut self, relay_id: &str, previous: &RegisteredKeys, moved: &HashMap<String, String>) {
        let mut retained = Vec::new();
        for name in previous.slots.keys() {
            let old_id = previous.runtime_id(name);
            let old = (relay_id.to_owned(), old_id.to_owned());
            let health = self.keys.remove(&old);
            let usage = self.usage.remove(&old);
            if let Some(id) = moved.get(old_id) {
                retained.push(((relay_id.to_owned(), id.clone()), health, usage));
            }
        }
        for (slot, health, usage) in retained {
            if let Some(health) = health {
                self.keys.insert(slot.clone(), health);
            }
            if let Some(usage) = usage {
                self.usage.insert(slot, usage);
            }
        }
        self.sticky.retain(|(relay, _), id| {
            if relay != relay_id {
                return true;
            }
            if let Some(new_id) = moved.get(id.as_str()) {
                id.clone_from(new_id);
                return true;
            }
            false
        });
    }

    fn retire_provider(&mut self, relay_id: &str) {
        self.origins.remove(relay_id);
        self.registered
            .insert(relay_id.to_owned(), RegisteredKeys::default());
        self.keys.retain(|(relay, _), _| relay != relay_id);
        self.usage.retain(|(relay, _), _| relay != relay_id);
        self.sticky.retain(|(relay, _), _| relay != relay_id);
        self.round_robin.remove(relay_id);
        limit_notify().notify_waiters();
    }
}

#[cfg(test)]
pub(super) fn register_provider(provider: &GatewayProvider) {
    register_provider_in(provider, None);
}

/// 在有序的配置读取后同步凭据。直连引用的改动也可能由另一个进程写入。
pub(super) fn register_provider_in(provider: &GatewayProvider, origin: Option<(&GatewayStore, bool)>) {
    let relay = &provider.relay;
    if super::apply::manages_api_keys(relay) {
        let slots = api_slots(relay);
        // 只存了模型信息、尚未配置 Key 的 API 供应商没有登录槽位。移除已有 Key 时仍需注销旧请求。
        let mut state = lock();
        state.sync_origin(&relay.id, origin);
        if slots.is_empty() && !state.registered.contains_key(&relay.id) {
            return;
        }
        state.replace_api_keys(&relay.id, &slots);
        if let Some(current) = state.registered.get_mut(&relay.id) {
            current.sync_policy(provider);
        }
        return;
    }
    // 身份和登录版本在进入 Key 池锁前计算。官方引用可能需要读取其他配置。
    let slots = relay.credential_views().iter().map(|view| {
        let (primary, usage_key) = if crate::official_login::member_uses_official_login_transport(view) {
            (OFFICIAL_KEY_ID, super::quota::official_usage_key(view))
        } else {
            (PRIMARY_KEY_ID, Some(super::quota::local_usage_key(view)))
        };
        (account_key_id(view, primary), account_hash(view), auth_version(&view.auth_contents), usage_key)
    }).collect::<Vec<_>>();
    let mut state = lock();
    if state.registered.get(&relay.id).is_some_and(|keys| !keys.account) {
        state.retire_provider(&relay.id);
    }
    state.sync_origin(&relay.id, origin);
    if let Some(current) = state.registered.get_mut(&relay.id)
        && current.account
        && current.slots.len() == slots.len()
        && slots.iter().all(|(id, identity, auth, _)| {
            current.slots.get(id).is_some_and(|old| {
                old.value_hash == *identity && old.auth_hash == Some(*auth)
            })
        })
    {
        current.sync_policy(provider);
        return;
    }
    let previous = state.registered.remove(&relay.id).unwrap_or_default();
    let mut old_slots: Vec<_> = previous.slots.iter()
        .map(|(id, slot)| (id.as_str(), slot.value_hash)).collect();
    old_slots.sort_unstable_by_key(|(id, _)| previous.slots[*id].position);
    let new_slots: Vec<_> = slots.iter()
        .map(|(id, identity, _, _)| (id.as_str(), *identity)).collect();
    let mut moved = HashMap::new();
    let mut retained = HashMap::new();
    for (old, new) in super::credentials::match_api_keys(&old_slots, &new_slots) {
        moved.insert(old.to_owned(), new.to_owned());
        retained.insert(new.to_owned(), &previous.slots[old]);
    }
    state.move_slots(&relay.id, &previous, &moved);
    let mut current = RegisteredKeys { account: true, ..Default::default() };
    current.sync_policy(provider);
    for (position, (id, value_hash, auth_hash, usage_key)) in slots.into_iter().enumerate() {
        let generation = if let Some(old) = retained.get(&id) {
            if old.auth_hash != Some(auth_hash)
                && let Some(health) = state.keys.get_mut(&(relay.id.clone(), id.clone()))
            {
                health.disabled_fingerprint = None;
                health.auth_cooldown_until = None;
                health.auth_failed_at = None;
            }
            old.fingerprint
        } else {
            next_identity(value_hash)
        };
        current.slots.insert(id, CredentialIdentity {
            value_hash, auth_hash: Some(auth_hash), usage_key, fingerprint: generation, position,
        });
    }
    super::quota::sync_accounts(&relay.id, current.slots.iter().filter_map(|(id, slot)| {
        Some((id.as_str(), slot.usage_key.as_deref()?))
    }));
    state.registered.insert(relay.id.clone(), current);
    notify_limits_changed();
}

/// 空表注销所有旧候选，后续即使重用供应商 id 也要分配新的身份。
pub(super) fn remove_provider(relay_id: &str) {
    lock().retire_provider(relay_id);
}

/// 关闭「认证失败时自动停用 Key」时，立刻解除当前内存中已被 401/403 停用的所有 Key（#3386），
/// 保留其他仍在进行的限流冷却与熔断状态。
pub fn clear_auth_disabled() {
    let mut state = lock();
    for entry in state.keys.values_mut() {
        entry.disabled_fingerprint = None;
    }
}

/// 某个 Key 被删除或换成新值（#2782）：清掉它的冷却 / 停用记录、限速计数，以及固定到它的会话。
///
/// 会话固定指向已删的 Key 时，下次请求按策略重新选 Key；进行中的请求名额释放时找不到计数，自然无事。
pub fn forget_key(relay_id: &str, key_id: &str) {
    lock().forget_key(relay_id, key_id);
}

/// UI 展示用的健康快照，不含 Key 原文。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct KeyHealthView {
    pub relay_id: String,
    pub key_id: String,
    /// `ok` / `cooling` / `disabled`
    pub state: String,
    pub remaining_ms: Option<u64>,
    pub last_failure: Option<String>,
    pub last_failure_at_ms: Option<u64>,
    /// 是否由用户在界面手动临时停用（仅存内存，重启自动恢复）。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub manually_disabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderHealthView {
    pub relay_id: String,
    pub breaker_open: bool,
    pub remaining_ms: Option<u64>,
    pub consecutive_errors: u32,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PoolSnapshot {
    pub keys: Vec<KeyHealthView>,
    pub providers: Vec<ProviderHealthView>,
}

pub fn snapshot(now: Instant) -> PoolSnapshot {
    let state = lock();
    let mut keys = state
        .keys
        .iter()
        .map(|((relay_id, key_id), health)| {
            // 只有某个模型被限流时也显示成冷却中（界面上的「被限流」「冷却 Key」照旧），
            // 剩余时间取这个 Key 全部恢复要多久。
            let remaining = health
                .longest_cooling(now)
                .map(|remaining| remaining.as_millis() as u64);
            KeyHealthView {
                relay_id: relay_id.clone(),
                key_id: key_id.clone(),
                state: if health.manually_disabled || health.disabled_fingerprint.is_some() {
                    "disabled"
                } else if remaining.is_some() {
                    "cooling"
                } else {
                    "ok"
                }
                .to_string(),
                remaining_ms: remaining,
                last_failure: if health.manually_disabled && health.disabled_fingerprint.is_none() {
                    Some("manually_disabled".to_string())
                } else {
                    health.last_failure.clone()
                },
                last_failure_at_ms: health.last_failure_at_ms,
                manually_disabled: health.manually_disabled,
            }
        })
        .collect::<Vec<_>>();
    keys.sort_by(|left, right| {
        (left.relay_id.as_str(), left.key_id.as_str())
            .cmp(&(right.relay_id.as_str(), right.key_id.as_str()))
    });
    // 前端的供应商摘要仍只展示一行，实际调度不使用聚合值。
    let mut summaries = HashMap::<&str, ProviderHealthView>::new();
    for ((id, _), health) in &state.keys {
        for model in health.models.values() {
            if model.open_until.is_none() && model.consecutive_errors == 0 {
                continue;
            }
            let view = summaries.entry(id).or_insert_with(|| ProviderHealthView {
                relay_id: id.clone(), breaker_open: false, remaining_ms: None, consecutive_errors: 0,
            });
            if let Some(until) = model.open_until.filter(|until| *until > now) {
                view.breaker_open = true;
                view.remaining_ms = view.remaining_ms.max(Some((until - now).as_millis() as u64));
            }
            view.consecutive_errors = view.consecutive_errors.max(model.consecutive_errors);
        }
    }
    let mut providers = summaries.into_values().collect::<Vec<_>>();
    providers.sort_by(|left, right| left.relay_id.cmp(&right.relay_id));
    PoolSnapshot { keys, providers }
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// 主动限速（#1130 / #2726）
//
// 用户按供应商填「每个 Key 每分钟最多请求数」「每个 Key 同时进行的最多请求数」，网关发请求前先占名额：
// 名额满了的 Key 像冷却中一样先跳过（换同一家的下一个 Key 或下一家），但不算失败、不冷却、不熔断，
// 也不改会话固定；所有候选都满了由候选循环排队等最早空出的名额（见 `pipeline`）。
// 计数和冷却一样只放内存：按 (供应商 id, Key id) 记最近 60 秒发出的时间和进行中的请求数。
// 没填上限的 Key 完全不进这张表，行为和以前一样。
// ---------------------------------------------------------------------------

/// 所有候选都因限速满了时，最多排队等这么久；超时返回本地限速错误。
pub const LIMIT_QUEUE_TIMEOUT: Duration = Duration::from_secs(120);
/// RPM 的滑动窗口。
const RPM_WINDOW: Duration = Duration::from_secs(60);

/// 一个 Key 的主动限速上限；都为 None 表示不限。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct KeyLimits {
    /// 每分钟最多发出的请求数（滑动 60 秒）。
    pub rpm: Option<u32>,
    /// 同时进行中的最多请求数。
    pub concurrency: Option<u32>,
}

impl KeyLimits {
    pub fn is_unlimited(&self) -> bool {
        self.rpm.is_none() && self.concurrency.is_none()
    }
}

/// 某个 Key 现在能不能再发一个请求。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyLimitState {
    Free,
    /// 满了。`retry_in` 是按 RPM 窗口算出的最早空出时间；只因并发满了时为 None（要等进行中的请求结束）。
    Full {
        retry_in: Option<Duration>,
    },
}

#[derive(Debug, Default)]
struct KeyUsage {
    /// 最近 60 秒内发出请求的时间，按先后排。
    sent: std::collections::VecDeque<Instant>,
    in_flight: u32,
}

impl KeyUsage {
    fn prune(&mut self, now: Instant) {
        while self
            .sent
            .front()
            .is_some_and(|at| now.saturating_duration_since(*at) >= RPM_WINDOW)
        {
            self.sent.pop_front();
        }
    }

    fn state(&self, limits: KeyLimits, now: Instant) -> KeyLimitState {
        let rpm_full = limits
            .rpm
            .is_some_and(|rpm| self.sent.len() >= rpm as usize);
        let busy = limits
            .concurrency
            .is_some_and(|concurrency| self.in_flight >= concurrency);
        if !rpm_full && !busy {
            return KeyLimitState::Free;
        }
        // 窗口里第 (len - rpm + 1) 早的那次滑出窗口后才有名额。
        let retry_in = rpm_full
            .then(|| {
                let rpm = limits.rpm.unwrap_or_default() as usize;
                self.sent
                    .len()
                    .checked_sub(rpm.max(1))
                    .and_then(|index| self.sent.get(index))
            })
            .flatten()
            .map(|at| (*at + RPM_WINDOW).saturating_duration_since(now));
        KeyLimitState::Full { retry_in }
    }
}

fn limit_notify() -> &'static tokio::sync::Notify {
    static NOTIFY: OnceLock<tokio::sync::Notify> = OnceLock::new();
    NOTIFY.get_or_init(tokio::sync::Notify::new)
}

/// 除释放并发名额外，限额、账号状态或读数的变化也会改变排队请求能否发送。
pub(super) fn notify_limits_changed() {
    limit_notify().notify_waiters();
}

/// 有名额被释放时会被唤醒的 future。排队方要先 `enable` 再检查名额，避免漏掉检查和等待之间的释放。
pub fn limit_released() -> tokio::sync::futures::Notified<'static> {
    limit_notify().notified()
}

/// 这个 Key 按上限看现在有没有名额（不占名额）。
pub fn limit_state(key: &KeyRef, limits: KeyLimits, now: Instant) -> KeyLimitState {
    let state = lock();
    let Some(slot) = state.runtime_slot(key) else {
        return KeyLimitState::Full { retry_in: None };
    };
    let Some(usage) = state.usage.get(&slot) else {
        return KeyLimitState::Free;
    };
    let mut usage = usage.lock().unwrap_or_else(|err| err.into_inner());
    usage.prune(now);
    usage.state(limits, now)
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum AcquireError {
    Blocked,
    Full,
}

/// 在同一把锁内检查当前身份、模型健康和限额，只有名额满了才应排队。
pub(crate) fn try_acquire_for(
    key: &KeyRef,
    model: &str,
    limits: KeyLimits,
    policy: DispatchPolicy,
    now: Instant,
) -> Result<KeySlot, AcquireError> {
    let mut state = lock();
    let id = state.runtime_slot(key).ok_or(AcquireError::Blocked)?;
    if policy.blocked_in(&state, &id, key, model, now).is_some() {
        return Err(AcquireError::Blocked);
    }
    let limits = policy.limits_in(&state, key, limits);
    if limits.is_unlimited() {
        return Ok(KeySlot { held: None });
    }
    let counter = state.usage.entry(id).or_default();
    let mut usage = counter.lock().unwrap_or_else(|err| err.into_inner());
    usage.prune(now);
    if usage.state(limits, now) != KeyLimitState::Free {
        return Err(AcquireError::Full);
    }
    usage.sent.push_back(now);
    usage.in_flight = usage.in_flight.saturating_add(1);
    Ok(KeySlot {
        held: Some((counter.clone(), now)),
    })
}

/// 未指定模型的入口只检查整个凭据的健康和限额。
pub fn try_acquire(key: &KeyRef, limits: KeyLimits, now: Instant) -> Option<KeySlot> {
    try_acquire_for(key, "", limits, DispatchPolicy::default(), now).ok()
}

/// 名额直接持有所属凭据的计数。删除、换槽或复用 id 都不会误减另一份计数。
#[derive(Debug)]
#[must_use = "名额在 drop 时释放，要持有到请求真正结束"]
pub struct KeySlot {
    held: Option<(Arc<Mutex<KeyUsage>>, Instant)>,
}

impl KeySlot {
    /// 请求其实没发出去（例如发之前换 token 失败）：连 RPM 的这一次也退掉。
    pub fn cancel(mut self) {
        self.release(true);
    }

    fn release(&mut self, refund: bool) {
        if let Some((counter, at)) = self.held.take() {
            let mut usage = counter.lock().unwrap_or_else(|err| err.into_inner());
            if refund && let Some(position) = usage.sent.iter().rposition(|sent| *sent == at) {
                usage.sent.remove(position);
            }
            usage.in_flight = usage.in_flight.saturating_sub(1);
            drop(usage);
            limit_notify().notify_waiters();
        }
    }
}

impl Drop for KeySlot {
    fn drop(&mut self) {
        self.release(false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::{RelayApiKey, RelayMode};
    use reqwest::header::{HeaderMap, HeaderValue};

    // clear_auth_disabled 会清空进程里所有供应商的认证停用状态。
    static AUTH_TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn quota_reset_releases_only_the_matching_accounts_older_quota_cooldown() {
        let mut profile = relay("quota-reset-account", &[]);
        profile.account_id = "second-account".into();
        let key = KeyRef {
            relay_id: profile.id.clone(),
            key_id: profile.account_id.clone(),
            purpose: Default::default(),
            fingerprint: 0,
        };
        let primary = KeyRef { key_id: OFFICIAL_KEY_ID.into(), ..key.clone() };
        let health_key = official_health_key(&profile);
        let started = Instant::now();
        let later = started + Duration::from_secs(1);
        let quota = FailureClass::QuotaExhausted { reset_after: Some(Duration::from_secs(60)) };
        record_failure(&primary, "", &quota, started);
        record_failure(&key, "", &quota, started);
        record_failure(&key, "limited-model", &FailureClass::RateLimited { retry_after: None }, later);
        clear_quota_cooldown(&health_key, started);
        assert!(cooling_remaining(&primary, "", later).is_some());
        assert!(cooling_remaining(&key, "", later).is_none());
        assert!(cooling_remaining(&key, "limited-model", later).is_some());
        record_failure(&key, "", &quota, later);
        clear_quota_cooldown(&health_key, started);
        assert!(cooling_remaining(&key, "", later).is_some());
        record_failure(&key, "", &FailureClass::AuthInvalid, later);
        clear_quota_cooldown(&health_key, later);
        assert_eq!(cooling_remaining(&key, "", later), Some(OFFICIAL_AUTH_COOLDOWN));
        reset(&profile.id);
    }

    fn relay(id: &str, keys: &[(&str, &str)]) -> RelayProfile {
        RelayProfile {
            id: id.to_string(),
            name: id.to_string(),
            relay_mode: RelayMode::PureApi,
            base_url: "https://example.test/v1".to_string(),
            api_key: keys
                .first()
                .map(|(_, key)| key.to_string())
                .unwrap_or_default(),
            api_keys: keys
                .iter()
                .map(|(key_id, key)| RelayApiKey {
                    id: key_id.to_string(),
                    name: key_id.to_string(),
                    api_key: key.to_string(),
                })
                .collect(),
            active_api_key_id: keys
                .first()
                .map(|(id, _)| id.to_string())
                .unwrap_or_default(),
            ..RelayProfile::default()
        }
    }

    /// 用 `upstream_model` 请求这家时现在可用的 Key（不推进轮询）。
    fn available_ids(relay: &RelayProfile, upstream_model: &str, now: Instant) -> Vec<String> {
        order_keys_detailed(relay, upstream_model, KeyRotationMode::Sticky, None, now, false)
            .available
            .into_iter()
            .map(|key| key.key.key_id)
            .collect()
    }

    fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.insert(*name, HeaderValue::from_str(value).unwrap());
        }
        map
    }

    #[test]
    fn balance_reservation_rejection_fails_over_without_cooling_the_key() {
        let key = KeyRef {
            relay_id: "request-balance-reservation-test".into(),
            key_id: "fixture".into(),
            purpose: Default::default(),
            fingerprint: 1,
        };
        let now = Instant::now();
        let class = classify_failure(
            402, &HeaderMap::new(),
            br#"{"error":"Insufficient balance","code":"insufficient_balance","estimatedOutputTokens":131072}"#,
        );
        assert!(record_failure(&key, "thinking-model", &class, now));
        assert_eq!(cooling_remaining(&key, "thinking-model", now), None);
        reset(&key.relay_id);
    }

    #[test]
    fn classify_failure_table() {
        let none = HeaderMap::new();
        let cases: Vec<(u16, HeaderMap, &str, FailureClass)> = vec![
            (
                429,
                headers(&[("retry-after", "12")]),
                "{}",
                FailureClass::RateLimited {
                    retry_after: Some(Duration::from_secs(12)),
                },
            ),
            (
                429,
                none.clone(),
                r#"{"error":{"type":"FreeUsageLimitError","message":"Free models work in OpenCode"}}"#,
                FailureClass::ClientError,
            ),
            (410, none.clone(), r#"{"error":"Model retired"}"#, FailureClass::ClientError),
            (
                429,
                headers(&[("retry-after-ms", "1500")]),
                "{}",
                FailureClass::RateLimited {
                    retry_after: Some(Duration::from_millis(1500)),
                },
            ),
            (
                429,
                none.clone(),
                "{}",
                FailureClass::RateLimited { retry_after: None },
            ),
            (
                429,
                none.clone(),
                r#"{"error":{"type":"insufficient_quota"}}"#,
                FailureClass::QuotaExhausted { reset_after: None },
            ),
            (
                429,
                none.clone(),
                r#"{"error":{"type":"usage_limit_reached","resets_in_seconds":3600}}"#,
                FailureClass::QuotaExhausted {
                    reset_after: Some(Duration::from_secs(3600)),
                },
            ),
            (
                429,
                none.clone(),
                r#"{"error":{"code":"usage_limit_exceeded"}}"#,
                FailureClass::QuotaExhausted { reset_after: None },
            ),
            (
                429,
                none.clone(),
                r#"{"error":{"message":"The usage limit has been reached"}}"#,
                FailureClass::QuotaExhausted { reset_after: None },
            ),
            (
                402,
                none.clone(),
                "{}",
                FailureClass::QuotaExhausted { reset_after: None },
            ),
            (
                402,
                none.clone(),
                r#"{"error":"Insufficient balance","code":"insufficient_balance","estimatedOutputTokens":131072}"#,
                FailureClass::Failover,
            ),
            (401, none.clone(), "{}", FailureClass::AuthInvalid),
            (
                403,
                none.clone(),
                r#"{"error":{"code":"invalid_api_key"}}"#,
                FailureClass::AuthInvalid,
            ),
            (
                403,
                none.clone(),
                r#"{"error":"forbidden region"}"#,
                FailureClass::Failover,
            ),
            (404, none.clone(), "{}", FailureClass::Failover),
            (
                400,
                none.clone(),
                "context_length_exceeded",
                FailureClass::ClientError,
            ),
            (413, none.clone(), "{}", FailureClass::ClientError),
            (422, none.clone(), "{}", FailureClass::ClientError),
            (500, none.clone(), "{}", FailureClass::ServerError),
            (529, none.clone(), "{}", FailureClass::ServerError),
            (408, none.clone(), "{}", FailureClass::ServerError),
        ];
        for (status, headers, body, expected) in cases {
            assert_eq!(
                classify_failure(status, &headers, body.as_bytes()),
                expected,
                "status {status} body {body}"
            );
        }
    }

    #[test]
    fn single_key_relay_expands_to_primary() {
        let relay = relay("kp-single", &[("a", "sk-a")]);
        let keys = expand_keys(&relay);
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0].key.key_id, PRIMARY_KEY_ID);
        assert_eq!(keys[0].relay.api_key, "sk-a");
    }

    #[test]
    fn active_key_goes_first_and_each_candidate_carries_its_key() {
        let mut relay = relay("kp-order", &[("a", "sk-a"), ("b", "sk-b"), ("c", "sk-c")]);
        relay.active_api_key_id = "b".to_string();
        let keys = expand_keys(&relay);
        let ids = keys
            .iter()
            .map(|key| key.key.key_id.as_str())
            .collect::<Vec<_>>();
        assert_eq!(ids, vec!["b", "a", "c"]);
        assert_eq!(keys[1].relay.api_key, "sk-a");
    }

    #[test]
    fn rate_limited_key_cools_down_and_recovers() {
        let relay = relay("kp-cool", &[("a", "sk-a"), ("b", "sk-b")]);
        let now = Instant::now();
        let (keys, _) = order_keys(&relay, KeyRotationMode::Sticky, None, now);
        assert_eq!(keys[0].key.key_id, "a");
        assert!(record_failure(
            &keys[0].key,
            "m",
            &FailureClass::RateLimited {
                retry_after: Some(Duration::from_secs(20))
            },
            now
        ));
        assert_eq!(available_ids(&relay, "m", now), vec!["b"]);
        let later = now + Duration::from_secs(21);
        assert_eq!(available_ids(&relay, "m", later), vec!["a", "b"]);
    }

    #[test]
    fn all_keys_cooling_reports_soonest_recovery() {
        let relay = relay("kp-all", &[("a", "sk-a"), ("b", "sk-b")]);
        let now = Instant::now();
        for (key_id, seconds) in [("a", 50), ("b", 10)] {
            let key = expand_keys(&relay)
                .into_iter()
                .find(|key| key.key.key_id == key_id)
                .unwrap()
                .key;
            record_failure(
                &key,
                "m",
                &FailureClass::RateLimited {
                    retry_after: Some(Duration::from_secs(seconds)),
                },
                now,
            );
        }
        let order = order_keys_detailed(&relay, "m", KeyRotationMode::Sticky, None, now, false);
        assert!(order.available.is_empty());
        assert_eq!(order.soonest, Some(Duration::from_secs(10)));
    }

    #[test]
    fn a_success_started_before_a_failure_cannot_clear_newer_health() {
        let _guard = AUTH_TEST_LOCK.lock().unwrap_or_else(|err| err.into_inner());
        let relay = relay("kp-late-success", &[("a", "fixture")]);
        let key = expand_keys(&relay).remove(0).key;
        let started = Instant::now();
        let later = started + Duration::from_millis(1);
        let probe = later + Duration::from_millis(1);
        for (failure, reason) in [
            (FailureClass::RateLimited { retry_after: Some(Duration::from_secs(120)) }, "cooling"),
            (FailureClass::QuotaExhausted { reset_after: None }, "cooling"),
            (FailureClass::AuthInvalid, "key_disabled"),
            (FailureClass::ServerError, "breaker_open"),
        ] {
            let attempts = if failure == FailureClass::ServerError { BREAKER_THRESHOLD } else { 1 };
            for _ in 0..attempts {
                record_failure(&key, "m", &failure, later);
            }
            assert!(!record_success_since(&key, "m", Some("stale"), started));
            assert_eq!(retry_blocked(&key, "m", probe), Some(reason));
            let other_ok = record_success_since(&key, "other", None, started);
            assert_eq!(other_ok, failure != FailureClass::AuthInvalid);
            assert_eq!(retry_blocked(&key, "m", probe), Some(reason));
            assert!(record_success_since(&key, "m", None, probe));
            assert_eq!(retry_blocked(&key, "m", probe), None);
        }
    }

    #[test]
    fn auth_failure_checks_the_sent_login_version_and_the_latest_disable_policy() {
        use crate::gateway::store::GatewaySettings;

        let _guard = AUTH_TEST_LOCK.lock().unwrap_or_else(|err| err.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let store = GatewayStore::at(dir.path().join("gateway.json"));
        let id = "kp-late-auth";
        let login = |version: u32| serde_json::json!({
            "codex_plus_account": "copilot", "login": "person", "version": version,
        }).to_string();
        let mut profile = relay(id, &[]);
        profile.auth_contents = login(1);
        let mut gateway = GatewaySettings::default();
        gateway.key_policy.disable_on_auth_error = true;
        gateway.providers.push(GatewayProvider::new(profile, "login:copilot"));
        store.save(&gateway).unwrap();
        let old = expand_keys(&store.load().unwrap().providers[0].relay).remove(0);
        store.update(|gateway| {
            assert!(gateway.set_credential_auth(id, login(2)));
            Ok(())
        }).unwrap();
        let current = expand_keys(&store.load().unwrap().providers[0].relay).remove(0);
        let reject = |candidate: &KeyCandidate, plan_disable| {
            record_failure_for_login(
                &candidate.key, "m", &FailureClass::AuthInvalid, plan_disable,
                Instant::now(), Some(&candidate.relay.auth_contents),
            );
            retry_blocked(&current.key, "m", Instant::now())
        };
        assert_eq!(old.key, current.key);
        assert_eq!(reject(&old, true), None);
        assert_eq!(reject(&current, true), Some("key_disabled"));
        store.update(|gateway| {
            gateway.key_policy.disable_on_auth_error = false;
            Ok(())
        }).unwrap();
        assert_eq!(retry_blocked(&current.key, "m", Instant::now()), None);
        assert_eq!(reject(&current, true), Some("cooling"));
        let recovered = Instant::now() + AUTH_FAILURE_COOLDOWN + Duration::from_secs(1);
        assert_eq!(retry_blocked(&current.key, "m", recovered), None);
        store.update(|gateway| {
            gateway.key_policy.disable_on_auth_error = true;
            Ok(())
        }).unwrap();
        assert_eq!(reject(&current, false), Some("key_disabled"));
    }

    #[test]
    fn auth_invalid_disables_until_key_changes() {
        let _guard = AUTH_TEST_LOCK.lock().unwrap_or_else(|err| err.into_inner());
        let mut relay = relay("kp-auth", &[("a", "sk-a"), ("b", "sk-b")]);
        let now = Instant::now();
        let key_a = expand_keys(&relay)[0].key.clone();
        record_failure(&key_a, "m", &FailureClass::AuthInvalid, now);
        let (keys, _) = order_keys(&relay, KeyRotationMode::Sticky, None, now);
        assert_eq!(keys.len(), 1);
        relay.api_keys[0].api_key = "sk-a-new".to_string();
        let (keys, _) = order_keys(&relay, KeyRotationMode::Sticky, None, now);
        assert_eq!(keys.len(), 2);
    }

    /// 账号类供应商不存 `api_key`：401 后刷新或重新登录（auth_contents 变了）就恢复，成功一次也恢复。
    #[test]
    fn account_provider_recovers_after_token_changes() {
        let _guard = AUTH_TEST_LOCK.lock().unwrap_or_else(|err| err.into_inner());
        let mut relay = relay("kp-account", &[]);
        relay.api_key = String::new();
        relay.auth_contents = r#"{"access_token":"old"}"#.to_string();
        let now = Instant::now();
        let key = expand_keys(&relay)[0].key.clone();
        record_failure(&key, "m", &FailureClass::AuthInvalid, now);
        assert!(order_keys(&relay, KeyRotationMode::Sticky, None, now).0.is_empty());
        relay.auth_contents = r#"{"access_token":"new"}"#.to_string();
        assert_eq!(order_keys(&relay, KeyRotationMode::Sticky, None, now).0.len(), 1);

        relay.auth_contents = r#"{"access_token":"old"}"#.to_string();
        record_success(&key, "m", None);
        assert_eq!(order_keys(&relay, KeyRotationMode::Sticky, None, now).0.len(), 1, "成功一次就解除");
    }

    #[test]
    fn sticky_conversation_keeps_its_key() {
        let relay = relay("kp-sticky", &[("a", "sk-a"), ("b", "sk-b")]);
        let now = Instant::now();
        let key_b = expand_keys(&relay)[1].key.clone();
        record_success(&key_b, "m", Some("conv-1"));
        let (keys, _) = order_keys(&relay, KeyRotationMode::Sticky, Some("conv-1"), now);
        assert_eq!(keys[0].key.key_id, "b");
        let (keys, _) = order_keys(&relay, KeyRotationMode::Sticky, Some("conv-2"), now);
        assert_eq!(keys[0].key.key_id, "a");
    }

    #[test]
    fn a_cut_off_stream_unpins_only_its_own_key() {
        let relay = relay("kp-unpin", &[("a", "sk-a"), ("b", "sk-b")]);
        let now = Instant::now();
        let keys = expand_keys(&relay);
        let (key_a, key_b) = (keys[0].key.clone(), keys[1].key.clone());
        record_success(&key_b, "m", Some("conv-1"));
        // 会话已经固定到 b：撤 a 的固定不影响它。
        unpin_conversation(&key_a, "conv-1");
        assert_eq!(order_keys(&relay, KeyRotationMode::Sticky, Some("conv-1"), now).0[0].key.key_id, "b");
        unpin_conversation(&key_b, "conv-1");
        assert_eq!(order_keys(&relay, KeyRotationMode::Sticky, Some("conv-1"), now).0[0].key.key_id, "a");
    }

    #[test]
    fn round_robin_rotates_per_request() {
        let relay = relay("kp-rr", &[("a", "sk-a"), ("b", "sk-b")]);
        let now = Instant::now();
        let first = order_keys(&relay, KeyRotationMode::RoundRobin, None, now).0[0]
            .key
            .key_id
            .clone();
        let second = order_keys(&relay, KeyRotationMode::RoundRobin, None, now).0[0]
            .key
            .key_id
            .clone();
        assert_ne!(first, second);
    }

    #[test]
    fn preview_ordering_does_not_advance_round_robin() {
        let relay = relay("kp-rr-preview", &[("a", "sk-a"), ("b", "sk-b")]);
        let now = Instant::now();
        let first = |advance| {
            order_keys_with(&relay, KeyRotationMode::RoundRobin, None, now, advance).0[0]
                .key
                .key_id
                .clone()
        };
        let preview = first(false);
        assert_eq!(first(false), preview, "预览不推进轮询");
        assert_eq!(first(true), preview, "预览看到的就是下一个真实请求的 Key");
        assert_ne!(first(true), preview);
    }

    #[test]
    fn explicit_probe_recovery_rejects_newer_failures_changed_keys_and_quota() {
        let relay = relay("kp-probe-race", &[]);
        let key = expand_keys(&relay).remove(0).key;
        let wait = FailureClass::RateLimited { retry_after: Some(Duration::from_secs(120)) };
        let before = Instant::now() - Duration::from_secs(1);
        record_failure(&key, "m", &wait, before);
        let started = Instant::now();
        assert!(probe_rate_limit(&key, "m", started, false));
        let changed = KeyRef { fingerprint: key.fingerprint.wrapping_add(1), ..key.clone() };
        assert!(!probe_rate_limit(&changed, "m", started, true));
        record_failure(&key, "m", &wait, started);
        assert!(!probe_rate_limit(&key, "m", started, true));
        record_failure(&key, "m", &FailureClass::QuotaExhausted { reset_after: None }, Instant::now());
        assert!(!probe_rate_limit(&key, "m", Instant::now(), true));
        assert_eq!(retry_blocked(&key, "m", Instant::now()), Some("cooling"));
        reset(&relay.id);
    }

    #[test]
    fn server_failures_and_recovery_do_not_cross_key_model_or_review_channels() {
        let _guard = AUTH_TEST_LOCK.lock().unwrap_or_else(|err| err.into_inner());
        let relay = relay("kp-review-breaker", &[("a", "sk-a"), ("b", "sk-b")]);
        let now = Instant::now();
        let normal = expand_keys(&relay)[0].key.clone();
        let review = KeyRef { purpose: RequestPurpose::AutoReview, ..normal.clone() };
        for _ in 0..BREAKER_THRESHOLD {
            record_failure(&normal, "m", &FailureClass::ServerError, now);
        }
        assert_eq!(available_ids(&relay, "m", now), ["b"]);
        assert_eq!(retry_blocked(&normal, "m", now), Some("breaker_open"));
        assert_eq!(retry_blocked(&review, "m", now), None);
        assert_eq!(retry_blocked(&normal, "other", now), None);
        record_success(&review, "m", None);
        assert!(breaker_open_for(&normal, "m", now));
        record_failure(&normal, "m", &FailureClass::AuthInvalid, now);
        assert_eq!(retry_blocked(&review, "m", now), Some("key_disabled"));
        reset(&relay.id);
    }

    #[test]
    fn repeated_server_errors_open_the_breaker() {
        let relay = relay("kp-breaker", &[("a", "sk-a")]);
        let now = Instant::now();
        let key = expand_keys(&relay)[0].key.clone();
        for _ in 0..BREAKER_THRESHOLD {
            record_failure(&key, "m", &FailureClass::ServerError, now);
        }
        let order = order_keys_detailed(&relay, "m", KeyRotationMode::Sticky, None, now, false);
        assert!(order.available.is_empty());
        assert_eq!(order.soonest, Some(BREAKER_OPEN));
        assert_eq!(available_ids(&relay, "other-model", now).len(), 1);
        record_success(&key, "m", None);
        assert_eq!(available_ids(&relay, "m", now).len(), 1);
    }

    /// 429 没给 Retry-After 时看限流重置头（#2802）：超限的那一项（remaining 为 0）说了算。
    #[test]
    fn rate_limit_reset_headers_set_the_cooldown() {
        let class = |pairs: &[(&'static str, &str)]| classify_failure(429, &headers(pairs), b"{}");
        assert_eq!(
            class(&[
                ("x-ratelimit-remaining-requests", "0"),
                ("x-ratelimit-reset-requests", "1m2.5s"),
                ("x-ratelimit-remaining-tokens", "5000"),
                ("x-ratelimit-reset-tokens", "250ms"),
            ]),
            FailureClass::RateLimited {
                retry_after: Some(Duration::from_millis(62_500))
            }
        );
        assert_eq!(
            class(&[
                ("x-ratelimit-reset-requests", "6s"),
                ("x-ratelimit-reset-tokens", "250ms"),
            ]),
            FailureClass::RateLimited {
                retry_after: Some(Duration::from_millis(250))
            },
            "看不出是哪一项超限时取最早的"
        );
        assert_eq!(
            class(&[("x-ratelimit-reset", "3")]),
            FailureClass::RateLimited {
                retry_after: Some(Duration::from_secs(3))
            }
        );
        assert_eq!(
            class(&[("retry-after", "7"), ("x-ratelimit-reset-requests", "1s")]),
            FailureClass::RateLimited {
                retry_after: Some(Duration::from_secs(7))
            },
            "Retry-After 优先"
        );
        assert_eq!(
            class(&[("x-ratelimit-reset-requests", "5h")]),
            FailureClass::RateLimited {
                retry_after: Some(RATE_LIMIT_MAX_COOLDOWN)
            },
            "重置头给的时间同样封顶"
        );
        assert_eq!(
            class(&[("x-ratelimit-reset-requests", "soon")]),
            FailureClass::RateLimited { retry_after: None },
            "看不懂的写法当没给"
        );
        let epoch = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 30;
        let FailureClass::RateLimited {
            retry_after: Some(wait),
        } = class(&[("x-ratelimit-reset", &epoch.to_string())])
        else {
            panic!("Unix 时间戳也认");
        };
        assert!(
            (Duration::from_secs(28)..=Duration::from_secs(30)).contains(&wait),
            "{wait:?}"
        );
        // 额度耗尽不看这些头：它们说的是限流窗口，不是额度何时恢复。
        assert_eq!(
            classify_failure(
                429,
                &headers(&[("x-ratelimit-reset-requests", "1s")]),
                br#"{"error":{"code":"insufficient_quota"}}"#
            ),
            FailureClass::QuotaExhausted { reset_after: None }
        );
    }

    /// 无提示的 429：第一次只冷却 5 秒，连续再翻倍（#2802，原来 30 秒起步）。
    #[test]
    fn first_rate_limit_without_hint_cools_briefly() {
        let relay = relay("kp-short-cool", &[("a", "sk-a")]);
        let now = Instant::now();
        let key = expand_keys(&relay)[0].key.clone();
        let limited = FailureClass::RateLimited { retry_after: None };
        record_failure(&key, "m", &limited, now);
        assert_eq!(cooling_remaining(&key, "m", now), Some(Duration::from_secs(5)));
        record_failure(&key, "m", &limited, now);
        assert_eq!(cooling_remaining(&key, "m", now), Some(Duration::from_secs(10)));
        record_success(&key, "m", None);
        assert_eq!(cooling_remaining(&key, "m", now), None);
        record_failure(&key, "m", &limited, now);
        assert_eq!(
            cooling_remaining(&key, "m", now),
            Some(Duration::from_secs(5)),
            "成功一次后从头算"
        );
    }

    /// 熔断中的 Key 交回时标明是熔断，自己在冷却的标明是冷却（候选全空时据此决定放行还是等）。
    #[test]
    fn waiting_keys_carry_the_reason() {
        let relay = relay("kp-waiting", &[("a", "sk-a"), ("b", "sk-b")]);
        let now = Instant::now();
        let keys = expand_keys(&relay);
        record_failure(
            &keys[0].key,
            "m",
            &FailureClass::RateLimited {
                retry_after: Some(Duration::from_secs(8)),
            },
            now,
        );
        let order = order_keys_detailed(&relay, "m", KeyRotationMode::Sticky, None, now, false);
        assert_eq!(order.available.len(), 1);
        assert_eq!(order.waiting.len(), 1);
        assert_eq!(order.waiting[0].reason, WaitReason::Cooling);
        assert_eq!(order.waiting[0].remaining, Duration::from_secs(8));
        for _ in 0..BREAKER_THRESHOLD {
            record_failure(&keys[1].key, "m", &FailureClass::ServerError, now);
        }
        let order = order_keys_detailed(&relay, "m", KeyRotationMode::Sticky, None, now, false);
        assert!(order.available.is_empty());
        assert_eq!(order.soonest, Some(Duration::from_secs(8)));
        let reasons = order
            .waiting
            .iter()
            .map(|item| (item.candidate.key.key_id.as_str(), item.reason))
            .collect::<Vec<_>>();
        assert_eq!(
            reasons,
            vec![("a", WaitReason::Cooling), ("b", WaitReason::Breaker)]
        );
    }

    /// 429 只冷却被限流的那个模型（#3229）：同一个 Key 的其它模型照常可选，界面上 Key 仍显示冷却中。
    #[test]
    fn rate_limit_on_one_model_keeps_other_models_on_the_same_key() {
        let relay = relay("kp-model-cool", &[("a", "sk-a")]);
        let now = Instant::now();
        let key = expand_keys(&relay)[0].key.clone();
        let limited = FailureClass::RateLimited { retry_after: None };
        assert!(record_failure(&key, "gpt-888", &limited, now));
        record_failure(&key, "gpt-888", &limited, now);

        assert!(available_ids(&relay, "gpt-888", now).is_empty());
        let order = order_keys_detailed(&relay, "gpt-888", KeyRotationMode::Sticky, None, now, false);
        assert_eq!(order.soonest, Some(Duration::from_secs(10)));
        assert_eq!(order.waiting[0].reason, WaitReason::Cooling);
        assert_eq!(cooling_remaining(&key, "gpt-888", now), Some(Duration::from_secs(10)));

        assert_eq!(available_ids(&relay, "other-model", now), vec![PRIMARY_KEY_ID]);
        let order = order_keys_detailed(&relay, "other-model", KeyRotationMode::Sticky, None, now, false);
        assert_eq!(order.soonest, None, "别的模型不受冷却影响，也不报恢复时间");
        assert!(order.waiting.is_empty());
        assert_eq!(cooling_remaining(&key, "other-model", now), None);

        // 另一个模型自己的 429 从头退避，不接着 gpt-888 的连续次数翻倍。
        record_failure(&key, "other-model", &limited, now);
        assert_eq!(cooling_remaining(&key, "other-model", now), Some(Duration::from_secs(5)));
        // 另一个模型成功只清它自己的冷却。
        record_success(&key, "other-model", None);
        assert_eq!(cooling_remaining(&key, "other-model", now), None);
        assert_eq!(cooling_remaining(&key, "gpt-888", now), Some(Duration::from_secs(10)));

        let view = snapshot(now)
            .keys
            .into_iter()
            .find(|view| view.relay_id == "kp-model-cool")
            .expect("Key 有健康记录");
        assert_eq!(view.state, "cooling", "界面上照旧显示被限流");
        assert_eq!(view.remaining_ms, Some(10_000));
        assert_eq!(view.last_failure.as_deref(), Some("rate_limited"));

        assert_eq!(available_ids(&relay, "gpt-888", now + Duration::from_secs(10)), vec![PRIMARY_KEY_ID]);
    }

    /// #3871 同一凭据的其它模型仍可用。
    #[test]
    fn quota_exhaustion_cools_only_the_matching_model() {
        let relay = relay("kp-model-quota", &[("a", "sk-a"), ("b", "sk-b")]);
        let now = Instant::now();
        let key_a = expand_keys(&relay)[0].key.clone();
        record_failure(
            &key_a,
            "gpt-888",
            &FailureClass::QuotaExhausted {
                reset_after: Some(Duration::from_secs(600)),
            },
            now,
        );
        assert_eq!(available_ids(&relay, "gpt-888", now), vec!["b"]);
        assert_eq!(available_ids(&relay, "other-model", now), vec!["a", "b"]);
        assert_eq!(available_ids(&relay, "", now), vec!["a", "b"]);
        assert_eq!(cooling_remaining(&key_a, "other-model", now), None);
        assert_eq!(cooling_remaining(&key_a, "gpt-888", now), Some(Duration::from_secs(600)));
    }

    /// 界面上的「重置」和删 / 改 Key 同样清掉按模型记的冷却。
    #[test]
    fn reset_and_forget_clear_model_cooldowns() {
        let relay = relay("kp-model-reset", &[("a", "sk-a"), ("b", "sk-b")]);
        let now = Instant::now();
        let keys = expand_keys(&relay);
        let limited = FailureClass::RateLimited {
            retry_after: Some(Duration::from_secs(120)),
        };
        record_failure(&keys[0].key, "gpt-888", &limited, now);
        record_failure(&keys[1].key, "gpt-888", &limited, now);
        assert!(available_ids(&relay, "gpt-888", now).is_empty());

        reset("kp-model-reset");
        assert_eq!(available_ids(&relay, "gpt-888", now), vec!["a", "b"]);
        assert!(
            snapshot(now)
                .keys
                .iter()
                .all(|view| view.relay_id != "kp-model-reset"),
            "重置后界面上不再显示冷却"
        );

        record_failure(&keys[0].key, "gpt-888", &limited, now);
        forget_key("kp-model-reset", "a");
        assert_eq!(available_ids(&relay, "gpt-888", now), vec!["a", "b"]);
    }

    #[test]
    fn client_errors_do_not_failover_or_cool_down() {
        let relay = relay("kp-client", &[("a", "sk-a"), ("b", "sk-b")]);
        let now = Instant::now();
        let key = expand_keys(&relay)[0].key.clone();
        assert!(!record_failure(&key, "m", &FailureClass::ClientError, now));
        let (keys, _) = order_keys(&relay, KeyRotationMode::Sticky, None, now);
        assert_eq!(keys.len(), 2);
    }

    fn limits(rpm: Option<u32>, concurrency: Option<u32>) -> KeyLimits {
        KeyLimits { rpm, concurrency }
    }

    /// 选出第一个有名额的 Key（候选循环里跳过满了的 Key 就是这样）。
    fn first_free(relay: &RelayProfile, limits: KeyLimits, now: Instant) -> Option<String> {
        order_keys(relay, KeyRotationMode::Sticky, None, now)
            .0
            .into_iter()
            .find(|key| limit_state(&key.key, limits, now) == KeyLimitState::Free)
            .map(|key| key.key.key_id)
    }

    #[test]
    fn rpm_full_key_is_skipped_for_the_next_key() {
        let relay = relay("kp-rpm", &[("a", "sk-a"), ("b", "sk-b")]);
        let limits = limits(Some(2), None);
        let now = Instant::now();
        let key_a = expand_keys(&relay)[0].key.clone();
        for _ in 0..2 {
            drop(try_acquire(&key_a, limits, now).expect("有名额"));
        }
        assert!(
            try_acquire(&key_a, limits, now).is_none(),
            "一分钟内第 3 次超出上限"
        );
        assert_eq!(first_free(&relay, limits, now).as_deref(), Some("b"));
        assert_eq!(
            limit_state(&key_a, limits, now + Duration::from_secs(10)),
            KeyLimitState::Full {
                retry_in: Some(Duration::from_secs(50))
            },
            "最早那次滑出 60 秒窗口才有名额"
        );
        // 滑动窗口：60 秒后又有名额。
        let later = now + RPM_WINDOW;
        assert_eq!(limit_state(&key_a, limits, later), KeyLimitState::Free);
        assert_eq!(first_free(&relay, limits, later).as_deref(), Some("a"));
    }

    #[test]
    fn concurrency_full_key_recovers_when_the_slot_is_released() {
        let relay = relay("kp-conc", &[("a", "sk-a"), ("b", "sk-b")]);
        let limits = limits(None, Some(1));
        let now = Instant::now();
        let key_a = expand_keys(&relay)[0].key.clone();
        let slot = try_acquire(&key_a, limits, now).unwrap();
        assert_eq!(
            limit_state(&key_a, limits, now),
            KeyLimitState::Full { retry_in: None },
            "只因并发满了：要等进行中的请求结束"
        );
        assert!(try_acquire(&key_a, limits, now).is_none());
        assert_eq!(first_free(&relay, limits, now).as_deref(), Some("b"));
        drop(slot);
        assert_eq!(limit_state(&key_a, limits, now), KeyLimitState::Free);
        assert_eq!(first_free(&relay, limits, now).as_deref(), Some("a"));
    }

    #[test]
    fn cancelled_slot_refunds_the_rpm_count() {
        let relay = relay("kp-cancel", &[("a", "sk-a")]);
        let limits = limits(Some(1), Some(1));
        let now = Instant::now();
        let key = expand_keys(&relay)[0].key.clone();
        try_acquire(&key, limits, now).unwrap().cancel();
        assert_eq!(limit_state(&key, limits, now), KeyLimitState::Free);
        let slot = try_acquire(&key, limits, now).unwrap();
        drop(slot);
        assert!(
            matches!(
                limit_state(&key, limits, now),
                KeyLimitState::Full { retry_in: Some(_) }
            ),
            "真正发出去的那次留在 RPM 窗口里"
        );
    }

    #[test]
    fn unlimited_keys_are_never_tracked() {
        let relay = relay("kp-unlimited", &[("a", "sk-a")]);
        let key = expand_keys(&relay)[0].key.clone();
        let now = Instant::now();
        let slots: Vec<KeySlot> = (0..100)
            .map(|_| try_acquire(&key, KeyLimits::default(), now).unwrap())
            .collect();
        assert_eq!(
            limit_state(&key, KeyLimits::default(), now),
            KeyLimitState::Free
        );
        assert!(
            !lock()
                .usage
                .contains_key(&(key.relay_id.clone(), key.key_id.clone())),
            "没设上限的 Key 不进计数表"
        );
        drop(slots);
    }

    #[test]
    fn saturated_keys_do_not_cool_down_or_trip_the_breaker() {
        let relay = relay("kp-limit-health", &[("a", "sk-a")]);
        let limits = limits(Some(1), Some(1));
        let now = Instant::now();
        let key = expand_keys(&relay)[0].key.clone();
        let _slot = try_acquire(&key, limits, now).unwrap();
        for _ in 0..5 {
            assert!(try_acquire(&key, limits, now).is_none());
        }
        let (keys, soonest) = order_keys(&relay, KeyRotationMode::Sticky, None, now);
        assert_eq!(keys.len(), 1, "限速满了不算冷却，Key 仍在候选里");
        assert_eq!(soonest, None);
        let snapshot = snapshot(now);
        assert!(
            snapshot
                .keys
                .iter()
                .all(|view| view.relay_id != "kp-limit-health")
        );
        assert!(
            snapshot
                .providers
                .iter()
                .all(|view| view.relay_id != "kp-limit-health")
        );
    }

    #[test]
    fn disable_on_auth_error_false_cools_instead_of_disabling_and_clear_unblocks() {
        let _guard = AUTH_TEST_LOCK.lock().unwrap_or_else(|err| err.into_inner());
        let relay = relay("kp-auth-policy-3386", &[("a", "sk-a")]);
        let key = expand_keys(&relay)[0].key.clone();
        let now = Instant::now();
        record_failure_with_policy(&key, "gpt-5", &FailureClass::AuthInvalid, false, now);
        let (available, soonest) = order_keys(&relay, KeyRotationMode::Sticky, None, now);
        assert!(available.is_empty());
        assert!(
            soonest.is_some_and(|wait| wait <= AUTH_FAILURE_COOLDOWN),
            "关闭自动停用后应进入短冷却而不是永久停用"
        );
        let (recovered, _) = order_keys(
            &relay,
            KeyRotationMode::Sticky,
            None,
            now + AUTH_FAILURE_COOLDOWN + Duration::from_secs(1),
        );
        assert_eq!(recovered.len(), 1);

        // 开启自动停用后 401 会停用，调 clear_auth_disabled 立即解除。
        reset("kp-auth-policy-3386");
        record_failure_with_policy(&key, "gpt-5", &FailureClass::AuthInvalid, true, now);
        let (disabled, soonest) = order_keys(&relay, KeyRotationMode::Sticky, None, now);
        assert!(disabled.is_empty());
        assert_eq!(soonest, None);
        clear_auth_disabled();
        let (after_clear, _) = order_keys(&relay, KeyRotationMode::Sticky, None, now);
        assert_eq!(after_clear.len(), 1);
        reset("kp-auth-policy-3386");
    }

    #[test]
    fn encrypted_agent_owner_conflict_409_does_not_failover() {
        let headers = reqwest::header::HeaderMap::new();
        let by_code = br#"{"error":{"code":"encrypted_agent_recovery_owner_conflict","message":"conflict"}}"#;
        let by_message = br#"The encrypted agent items have conflicting compatible owners."#;
        assert!(is_encrypted_agent_owner_conflict(409, by_code));
        assert!(is_encrypted_agent_owner_conflict(409, by_message));
        assert_eq!(classify_failure(409, &headers, by_code), FailureClass::ClientError);
        assert!(!classify_failure(409, &headers, by_code).should_failover());
        assert_eq!(classify_failure(409, &headers, by_message), FailureClass::ClientError);

        // 普通 409 冲突不误拦，仍允许切换。
        let generic_409 = br#"{"error":{"message":"resource busy"}}"#;
        assert!(!is_encrypted_agent_owner_conflict(409, generic_409));
        assert_eq!(classify_failure(409, &headers, generic_409), FailureClass::Failover);
    }

    #[test]
    fn compaction_capability_rejection_fails_over_between_model_group_members() {
        let headers = reqwest::header::HeaderMap::new();
        let body = br#"{"error":{"type":"invalid_request_error","message":"Model \"deepseek/deepseek-v4.1-flash-1214\" is not available on OpenAI; input items of type \"compaction\" and \"compaction_trigger\" are only supported for OpenAI-routed models"}}"#;
        let class = classify_failure(400, &headers, body);
        assert_eq!(class, FailureClass::Failover);
        assert!(class.should_failover());
    }

    #[test]
    fn tool_search_capability_rejection_fails_over_between_model_group_members() {
        let headers = reqwest::header::HeaderMap::new();
        let body = br#"{"error":{"type":"invalid_request_error","message":"tools[3].type tool_search is not supported by this Responses model"}}"#;
        let class = classify_failure(400, &headers, body);
        assert_eq!(class, FailureClass::Failover);
        assert!(class.should_failover());
    }

    /// 上游 429 的重置头若给出超出 Duration 上限的数值（如单位时长或超大伪时间戳），
    /// 应按无法解析处理返回 None，而不是让 Duration::from_secs_f64 直接 panic。
    #[test]
    fn rate_limit_reset_extreme_values_do_not_panic() {
        for value in [
            "100000000000000000000s",
            "100000000000000000000000",
            "99999999999999999999h30m",
        ] {
            let class = classify_failure(
                429,
                &headers(&[("x-ratelimit-reset-requests", value)]),
                b"{}",
            );
            assert_eq!(
                class,
                FailureClass::RateLimited { retry_after: None },
                "超大重置头值应按未提供处理: {value}"
            );
        }
    }

    /// 并发上限类 429（#3963）：短冷却，不按普通限流的 5 秒起步指数退避；
    /// 上游给了 Retry-After 就照办，但压在并发冷却上限内。额度耗尽类 429 不受影响。
    #[test]
    fn concurrency_limit_exceeded_gets_short_cooldown() {
        let body = br#"{"error":{"message":"You exceeded your concurrent request limit for this model","type":"rate_limit_error","code":"concurrency_limit_exceeded"}}"#;
        assert_eq!(
            classify_failure(429, &headers(&[]), body),
            FailureClass::RateLimited { retry_after: Some(Duration::from_secs(1)) }
        );
        assert_eq!(
            classify_failure(429, &headers(&[("retry-after", "60")]), body),
            FailureClass::RateLimited { retry_after: Some(Duration::from_secs(20)) }
        );
        assert_eq!(
            classify_failure(429, &headers(&[("retry-after-ms", "500")]), body),
            FailureClass::RateLimited { retry_after: Some(Duration::from_millis(500)) }
        );
        let quota = br#"{"error":{"type":"usage_limit_reached","resets_in_seconds":3600}}"#;
        assert_eq!(
            classify_failure(429, &headers(&[]), quota),
            FailureClass::QuotaExhausted { reset_after: Some(Duration::from_secs(3600)) }
        );
        assert!(is_concurrency_limited(429, body));
        assert!(!is_concurrency_limited(503, body));
        assert!(!is_concurrency_limited(429, quota));
        assert!(!is_concurrency_limited(429, br#"{"error":{"message":"Rate limit reached for requests"}}"#));
        assert!(is_concurrency_limited(429, "{\"error\":{\"code\":\"1302\",\"message\":\"您当前使用该API的并发数过高\"}}".as_bytes()));
    }

    /// 额度耗尽正文里的 resets_at 时间戳溢出 Duration 时，不应 panic，应回退到 Retry-After。
    #[test]
    fn quota_reset_after_overflow_falls_back_to_retry_after() {
        let body =
            br#"{"error":{"type":"usage_limit_reached","resets_at":100000000000000000000000}}"#;
        assert_eq!(
            classify_failure(429, &headers(&[("retry-after", "60")]), body),
            FailureClass::QuotaExhausted {
                reset_after: Some(Duration::from_secs(60))
            }
        );
    }

    /// resets_in_seconds 为 null 或非数字时，不能把后续其它 JSON 字段里的数字当成重置秒数。
    #[test]
    fn quota_reset_in_seconds_does_not_scan_into_next_field() {
        let body = br#"{"error":{"type":"usage_limit_reached","resets_in_seconds":null,"max_wait_seconds":7200}}"#;
        assert_eq!(
            classify_failure(429, &headers(&[("retry-after", "30")]), body),
            FailureClass::QuotaExhausted {
                reset_after: Some(Duration::from_secs(30))
            },
            "null 的 resets_in_seconds 不应吞掉后面的 7200"
        );
        // 中转把上游错误转义后塞进 message 字符串，仍要读出来（一层、两层转义，值带不带引号都行）。
        for nested in [
            r#"{"error":{"message":"{\"error\":{\"type\":\"usage_limit_reached\",\"resets_in_seconds\":3600}}"}}"#,
            r#"{"error":{"message":"{\\\"type\\\":\\\"usage_limit_reached\\\",\\\"resets_in_seconds\\\": \\\"3600\\\"}"}}"#,
            r#"{"error":{"type":"usage_limit_reached","resets_in_seconds":null},"upstream":{"resets_in_seconds":3600}}"#,
        ] {
            assert_eq!(
                classify_failure(429, &headers(&[]), nested.as_bytes()),
                FailureClass::QuotaExhausted { reset_after: Some(Duration::from_secs(3600)) },
                "{nested}"
            );
        }
        // 引号包裹的数字秒数仍兼容解析。
        let quoted = br#"{"error":{"type":"usage_limit_reached","resets_in_seconds": "45"}}"#;
        assert_eq!(
            classify_failure(429, &headers(&[]), quoted),
            FailureClass::QuotaExhausted {
                reset_after: Some(Duration::from_secs(45))
            }
        );
    }

    #[test]
    fn excessive_retry_after_and_quota_reset_are_capped() {
        assert_eq!(
            classify_failure(429, &headers(&[("retry-after", "999999999")]), b"{}"),
            FailureClass::RateLimited {
                retry_after: Some(RATE_LIMIT_RETRY_AFTER_MAX)
            }
        );
        assert_eq!(
            classify_failure(429, &headers(&[("retry-after-ms", "1e30")]), b"{}"),
            FailureClass::RateLimited {
                retry_after: Some(RATE_LIMIT_RETRY_AFTER_MAX)
            }
        );
        let huge_quota = br#"{"error":{"type":"usage_limit_reached","resets_in_seconds":9999999999}}"#;
        assert_eq!(
            classify_failure(429, &headers(&[]), huge_quota),
            FailureClass::QuotaExhausted {
                reset_after: Some(QUOTA_MAX_COOLDOWN)
            }
        );

        let relay = relay("kp-cap-direct", &[("a", "sk-a")]);
        let key = expand_keys(&relay)[0].key.clone();
        let now = Instant::now();
        record_failure(
            &key,
            "m",
            &FailureClass::RateLimited {
                retry_after: Some(Duration::from_secs(365 * 24 * 3600)),
            },
            now,
        );
        assert_eq!(
            cooling_remaining(&key, "m", now),
            Some(RATE_LIMIT_RETRY_AFTER_MAX)
        );
        record_failure(
            &key,
            "m2",
            &FailureClass::QuotaExhausted {
                reset_after: Some(Duration::from_secs(365 * 24 * 3600)),
            },
            now,
        );
        assert_eq!(cooling_remaining(&key, "m2", now), Some(QUOTA_MAX_COOLDOWN));
        reset(&relay.id);
    }

    #[test]
    fn manually_disabled_key_skips_selection_and_restores_cleanly() {
        let relay = relay("kp-manual-disable", &[("k1", "sk-1"), ("k2", "sk-2")]);
        let candidates = expand_keys(&relay);
        let now = Instant::now();

        // 先把会话粘在 k1 上。
        record_success(&candidates[0].key, "m", Some("conv-manual"));
        let before = order_keys_detailed(&relay, "m", KeyRotationMode::Sticky, Some("conv-manual"), now, true);
        assert_eq!(before.available.len(), 2);
        assert_eq!(before.available[0].key.key_id, "k1");

        // 临时停用 k1：立即跳过 k1 且不进入 waiting，请求直接交由 k2；避震重试也拦截 k1。
        set_key_manually_disabled(&relay.id, "k1", true);
        assert!(is_key_manually_disabled(&relay.id, "k1"));
        assert!(try_acquire(&candidates[0].key, KeyLimits::default(), now).is_none());
        assert_eq!(retry_blocked(&candidates[0].key, "m", now), Some("key_disabled"));

        let after_disable = order_keys_detailed(&relay, "m", KeyRotationMode::Sticky, Some("conv-manual"), now, true);
        assert_eq!(after_disable.available.len(), 1);
        assert_eq!(after_disable.available[0].key.key_id, "k2");
        assert!(after_disable.waiting.is_empty());

        let snap = snapshot(now);
        let view = snap
            .keys
            .iter()
            .find(|item| item.relay_id == relay.id && item.key_id == "k1")
            .expect("snapshot should include manually disabled key");
        assert_eq!(view.state, "disabled");
        assert!(view.manually_disabled);
        assert_eq!(view.last_failure.as_deref(), Some("manually_disabled"));

        // 关闭「认证失败自动停用」与在途旧请求成功均不能误解手动临时停用。
        {
            let _guard = AUTH_TEST_LOCK.lock().unwrap_or_else(|err| err.into_inner());
            clear_auth_disabled();
        }
        record_success(&candidates[0].key, "m", Some("conv-manual"));
        assert!(
            !lock()
                .sticky
                .contains_key(&(relay.id.clone(), "conv-manual".into()))
        );
        assert!(is_key_manually_disabled(&relay.id, "k1"));

        // 重新启用 k1：立刻恢复参与选择并清理健康快照里的临时停用记录。
        set_key_manually_disabled(&relay.id, "k1", false);
        assert!(!is_key_manually_disabled(&relay.id, "k1"));
        assert_eq!(retry_blocked(&candidates[0].key, "m", now), None);
        let restored = order_keys_detailed(&relay, "m", KeyRotationMode::Sticky, None, now, true);
        assert_eq!(restored.available.len(), 2);
        assert_eq!(restored.available[0].key.key_id, "k1");
        assert!(
            !snapshot(now)
                .keys
                .iter()
                .any(|item| item.relay_id == relay.id && item.key_id == "k1")
        );

        // 重置整家能清理手动临时停用。
        set_key_manually_disabled(&relay.id, "k2", true);
        reset(&relay.id);
        assert!(!is_key_manually_disabled(&relay.id, "k2"));

        // 隔离状态验证 reset_all 底层 clear_all 逻辑，避免并发单测互相清掉全局池状态。
        let mut isolated = PoolState::default();
        isolated
            .keys
            .entry((relay.id.clone(), "k1".to_string()))
            .or_default()
            .manually_disabled = true;
        isolated
            .sticky
            .insert((relay.id.clone(), "conv-isolated".to_string()), "k1".to_string());
        isolated.round_robin.insert(relay.id.clone(), 1);
        isolated.clear_all();
        assert!(isolated.keys.is_empty());
        assert!(isolated.sticky.is_empty());
        assert!(isolated.round_robin.is_empty());
    }

    #[test]
    fn resolve_runtime_key_id_handles_single_and_multi_key_relays() {
        let single = relay("kp-resolve-single", &[("default", "sk-only")]);
        assert_eq!(
            resolve_runtime_key_id(&single, "default").as_deref(),
            Some(PRIMARY_KEY_ID)
        );
        assert_eq!(
            resolve_runtime_key_id(&single, PRIMARY_KEY_ID).as_deref(),
            Some(PRIMARY_KEY_ID)
        );
        assert_eq!(resolve_runtime_key_id(&single, "missing"), None);

        let multi = relay("kp-resolve-multi", &[("k1", "sk-1"), ("k2", "sk-2")]);
        assert_eq!(resolve_runtime_key_id(&multi, "k1").as_deref(), Some("k1"));
        assert_eq!(resolve_runtime_key_id(&multi, "k2").as_deref(), Some("k2"));
        assert_eq!(resolve_runtime_key_id(&multi, "missing"), None);
    }
}
