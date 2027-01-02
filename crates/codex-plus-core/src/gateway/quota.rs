//! 订阅账号的额度：ChatGPT 账号的 5 小时 / 每周用量百分比，Copilot 的本月高级请求，
//! SuperGrok 的本周期额度；以及 API Key 型套餐 OpenCode Go、Command Code 的
//! 5 小时 / 每周 / 每月窗口（#3084，见 [`crate::gateway::coding_plan`]）。
//!
//! 两个来源：ChatGPT 后端每次响应都带的 `x-codex-*` 响应头，以及后台定期查询额度接口
//! （ChatGPT `wham/usage`、Copilot `copilot_internal/user`、SuperGrok `billing`、套餐用量接口）。
//! 只存在内存，重启后重新查；同一官方账号的不同供应商别名按身份作用域共享。
//! 模型组「额度优先」按剩余额度排先后，共享供应商在账号行上显示。

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use futures_util::{StreamExt, stream};
use reqwest::header::HeaderMap;
use serde::Serialize;
use serde_json::Value;

use crate::gateway::store::{
    GatewaySettings, GatewayStore, SubscriptionLimitAction, SubscriptionPolicy,
    SubscriptionUnknownUsage,
};
use crate::settings::RelayProfile;

const CHATGPT_USAGE_URL: &str = "https://chatgpt.com/backend-api/wham/usage";
/// 后台多久查一次额度。
const REFRESH_EVERY: Duration = Duration::from_secs(60);
const RETRY_AFTER_MS: u64 = 30_000;

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaWindow {
    /// 窗口时长（分钟）：300 是 5 小时、10080 是每周；按月重置的额度（Copilot）为 None。
    pub window_minutes: Option<u64>,
    pub used_percent: f64,
    /// 重置时间（毫秒时间戳）。
    pub resets_at_ms: Option<u64>,
    /// 合并部分响应头时保留每个窗口原来的观测时间。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observed_at_ms: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderQuota {
    pub plan_type: Option<String>,
    pub windows: Vec<QuotaWindow>,
    pub updated_at_ms: u64,
    /// 完整 usage 库存；部分响应头不能证明未返回的窗口不适用。
    pub windows_complete: bool,
    pub official_allowed: Option<bool>,
    pub official_limit_reached: Option<bool>,
    /// 上游运行时明确返回额度耗尽后推导的本地受限截止时间（毫秒时间戳）；
    /// 后续更晚的完整 `wham/usage` 查询会自动覆盖并清空此标记。
    #[serde(skip)]
    pub official_limit_resets_at_ms: Option<u64>,
    /// 积分独立于订阅窗口，不授予额外积分消费权限。
    pub credits_available: Option<bool>,
}

#[derive(Default)]
struct QuotaCache {
    readings: HashMap<String, ProviderQuota>,
    accounts: HashMap<String, String>,
    // 同一供应商可能换账号。只存本轮登录的摘要和观察时间，不保留令牌或用户信息。
    copilot_students: HashMap<String, ([u8; 32], Instant)>,
}

fn cache() -> &'static Mutex<QuotaCache> {
    static CACHE: OnceLock<Mutex<QuotaCache>> = OnceLock::new();
    CACHE.get_or_init(Mutex::default)
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

pub(super) fn set_student_status(reference: String, login: [u8; 32], student: bool) {
    let mut cache = cache().lock().unwrap_or_else(|e| e.into_inner());
    if student {
        cache.copilot_students.insert(reference, (login, Instant::now()));
    } else if cache.copilot_students.get(&reference).is_some_and(|(key, _)| key == &login) {
        cache.copilot_students.remove(&reference);
    }
}

pub(super) fn confirmed_student(reference: &str, login: [u8; 32]) -> bool {
    let cache = cache().lock().unwrap_or_else(|e| e.into_inner());
    cache.copilot_students.get(reference).is_some_and(|(key, observed)| {
        key == &login && observed.elapsed() < Duration::from_secs(900)
    })
}

pub fn record(relay_id: &str, quota: ProviderQuota) {
    if quota.windows.is_empty() && !quota.windows_complete {
        return;
    }
    let mut cache = cache().lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let key = cache.accounts.get(relay_id).cloned().unwrap_or_else(|| relay_id.to_string());
    if insert_reading(&mut cache, key, quota) {
        drop(cache);
        super::key_pool::notify_limits_changed();
    }
}

fn insert_reading(cache: &mut QuotaCache, key: String, mut quota: ProviderQuota) -> bool {
    for window in &mut quota.windows {
        window.observed_at_ms.get_or_insert(quota.updated_at_ms);
    }
    if let Some(old) = cache.readings.get(&key) {
        let old_has_limit = old.official_allowed == Some(false)
            || old.official_limit_reached == Some(true);
        if (old.windows_complete || old_has_limit) && old.updated_at_ms > quota.updated_at_ms {
            return false;
        }
        if quota.windows_complete {
            // 较晚才返回的完整查询不能覆写查询期间已到达的新响应头。
            for window in &old.windows {
                if window.observed_at_ms.unwrap_or(old.updated_at_ms) > quota.updated_at_ms {
                    quota.windows.retain(|item| item.window_minutes != window.window_minutes);
                    quota.windows.push(window.clone());
                }
            }
        } else {
            let mut merged = old.clone();
            for window in quota.windows {
                if let Some(previous) = merged.windows.iter_mut().find(|item| item.window_minutes == window.window_minutes) {
                    if previous.observed_at_ms.unwrap_or(old.updated_at_ms) <= quota.updated_at_ms {
                        *previous = window;
                    }
                } else {
                    merged.windows.push(window);
                }
            }
            // 完整库存和官方标记仍保留原时间，不能被单个窗口的头部刷新。
            if !merged.windows_complete {
                merged.updated_at_ms = merged.updated_at_ms.max(quota.updated_at_ms);
            }
            quota = merged;
        }
    }
    quota.windows.sort_by_key(|window| window.window_minutes);
    cache.readings.insert(key, quota);
    true
}

/// 判断刚写入的额度快照是否权威证明该账号已从额度耗尽恢复可用（可用于解除早于本次观测的 key_pool 额度冷却）。
fn reading_confirms_recovery(quota: &ProviderQuota, now: u64) -> bool {
    if !quota.windows_complete {
        return false;
    }
    if quota
        .official_limit_resets_at_ms
        .is_some_and(|reset| reset > now)
    {
        return false;
    }
    if quota.official_allowed == Some(false)
        || (quota.official_limit_reached == Some(true) && quota.official_allowed != Some(true))
    {
        return false;
    }
    let fresh = |at: u64| at <= now && now - at <= 600_000;
    if !fresh(quota.updated_at_ms) {
        return false;
    }
    if quota.windows.is_empty() {
        return quota.official_allowed == Some(true);
    }
    quota.windows.iter().all(|window| {
        fresh(window.observed_at_ms.unwrap_or(quota.updated_at_ms))
            && window.used_percent.is_finite()
            && (0.0..100.0).contains(&window.used_percent)
            && window.resets_at_ms.is_none_or(|reset| reset > now)
    })
}

fn credential_health_key(credential: &str, primary_key_id: &str) -> (String, String) {
    match credential.split_once(crate::settings::ACCOUNT_REF_SEPARATOR) {
        Some((relay_id, account_id)) => (relay_id.to_string(), account_id.to_string()),
        None => (credential.to_string(), primary_key_id.to_string()),
    }
}

pub(super) fn official_usage_key(relay: &RelayProfile) -> Option<String> {
    crate::native_auth::account_scope(&relay.auth_contents).map(|scope| format!("chatgpt:{scope}"))
}

/// 登录账号按身份保存，供应商或账号的短引用只供兼容查询。晋升不丢失窗口或切换到原主账号的读数。
pub(super) fn local_usage_key(relay: &RelayProfile) -> String {
    super::credentials::account_fingerprint(relay)
        .map(|identity| super::credentials::account_usage_key(&relay.id, &identity))
        .unwrap_or_else(|| relay.credential_ref())
}

/// 在有序发布账号的同时重建引用。迟到的刷新只能写它自己的身份，不改当前短引用。
pub(super) fn sync_accounts<'a>(
    relay_id: &str,
    accounts: impl Iterator<Item = (&'a str, &'a str)>,
) {
    let prefix = format!("{relay_id}{}", crate::settings::ACCOUNT_REF_SEPARATOR);
    let mut cache = cache().lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    cache.accounts.retain(|id, _| id != relay_id && !id.starts_with(&prefix));
    for (id, key) in accounts {
        let reference = match id {
            super::key_pool::PRIMARY_KEY_ID | super::key_pool::OFFICIAL_KEY_ID => relay_id.to_string(),
            _ => format!("{prefix}{id}"),
        };
        if reference != key {
            cache.readings.remove(&reference);
            cache.accounts.insert(reference, key.to_string());
        }
    }
    let active = cache.accounts.values().filter(|key| key.starts_with(&prefix))
        .cloned().collect::<std::collections::HashSet<_>>();
    cache.readings.retain(|id, _| !id.starts_with(&prefix) || active.contains(id));
    cache.copilot_students.retain(|id, _| !id.starts_with(&prefix) || active.contains(id));
}

/// Share the vendor's allowance, never rotating OAuth tokens, across aliases and login sessions.
pub fn record_for_relay(relay: &RelayProfile, quota: ProviderQuota) {
    if quota.windows.is_empty() && !quota.windows_complete {
        return;
    }
    // 一家多个账号时按账号记（`<供应商 id>~<账号 id>`），第一个账号仍按供应商 id。
    let credential = relay.credential_ref();
    let observed_at_ms = quota.updated_at_ms;
    if !crate::official_login::member_uses_official_login_transport(relay) {
        // 中转站的读数来自某一个 Key 的响应头，说明不了其他 Key，不能据此解除冷却。
        let key = local_usage_key(relay);
        let mut cache = cache().lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if key != credential {
            cache.accounts.entry(credential).or_insert_with(|| key.clone());
        }
        if insert_reading(&mut cache, key, quota) {
            drop(cache);
            super::key_pool::notify_limits_changed();
        }
        return;
    }
    let Some(key) = official_usage_key(relay) else {
        // An incomplete identity cannot safely inherit a previous occupant's reading.
        forget_credential(&credential);
        return;
    };
    let keys_to_clear: Vec<(String, String)> = {
        let mut cache = cache().lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        cache.accounts.entry(credential.clone()).or_insert_with(|| key.clone());
        cache.readings.remove(&credential);
        if insert_reading(&mut cache, key.clone(), quota)
            && cache
                .readings
                .get(&key)
                .is_some_and(|stored| reading_confirms_recovery(stored, now_ms()))
        {
            cache
                .accounts
                .iter()
                .filter(|(_, mapped)| mapped.as_str() == key.as_str())
                .map(|(cred, _)| {
                    credential_health_key(cred, crate::gateway::key_pool::OFFICIAL_KEY_ID)
                })
                .collect()
        } else {
            Vec::new()
        }
    };
    for health_key in keys_to_clear {
        crate::gateway::key_pool::clear_quota_cooldown_before_ms(&health_key, observed_at_ms);
    }
    super::key_pool::notify_limits_changed();
}

/// 上游在真实请求（HTTP 或 WS）中明确返回官方订阅额度耗尽时，立即更新该官方账号的额度受限状态，
/// 让 `DispatchGate`、同账号别名及加权/轮换槽位无需等待周期性 `wham/usage` 轮询即可立即避开该账号。
/// `windows_complete` 置为 `false`，确保下一次周期/手动刷新不会因缓存新鲜而跳过权威查询。
pub(crate) fn record_official_limit_reached(relay: &RelayProfile, reset_after: Option<Duration>) {
    if !crate::official_login::member_uses_official_login_transport(relay) {
        return;
    }
    let Some(key) = official_usage_key(relay) else {
        return;
    };
    let now = now_ms();
    let cooldown = reset_after.unwrap_or(crate::gateway::key_pool::QUOTA_DEFAULT_COOLDOWN);
    let cooldown_ms = cooldown.as_millis().min(u64::MAX as u128) as u64;
    let resets_at_ms = now.saturating_add(cooldown_ms);
    let credential = relay.credential_ref();
    let mut cache = cache().lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    cache.accounts.entry(credential.clone()).or_insert_with(|| key.clone());
    cache.readings.remove(&credential);
    let mut entry = cache.readings.get(&key).cloned().unwrap_or_default();
    entry.updated_at_ms = entry.updated_at_ms.max(now);
    entry.windows_complete = false;
    entry.official_allowed = Some(false);
    entry.official_limit_reached = Some(true);
    entry.official_limit_resets_at_ms = Some(
        entry
            .official_limit_resets_at_ms
            .map_or(resets_at_ms, |prev| prev.max(resets_at_ms)),
    );
    cache.readings.insert(key, entry);
    drop(cache);
    super::key_pool::notify_limits_changed();
}

pub fn quota_for_relay(relay: &RelayProfile) -> Option<ProviderQuota> {
    let credential = relay.credential_ref();
    if !crate::official_login::member_uses_official_login_transport(relay) {
        return get(&local_usage_key(relay));
    }
    let key = official_usage_key(relay)?;
    let mut cache = cache().lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    cache.accounts.entry(credential).or_insert_with(|| key.clone());
    cache.readings.get(&key).cloned()
}

/// 这个账号（或供应商）最紧的一个额度窗口用了百分之多少；已过重置时间的窗口不算。查不到返回 None。
pub fn used_percent_for_relay(relay: &RelayProfile) -> Option<f64> {
    used_percent(&quota_for_relay(relay)?)
}

fn used_percent(quota: &ProviderQuota) -> Option<f64> {
    let now = now_ms();
    quota
        .windows
        .iter()
        .filter(|window| window.resets_at_ms.is_none_or(|reset| reset > now))
        .map(|window| window.used_percent)
        .filter(|used| used.is_finite())
        .reduce(f64::max)
}

/// Key 池持锁时只按已登记的引用查缓存，避免解析登录引用时重入配置锁。
pub(super) fn credential_limit_reached(key: &str, cap: u8) -> bool {
    let cache = cache().lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    cache.readings.get(key).and_then(used_percent)
        .is_some_and(|used| used >= f64::from(cap.min(100)))
}

/// 这个账号（或供应商）剩余额度的比例（0–1），口径同 [`remaining`]。查不到返回 None。
pub fn remaining_for_relay(relay: &RelayProfile) -> Option<f64> {
    quota_for_relay(relay).map(|quota| remaining_at(&quota, now_ms()))
}

/// 一家供应商剩余最多的那个账号的剩余比例：多账号时任一账号还有额度，这家就还能用。
pub fn best_remaining(relay: &RelayProfile) -> Option<f64> {
    relay
        .credential_views()
        .iter()
        .filter_map(remaining_for_relay)
        .reduce(f64::max)
}

/// 顺序即优先级。未知或过期的读数不能证明额度已经恢复。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum ResetRank {
    Known(u64),
    Unknown,
    Limited,
}

fn reset_priority_rank(
    quota: Option<&ProviderQuota>,
    policy: Option<&SubscriptionPolicy>,
    now: u64,
) -> ResetRank {
    if policy.is_some_and(|policy| policy.default_used_percent_limit == Some(0)) {
        return ResetRank::Limited;
    }
    let Some(quota) = quota else {
        return ResetRank::Unknown;
    };
    let max_age = policy.map_or(600, |policy| policy.max_age_seconds);
    let fresh = |at| at <= now && now - at <= max_age.saturating_mul(1000);
    let official_limit_expired = quota
        .official_limit_resets_at_ms
        .is_some_and(|reset| reset <= now);
    let official_limit_active = !official_limit_expired
        && (fresh(quota.updated_at_ms)
            || quota
                .official_limit_resets_at_ms
                .is_some_and(|reset| reset > now));
    if official_limit_active
        && (quota.official_allowed == Some(false)
            || (quota.official_limit_reached == Some(true) && quota.official_allowed != Some(true)))
    {
        return ResetRank::Limited;
    }
    let mut uncertain = !fresh(quota.updated_at_ms);
    let mut rank = ResetRank::Unknown;
    for window in &quota.windows {
        if !fresh(window.observed_at_ms.unwrap_or(quota.updated_at_ms))
            || !window.used_percent.is_finite()
            || !(0.0..=100.0).contains(&window.used_percent)
            || window.resets_at_ms.is_some_and(|at| at <= now)
        {
            uncertain = true;
            continue;
        }
        let cap = policy
            .and_then(|policy| {
                effective_percent_limit(policy, window.window_minutes, super::key_pool::RequestPurpose::General)
            })
            .unwrap_or(100)
            .min(100);
        if window.used_percent >= f64::from(cap) {
            return ResetRank::Limited;
        }
        if window.window_minutes == Some(300) && let Some(at) = window.resets_at_ms {
            rank = ResetRank::Known(at);
        }
    }
    if uncertain { ResetRank::Unknown } else { rank }
}

/// 只用本次 DispatchGate 放行的账号计算重置顺序。
pub(super) fn best_reset_priority_rank(gateway: &GatewaySettings, keys: &super::key_pool::KeyOrder) -> ResetRank {
    let now = now_ms();
    keys.available.iter()
        .chain(keys.waiting.iter().map(|item| &item.candidate))
        .map(|candidate| {
            let quota = quota_for_relay(&candidate.relay);
            let policy = shared_policy(gateway, &candidate.relay);
            reset_priority_rank(quota.as_ref(), policy.as_ref(), now)
        })
        .min()
        .unwrap_or(ResetRank::Unknown)
}

/// 忘掉一个供应商的额度（删除供应商时用：`login:chatgpt` 的 id 会被新登录的账号复用，
/// 不清的话新账号会沿用旧账号的额度）。它名下其余账号的额度一起清掉。
pub fn forget(relay_id: &str) {
    let prefix = format!("{relay_id}{}", crate::settings::ACCOUNT_REF_SEPARATOR);
    let mut cache = cache().lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    cache.copilot_students.retain(|key, _| key != relay_id && !key.starts_with(&prefix));
    cache.accounts.retain(|key, _| key != relay_id && !key.starts_with(&prefix));
    cache.readings.retain(|key, _| key != relay_id && !key.starts_with(&prefix));
}

/// 只忘掉一个凭据（供应商本身或其中一个账号）的额度。
pub fn forget_credential(credential: &str) {
    let mut cache = cache().lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    cache.copilot_students.remove(credential);
    cache.accounts.remove(credential);
    cache.readings.remove(credential);
}

/// 秒（可能是小数、负数或很大的数）→ 毫秒，越界时取边界值，不溢出。
fn seconds_to_ms(seconds: f64) -> u64 {
    // f64 → u64 的 `as` 本身是饱和转换（负数、NaN 得 0，过大得 u64::MAX）。
    (seconds * 1000.0) as u64
}

pub fn get(relay_id: &str) -> Option<ProviderQuota> {
    let cache = cache().lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let key = cache.accounts.get(relay_id).map(String::as_str).unwrap_or(relay_id);
    cache.readings.get(key).cloned()
}

#[derive(Debug, Clone)]
pub struct SubscriptionBlocked {
    pub action: SubscriptionLimitAction,
    pub status: u16,
    pub message: String,
}

impl std::fmt::Display for SubscriptionBlocked {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for SubscriptionBlocked {}

#[derive(Default)]
pub struct DispatchGate {
    // 最严格的回退限制随整次尝试保留，外层压缩重发也必须遵守。
    restriction: Option<SubscriptionLimitAction>,
}

impl DispatchGate {
    /// 预判与实际分配共用同一批账号。额度耗尽也会触发冷却，等待中的账号仍须参与
    /// Stop / NextPermitted 判定；同家另有可用账号时，只让放行的账号参与后续轮换。
    pub(super) fn check_member_for(
        &mut self,
        gateway: &GatewaySettings,
        relay: &RelayProfile,
        model: &str,
        purpose: super::key_pool::RequestPurpose,
        now: Instant,
    ) -> Result<super::key_pool::KeyOrder, SubscriptionBlocked> {
        let defaults = super::store::ProviderCredentials::default();
        let credentials = gateway.provider(&relay.id).map_or(&defaults, |provider| &provider.credentials);
        let mut keys = super::key_pool::matching_credentials(relay, model, credentials, now, purpose);
        let mut blocked: Option<SubscriptionBlocked> = None;
        keys.retain(|candidate| {
            if let Err(error) = self.decision_for(gateway, &candidate.relay, purpose) {
                if blocked.as_ref().is_none_or(|old| action_rank(&error.action) < action_rank(&old.action)) {
                    blocked = Some(error);
                }
                return false;
            }
            super::key_pool::within_usage_limit(credentials, candidate)
        });
        if keys.is_empty() && let Some(error) = blocked {
            self.allow_fallback(error.action);
            return Err(error);
        }
        Ok(keys)
    }

    pub(super) fn permits_transport(&self, relay: &RelayProfile) -> bool {
        match self.restriction {
            Some(SubscriptionLimitAction::Stop) => false,
            Some(SubscriptionLimitAction::NextPermitted) => {
                crate::official_login::member_uses_official_login_transport(relay)
            }
            _ => true,
        }
    }

    pub(super) fn permits_api_fallback(&self) -> bool {
        self.restriction.is_none()
    }

    /// 对本次请求立即生效。返回 false 时应把当前失败原样交还客户端。
    pub(super) fn allow_fallback(&mut self, action: SubscriptionLimitAction) -> bool {
        if action != SubscriptionLimitAction::ApiFallback
            && self.restriction.is_none_or(|old| action_rank(&action) < action_rank(&old))
        {
            self.restriction = Some(action);
        }
        self.restriction != Some(SubscriptionLimitAction::Stop)
    }

    /// 当前请求自身已明确报额度耗尽，立即遵守回退设置。普通和自动审批的耗尽记录仍各自独立。
    pub(super) fn after_exhaustion(
        &mut self,
        gateway: &GatewaySettings,
        relay: &RelayProfile,
    ) -> bool {
        if !crate::official_login::member_uses_official_login_transport(relay) {
            return true;
        }
        if let Some(policy) = shared_policy(gateway, relay)
            && !self.allow_fallback(policy.on_limit)
        {
            return false;
        }
        // 等待响应时用户可能刚收紧回退策略。配置读失败时保留当前上游错误，避免继续计费。
        let store = super::key_pool::registered_store(&relay.id).unwrap_or_default();
        let Ok(latest) = store.load() else {
            return self.allow_fallback(SubscriptionLimitAction::Stop);
        };
        shared_policy(&latest, relay).is_none_or(|policy| self.allow_fallback(policy.on_limit))
    }

    pub fn check(
        &mut self,
        gateway: &GatewaySettings,
        relay: &RelayProfile,
    ) -> Result<(), SubscriptionBlocked> {
        self.check_for(gateway, relay, super::key_pool::RequestPurpose::General)
    }

    pub(super) fn check_for(
        &mut self,
        gateway: &GatewaySettings,
        relay: &RelayProfile,
        purpose: super::key_pool::RequestPurpose,
    ) -> Result<(), SubscriptionBlocked> {
        let result = self.decision_for(gateway, relay, purpose);
        if let Err(blocked) = &result {
            self.allow_fallback(blocked.action);
        }
        result
    }

    fn decision_for(
        &self,
        gateway: &GatewaySettings,
        relay: &RelayProfile,
        purpose: super::key_pool::RequestPurpose,
    ) -> Result<(), SubscriptionBlocked> {
        if !self.permits_transport(relay) {
            return Err(SubscriptionBlocked {
                action: SubscriptionLimitAction::NextPermitted,
                status: 403,
                message: "订阅账号的回退策略仅允许下一个订阅账号，未允许 API 回退".to_string(),
            });
        }
        dispatch_decision_for(gateway, relay, purpose)
    }
}

pub(super) fn action_rank(action: &SubscriptionLimitAction) -> u8 {
    match action {
        SubscriptionLimitAction::Stop => 0,
        SubscriptionLimitAction::NextPermitted => 1,
        SubscriptionLimitAction::ApiFallback => 2,
    }
}

fn shared_policy(gateway: &GatewaySettings, relay: &RelayProfile) -> Option<SubscriptionPolicy> {
    let mut policy = gateway.provider(&relay.id)?.subscription_policy.clone()?;
    let Some(scope) = crate::native_auth::account_scope(&relay.auth_contents) else {
        return Some(policy);
    };
    for alias in &gateway.providers {
        let Some(other) = alias.subscription_policy.as_ref() else {
            continue;
        };
        if !alias.enabled || alias.relay.id == relay.id
            || !crate::official_login::is_official_login_profile(&alias.relay)
        {
            continue;
        }
        // 同一登录可能在另一家是附加账号。只比较稳定的用户 + 工作区身份，不比较槽位或 token。
        let same_account = std::iter::once(("", alias.relay.auth_contents.as_str()))
            .chain(alias.relay.accounts.iter().map(|account| (account.id.as_str(), account.auth_contents.as_str())))
            .any(|(slot, auth)| {
                let id = if slot.is_empty() { super::key_pool::OFFICIAL_KEY_ID } else { slot };
                !alias.credentials.settings_for(id).is_some_and(|settings| settings.disabled)
                    && crate::native_auth::account_scope(auth).as_ref() == Some(&scope)
                    && alias.relay.account_view(slot).is_some_and(|view| {
                        crate::official_login::member_uses_official_login_transport(&view)
                    })
            });
        if !same_account {
            continue;
        }
        policy.max_age_seconds = policy.max_age_seconds.min(other.max_age_seconds);
        if matches!(
            &other.unknown_usage,
            &SubscriptionUnknownUsage::Block
        ) {
            policy.unknown_usage = SubscriptionUnknownUsage::Block;
        }
        if action_rank(&other.on_limit) < action_rank(&policy.on_limit) {
            policy.on_limit = other.on_limit.clone();
        }
        // Keep effective per-window minima before reducing the common default.
        let mut windows = policy.window_used_percent_limits.clone();
        for key in other.window_used_percent_limits.keys() {
            windows.entry(key.clone()).or_insert_with(|| policy.default_used_percent_limit.unwrap_or(100));
        }
        for (key, cap) in &mut windows {
            let other_cap = other.window_used_percent_limits.get(key).copied()
                .or(other.default_used_percent_limit).unwrap_or(100);
            *cap = (*cap).min(other_cap);
        }
        policy.window_used_percent_limits = windows;
        policy.auto_review_reserve_percent = policy
            .auto_review_reserve_percent
            .max(other.auto_review_reserve_percent);
        // 只有普通请求把未配置的上限解释为 100%，自动审批只认显式上限。
        policy.default_used_percent_limit = policy.default_used_percent_limit
            .into_iter().chain(other.default_used_percent_limit).min();
    }
    Some(policy)
}

/// 返回某个窗口对指定用途生效的本地上限。保留额度只约束普通请求，且与用户设置的上限取更严格值。
fn effective_percent_limit(
    policy: &SubscriptionPolicy,
    window_minutes: Option<u64>,
    purpose: super::key_pool::RequestPurpose,
) -> Option<u8> {
    let configured = window_minutes
        .and_then(|minutes| policy.window_used_percent_limits.get(&minutes.to_string()).copied())
        .or(policy.default_used_percent_limit);
    if purpose == super::key_pool::RequestPurpose::AutoReview
        || policy.auto_review_reserve_percent == 0
    {
        return configured;
    }
    let ordinary_cap = 100u8.saturating_sub(policy.auto_review_reserve_percent.min(10));
    Some(configured.map_or(ordinary_cap, |cap| cap.min(ordinary_cap)))
}

/// A local admission decision only: this neither reserves official quota nor changes native auth.
pub fn dispatch_decision(
    gateway: &GatewaySettings,
    relay: &RelayProfile,
) -> Result<(), SubscriptionBlocked> {
    dispatch_decision_for(gateway, relay, super::key_pool::RequestPurpose::General)
}

/// 普通订阅的自动耗尽标记不代表自动审批容量也已耗尽。手动停用、显式限额和未知额度策略仍然有效。
pub(super) fn dispatch_decision_for(
    gateway: &GatewaySettings,
    relay: &RelayProfile,
    purpose: super::key_pool::RequestPurpose,
) -> Result<(), SubscriptionBlocked> {
    dispatch_for_at(gateway, relay, now_ms(), purpose)
}

#[cfg(test)]
fn dispatch_decision_at(
    gateway: &GatewaySettings,
    relay: &RelayProfile,
    now: u64,
) -> Result<(), SubscriptionBlocked> {
    dispatch_for_at(gateway, relay, now, super::key_pool::RequestPurpose::General)
}

fn dispatch_for_at(
    gateway: &GatewaySettings,
    relay: &RelayProfile,
    now: u64,
    purpose: super::key_pool::RequestPurpose,
) -> Result<(), SubscriptionBlocked> {
    let auto_review = purpose == super::key_pool::RequestPurpose::AutoReview;
    if !crate::official_login::member_uses_official_login_transport(relay) {
        return Ok(());
    }
    let denied = |action, status, reason: &str| SubscriptionBlocked {
        action,
        status,
        message: format!(
            "ChatGPT 订阅账号「{}」：{reason}",
            super::accounts::mask_account_name(&relay.name)
        ),
    };
    let Some(policy) = shared_policy(gateway, relay) else {
        return Ok(());
    };
    let unknown = |reason: &str| {
        if matches!(
            &policy.unknown_usage,
            &SubscriptionUnknownUsage::Allow
        ) {
            Ok(())
        } else {
            Err(denied(policy.on_limit.clone(), 503, reason))
        }
    };
    if policy.default_used_percent_limit == Some(0) {
        return Err(denied(policy.on_limit.clone(), 429, "订阅额度已用上限设为 0%，已停止新请求"));
    }
    let Some(quota) = quota_for_relay(relay) else {
        return unknown("官方额度未知，请刷新额度或明确允许未知额度");
    };
    let fresh = |at: u64| at <= now && now - at <= policy.max_age_seconds.saturating_mul(1000);
    let inventory_fresh = fresh(quota.updated_at_ms);
    let official_limit_expired = quota
        .official_limit_resets_at_ms
        .is_some_and(|reset| reset <= now);
    let official_limit_active = !official_limit_expired
        && (inventory_fresh
            || quota
                .official_limit_resets_at_ms
                .is_some_and(|reset| reset > now));
    if !auto_review && official_limit_active && (quota.official_allowed == Some(false)
        || (quota.official_limit_reached == Some(true) && quota.official_allowed != Some(true)))
    {
        return Err(denied(policy.on_limit.clone(), 429, "官方订阅额度受限，请等待重置或刷新额度"));
    }
    // 有效完整库存内没有的窗口不适用；部分头部的缺失仍然未知。
    let missing_window = !quota.windows_complete && policy.window_used_percent_limits.keys().any(|key| {
        !quota.windows.iter().any(|window| window.window_minutes.map(|minutes| minutes.to_string()).as_ref() == Some(key))
    });
    let mut uncertain = !inventory_fresh || missing_window
        || (quota.windows.is_empty() && !(quota.windows_complete && quota.official_allowed == Some(true)));
    for window in &quota.windows {
        if !fresh(window.observed_at_ms.unwrap_or(quota.updated_at_ms))
            || !window.used_percent.is_finite() || !(0.0..=100.0).contains(&window.used_percent) {
            uncertain = true;
            continue;
        }
        if window.resets_at_ms.is_some_and(|reset| reset <= now) {
            uncertain = true;
            continue;
        }
        let cap = effective_percent_limit(&policy, window.window_minutes, purpose);
        if auto_review && cap.is_none() {
            continue;
        }
        let cap = cap.unwrap_or(100).min(100);
        if window.used_percent >= f64::from(cap) {
            let label = window.window_minutes.map(|minutes| format!("{minutes} 分钟窗口"))
                .unwrap_or_else(|| "官方窗口".to_string());
            return Err(denied(policy.on_limit.clone(), 429,
                &format!("{label}已用 {:.1}%，达到 {cap}% 上限；已停止该账号的新请求", window.used_percent)));
        }
    }
    if uncertain {
        return unknown("官方窗口已重置或读数不完整，请刷新额度");
    }
    Ok(())
}

/// 判断该凭据当前是否处于明确观测到的「额度耗尽 / 达到配额上限」状态（不含手动 0% 停用与未知/过期读数）。
pub(super) fn is_view_quota_exhausted_at(
    gateway: &GatewaySettings,
    view: &RelayProfile,
    now: u64,
) -> bool {
    let policy = shared_policy(gateway, view);
    if policy
        .as_ref()
        .is_some_and(|p| p.default_used_percent_limit == Some(0))
    {
        return false;
    }
    let Some(quota) = quota_for_relay(view) else {
        return false;
    };
    let max_age_ms = policy
        .as_ref()
        .map_or(600, |p| p.max_age_seconds)
        .saturating_mul(1000);
    let fresh = |at: u64| at <= now && now - at <= max_age_ms;
    let official_limit_expired = quota
        .official_limit_resets_at_ms
        .is_some_and(|reset| reset <= now);
    let official_limit_active = !official_limit_expired
        && (fresh(quota.updated_at_ms)
            || quota
                .official_limit_resets_at_ms
                .is_some_and(|reset| reset > now));
    if official_limit_active
        && (quota.official_allowed == Some(false)
            || (quota.official_limit_reached == Some(true)
                && quota.official_allowed != Some(true)))
    {
        return true;
    }
    for window in &quota.windows {
        if !fresh(window.observed_at_ms.unwrap_or(quota.updated_at_ms))
            || !window.used_percent.is_finite()
            || !(0.0..=100.0).contains(&window.used_percent)
            || window.resets_at_ms.is_some_and(|reset| reset <= now)
        {
            continue;
        }
        let cap = policy
            .as_ref()
            .and_then(|p| effective_percent_limit(p, window.window_minutes, super::key_pool::RequestPurpose::General))
            .unwrap_or(100)
            .min(100);
        if window.used_percent >= f64::from(cap) {
            return true;
        }
    }
    false
}

/// 判断该凭据是否已具备**新鲜且确认可用**的额度快照（未知、过期、未刷新旧重置点、官方受限或任一窗口达上限均返回 false）。
/// 用于决定额度耗尽临时顶替能否提前让位切回，严格防止在未知/过期快照下乱切。
pub(super) fn confirmed_quota_available_at(
    gateway: &GatewaySettings,
    view: &RelayProfile,
    now: u64,
) -> bool {
    let policy = shared_policy(gateway, view);
    if policy
        .as_ref()
        .is_some_and(|p| p.default_used_percent_limit == Some(0))
    {
        return false;
    }
    let Some(quota) = quota_for_relay(view) else {
        return false;
    };
    let official = crate::official_login::member_uses_official_login_transport(view);
    if official && !quota.windows_complete {
        return false;
    }
    if quota
        .official_limit_resets_at_ms
        .is_some_and(|reset| reset > now)
    {
        return false;
    }
    if quota.official_allowed == Some(false)
        || (quota.official_limit_reached == Some(true) && quota.official_allowed != Some(true))
    {
        return false;
    }
    let max_age_ms = policy
        .as_ref()
        .map_or(600, |p| p.max_age_seconds)
        .saturating_mul(1000);
    let fresh = |at: u64| at <= now && now - at <= max_age_ms;
    if !fresh(quota.updated_at_ms) {
        return false;
    }
    if !quota.windows_complete
        && policy.as_ref().is_some_and(|p| {
            p.window_used_percent_limits.keys().any(|key| {
                !quota.windows.iter().any(|window| {
                    window
                        .window_minutes
                        .map(|minutes| minutes.to_string())
                        .as_ref()
                        == Some(key)
                })
            })
        })
    {
        return false;
    }
    if quota.windows.is_empty() {
        return official && quota.windows_complete && quota.official_allowed == Some(true);
    }
    for window in &quota.windows {
        if !fresh(window.observed_at_ms.unwrap_or(quota.updated_at_ms))
            || !window.used_percent.is_finite()
            || !(0.0..=100.0).contains(&window.used_percent)
            || window.resets_at_ms.is_some_and(|reset| reset <= now)
        {
            return false;
        }
        let cap = policy
            .as_ref()
            .and_then(|p| effective_percent_limit(p, window.window_minutes, super::key_pool::RequestPurpose::General))
            .unwrap_or(100)
            .min(100);
        if window.used_percent >= f64::from(cap) {
            return false;
        }
    }
    true
}

/// 剩余比例（0–1），保持旧版排序：已过重置时间的窗口按满额算，不代替派发准入检查。
pub fn remaining(relay_id: &str) -> Option<f64> {
    get(relay_id).map(|quota| remaining_at(&quota, now_ms()))
}

pub fn remaining_at(quota: &ProviderQuota, now_ms: u64) -> f64 {
    quota
        .windows
        .iter()
        .map(|window| {
            if window.resets_at_ms.is_some_and(|reset| reset <= now_ms) {
                1.0
            } else {
                (1.0 - window.used_percent / 100.0).clamp(0.0, 1.0)
            }
        })
        .fold(1.0, f64::min)
}

/// 响应头是部分观测，窗口时长以字段为准，不能由 primary/secondary 推断。
pub fn from_codex_headers(headers: &HeaderMap, now_ms: u64) -> Option<ProviderQuota> {
    let read = |name: String| {
        headers
            .get(name.as_str())
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.trim().parse::<f64>().ok())
    };
    let mut windows = Vec::new();
    for slot in ["primary", "secondary"] {
        let Some(used) = read(format!("x-codex-{slot}-used-percent")) else {
            continue;
        };
        if !used.is_finite() || !(0.0..=100.0).contains(&used) {
            continue;
        }
        let resets_at_ms = read(format!("x-codex-{slot}-reset-at"))
            .map(seconds_to_ms)
            .or_else(|| {
                read(format!("x-codex-{slot}-reset-after-seconds"))
                    .map(|seconds| now_ms.saturating_add(seconds_to_ms(seconds)))
            });
        windows.push(QuotaWindow {
            window_minutes: read(format!("x-codex-{slot}-window-minutes"))
                .map(|value| value as u64),
            used_percent: used,
            resets_at_ms,
            observed_at_ms: Some(now_ms),
        });
    }
    (!windows.is_empty()).then_some(ProviderQuota {
        windows,
        updated_at_ms: now_ms,
        ..ProviderQuota::default()
    })
}

/// `wham/usage` 的返回：`rate_limit.primary_window` / `secondary_window`。
pub fn parse_chatgpt_usage(value: &Value, now_ms: u64) -> Option<ProviderQuota> {
    let limit = value.get("rate_limit")?.as_object()?;
    let mut windows = Vec::new();
    for slot in ["primary_window", "secondary_window"] {
        let window = limit.get(slot)?;
        if window.is_null() {
            continue;
        }
        let window = window.as_object()?;
        let used = window.get("used_percent")?.as_f64()?;
        let seconds = window.get("limit_window_seconds")?.as_u64()?;
        if !used.is_finite() || !(0.0..=100.0).contains(&used) || seconds < 60 || seconds % 60 != 0 {
            return None;
        }
        let resets_at_ms = window
            .get("reset_at")
            .and_then(Value::as_u64)
            .map(|seconds| seconds.saturating_mul(1000))
            .or_else(|| {
                window
                    .get("reset_after_seconds")
                    .and_then(Value::as_u64)
                    .map(|seconds| now_ms.saturating_add(seconds.saturating_mul(1000)))
            });
        windows.push(QuotaWindow {
            window_minutes: Some(seconds / 60),
            used_percent: used,
            resets_at_ms,
            observed_at_ms: Some(now_ms),
        });
    }
    let allowed = limit.get("allowed").and_then(Value::as_bool);
    let reached = limit.get("limit_reached").and_then(Value::as_bool);
    if ["allowed", "limit_reached"].iter().any(|key| limit.get(*key).is_some_and(|value| !value.is_boolean())) {
        return None;
    }
    Some(ProviderQuota {
        windows,
        updated_at_ms: now_ms,
        windows_complete: true,
        plan_type: value.get("plan_type").and_then(Value::as_str)
            .map(str::trim).filter(|plan| !plan.is_empty()).map(str::to_owned),
        official_allowed: allowed,
        official_limit_reached: reached,
        official_limit_resets_at_ms: None,
        credits_available: value.get("credits").and_then(|credits| {
            let unlimited = credits.get("unlimited").and_then(Value::as_bool);
            let has = credits.get("has_credits").and_then(Value::as_bool);
            if unlimited == Some(true) || has == Some(true) { Some(true) } else { has.or(unlimited) }
        }),
    })
}

/// `copilot_internal/user` 的返回：本月高级请求（`quota_snapshots.premium_interactions`），无限额度不算。
pub fn parse_copilot_user(value: &Value, now_ms: u64) -> Option<ProviderQuota> {
    let premium = value.pointer("/quota_snapshots/premium_interactions")?;
    if premium.get("unlimited").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    let remaining = premium.get("percent_remaining").and_then(Value::as_f64)?;
    let resets_at_ms = value
        .get("quota_reset_date_utc")
        .or_else(|| value.get("quota_reset_date"))
        .and_then(Value::as_str)
        .and_then(parse_reset_date);
    Some(ProviderQuota {
        windows: vec![QuotaWindow {
            window_minutes: None,
            used_percent: (100.0 - remaining).clamp(0.0, 100.0),
            resets_at_ms,
            observed_at_ms: Some(now_ms),
        }],
        updated_at_ms: now_ms,
        ..ProviderQuota::default()
    })
}

/// SuperGrok 订阅代理 `billing?format=credits` 的返回：`config.creditUsagePercent` 是本周期已用百分比，
/// 周期看 `config.currentPeriod`（SuperGrok 是每周），没有时按账单周期（`billingPeriodEnd`）。
/// 按量付费（`onDemandUsed` / `onDemandCap`）不是时间窗口，不计入。
pub fn parse_grok_billing(value: &Value, now_ms: u64) -> Option<ProviderQuota> {
    let config = value.get("config")?.as_object()?;
    let used = config
        .get("creditUsagePercent")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let (window_minutes, end) = match config
        .get("currentPeriod")
        .filter(|period| period.is_object())
    {
        Some(period) => {
            let kind = period
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim_start_matches("USAGE_PERIOD_TYPE_");
            let minutes = match kind {
                "DAILY" => Some(24 * 60),
                "WEEKLY" => Some(7 * 24 * 60),
                _ => None,
            };
            (minutes, period.get("end"))
        }
        None => (None, config.get("billingPeriodEnd")),
    };
    Some(ProviderQuota {
        windows: vec![QuotaWindow {
            window_minutes,
            used_percent: used.clamp(0.0, 100.0),
            resets_at_ms: end.and_then(Value::as_str).and_then(parse_rfc3339_ms),
            observed_at_ms: Some(now_ms),
        }],
        updated_at_ms: now_ms,
        ..ProviderQuota::default()
    })
}

/// RFC 3339 时间（`2026-10-12T02:17:59.504011+00:00`、`…Z`）→ 毫秒时间戳。
pub(crate) fn parse_rfc3339_ms(text: &str) -> Option<u64> {
    let day_ms = i64::try_from(parse_reset_date(text)?).ok()?;
    let time = text.get(10..)?.strip_prefix(['T', 't', ' '])?;
    let number = |range: std::ops::Range<usize>| -> Option<i64> {
        let digits = time.get(range)?;
        digits
            .bytes()
            .all(|byte| byte.is_ascii_digit())
            .then(|| digits.parse().ok())
            .flatten()
    };
    let (hour, minute, second) = (number(0..2)?, number(3..5)?, number(6..8)?);
    if time.get(2..3)? != ":" || time.get(5..6)? != ":" || hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    let mut rest = time.get(8..)?;
    let mut millis = 0;
    if let Some(fraction) = rest.strip_prefix('.') {
        let digits = fraction.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 {
            return None;
        }
        millis = format!("{:0<3}", &fraction[..digits.min(3)]).parse().ok()?;
        rest = &fraction[digits..];
    }
    let offset_minutes = match rest {
        "Z" | "z" => 0,
        _ => {
            let sign = match rest.get(..1)? {
                "+" => 1,
                "-" => -1,
                _ => return None,
            };
            let (hours, minutes) = rest.get(1..)?.split_once(':')?;
            if hours.len() != 2 || minutes.len() != 2 {
                return None;
            }
            sign * (hours.parse::<i64>().ok()? * 60 + minutes.parse::<i64>().ok()?)
        }
    };
    let ms =
        day_ms + ((hour * 60 + minute) * 60 + second) * 1000 + millis - offset_minutes * 60_000;
    u64::try_from(ms).ok()
}

/// `2026-11-01`（或以它开头的时间）→ 当天 0 点（UTC）的毫秒时间戳。
fn parse_reset_date(text: &str) -> Option<u64> {
    let date = text.get(..10)?;
    let mut parts = date.split('-');
    let year: i64 = parts.next()?.parse().ok()?;
    let month: i64 = parts.next()?.parse().ok()?;
    let day: i64 = parts.next()?.parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    // 公历日期 → 1970-01-01 起的天数（Howard Hinnant 的 days_from_civil）。
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let day_of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    let days = era * 146_097 + day_of_era - 719_468;
    u64::try_from(days * 86_400_000).ok()
}

/// 这个供应商有没有额度可查：ChatGPT 订阅账号、Copilot 账号、SuperGrok 账号，
/// 或地址认得出的 API Key 型套餐（OpenCode Go、Command Code）。
pub fn supports(relay: &RelayProfile) -> bool {
    crate::official_login::member_uses_official_login_transport(relay)
        || matches!(
            crate::gateway::accounts::relay_account_kind(relay).as_deref(),
            Some("copilot" | "grok")
        )
        || crate::gateway::coding_plan::plan_for_relay(relay).is_some()
}

#[derive(Default)]
struct RefreshFlight {
    lock: tokio::sync::Mutex<()>,
    outcome: Mutex<Option<(Instant, Result<Option<ProviderQuota>, String>)>>,
}

fn refresh_key(relay: &RelayProfile) -> String {
    if !relay.official_account_ref.trim().is_empty() && relay.account_id.is_empty() {
        return format!("credential:{}", relay.official_account_ref.trim());
    }
    let reference = if crate::official_login::member_uses_official_login_transport(relay) {
        relay.credential_ref()
    } else {
        local_usage_key(relay)
    };
    format!("credential:{reference}")
}

fn refresh_flight(relay: &RelayProfile) -> Arc<RefreshFlight> {
    static FLIGHTS: OnceLock<Mutex<HashMap<String, Arc<RefreshFlight>>>> = OnceLock::new();
    FLIGHTS.get_or_init(Mutex::default).lock().unwrap_or_else(|error| error.into_inner())
        .entry(refresh_key(relay)).or_default().clone()
}

fn reading_fresh(quota: &ProviderQuota, now: u64, max_age_ms: u64, official: bool) -> bool {
    let fresh = |at| at <= now && now - at < max_age_ms;
    (!official || quota.windows_complete)
        && fresh(quota.updated_at_ms)
        && quota.windows.iter().all(|window| {
            fresh(window.observed_at_ms.unwrap_or(quota.updated_at_ms))
                && window.resets_at_ms.is_none_or(|reset| reset > now)
        })
}

async fn refresh_coordinated<F, Fut>(
    relay: &RelayProfile, max_age_ms: Option<u64>, fetch: F,
) -> anyhow::Result<Option<ProviderQuota>>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<Option<ProviderQuota>>>,
{
    refresh_with_policy(relay, max_age_ms, true, fetch).await
}

async fn refresh_with_policy<F, Fut>(
    relay: &RelayProfile, max_age_ms: Option<u64>, share_in_flight: bool, fetch: F,
) -> anyhow::Result<Option<ProviderQuota>>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<Option<ProviderQuota>>>,
{
    let started = Instant::now();
    let flight = refresh_flight(relay);
    // 取消查询时异步锁自动释放，下一次刷新不会永久等待。
    let _guard = flight.lock.lock().await;
    let previous = flight.outcome.lock().unwrap_or_else(|error| error.into_inner()).clone();
    if let Some((finished, result)) = previous {
        if (share_in_flight && finished >= started) || (max_age_ms.is_some() && result.is_err()
            && finished.elapsed().as_millis() < u128::from(RETRY_AFTER_MS))
            || (matches!(&result, Ok(None)) && max_age_ms.is_some_and(|age|
                finished.elapsed().as_millis() < u128::from(age)))
        {
            return result.map_err(anyhow::Error::msg);
        }
    }
    if let Some(max_age) = max_age_ms
        && let Some(quota) = quota_for_relay(relay)
        && reading_fresh(&quota, now_ms(), max_age,
            crate::official_login::member_uses_official_login_transport(relay))
    {
        return Ok(Some(quota));
    }
    let result = fetch().await;
    if let Ok(Some(quota)) = &result {
        record_for_relay(relay, quota.clone());
        #[cfg(not(test))]
        super::quota_history::record_refresh(relay, quota).await;
    }
    *flight.outcome.lock().unwrap_or_else(|error| error.into_inner()) =
        Some((Instant::now(), result.as_ref().map(Clone::clone).map_err(|error| format!("{error:#}"))));
    result
}

/// 手动刷新可绕过缓存，与同一凭证的在途查询共享结果。
pub async fn refresh(relay: &RelayProfile) -> anyhow::Result<Option<ProviderQuota>> {
    refresh_coordinated(relay, None, || fetch_reading(relay)).await
}

/// 重置成功后必须发起新查询，在途的旧查询可能读到了重置前的额度。
pub async fn refresh_after_reset(relay: &RelayProfile) -> anyhow::Result<Option<ProviderQuota>> {
    refresh_with_policy(relay, None, false, || fetch_reading(relay)).await
}

async fn fetch_reading(relay: &RelayProfile) -> anyhow::Result<Option<ProviderQuota>> {
    let now = now_ms();
    let quota = if crate::official_login::member_uses_official_login_transport(relay) {
        let credential = crate::official_login::resolve_official_credential_for_quota(relay).await?;
        // 额度查询按这个供应商自己的代理设置发（#2775）。
        let mut request = crate::http_client::build_for_relay(
            reqwest::Client::builder().timeout(Duration::from_secs(20)),
            relay,
        )?
        .get(CHATGPT_USAGE_URL)
        .bearer_auth(&credential.access_token)
        .header(reqwest::header::ACCEPT, "application/json");
        if !credential.account_id.is_empty() {
            request = request.header("chatgpt-account-id", credential.account_id.as_str());
        }
        let response = request.send().await?;
        if !response.status().is_success() {
            anyhow::bail!("查询额度失败：HTTP {}", response.status().as_u16());
        }
        Some(parse_chatgpt_usage(
            &crate::http_client::read_response_json_limited(response, 1024 * 1024).await?,
            now,
        )
            .ok_or_else(|| anyhow::anyhow!("官方额度响应不完整，保留上次读数"))?)
    } else if crate::gateway::accounts::relay_account_kind(relay).as_deref() == Some("copilot") {
        let value = crate::gateway::accounts::copilot_user(relay).await?;
        parse_copilot_user(&value, now)
    } else if crate::gateway::accounts::relay_account_kind(relay).as_deref() == Some("grok") {
        // 先过 prepare：access token 快过期时换新，请求头同步到当前版本。
        let prepared = crate::gateway::accounts::prepare_relay(relay).await?;
        let value = crate::gateway::accounts::grok_billing(&prepared).await?;
        parse_grok_billing(&value, now)
    } else {
        // API Key 型套餐；地址认不出时不发请求。
        return crate::gateway::coding_plan::fetch(relay, now).await;
    };
    Ok(quota)
}

/// 包含尚未启用的已导入账号，按凭证引用去重。有效缓存与失败退避限制轮询请求。
/// 一家登录了多个账号时每个账号各查各的。
fn prefetch_targets(gateway: &GatewaySettings) -> Vec<(RelayProfile, u64)> {
    let mut targets: Vec<(RelayProfile, u64)> = Vec::new();
    let mut positions = HashMap::new();
    for provider in &gateway.providers {
        for relay in provider.relay.credential_views() {
            if !supports(&relay) {
                continue;
            }
            // Disabled native backups are kept for account recovery. Enabled native
            // subscriptions use the quota resolver's read-only credential path.
            if !provider.enabled
                && (provider.source == "native:external"
                    || crate::official_login::is_native_owned_login(&relay))
            {
                continue;
            }
            // API Key 型套餐关着时不在后台轮询（手动刷新照常可查）。
            if !provider.enabled && crate::gateway::coding_plan::plan_for_relay(&relay).is_some() {
                continue;
            }
            let max_age_ms = provider.subscription_policy.as_ref()
                .map(|policy| policy.max_age_seconds.saturating_mul(500))
                .unwrap_or(300_000).clamp(1_000, 300_000);
            let next_position = targets.len();
            let position = *positions.entry(refresh_key(&relay)).or_insert(next_position);
            if position == next_position {
                targets.push((relay, max_age_ms));
            } else {
                targets[position].1 = targets[position].1.min(max_age_ms);
            }
        }
    }
    targets
}

pub async fn prefetch(gateway: &GatewaySettings) {
    stream::iter(prefetch_targets(gateway))
        .for_each_concurrent(4, |(relay, max_age_ms)| async move {
            let _ = refresh_coordinated(&relay, Some(max_age_ms), || fetch_reading(&relay)).await;
        })
        .await;
}

/// 单供应商额度读数超过此时间时经协调刷新更新一次（毫秒）。
const SINGLE_RELAY_AVAILABILITY_MAX_AGE_MS: u64 = 60_000;
/// 本地服务可能有很多账号，读数放宽到 2 分钟。
const GATEWAY_AVAILABILITY_MAX_AGE_MS: u64 = 120_000;

/// `/quota/availability` 返回的额度来源。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum QuotaAvailabilitySource {
    Gateway,
    Relay,
    Codex,
}

/// `/quota/availability` 返回的额度可用性状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum QuotaAvailabilityState {
    Available,
    Limited,
    Unknown,
}

/// `/quota/availability` 的结构化只读结果（不含账号名、凭据或内网地址）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaAvailability {
    pub source: QuotaAvailabilitySource,
    pub state: QuotaAvailabilityState,
    pub observed_at_ms: Option<u64>,
    pub reset_at_ms: Option<u64>,
}

/// 单个凭据视图提炼出的纯额度信号，便于单测和聚合。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CredentialQuotaSignal {
    pub confirmed_available: bool,
    pub confirmed_exhausted: bool,
    /// 可用读数的保守观测时间（毫秒）；仅在 confirmed_available 为 true 时有效。
    pub available_observed_at_ms: Option<u64>,
    /// 耗尽窗口或官方受限的预计重置时间（毫秒）。
    pub exhausted_reset_at_ms: Option<u64>,
    /// 生效中的 key_pool 额度冷却预计结束时间（毫秒）；None 表示无生效中额度冷却。
    pub active_cooldown_reset_at_ms: Option<u64>,
}

/// 纯函数：把一组候选凭据的额度信号归并为整体可用性。
///
/// 规则：
/// - 任一凭据确认可用且不在额度冷却中 → `Available`，`observed_at_ms` 取该可用读数时间；
/// - 全部凭据确认耗尽或处于额度冷却中 → `Limited`，`reset_at_ms` 取最早重置时间；
/// - 其余（无候选、存在过期/未知凭据且没有可用凭据）→ `Unknown`。
pub fn evaluate_credential_signals(
    source: QuotaAvailabilitySource,
    signals: &[CredentialQuotaSignal],
) -> QuotaAvailability {
    if signals.is_empty() {
        return QuotaAvailability {
            source,
            state: QuotaAvailabilityState::Unknown,
            observed_at_ms: None,
            reset_at_ms: None,
        };
    }
    let mut best_available_observed: Option<u64> = None;
    let mut earliest_limited_reset: Option<u64> = None;
    let mut any_unknown = false;
    for signal in signals {
        if signal.confirmed_available
            && signal.active_cooldown_reset_at_ms.is_none()
            && let Some(observed) = signal.available_observed_at_ms
        {
            best_available_observed = Some(
                best_available_observed.map_or(observed, |prev| prev.max(observed)),
            );
        } else if signal.confirmed_exhausted || signal.active_cooldown_reset_at_ms.is_some() {
            let reset = signal
                .exhausted_reset_at_ms
                .or(signal.active_cooldown_reset_at_ms);
            if let Some(reset_ms) = reset {
                earliest_limited_reset = Some(
                    earliest_limited_reset.map_or(reset_ms, |prev| prev.min(reset_ms)),
                );
            }
        } else {
            any_unknown = true;
        }
    }
    if let Some(observed_at_ms) = best_available_observed {
        return QuotaAvailability {
            source,
            state: QuotaAvailabilityState::Available,
            observed_at_ms: Some(observed_at_ms),
            reset_at_ms: None,
        };
    }
    if !any_unknown {
        return QuotaAvailability {
            source,
            state: QuotaAvailabilityState::Limited,
            observed_at_ms: None,
            reset_at_ms: earliest_limited_reset,
        };
    }
    QuotaAvailability {
        source,
        state: QuotaAvailabilityState::Unknown,
        observed_at_ms: None,
        reset_at_ms: None,
    }
}

/// 可用读数的保守观测时间：取整体更新时间和所有窗口观测时间的最小值，避免旧窗口被新合并掩盖。
fn conservative_available_observed_at_ms(quota: &ProviderQuota) -> u64 {
    quota
        .windows
        .iter()
        .filter_map(|window| window.observed_at_ms)
        .fold(quota.updated_at_ms, u64::min)
}

/// 单个凭据视图处于确认耗尽时的预计重置时间（毫秒）；同一凭据有多个耗尽窗口时取最晚的。
fn view_exhausted_reset_at_ms(
    gateway: &GatewaySettings,
    view: &RelayProfile,
    quota: &ProviderQuota,
    now: u64,
) -> Option<u64> {
    let policy = shared_policy(gateway, view);
    let max_age_ms = policy
        .as_ref()
        .map_or(600, |p| p.max_age_seconds)
        .saturating_mul(1000);
    let fresh = |at: u64| at <= now && now - at <= max_age_ms;
    let mut latest: Option<u64> = None;

    let official_limit_expired = quota
        .official_limit_resets_at_ms
        .is_some_and(|reset| reset <= now);
    let official_limit_active = !official_limit_expired
        && (fresh(quota.updated_at_ms)
            || quota
                .official_limit_resets_at_ms
                .is_some_and(|reset| reset > now));
    if official_limit_active
        && (quota.official_allowed == Some(false)
            || (quota.official_limit_reached == Some(true)
                && quota.official_allowed != Some(true)))
        && let Some(reset) = quota.official_limit_resets_at_ms.filter(|&r| r > now)
    {
        latest = Some(latest.map_or(reset, |prev| prev.max(reset)));
    }

    for window in &quota.windows {
        if !fresh(window.observed_at_ms.unwrap_or(quota.updated_at_ms))
            || !window.used_percent.is_finite()
            || !(0.0..=100.0).contains(&window.used_percent)
            || window.resets_at_ms.is_some_and(|reset| reset <= now)
        {
            continue;
        }
        let cap = policy
            .as_ref()
            .and_then(|p| {
                window
                    .window_minutes
                    .and_then(|minutes| {
                        p.window_used_percent_limits
                            .get(&minutes.to_string())
                            .copied()
                    })
                    .or(p.default_used_percent_limit)
            })
            .unwrap_or(100)
            .min(100);
        if window.used_percent >= f64::from(cap)
            && let Some(reset) = window.resets_at_ms.filter(|&r| r > now)
        {
            latest = Some(latest.map_or(reset, |prev| prev.max(reset)));
        }
    }
    latest
}

/// 读取一个凭据视图在指定模型上的额度信号（只读，不推进任何轮换状态）。
fn signal_for_view(
    gateway: &GatewaySettings,
    view: &RelayProfile,
    upstream_model: &str,
    now_ms: u64,
    now_instant: Instant,
) -> CredentialQuotaSignal {
    let keys = super::key_pool::expand_keys(view);
    let mut all_keys_cooling = !keys.is_empty();
    let mut earliest_cooldown: Option<Duration> = None;
    for candidate in &keys {
        if let Some(remaining) = super::key_pool::active_quota_cooldown_remaining(
            &candidate.key.relay_id,
            &candidate.key.key_id,
            upstream_model,
            super::key_pool::RequestPurpose::General,
            now_instant,
        ) {
            earliest_cooldown = Some(
                earliest_cooldown.map_or(remaining, |prev| prev.min(remaining)),
            );
        } else {
            all_keys_cooling = false;
        }
    }
    let active_cooldown_reset_at_ms = if all_keys_cooling {
        earliest_cooldown.map(|rem| {
            let add = rem.as_millis().min(u64::MAX as u128) as u64;
            now_ms.saturating_add(add)
        })
    } else {
        None
    };

    let confirmed_available = confirmed_quota_available_at(gateway, view, now_ms);
    let confirmed_exhausted = is_view_quota_exhausted_at(gateway, view, now_ms);
    let quota = quota_for_relay(view);
    let available_observed_at_ms = if confirmed_available {
        quota.as_ref().map(conservative_available_observed_at_ms)
    } else {
        None
    };
    let exhausted_reset_at_ms = if confirmed_exhausted {
        quota
            .as_ref()
            .and_then(|reading| view_exhausted_reset_at_ms(gateway, view, reading, now_ms))
    } else {
        None
    };
    CredentialQuotaSignal {
        confirmed_available,
        confirmed_exhausted,
        available_observed_at_ms,
        exhausted_reset_at_ms,
        active_cooldown_reset_at_ms,
    }
}

/// 纯只读预览：评估网关模式下 Codex 指定模型的额度可用性（不推进轮换 / 权重 / 会话固定）。
pub fn evaluate_gateway_availability_at(
    gateway: &GatewaySettings,
    requested_model: &str,
    now_ms: u64,
    now_instant: Instant,
) -> QuotaAvailability {
    let scoped = gateway.for_agent(&crate::tools::ToolId::Codex);
    let Some(binding) = scoped.active_binding(&crate::tools::ToolId::Codex) else {
        return QuotaAvailability {
            source: QuotaAvailabilitySource::Gateway,
            state: QuotaAvailabilityState::Unknown,
            observed_at_ms: None,
            reset_at_ms: None,
        };
    };
    let targets = super::route::preview_binding_model_targets(&scoped, binding, requested_model);
    let mut signals = Vec::new();
    for (relay, upstream_model) in &targets {
        for view in relay.credential_views() {
            signals.push(signal_for_view(
                &scoped,
                &view,
                upstream_model,
                now_ms,
                now_instant,
            ));
        }
    }
    evaluate_credential_signals(QuotaAvailabilitySource::Gateway, &signals)
}

/// 纯只读评估：评估单个直连供应商的额度可用性。
pub fn evaluate_relay_availability_at(
    relay: &RelayProfile,
    requested_model: &str,
    now_ms: u64,
    now_instant: Instant,
) -> QuotaAvailability {
    let empty_gateway = GatewaySettings::default();
    let signals = relay
        .credential_views()
        .into_iter()
        .map(|view| {
            signal_for_view(
                &empty_gateway,
                &view,
                requested_model,
                now_ms,
                now_instant,
            )
        })
        .collect::<Vec<_>>();
    evaluate_credential_signals(QuotaAvailabilitySource::Relay, &signals)
}

/// 判断单供应商是否只是 Codex 默认的纯官方直连占位配置（没有 Codex++ 管理的凭据或 API 转发）。
fn is_plain_direct_official_profile(relay: &RelayProfile) -> bool {
    relay.relay_mode == crate::settings::RelayMode::Official
        && !relay.official_mix_api_key
        && relay.api_key.trim().is_empty()
        && relay.api_keys.is_empty()
        && !relay.uses_no_auth()
        && relay.auth_contents.trim().is_empty()
        && relay.official_account_ref.trim().is_empty()
        && relay.accounts.is_empty()
}

/// 该模型会用到的账号视图（只预览，不推进轮换）。
fn gateway_candidate_views(gateway: &GatewaySettings, requested_model: &str) -> Vec<RelayProfile> {
    let scoped = gateway.for_agent(&crate::tools::ToolId::Codex);
    let Some(binding) = scoped.active_binding(&crate::tools::ToolId::Codex) else {
        return Vec::new();
    };
    super::route::preview_binding_model_targets(&scoped, binding, requested_model)
        .iter()
        .flat_map(|(relay, _)| relay.credential_views())
        .collect()
}

async fn refresh_for_availability(views: Vec<RelayProfile>, max_age_ms: u64) {
    stream::iter(views.into_iter().filter(supports))
        .for_each_concurrent(4, |view| async move {
            let _ = refresh_coordinated(&view, Some(max_age_ms), || fetch_reading(&view)).await;
        })
        .await;
}

/// `/quota/availability` 路由的完整判定逻辑：区分网关、单供应商与纯官方直连；
/// 单供应商读数超过约 60 秒时经 `refresh_coordinated` 协调刷新一次（保留在途去重与失败退避）。
pub async fn check_codex_quota_availability(
    settings: &crate::settings::BackendSettings,
    gateway_store: &GatewayStore,
    chatgpt_compat_active: bool,
    requested_model: &str,
) -> QuotaAvailability {
    let gateway_active = settings.relay_profiles_enabled
        && settings.active_relay_id == super::apply::CODEX_GATEWAY_RELAY_ID;
    if gateway_active {
        let Ok(gateway) = gateway_store.load() else {
            return QuotaAvailability {
                source: QuotaAvailabilitySource::Gateway,
                state: QuotaAvailabilityState::Unknown,
                observed_at_ms: None,
                reset_at_ms: None,
            };
        };
        // 后台轮询只在管理器进程里跑；启动器单独运行时没人刷新读数，这里按需查一次（去重与失败退避照旧）。
        refresh_for_availability(
            gateway_candidate_views(&gateway, requested_model),
            GATEWAY_AVAILABILITY_MAX_AGE_MS,
        )
        .await;
        return evaluate_gateway_availability_at(&gateway, requested_model, now_ms(), Instant::now());
    }

    let virtual_account_active = settings.chatgpt_compat_enabled || chatgpt_compat_active;
    if !settings.relay_profiles_enabled {
        return QuotaAvailability {
            source: if virtual_account_active {
                QuotaAvailabilitySource::Relay
            } else {
                QuotaAvailabilitySource::Codex
            },
            state: QuotaAvailabilityState::Unknown,
            observed_at_ms: None,
            reset_at_ms: None,
        };
    }

    let relay = settings.active_relay_profile();
    if !virtual_account_active && is_plain_direct_official_profile(&relay) {
        return QuotaAvailability {
            source: QuotaAvailabilitySource::Codex,
            state: QuotaAvailabilityState::Unknown,
            observed_at_ms: None,
            reset_at_ms: None,
        };
    }

    refresh_for_availability(relay.credential_views(), SINGLE_RELAY_AVAILABILITY_MAX_AGE_MS).await;
    evaluate_relay_availability_at(&relay, requested_model, now_ms(), Instant::now())
}

/// 启动立即预取；之后按缓存年龄和重置时间更新。
pub async fn watch(store: GatewayStore) {
    loop {
        if let Ok(gateway) = store.load() {
            prefetch(&gateway).await;
        }
        tokio::time::sleep(REFRESH_EVERY).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    fn canonical_gateway_fixture(
        relay: &RelayProfile,
    ) -> (tempfile::TempDir, super::super::store::GatewayPathTestScope) {
        let directory = tempfile::tempdir().unwrap();
        let scope = super::super::store::GatewayPathTestScope::new(directory.path());
        let mut gateway = GatewaySettings::default();
        add_subscription(&mut gateway, relay, None);
        GatewayStore::default().save(&gateway).unwrap();
        (directory, scope)
    }

    fn subscription_relay(id: &str, subject: &str) -> RelayProfile {
        use base64::Engine;
        let claims = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
            serde_json::to_vec(&json!({
                "iss": "https://auth.openai.com",
                "sub": subject,
            }))
            .unwrap(),
        );
        RelayProfile {
            id: id.to_string(),
            name: id.to_string(),
            relay_mode: crate::settings::RelayMode::Official,
            protocol: crate::settings::RelayProtocol::Responses,
            base_url: String::new(),
            api_key: String::new(),
            auth_contents: json!({
                "auth_mode": "chatgpt",
                "tokens": {
                    "id_token": format!("header.{claims}.signature"),
                    "access_token": format!("access-{id}"),
                    "refresh_token": format!("refresh-{id}"),
                    "account_id": "quota-test-workspace",
                },
            })
            .to_string(),
            ..RelayProfile::default()
        }
    }

    fn add_subscription(
        gateway: &mut GatewaySettings,
        relay: &RelayProfile,
        policy: Option<SubscriptionPolicy>,
    ) {
        gateway.providers.push(
            serde_json::from_value(json!({
                "relay": relay,
                "subscriptionPolicy": policy,
            }))
            .unwrap(),
        );
    }

    #[test]
    fn subscription_reset_rank_handles_weekly_limits_unknown_and_stale_readings() {
        let now = 10_000_000;
        let mut quota = ProviderQuota {
            updated_at_ms: now,
            windows: vec![QuotaWindow { window_minutes: Some(300), used_percent: 50.0,
                resets_at_ms: Some(now + 10_000), ..Default::default() }],
            ..Default::default()
        };
        assert_eq!(reset_priority_rank(Some(&quota), None, now), ResetRank::Known(now + 10_000));
        quota.windows.push(QuotaWindow { window_minutes: Some(10080), used_percent: 100.0,
            resets_at_ms: Some(now + 100_000), ..Default::default() });
        assert_eq!(reset_priority_rank(Some(&quota), None, now), ResetRank::Limited);
        quota.windows.pop();
        quota.windows[0].resets_at_ms = Some(now);
        assert_eq!(reset_priority_rank(Some(&quota), None, now), ResetRank::Unknown);
        quota.windows[0].resets_at_ms = Some(now + 10_000);
        quota.updated_at_ms = now - 601_000;
        assert_eq!(reset_priority_rank(Some(&quota), None, now), ResetRank::Unknown);
        assert_eq!(reset_priority_rank(None, None, now), ResetRank::Unknown);
        quota.updated_at_ms = now;
        let policy = SubscriptionPolicy { default_used_percent_limit: Some(40), ..Default::default() };
        assert_eq!(reset_priority_rank(Some(&quota), Some(&policy), now), ResetRank::Limited);
    }

    fn reading(used_percent: f64, updated_at_ms: u64, resets_at_ms: u64) -> ProviderQuota {
        ProviderQuota {
            windows: vec![QuotaWindow {
                window_minutes: Some(300),
                used_percent,
                resets_at_ms: Some(resets_at_ms),
                ..QuotaWindow::default()
            }],
            updated_at_ms,
            ..ProviderQuota::default()
        }
    }

    #[test]
    fn legacy_subscription_is_usable_without_a_policy_or_usage_reading() {
        let relay = subscription_relay("quota-legacy", "quota-legacy");
        let mut gateway = GatewaySettings::default();
        add_subscription(&mut gateway, &relay, None);
        assert!(dispatch_decision_at(&gateway, &relay, 1_000).is_ok());
        record_for_relay(&relay, reading(0.0, 1_000, 2_000));
        assert!(dispatch_decision_at(&gateway, &relay, 1_000).is_ok());
        let mut exhausted = reading(100.0, 1_000, 2_000);
        exhausted.official_allowed = Some(false);
        record_for_relay(&relay, exhausted);
        assert!(dispatch_decision_at(&gateway, &relay, 1_000).is_ok());
        let alias = subscription_relay("quota-legacy-alias", "quota-legacy");
        add_subscription(&mut gateway, &alias, Some(SubscriptionPolicy {
            default_used_percent_limit: Some(0),
            ..SubscriptionPolicy::default()
        }));
        assert!(dispatch_decision_at(&gateway, &relay, 1_000).is_ok());
        assert_eq!(dispatch_decision_at(&gateway, &alias, 1_000).unwrap_err().status, 429);
        let mut available = reading(0.0, 1_001, 2_000);
        available.windows_complete = true;
        available.official_allowed = Some(true);
        record_for_relay(&relay, available);
        gateway.providers.pop();
        gateway.providers[0].subscription_policy = Some(SubscriptionPolicy::default());
        assert!(dispatch_decision_at(&gateway, &relay, 1_001).is_ok());
        let legacy: SubscriptionPolicy = serde_json::from_value(json!({"permitted": false})).unwrap();
        assert_eq!(legacy, SubscriptionPolicy::default());
        assert!(serde_json::to_value(&legacy).unwrap().get("permitted").is_none());
    }

    #[test]
    fn zero_cap_and_reached_cap_block_even_a_fresh_official_reading() {
        let relay = subscription_relay("quota-zero", "quota-zero");
        let mut gateway = GatewaySettings::default();
        add_subscription(
            &mut gateway,
            &relay,
            Some(SubscriptionPolicy {
                default_used_percent_limit: Some(0),
                ..SubscriptionPolicy::default()
            }),
        );
        record_for_relay(&relay, reading(0.0, 1_000, 2_000));
        assert_eq!(
            dispatch_decision_at(&gateway, &relay, 1_000)
                .unwrap_err()
                .status,
            429
        );
        gateway.providers[0]
            .subscription_policy
            .as_mut()
            .unwrap()
            .default_used_percent_limit = Some(80);
        record_for_relay(&relay, reading(79.9, 1_001, 2_000));
        assert!(dispatch_decision_at(&gateway, &relay, 1_001).is_ok());
        record_for_relay(&relay, reading(80.0, 1_002, 2_000));
        assert_eq!(
            dispatch_decision_at(&gateway, &relay, 1_002)
                .unwrap_err()
                .status,
            429
        );
    }

    #[test]
    fn unknown_stale_future_and_reset_windows_require_explicit_allow() {
        let relay = subscription_relay("quota-uncertain", "quota-uncertain");
        let mut gateway = GatewaySettings::default();
        add_subscription(
            &mut gateway,
            &relay,
            Some(SubscriptionPolicy {
                unknown_usage: SubscriptionUnknownUsage::Block,
                ..SubscriptionPolicy::default()
            }),
        );
        assert_eq!(
            dispatch_decision_at(&gateway, &relay, 1_000)
                .unwrap_err()
                .status,
            503
        );
        record_for_relay(&relay, reading(20.0, 1_000, 1_000_000));
        assert!(dispatch_decision_at(&gateway, &relay, 1_000).is_ok());
        for now in [999, 601_001] {
            assert_eq!(
                dispatch_decision_at(&gateway, &relay, now)
                    .unwrap_err()
                    .status,
                503
            );
        }
        record_for_relay(&relay, reading(20.0, 1_001, 1_002));
        assert_eq!(
            dispatch_decision_at(&gateway, &relay, 1_002)
                .unwrap_err()
                .status,
            503
        );
        let policy = gateway.providers[0].subscription_policy.as_mut().unwrap();
        policy.unknown_usage = SubscriptionUnknownUsage::Allow;
        assert!(dispatch_decision_at(&gateway, &relay, 1_002).is_ok());
        record_for_relay(&relay, reading(0.0, 1_003, 2_000));
        assert!(dispatch_decision_at(&gateway, &relay, 1_003).is_ok());
        gateway.providers[0]
            .subscription_policy
            .as_mut()
            .unwrap()
            .unknown_usage = SubscriptionUnknownUsage::Block;
        gateway.providers[0]
            .subscription_policy
            .as_mut()
            .unwrap()
            .window_used_percent_limits
            .insert("10080".to_string(), 90);
        assert_eq!(
            dispatch_decision_at(&gateway, &relay, 1_003)
                .unwrap_err()
                .status,
            503
        );
    }

    #[test]
    fn separate_sessions_for_one_account_share_readings_and_strictest_cap() {
        let first = subscription_relay("quota-shared-a", "quota-shared");
        let alias = subscription_relay("quota-shared-b", "quota-shared");
        let other_member = subscription_relay("quota-other-member", "quota-other-member");
        let mut gateway = GatewaySettings::default();
        for (relay, cap) in [(&first, 90), (&alias, 80), (&other_member, 90)] {
            add_subscription(
                &mut gateway,
                relay,
                Some(SubscriptionPolicy {
                    default_used_percent_limit: Some(cap),
                    unknown_usage: SubscriptionUnknownUsage::Block,
                    ..SubscriptionPolicy::default()
                }),
            );
        }
        record_for_relay(&first, reading(81.0, 1_000, 2_000));
        assert_eq!(quota_for_relay(&first), quota_for_relay(&alias));
        for relay in [&first, &alias] {
            assert_eq!(
                dispatch_decision_at(&gateway, relay, 1_000)
                    .unwrap_err()
                    .status,
                429
            );
        }
        assert_eq!(
            dispatch_decision_at(&gateway, &other_member, 1_000)
                .unwrap_err()
                .status,
            503
        );
    }

    #[test]
    fn secondary_logins_share_window_limits_and_fallback_by_account() {
        let mut first = subscription_relay("quota-secondary", "quota-secondary-owner");
        let other = subscription_relay("quota-secondary-alias", "quota-secondary-shared");
        first.accounts.push(crate::settings::RelayAccount {
            id: "second".into(),
            name: "Second".into(),
            auth_contents: other.auth_contents.clone(),
        });
        let second = first.account_view("second").unwrap();
        let mut gateway = GatewaySettings::default();
        add_subscription(&mut gateway, &first, Some(SubscriptionPolicy {
            default_used_percent_limit: Some(80),
            unknown_usage: SubscriptionUnknownUsage::Block,
            max_age_seconds: 2,
            ..Default::default()
        }));
        add_subscription(&mut gateway, &other, Some(SubscriptionPolicy {
            default_used_percent_limit: Some(90),
            window_used_percent_limits: [("300".into(), 95)].into(),
            on_limit: SubscriptionLimitAction::ApiFallback,
            ..Default::default()
        }));
        record_for_relay(&first, reading(10.0, 1_000, 10_000));
        record_for_relay(&second, reading(85.0, 1_000, 10_000));
        for relay in [&other, &second] {
            let blocked = dispatch_decision_at(&gateway, relay, 1_001).unwrap_err();
            assert_eq!(blocked.status, 429);
            assert_eq!(blocked.action, SubscriptionLimitAction::Stop);
            assert_eq!(dispatch_decision_at(&gateway, relay, 3_001).unwrap_err().status, 503);
        }
        assert!(dispatch_decision_at(&gateway, &first, 1_001).is_ok());
        // 别名的主登录已经失效，也不能忽略其有效附加账号的显式限制。
        gateway.providers[0].relay.auth_contents.clear();
        assert_eq!(dispatch_decision_at(&gateway, &other, 1_001).unwrap_err().status, 429);
        gateway.providers[0].credentials.settings.entry("second".into()).or_default().disabled = true;
        assert!(dispatch_decision_at(&gateway, &other, 1_001).is_ok());
    }

    #[test]
    fn credential_cap_rechecks_shared_readings_without_a_prior_slot_lookup() {
        use crate::gateway::{key_pool, store::GatewayProvider};

        let mut first = subscription_relay("quota-registered", "quota-registered-primary");
        let alias = subscription_relay("quota-registered-alias", "quota-registered-second");
        first.accounts.push(crate::settings::RelayAccount {
            id: "second".into(),
            name: "Second".into(),
            auth_contents: alias.auth_contents.clone(),
        });
        let mut provider = GatewayProvider::new(first, "login:chatgpt");
        key_pool::register_provider(&provider);
        let keys = key_pool::expand_keys(&provider.relay);
        // 只有别名读过额度，候选排队后才新增单账号的硬上限。
        record_for_relay(&alias, reading(85.0, now_ms(), now_ms() + 60_000));
        provider.credentials.settings.entry("second".into()).or_default().used_percent_limit = Some(80);
        key_pool::register_provider(&provider);
        assert_eq!(key_pool::retry_blocked(&keys[0].key, "model", Instant::now()), None);
        assert_eq!(key_pool::retry_blocked(&keys[1].key, "model", Instant::now()), Some("credential_quota"));
        key_pool::remove_provider(&provider.relay.id);
        forget(&alias.id);
    }

    #[test]
    fn automatic_review_only_obeys_explicit_percent_limits_including_shared_ones() {
        use super::super::key_pool::RequestPurpose;
        let first = subscription_relay("quota-review-first", "quota-review-shared");
        let other = subscription_relay("quota-review-other", "quota-review-shared");
        let mut gateway = GatewaySettings::default();
        add_subscription(&mut gateway, &first, Some(SubscriptionPolicy::default()));
        add_subscription(&mut gateway, &other, Some(SubscriptionPolicy::default()));
        record_for_relay(&first, reading(100.0, 1_000, 2_000));
        let review = |gateway: &GatewaySettings| {
            dispatch_for_at(gateway, &first, 1_001, RequestPurpose::AutoReview)
        };
        assert_eq!(dispatch_decision_at(&gateway, &first, 1_001).unwrap_err().status, 429);
        assert!(review(&gateway).is_ok());
        gateway.providers[1].subscription_policy.as_mut().unwrap().default_used_percent_limit = Some(100);
        assert_eq!(review(&gateway).unwrap_err().status, 429);
        let policy = gateway.providers[1].subscription_policy.as_mut().unwrap();
        policy.default_used_percent_limit = None;
        policy.window_used_percent_limits.insert("300".into(), 80);
        assert_eq!(review(&gateway).unwrap_err().status, 429);
    }

    #[test]
    fn auto_review_reserve_stops_general_requests_but_keeps_review_capacity() {
        use super::super::key_pool::RequestPurpose;

        let relay = subscription_relay("quota-reserve", "quota-reserve");
        let mut gateway = GatewaySettings::default();
        add_subscription(
            &mut gateway,
            &relay,
            Some(SubscriptionPolicy {
                auto_review_reserve_percent: 5,
                unknown_usage: SubscriptionUnknownUsage::Block,
                ..SubscriptionPolicy::default()
            }),
        );
        let mut quota = reading(95.0, 1_000, 2_000);
        quota.windows_complete = true;
        quota.official_allowed = Some(true);
        record_for_relay(&relay, quota);

        assert_eq!(
            dispatch_for_at(&gateway, &relay, 1_001, RequestPurpose::General)
                .unwrap_err()
                .status,
            429
        );
        assert!(dispatch_for_at(&gateway, &relay, 1_001, RequestPurpose::AutoReview).is_ok());

        gateway.providers[0]
            .subscription_policy
            .as_mut()
            .unwrap()
            .default_used_percent_limit = Some(90);
        assert_eq!(
            dispatch_for_at(&gateway, &relay, 1_001, RequestPurpose::AutoReview)
                .unwrap_err()
                .status,
            429,
            "自动审批仍遵守用户显式设置的 90% 上限"
        );
    }

    #[test]
    fn next_permitted_rejects_api_candidates_after_a_dispatch_time_cap_change() {
        let relay = subscription_relay("quota-next", "quota-next");
        let mut gateway = GatewaySettings::default();
        add_subscription(
            &mut gateway,
            &relay,
            Some(SubscriptionPolicy {
                default_used_percent_limit: Some(80),
                on_limit: SubscriptionLimitAction::NextPermitted,
                ..SubscriptionPolicy::default()
            }),
        );
        let api = RelayProfile {
            id: "quota-api".to_string(),
            relay_mode: crate::settings::RelayMode::PureApi,
            base_url: "https://example.test/v1".to_string(),
            api_key: "test-key".to_string(),
            ..RelayProfile::default()
        };
        let now = now_ms();
        record_for_relay(&relay, reading(20.0, now, u64::MAX));
        let mut planning = DispatchGate::default();
        assert!(planning.check(&gateway, &relay).is_ok());
        assert!(planning.check(&gateway, &api).is_ok());
        record_for_relay(&relay, reading(80.0, now, u64::MAX));
        let mut dispatch = DispatchGate::default();
        assert_eq!(
            dispatch.check(&gateway, &relay).unwrap_err().action,
            SubscriptionLimitAction::NextPermitted
        );
        assert_eq!(
            dispatch.check(&GatewaySettings::default(), &api).unwrap_err().status,
            403
        );
    }

    #[test]
    fn reads_grok_billing() {
        let midnight = parse_reset_date("2026-10-12").unwrap();
        let weekly = parse_grok_billing(
            &json!({"config": {
                "creditUsagePercent": 37.5,
                "currentPeriod": {"type": "USAGE_PERIOD_TYPE_WEEKLY", "end": "2026-10-12T02:17:59.504011+00:00"},
                "billingPeriodEnd": "2026-11-01T00:00:00Z",
                "onDemandCap": {"val": 10}, "onDemandUsed": {"val": 5}
            }}),
            7,
        )
        .unwrap();
        assert_eq!(
            weekly,
            ProviderQuota {
                windows: vec![QuotaWindow {
                    window_minutes: Some(10080),
                    used_percent: 37.5,
                    resets_at_ms: Some(midnight + (2 * 3600 + 17 * 60 + 59) * 1000 + 504),
                    observed_at_ms: Some(7),
                }],
                updated_at_ms: 7,
                ..ProviderQuota::default()
            },
            "按量付费不算时间窗口"
        );

        let billing_period = parse_grok_billing(
            &json!({"config": {"creditUsagePercent": 120, "billingPeriodEnd": "2026-10-05T08:00:00+08:00"}}),
            0,
        )
        .unwrap();
        assert_eq!(billing_period.windows[0].window_minutes, None);
        assert_eq!(billing_period.windows[0].used_percent, 100.0);
        assert_eq!(
            billing_period.windows[0].resets_at_ms,
            parse_reset_date("2026-10-05"),
            "带时区偏移的时间换成 UTC"
        );

        let daily = parse_grok_billing(
            &json!({"config": {"currentPeriod": {"type": "USAGE_PERIOD_TYPE_DAILY", "end": "bad"}}}),
            0,
        )
        .unwrap();
        assert_eq!(daily.windows[0].window_minutes, Some(1440));
        assert_eq!(daily.windows[0].used_percent, 0.0);
        assert_eq!(daily.windows[0].resets_at_ms, None);

        assert!(parse_grok_billing(&json!({"error": "unauthorized"}), 0).is_none());
        for bad in [
            "2026-10-12",
            "2026-10-12T25:00:00Z",
            "2026-10-12T02:17:59",
            "2026-10-12T02:17:59.Z",
        ] {
            assert_eq!(parse_rfc3339_ms(bad), None, "{bad}");
        }
    }

    #[test]
    fn reads_codex_headers() {
        let mut headers = HeaderMap::new();
        headers.insert("x-codex-primary-used-percent", "32".parse().unwrap());
        headers.insert("x-codex-primary-window-minutes", "300".parse().unwrap());
        headers.insert("x-codex-primary-reset-after-seconds", "60".parse().unwrap());
        headers.insert("x-codex-secondary-used-percent", "80.5".parse().unwrap());
        headers.insert("x-codex-secondary-window-minutes", "10080".parse().unwrap());
        let quota = from_codex_headers(&headers, 1_000).unwrap();
        assert_eq!(quota.windows.len(), 2);
        assert_eq!(quota.windows[0].window_minutes, Some(300));
        assert_eq!(quota.windows[0].resets_at_ms, Some(61_000));
        assert!(
            (remaining_at(&quota, 1_000) - 0.195).abs() < 1e-9,
            "取最紧的窗口"
        );
        assert!(
            (remaining_at(&quota, 70_000) - 0.195).abs() < 1e-9,
            "已重置5h按满额排序，仍受未重置7d限制"
        );
        assert_eq!(remaining_at(&reading(100.0, 1_000, 2_000), 2_000), 1.0);
        assert!(from_codex_headers(&HeaderMap::new(), 0).is_none());
    }

    #[test]
    fn huge_reset_values_saturate_instead_of_overflowing() {
        let mut headers = HeaderMap::new();
        headers.insert("x-codex-primary-used-percent", "5".parse().unwrap());
        headers.insert(
            "x-codex-primary-reset-after-seconds",
            "1e300".parse().unwrap(),
        );
        let quota = from_codex_headers(&headers, u64::MAX - 1).unwrap();
        assert_eq!(quota.windows[0].resets_at_ms, Some(u64::MAX));

        let usage = json!({
            "rate_limit": {
                "primary_window": { "used_percent": 1, "limit_window_seconds": 18000, "reset_at": u64::MAX },
                "secondary_window": { "used_percent": 1, "limit_window_seconds": 604800, "reset_after_seconds": u64::MAX }
            }
        });
        let quota = parse_chatgpt_usage(&usage, 1_000).unwrap();
        assert_eq!(quota.windows[0].resets_at_ms, Some(u64::MAX));
        assert_eq!(quota.windows[1].resets_at_ms, Some(u64::MAX));
    }

    #[test]
    fn forget_drops_a_deleted_providers_quota() {
        record(
            "quota-forget",
            ProviderQuota {
                windows: vec![QuotaWindow {
                    window_minutes: Some(300),
                    used_percent: 90.0,
                    resets_at_ms: None,
                    ..QuotaWindow::default()
                }],
                updated_at_ms: 0,
                ..ProviderQuota::default()
            },
        );
        assert!(get("quota-forget").is_some());
        forget("quota-forget");
        assert!(get("quota-forget").is_none());
    }

    #[test]
    fn stale_observation_cannot_replace_newer_shared_reading() {
        let key = "quota-ordering";
        record(
            key,
            ProviderQuota {
                windows: vec![QuotaWindow {
                    window_minutes: Some(300),
                    used_percent: 82.0,
                    resets_at_ms: Some(u64::MAX),
                    ..QuotaWindow::default()
                }],
                updated_at_ms: 20,
                ..ProviderQuota::default()
            },
        );
        record(
            key,
            ProviderQuota {
                windows: vec![QuotaWindow {
                    window_minutes: Some(300),
                    used_percent: 12.0,
                    resets_at_ms: Some(u64::MAX),
                    ..QuotaWindow::default()
                }],
                updated_at_ms: 10,
                ..ProviderQuota::default()
            },
        );
        assert_eq!(get(key).unwrap().updated_at_ms, 20);
        forget(key);
    }

    #[test]
    fn subscription_limit_actions_are_ordered_from_stop_to_api_fallback() {
        assert!(action_rank(&SubscriptionLimitAction::Stop)
            < action_rank(&SubscriptionLimitAction::NextPermitted));
        assert!(action_rank(&SubscriptionLimitAction::NextPermitted)
            < action_rank(&SubscriptionLimitAction::ApiFallback));
    }

    fn weekly_usage(plan: &str, now: u64) -> ProviderQuota {
        parse_chatgpt_usage(&json!({
            "plan_type": plan,
            "rate_limit": {
                "allowed": true, "limit_reached": false,
                "primary_window": { "used_percent": 20, "limit_window_seconds": 604800, "reset_at": 2000000 },
                "secondary_window": null
            }
        }), now).unwrap()
    }

    #[test]
    fn actual_windows_apply_to_rare_plus_pro_and_team_without_a_five_hour_limit() {
        for plan in ["plus", "pro", "team"] {
            let relay = subscription_relay(&format!("quota-week-{plan}"), &format!("quota-week-{plan}"));
            let mut gateway = GatewaySettings::default();
            let mut policy = SubscriptionPolicy::default();
            policy.window_used_percent_limits.insert("300".into(), 0);
            policy.window_used_percent_limits.insert("10080".into(), 80);
            add_subscription(&mut gateway, &relay, Some(policy));
            record_for_relay(&relay, reading(100.0, 999, u64::MAX));
            record_for_relay(&relay, weekly_usage(plan, 1000));
            let quota = quota_for_relay(&relay).unwrap();
            assert_eq!(quota.windows.len(), 1, "完整新库存应移除旧5h");
            assert_eq!(quota.windows[0].window_minutes, Some(10080));
            assert!(dispatch_decision_at(&gateway, &relay, 1000).is_ok(), "{plan}");
            let mut exhausted = weekly_usage(plan, 1001);
            exhausted.windows[0].used_percent = 100.0;
            record_for_relay(&relay, exhausted);
            assert_eq!(dispatch_decision_at(&gateway, &relay, 1001).unwrap_err().status, 429);
        }
    }

    #[test]
    fn empty_complete_inventory_requires_official_allowance_and_credits_do_not_grant_it() {
        let relay = subscription_relay("quota-empty-flags", "quota-empty-flags");
        let mut gateway = GatewaySettings::default();
        add_subscription(&mut gateway, &relay, Some(SubscriptionPolicy {
            unknown_usage: SubscriptionUnknownUsage::Block, ..SubscriptionPolicy::default()
        }));
        for (time, flags, status) in [
            (1000, json!({"allowed": true, "limit_reached": false}), None),
            (1001, json!({"allowed": false, "limit_reached": true}), Some(429)),
            (1002, json!({}), Some(503)),
        ] {
            let mut limit = flags;
            limit["primary_window"] = Value::Null;
            limit["secondary_window"] = Value::Null;
            let quota = parse_chatgpt_usage(&json!({"rate_limit": limit, "credits": {"unlimited": true}}), time).unwrap();
            assert_eq!(quota.credits_available, Some(true));
            record_for_relay(&relay, quota);
            assert_eq!(dispatch_decision_at(&gateway, &relay, time).err().map(|error| error.status), status);
        }
        gateway.providers[0].subscription_policy.as_mut().unwrap().unknown_usage = SubscriptionUnknownUsage::Allow;
        let mut limited = weekly_usage("pro", 1003);
        limited.official_allowed = Some(false);
        limited.credits_available = Some(true);
        record_for_relay(&relay, limited);
        assert_eq!(dispatch_decision_at(&gateway, &relay, 1003).unwrap_err().status, 429);
    }

    #[test]
    fn partial_headers_preserve_other_windows_inventory_age_and_official_flags() {
        let relay = subscription_relay("quota-merge", "quota-merge");
        let alias = subscription_relay("quota-merge-alias", "quota-merge");
        let mut full = weekly_usage("plus", 1000);
        full.windows.push(reading(30.0, 1000, u64::MAX).windows.remove(0));
        full.official_allowed = Some(false);
        record_for_relay(&relay, full);
        record_for_relay(&alias, reading(50.0, 700000, u64::MAX));
        let quota = quota_for_relay(&relay).unwrap();
        assert!(quota.windows_complete);
        assert_eq!(quota.updated_at_ms, 1000);
        assert_eq!(quota.official_allowed, Some(false));
        assert_eq!(quota.windows[0].observed_at_ms, Some(700000));
        assert_eq!(quota.windows[1].observed_at_ms, Some(1000));
        assert!(!reading_fresh(&quota, 700000, 600000, true));

        // 较早启动的完整查询不能把期间更晚的头部读数回退。
        record_for_relay(&relay, weekly_usage("plus", 699999));
        let quota = quota_for_relay(&relay).unwrap();
        assert_eq!(quota.windows[0].used_percent, 50.0);
        assert_eq!(quota.windows[0].observed_at_ms, Some(700000));
        record_for_relay(&relay, weekly_usage("plus", 700001));
        assert_eq!(quota_for_relay(&alias).unwrap().windows.len(), 1);
    }

    #[test]
    fn fresh_exhausted_window_blocks_even_when_another_observation_is_stale() {
        let relay = subscription_relay("quota-mixed-age", "quota-mixed-age");
        let mut gateway = GatewaySettings::default();
        add_subscription(&mut gateway, &relay, Some(SubscriptionPolicy {
            unknown_usage: SubscriptionUnknownUsage::Allow, ..SubscriptionPolicy::default()
        }));
        record_for_relay(&relay, weekly_usage("plus", 1000));
        record_for_relay(&relay, reading(100.0, 700000, u64::MAX));
        assert_eq!(dispatch_decision_at(&gateway, &relay, 700000).unwrap_err().status, 429);
    }

    #[test]
    fn malformed_usage_cannot_claim_a_complete_empty_inventory() {
        for limit in [
            json!({}),
            json!({"primary_window": null}),
            json!({"primary_window": [], "secondary_window": null}),
            json!({"primary_window": {"used_percent": 12}, "secondary_window": null}),
            json!({"primary_window": {"used_percent": -1, "limit_window_seconds": 18000}, "secondary_window": null}),
            json!({"primary_window": null, "secondary_window": null, "allowed": "true"}),
        ] {
            assert!(parse_chatgpt_usage(&json!({"rate_limit": limit}), 1000).is_none());
        }
    }

    #[tokio::test]
    async fn refresh_deduplicates_aliases_and_reuses_usage_without_consumption_permission() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let a = subscription_relay("quota-prefetch-a", "quota-prefetch");
        let mut b = subscription_relay("quota-prefetch-b", "quota-prefetch");
        b.official_account_ref = a.id.clone();
        let _canonical = canonical_gateway_fixture(&a);
        assert!(crate::official_login::member_uses_official_login_transport(&b));
        let calls = AtomicUsize::new(0);
        let fetch = || async {
            calls.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(20)).await;
            let now = now_ms();
            let mut quota = weekly_usage("plus", now);
            quota.windows[0].resets_at_ms = Some(now + 3_600_000);
            Ok(Some(quota))
        };
        let (first, second) = tokio::join!(
            refresh_coordinated(&a, None, fetch),
            refresh_coordinated(&b, None, fetch)
        );
        assert!(first.is_ok() && second.is_ok());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(refresh_coordinated(&b, Some(600000), fetch).await.is_ok());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(quota_for_relay(&b).unwrap().windows_complete);
        let other = subscription_relay("quota-prefetch-other", "quota-prefetch-other");
        assert!(refresh_coordinated(&other, None, fetch).await.is_ok());
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn quota_reset_does_not_reuse_a_query_already_in_flight() {
        let relay = subscription_relay("quota-after-reset", "quota-after-reset");
        let (release, wait) = tokio::sync::oneshot::channel();
        let (before, after, _) = tokio::join!(
            biased;
            refresh_coordinated(&relay, None, || async {
                wait.await.unwrap();
                Ok(Some(reading(100.0, 1_000, 60_000)))
            }),
            refresh_with_policy(&relay, None, false, || async {
                Ok(Some(reading(0.0, 2_000, 60_000)))
            }),
            async { release.send(()).unwrap() },
        );
        assert_eq!(before.unwrap().unwrap().windows[0].used_percent, 100.0);
        assert_eq!(after.unwrap().unwrap().windows[0].used_percent, 0.0);
    }

    #[tokio::test]
    async fn failed_refresh_backs_off_without_refreshing_old_data_and_manual_retry_works() {
        let relay = subscription_relay("quota-refresh-failed", "quota-refresh-failed");
        record_for_relay(&relay, weekly_usage("plus", 1000));
        let failure = || async { Err(anyhow::anyhow!("synthetic failure")) };
        assert!(refresh_coordinated(&relay, Some(600000), failure).await.is_err());
        assert!(refresh_coordinated(&relay, Some(600000), || async { panic!("must back off") }).await.is_err());
        assert_eq!(quota_for_relay(&relay).unwrap().updated_at_ms, 1000);
        assert!(refresh_coordinated(&relay, None, || async {
            Ok(Some(weekly_usage("plus", now_ms())))
        }).await.is_ok());
    }

    #[tokio::test]
    async fn failure_of_one_login_does_not_back_off_an_independent_session_of_the_same_account() {
        let first = subscription_relay("quota-session-failed", "quota-session-owner");
        let second = subscription_relay("quota-session-ok", "quota-session-owner");
        assert!(refresh_coordinated(&first, Some(600000), || async {
            Err(anyhow::anyhow!("expired native session"))
        }).await.is_err());
        assert!(refresh_coordinated(&second, Some(600000), || async {
            Ok(Some(weekly_usage("plus", now_ms())))
        }).await.is_ok());
        assert_eq!(quota_for_relay(&first), quota_for_relay(&second));
    }

    #[test]
    fn native_subscriptions_are_polled_only_when_enabled() {
        let relay = subscription_relay("native-backup-prefetch", "native-backup-owner");
        let mut gateway = GatewaySettings::default();
        add_subscription(&mut gateway, &relay, None);
        gateway.providers[0].source = "native:external".into();
        gateway.providers[0].enabled = false;
        assert!(prefetch_targets(&gateway).is_empty());
        gateway.providers[0].enabled = true;
        assert_eq!(prefetch_targets(&gateway).len(), 1);
        gateway.providers[0].source.clear();
        let mut auth: Value = serde_json::from_str(&gateway.providers[0].relay.auth_contents).unwrap();
        auth[crate::official_login::GATEWAY_OWNED_MARKER] = json!(true);
        auth[crate::official_login::NATIVE_OWNED_MARKER] = json!(true);
        gateway.providers[0].relay.auth_contents = auth.to_string();
        gateway.providers[0].enabled = false;
        assert!(prefetch_targets(&gateway).is_empty());
        gateway.providers[0].enabled = true;
        assert_eq!(prefetch_targets(&gateway).len(), 1);
        assert!(!crate::official_login::is_gateway_owned_login(&gateway.providers[0].relay));
    }

    #[tokio::test]
    async fn cancelled_refresh_releases_the_account_slot() {
        let relay = subscription_relay("quota-refresh-cancel", "quota-refresh-cancel");
        let notified = Arc::new(tokio::sync::Notify::new());
        let started = notified.clone();
        let task_relay = relay.clone();
        let task = tokio::spawn(async move {
            refresh_coordinated(&task_relay, None, || async {
                started.notify_one();
                std::future::pending::<anyhow::Result<Option<ProviderQuota>>>().await
            }).await
        });
        notified.notified().await;
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        tokio::time::timeout(Duration::from_secs(1), refresh_coordinated(&relay, None, || async {
            Ok(Some(weekly_usage("plus", now_ms())))
        })).await.unwrap().unwrap();
    }

    #[test]
    fn prefetch_uses_strictest_alias_freshness_regardless_of_order_or_permission() {
        let a = subscription_relay("quota-ttl-a", "quota-ttl");
        let mut b = subscription_relay("quota-ttl-b", "quota-ttl");
        b.official_account_ref = a.id.clone();
        let _canonical = canonical_gateway_fixture(&a);
        assert!(crate::official_login::member_uses_official_login_transport(&b));
        let mut gateway = GatewaySettings::default();
        for (relay, seconds) in [(&a, 600), (&b, 30)] {
            add_subscription(&mut gateway, relay, Some(SubscriptionPolicy {
                max_age_seconds: seconds, ..SubscriptionPolicy::default()
            }));
        }
        for _ in 0..2 {
            let targets = prefetch_targets(&gateway);
            assert_eq!(targets.len(), 1);
            assert_eq!(targets[0].1, 15000);
            gateway.providers.reverse();
        }
    }

    #[tokio::test]
    async fn successful_no_window_provider_refresh_also_has_an_automatic_ttl() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let relay = RelayProfile { id: "quota-none-ttl".into(), ..RelayProfile::default() };
        let calls = AtomicUsize::new(0);
        let fetch = || async { calls.fetch_add(1, Ordering::SeqCst); Ok(None) };
        refresh_coordinated(&relay, Some(600000), fetch).await.unwrap();
        refresh_coordinated(&relay, Some(600000), fetch).await.unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        refresh_coordinated(&relay, None, fetch).await.unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn parses_chatgpt_usage_and_copilot_user() {
        assert_eq!(weekly_usage("free", 1000).plan_type.as_deref(), Some("free"));
        let usage = json!({
            "plan_type": "pro",
            "rate_limit": {
                "primary_window": { "used_percent": 12, "limit_window_seconds": 18000, "reset_at": 1_700_000_000 },
                "secondary_window": null
            }
        });
        let quota = parse_chatgpt_usage(&usage, 0).unwrap();
        assert_eq!(quota.windows.len(), 1);
        assert_eq!(quota.windows[0].window_minutes, Some(300));
        assert_eq!(quota.windows[0].resets_at_ms, Some(1_700_000_000_000));

        let user = json!({
            "quota_reset_date": "2026-11-01",
            "quota_snapshots": { "premium_interactions": { "percent_remaining": 75.0, "unlimited": false } }
        });
        let quota = parse_copilot_user(&user, 0).unwrap();
        assert_eq!(quota.windows[0].used_percent, 25.0);
        assert_eq!(quota.windows[0].window_minutes, None);
        assert_eq!(
            quota.windows[0].resets_at_ms,
            Some(1_793_491_200_000),
            "2026-11-01T00:00:00Z"
        );
        let unlimited =
            json!({ "quota_snapshots": { "premium_interactions": { "unlimited": true } } });
        assert!(parse_copilot_user(&unlimited, 0).is_none());
    }

    #[test]
    fn runtime_official_limit_reached_blocks_immediately_honors_policy_aliases_and_recovers_on_refresh() {
        let a = subscription_relay("quota-rt-a", "quota-rt-scope-a");
        let a_alias = subscription_relay("quota-rt-a-alias", "quota-rt-scope-a");
        let b = subscription_relay("quota-rt-b", "quota-rt-scope-b");
        let api = RelayProfile {
            id: "quota-rt-api".into(),
            name: "API Fallback".into(),
            ..RelayProfile::default()
        };

        let mut gateway = GatewaySettings::default();
        let next_policy = SubscriptionPolicy {
            on_limit: SubscriptionLimitAction::NextPermitted,
            unknown_usage: SubscriptionUnknownUsage::Allow,
            max_age_seconds: 300,
            ..SubscriptionPolicy::default()
        };
        add_subscription(&mut gateway, &a, Some(next_policy.clone()));
        add_subscription(&mut gateway, &a_alias, Some(next_policy.clone()));
        add_subscription(&mut gateway, &b, Some(next_policy));
        add_subscription(&mut gateway, &api, None);

        // 模拟 A 缓存里仍是健康可用的读数。
        let before_ms = now_ms();
        record_for_relay(&a, weekly_usage("plus", before_ms));
        assert!(dispatch_decision(&gateway, &a).is_ok());

        // 运行时上游返回 usage_limit_reached（3600 秒重置）：应立即阻断 A 及其同账号别名。
        record_official_limit_reached(&a, Some(Duration::from_secs(3600)));
        let err_a = dispatch_decision(&gateway, &a).unwrap_err();
        assert_eq!(err_a.status, 429);
        assert_eq!(err_a.action, SubscriptionLimitAction::NextPermitted);
        assert_eq!(dispatch_decision(&gateway, &a_alias).unwrap_err().status, 429);

        // NextPermitted 边界：跳过 A 后允许订阅 B，但禁止回退到 API 供应商。
        let mut gate = DispatchGate::default();
        assert!(gate.check(&gateway, &a).is_err());
        assert!(gate.check(&gateway, &b).is_ok());
        assert_eq!(gate.check(&gateway, &api).unwrap_err().status, 403);

        // windows_complete=false 确保后台刷新不会因缓存新鲜而跳过权威 wham/usage 查询。
        let marked = quota_for_relay(&a).unwrap();
        assert!(!marked.windows_complete);
        assert!(!reading_fresh(&marked, marked.updated_at_ms, 300_000, true));

        // 较早启动的在途 wham/usage 不能覆盖更新的运行时受限记录。
        record_for_relay(&a, weekly_usage("plus", marked.updated_at_ms.saturating_sub(1)));
        assert_eq!(dispatch_decision(&gateway, &a).unwrap_err().status, 429);

        // 达到重置时间后运行时受限标记自动失效（回落未知策略）。
        let after_reset = marked.official_limit_resets_at_ms.unwrap() + 1;
        assert!(dispatch_decision_at(&gateway, &a, after_reset).is_ok());

        // 更晚的完整 wham/usage 刷新返回可用后立即解除受限。
        let fresh_ms = marked.updated_at_ms.saturating_add(10);
        let mut recovered = weekly_usage("plus", fresh_ms);
        recovered.windows[0].resets_at_ms = Some(fresh_ms + 3_600_000);
        record_for_relay(&a, recovered);
        assert!(dispatch_decision_at(&gateway, &a, fresh_ms).is_ok());
        assert!(quota_for_relay(&a).unwrap().official_limit_resets_at_ms.is_none());

        forget(&a.id);
        forget(&a_alias.id);
        forget(&b.id);
    }

    #[test]
    fn authoritative_quota_recovery_clears_stale_key_pool_quota_cooldown_only() {
        use crate::gateway::key_pool::{self, FailureClass, KeyRef, RequestPurpose};

        let sub = subscription_relay("q3914-kp-clear", "q3914-kp-clear-scope");
        let alias = subscription_relay("q3914-kp-clear-alias", "q3914-kp-clear-scope");
        let key_main = KeyRef {
            relay_id: sub.id.clone(),
            key_id: key_pool::OFFICIAL_KEY_ID.to_string(),
            fingerprint: 0,
            purpose: RequestPurpose::General,
        };
        let key_alias = KeyRef {
            relay_id: alias.id.clone(),
            key_id: key_pool::OFFICIAL_KEY_ID.to_string(),
            fingerprint: 0,
            purpose: RequestPurpose::General,
        };
        let key_review = KeyRef {
            purpose: RequestPurpose::AutoReview,
            ..key_main.clone()
        };

        // 先建立别名映射，再模拟主账号与别名分别进入 1 小时默认额度冷却，同时对另一模型记普通 429 限流。
        let before = now_ms();
        record_for_relay(&sub, weekly_usage("plus", before));
        record_for_relay(&alias, weekly_usage("plus", before));

        let failed_at = Instant::now();
        key_pool::record_failure(
            &key_main,
            "gpt-5",
            &FailureClass::QuotaExhausted { reset_after: None },
            failed_at,
        );
        key_pool::record_failure(
            &key_alias,
            "gpt-5",
            &FailureClass::QuotaExhausted { reset_after: None },
            failed_at,
        );
        key_pool::record_failure(
            &key_main,
            "gpt-5-mini",
            &FailureClass::RateLimited {
                retry_after: Some(Duration::from_secs(120)),
            },
            failed_at,
        );
        key_pool::record_failure(
            &key_review,
            "gpt-5",
            &FailureClass::QuotaExhausted { reset_after: None },
            failed_at,
        );
        assert!(key_pool::cooling_remaining(&key_main, "gpt-5", Instant::now()).is_some());
        assert!(key_pool::cooling_remaining(&key_alias, "gpt-5", Instant::now()).is_some());

        // 权威 wham/usage 确认额度恢复可用：应清除主账号和同账号别名的普通通道额度冷却，
        // 但不得清除普通 429 限流和自动审批通道冷却。
        let recovered_ms = now_ms();
        let mut recovered = weekly_usage("plus", recovered_ms);
        recovered.windows[0].used_percent = 0.0;
        recovered.windows[0].resets_at_ms = Some(recovered_ms + 18_000_000);
        record_for_relay(&sub, recovered);

        let check_now = Instant::now();
        assert!(
            key_pool::cooling_remaining(&key_main, "gpt-5", check_now).is_none(),
            "权威刷新确认可用后应清除遗留的额度耗尽冷却"
        );
        assert!(
            key_pool::cooling_remaining(&key_alias, "gpt-5", check_now).is_none(),
            "同账号别名的额度冷却也应一并清除"
        );
        assert!(
            key_pool::cooling_remaining(&key_main, "gpt-5-mini", check_now).is_some(),
            "普通 429 限流冷却不得被误清"
        );
        assert!(
            key_pool::cooling_remaining(&key_review, "gpt-5", check_now).is_some(),
            "自动审批通道的冷却不得被误清"
        );

        key_pool::reset(&sub.id);
        key_pool::reset(&alias.id);
        forget(&sub.id);
        forget(&alias.id);
    }

    #[test]
    fn quota_recovery_keeps_known_reset_and_other_relay_keys_cooling() {
        use crate::gateway::key_pool::{self, FailureClass, KeyRef, RequestPurpose};
        let exhausted = |relay: &str, key: &str, reset_after| {
            let key = KeyRef {
                relay_id: relay.to_string(),
                key_id: key.to_string(),
                fingerprint: 0,
                purpose: RequestPurpose::General,
            };
            key_pool::record_failure(&key, "gpt-5", &FailureClass::QuotaExhausted { reset_after }, Instant::now());
            key
        };
        let healthy = || {
            let mut quota = weekly_usage("plus", now_ms());
            quota.windows[0].used_percent = 0.0;
            quota.windows[0].resets_at_ms = Some(now_ms() + 18_000_000);
            quota
        };

        // 上游说了两小时后重置（可能只是这个模型的限额）：总额度正常也不能提前解除。
        let sub = subscription_relay("q3914-known-reset", "q3914-known-reset-scope");
        let known = exhausted(&sub.id, key_pool::OFFICIAL_KEY_ID, Some(Duration::from_secs(7_200)));
        record_for_relay(&sub, healthy());
        assert!(key_pool::cooling_remaining(&known, "gpt-5", Instant::now()).is_some());

        // 中转站的读数只代表发出请求的那个 Key。
        let relay = RelayProfile { id: "q3914-multi-key".to_string(), ..RelayProfile::default() };
        let other = exhausted(&relay.id, key_pool::PRIMARY_KEY_ID, None);
        record_for_relay(&relay, healthy());
        assert!(key_pool::cooling_remaining(&other, "gpt-5", Instant::now()).is_some());

        for id in [&sub.id, &relay.id] {
            key_pool::reset(id);
            forget(id);
        }
    }
}
