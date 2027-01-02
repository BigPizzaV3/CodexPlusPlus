//! 用量统计：每个请求结束时按「日期 × Agent × 供应商 × 模型」累加，存在 `<状态目录>/gateway-usage.json`。
//!
//! 请求日志会被裁剪到 1MB 左右，撑不起 30 天 / 全部的统计，所以单独存按天汇总的数字（不含请求内容）。
//! 统计覆盖经过 Codex++ 的全部流量：网关里的 Agent 按自己的名字，Codex 自己的请求记为 `codex`。

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Mutex, mpsc};

use anyhow::Context;
use serde::{Deserialize, Serialize};
use time::{Date, Duration, format_description::well_known::Iso8601};

use crate::gateway::store::{GatewayProvider, GatewaySettings, GatewayStore, ProviderPrice, ProviderPriceArchive};
use crate::request_log::{RequestLogEntry, input_including_cache};

pub mod sessions;

const USAGE_FILE: &str = "gateway-usage.json";
const UNDATED_USAGE_DAY: &str = "1970-01-01";
const MAX_CHART_DAYS: i64 = 3700;

/// 一组请求的累计数字。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageCounts {
    #[serde(default)]
    pub calls: u64,
    #[serde(default)]
    pub errors: u64,
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    /// 输入里命中缓存的部分（已包含在 `input_tokens` 里）。
    #[serde(default)]
    pub cached_tokens: u64,
    /// 输入里写入缓存的部分（已包含在 `input_tokens` 里）。
    #[serde(default)]
    pub cache_write_tokens: u64,
    /// 有多少请求明确上报了缓存读取字段。缺失时前端显示未知。
    #[serde(default, skip_serializing_if = "is_zero")]
    pub cached_tokens_known_calls: u64,
    /// 这些明确上报缓存读取字段的请求的输入 token 总数，用作缓存命中率分母。
    #[serde(default, skip_serializing_if = "is_zero")]
    pub cached_tokens_known_input_tokens: u64,
    /// 有多少请求明确上报了缓存写入字段。缺失时前端显示未知。
    #[serde(default, skip_serializing_if = "is_zero")]
    pub cache_write_known_calls: u64,
    /// 推理 token（已包含在 `output_tokens` 里）。
    #[serde(default)]
    pub reasoning_tokens: u64,
    /// 记了耗时的请求的总耗时（毫秒）；旧数据没有，平均耗时只按 `timed_calls` 算。
    #[serde(default)]
    pub duration_ms: u64,
    #[serde(default)]
    pub timed_calls: u64,
    /// 其中成功的生图请求（生图一般不返回 token，只能按次数看）。
    #[serde(default, skip_serializing_if = "is_zero")]
    pub images: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_metered_calls: Option<u64>,
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

impl UsageCounts {
    fn normalize_cached_input(&mut self) {
        self.input_tokens = input_including_cache(self.input_tokens, self.cached_tokens);
        // `cached_tokens_known_calls` was persisted before its input-token
        // denominator was added.  Those rows otherwise combine the old
        // cached-token numerator with only the new requests' denominator and
        // can display a hit rate above 100%.
        if self.cached_tokens_known_calls > 0 && self.cached_tokens_known_input_tokens == 0 {
            self.cached_tokens_known_input_tokens = self.input_tokens;
        }
    }

    fn add(&mut self, other: &UsageCounts) {
        self.calls += other.calls;
        self.errors += other.errors;
        self.input_tokens = self.input_tokens.saturating_add(other.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
        self.cached_tokens = self.cached_tokens.saturating_add(other.cached_tokens);
        self.cache_write_tokens = self
            .cache_write_tokens
            .saturating_add(other.cache_write_tokens);
        self.cached_tokens_known_calls = self
            .cached_tokens_known_calls
            .saturating_add(other.cached_tokens_known_calls);
        self.cached_tokens_known_input_tokens = self
            .cached_tokens_known_input_tokens
            .saturating_add(other.cached_tokens_known_input_tokens);
        self.cache_write_known_calls = self
            .cache_write_known_calls
            .saturating_add(other.cache_write_known_calls);
        self.reasoning_tokens += other.reasoning_tokens;
        self.duration_ms += other.duration_ms;
        self.timed_calls += other.timed_calls;
        self.images += other.images;
        if let Some(metered) = other.token_metered_calls {
            self.token_metered_calls = Some(self.token_metered_calls.unwrap_or(0) + metered);
        }
    }
}

/// 某一天里某个 Agent 经某个供应商用某个模型的累计。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageRow {
    pub agent: String,
    pub provider_id: String,
    /// 发出请求时的登录身份摘要。旧数据和普通 API 供应商无需该字段。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_identity: Option<String>,
    pub provider: String,
    pub model: String,
    /// 请求实际使用的服务档位（如 `priority`，空串表示标准档位，#3065）。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub service_tier: String,
    #[serde(flatten)]
    pub counts: UsageCounts,
    /// 不认识的字段（更新版本加的统计项）原样保留：回滚后这一版继续累加时不把它们丢掉。
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct UsageFile {
    #[serde(default)]
    version: u32,
    /// `YYYY-MM-DD`（本地日期）→ 当天各组合的累计。
    #[serde(default)]
    days: BTreeMap<String, Vec<UsageRow>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    hourly: BTreeMap<String, BTreeMap<u8, UsageCounts>>,
    /// 不认识的顶层字段原样保留。
    #[serde(flatten)]
    extra: serde_json::Map<String, serde_json::Value>,
}

#[derive(Debug, Clone)]
pub struct UsageStore {
    pub path: PathBuf,
}

impl Default for UsageStore {
    fn default() -> Self {
        Self {
            path: crate::paths::default_app_state_dir().join(USAGE_FILE),
        }
    }
}

impl UsageStore {
    pub fn at(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// 入队前取共享锁、记账后释放。清空取独占锁，等所有进程此前已收下的请求写完。
    /// 和实际改写 JSON 的独占锁分开，平时入队不必等前一笔的 fsync。
    fn pending_lock(&self, clear: bool) -> anyhow::Result<PendingLock> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(self.path.with_added_extension("pending.lock"))?;
        if clear {
            fs2::FileExt::lock_exclusive(&file)?;
        } else {
            fs2::FileExt::lock_shared(&file)?;
        }
        Ok(PendingLock(file))
    }

    fn load(&self) -> anyhow::Result<UsageFile> {
        match std::fs::read_to_string(&self.path) {
            Ok(text) if text.trim().is_empty() => Ok(UsageFile::default()),
            Ok(text) => {
                let mut file: UsageFile = serde_json::from_str(&text)
                    .with_context(|| format!("无法解析 {}", self.path.display()))?;
                // 旧数据按日行和小时桶分别校正，避免汇总或追加新请求后被其他行的普通输入掩盖。
                for row in file.days.values_mut().flatten() {
                    row.counts.normalize_cached_input();
                }
                for counts in file.hourly.values_mut().flat_map(|hours| hours.values_mut()) {
                    counts.normalize_cached_input();
                }
                Ok(file)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(UsageFile::default()),
            Err(error) => Err(error).with_context(|| format!("无法读取 {}", self.path.display())),
        }
    }

    fn save(&self, file: &UsageFile) -> anyhow::Result<()> {
        let mut file = file.clone();
        file.version = 1;
        let text = serde_json::to_string(&file)?;
        crate::settings::atomic_write(&self.path, text.as_bytes())
            .with_context(|| format!("无法写入 {}", self.path.display()))
    }

    /// 记一个请求。`day` 是本地日期 `YYYY-MM-DD`。
    pub fn record(&self, day: &str, mut row: UsageRow) -> anyhow::Result<()> {
        // 直接传入日记录的旧调用者没有请求上下文。只使用同目录、同名的当前账号补齐身份。
        let store = GatewayStore::at(self.path.with_file_name(super::store::STORE_FILE));
        if row.account_identity.is_none() && !row.provider_id.is_empty() && store.path.is_file()
            && let Ok(gateway) = store.load()
            && let Some(provider) = gateway.provider(&row.provider_id)
            && provider.relay.name == row.provider
        {
            row.account_identity = super::credentials::account_fingerprint(&provider.relay);
        }
        self.record_at(day, None, row)
    }

    fn record_at(&self, day: &str, hour: Option<u8>, mut row: UsageRow) -> anyhow::Result<()> {
        row.counts.normalize_cached_input();
        let _guard = crate::settings::lock_json_file(&self.path)?;
        let mut file = self.load()?;
        if let Some(hour) = hour {
            file.hourly
                .entry(day.to_string())
                .or_default()
                .entry(hour)
                .or_default()
                .add(&row.counts);
            while file.hourly.len() > 2 {
                file.hourly.pop_first();
            }
        }
        let rows = file.days.entry(day.to_string()).or_default();
        match rows.iter_mut().find(|known| {
            known.agent == row.agent
                && known.provider_id == row.provider_id
                && known.account_identity == row.account_identity
                && known.model == row.model
                && known.service_tier == row.service_tier
        }) {
            Some(known) => {
                known.counts.add(&row.counts);
                known.provider = row.provider;
            }
            None => rows.push(row),
        }
        self.save(&file)
    }

    /// 清空全部用量统计。
    pub fn clear(&self) -> anyhow::Result<()> {
        let _pending = self.pending_lock(true)?;
        let _guard = crate::settings::lock_json_file(&self.path)?;
        self.save(&UsageFile::default())
    }

    /// 汇总 `days` 天（含今天；None 表示全部）的用量。`today` 是本地日期。
    pub fn summary(
        &self,
        today: &str,
        days: Option<u32>,
        gateway: &GatewaySettings,
    ) -> anyhow::Result<UsageSummary> {
        self.summary_with_catalog(today, days, gateway, None)
    }

    /// 同 [`Self::summary`]，但供应商现价、存档价都拿不到时按公开价格表（models.dev）兜底估算，
    /// 让旧版（2.9.5 之前）就已退出、没有价格存档的账号的历史用量也能显示费用（#3464）。
    pub fn summary_with_catalog(
        &self,
        today: &str,
        days: Option<u32>,
        gateway: &GatewaySettings,
        catalog: Option<&crate::model_pricing::PriceCatalog>,
    ) -> anyhow::Result<UsageSummary> {
        let catalog = catalog.map(|catalog| std::sync::Arc::new(catalog.clone()));
        self.summary_with_fallback(today, days, gateway, move || catalog.clone())
    }

    /// 同 [`Self::summary_with_catalog`]，但价格表按需提供：`fallback` 在整个汇总过程中最多调用
    /// 一次，且只有目标 `days` 窗口内真的出现「已删除且无价格存档」的供应商行才会调用——调用方
    /// 可以放心在里面读盘甚至触发预热，没有兜底需求时零开销（#3464）。
    pub fn summary_with_fallback(
        &self,
        today: &str,
        days: Option<u32>,
        gateway: &GatewaySettings,
        mut fallback: impl FnMut() -> Option<std::sync::Arc<crate::model_pricing::PriceCatalog>>,
    ) -> anyhow::Result<UsageSummary> {
        let file = self.load()?;
        let today_date = Date::parse(today, &Iso8601::DATE)?;
        let first = days.map(|days| {
            today_date.saturating_sub(Duration::days(i64::from(days.saturating_sub(1))))
        });
        let mut summary = UsageSummary::default();
        if days == Some(1) {
            summary.hours = Some(
                file.hourly
                    .get(today)
                    .into_iter()
                    .flatten()
                    .map(|(&hour, &counts)| UsageHour { hour, counts })
                    .collect(),
            );
        }
        let mut dated_counts = BTreeMap::new();
        // 每个供应商及身份只解析一次，多个日期、模型和档位复用同一价格来源。
        let mut providers = BTreeMap::new();
        // 公开价格表兜底的按模型查询缓存：多天多行重复模型不再反复线性扫全表。
        let mut fallback_price_cache: std::collections::HashMap<&str, Option<ProviderPrice>> =
            std::collections::HashMap::new();
        // 公开价格表按需解析：窗口内真的遇到「已删除且无价格存档」的行才调用一次 fallback，
        // 没有兜底需求时调用方提供的闭包根本不会执行（读盘/预热零开销）。
        let mut catalog: Option<Option<std::sync::Arc<crate::model_pricing::PriceCatalog>>> = None;
        for (day, rows) in &file.days {
            if rows.is_empty() {
                continue;
            }
            // 旧版本可能把零时间戳按本地时区记在纪元当天或前一天。
            let date = match day.as_str() {
                UNDATED_USAGE_DAY | "1969-12-31" => None,
                _ => Date::parse(day, &Iso8601::DATE)
                    .ok()
                    .filter(|date| date.to_string() == *day),
            };
            match date {
                Some(date) if date > today_date || first.is_some_and(|first| date < first) => {
                    continue;
                }
                None if first.is_some() => continue,
                _ => {}
            }
            let mut counts = UsageCounts::default();
            for row in rows {
                counts.add(&row.counts);
                summary.totals.add(&row.counts);
                let identity = row.account_identity.as_deref();
                let provider = providers
                    .entry((row.provider_id.as_str(), identity))
                    .or_insert_with(|| UsageProvider::resolve(gateway, &row.provider_id, identity));
                let price = provider.price_for(&row.model, || {
                    let catalog = catalog.get_or_insert_with(|| fallback()).as_deref();
                    fallback_price_cache
                        .entry(row.model.as_str())
                        .or_insert_with(|| public_price_for(catalog, &row.model))
                        .clone()
                });
                let effective_price = price.and_then(|p| p.for_service_tier(Some(&row.service_tier)));
                let price = effective_price.as_ref();
                let provider_label = provider.active
                    .filter(|current| row.account_identity.is_none()
                        && !current.source.starts_with("login:")
                        && super::accounts::relay_account_kind(&current.relay).is_none())
                    .map(|current| current.relay.name.trim()).filter(|name| !name.is_empty())
                    .unwrap_or(row.provider.as_str());
                add_group(
                    &mut summary.by_agent,
                    &row.agent,
                    &row.agent,
                    &row.counts,
                    price,
                );
                let group = add_group(
                    &mut summary.by_provider,
                    &provider.key,
                    provider_label,
                    &row.counts,
                    price,
                );
                if provider.active.is_some() && provider.key != row.provider_id {
                    group.active_provider_id.get_or_insert_with(|| row.provider_id.clone());
                }
                add_group(
                    &mut summary.by_model,
                    &row.model,
                    &row.model,
                    &row.counts,
                    price,
                );
                if let Some(price) = price {
                    add_cost(&mut summary.costs, price, &row.counts);
                }
                if date.is_none() {
                    continue;
                }
                summary.daily_routes.push(UsageRouteDay {
                    date: day.clone(),
                    agent: row.agent.clone(),
                    provider_id: provider.key.clone(),
                    provider: provider_label.to_string(),
                    model: row.model.clone(),
                    counts: row.counts,
                });
            }
            if let Some(date) = date {
                dated_counts.insert(date, counts);
            }
        }
        // 「全部」的图表截止到最近一个有记录的日期。
        let chart_last = if first.is_none() {
            dated_counts
                .last_key_value()
                .map_or(today_date, |(&date, _)| date)
        } else {
            today_date
        };
        let chart_first = first
            .or_else(|| dated_counts.first_key_value().map(|(&date, _)| date))
            .unwrap_or(chart_last)
            .max(chart_last.saturating_sub(Duration::days(MAX_CHART_DAYS - 1)));
        summary.days = std::iter::successors(Some(chart_first), |date| date.next_day())
            .take_while(|date| *date <= chart_last)
            .map(|date| UsageDay {
                date: date.to_string(),
                counts: dated_counts.get(&date).copied().unwrap_or_default(),
            })
            .collect();
        if let (Some(first), Some(last)) =
            (summary.daily_routes.first(), summary.daily_routes.last())
        {
            summary.observed_date_range = Some(UsageDateRange {
                first: first.date.clone(),
                last: last.date.clone(),
            });
        }
        for groups in [
            &mut summary.by_agent,
            &mut summary.by_provider,
            &mut summary.by_model,
        ] {
            groups.sort_by(|left, right| {
                right.counts.input_tokens.saturating_add(right.counts.output_tokens)
                    .cmp(&left.counts.input_tokens.saturating_add(left.counts.output_tokens))
                    .then(right.counts.calls.cmp(&left.counts.calls))
            });
        }
        Ok(summary)
    }
}

struct PendingLock(std::fs::File);

impl Drop for PendingLock {
    fn drop(&mut self) {
        let _ = fs2::FileExt::unlock(&self.0);
    }
}

fn add_group<'a>(
    groups: &'a mut Vec<UsageGroup>,
    key: &str,
    label: &str,
    counts: &UsageCounts,
    price: Option<&ProviderPrice>,
) -> &'a mut UsageGroup {
    let index = match groups.iter().position(|group| group.key == key) {
        Some(index) => index,
        None => {
            groups.push(UsageGroup {
                key: key.to_string(),
                label: label.to_string(),
                ..UsageGroup::default()
            });
            groups.len() - 1
        }
    };
    let group = &mut groups[index];
    group.counts.add(counts);
    if let Some(price) = price {
        add_cost(&mut group.costs, price, counts);
    }
    group
}

/// 一条请求按供应商里填的价格估算的费用；没填价格或没有 token 时为空。
pub fn entry_cost(entry: &RequestLogEntry, gateway: &GatewaySettings) -> Option<UsageCost> {
    let usage = entry.usage.as_ref()?;
    let input_tokens = input_including_cache(usage.input_tokens, usage.cached_tokens);
    if input_tokens == 0 && usage.output_tokens == 0 {
        return None;
    }
    let provider = UsageProvider::resolve(gateway, &entry.relay_id, entry.account_identity.as_deref());
    let price = provider.price_for(entry.usage_model(), || None)?;
    let effective = price.for_service_tier(usage.service_tier.as_deref())?;
    let counts = UsageCounts {
        input_tokens,
        output_tokens: usage.output_tokens,
        cached_tokens: usage.cached_tokens,
        cache_write_tokens: usage.cache_write_tokens,
        ..UsageCounts::default()
    };
    let mut costs = Vec::new();
    add_cost(&mut costs, &effective, &counts);
    costs.pop()
}

/// 登录账号只匹配同一身份的现价或存档，绝不借用短 id 后来所有者的价格。
struct UsageProvider<'a> {
    key: String,
    active: Option<&'a GatewayProvider>,
    archive: Option<&'a ProviderPriceArchive>,
}

impl<'a> UsageProvider<'a> {
    fn resolve(gateway: &'a GatewaySettings, id: &str, identity: Option<&str>) -> Self {
        let current = gateway.provider(id);
        if let Some(identity) = identity {
            let key = super::credentials::account_usage_key(id, identity);
            let active = current.filter(|provider| {
                provider.relay.credential_views().iter().any(|view| {
                    super::credentials::account_fingerprint(view).as_deref() == Some(identity)
                })
            });
            return Self { archive: gateway.forgotten_prices.get(&key), key, active };
        }
        // 旧记录缺身份。短 id 复用后保留第一次删除时的价格和原名，不猜测它属于新账号。
        let archive = gateway.forgotten_prices.get(id);
        let has_login = current.is_some_and(|provider| {
            super::credentials::login_kind(&provider.relay).is_some()
        });
        let archived_login = archive.is_some() && gateway.forgotten_prices.keys()
            .any(|key| super::credentials::usage_identity(id, key).is_some());
        if has_login || archived_login {
            return Self {
                key: super::credentials::account_usage_key(id, "legacy"),
                active: current.filter(|_| archive.is_none()),
                archive,
            };
        }
        Self { key: id.to_owned(), active: current, archive }
    }

    /// 仅在没有在用供应商和价格存档时查公开价，保留用户清空单价以关闭估算的选择。
    fn price_for(&self, model: &str, fallback: impl FnOnce() -> Option<ProviderPrice>) -> Option<ProviderPrice> {
        if let Some(provider) = self.active {
            return provider.price_for(model).cloned();
        }
        if let Some(archive) = self.archive
            && (archive.price.is_some() || !archive.model_prices.is_empty())
        {
            return archive.price_for(model).cloned();
        }
        fallback()
    }
}

/// 按公开价格表（models.dev）兜底查一个模型的估算价格；表格没给或没传时为空。
/// 查询不带供应商地址：退出后没有原地址可对，走价格表按模型名的全表匹配。
fn public_price_for(
    catalog: Option<&crate::model_pricing::PriceCatalog>,
    model: &str,
) -> Option<ProviderPrice> {
    let matched = catalog?.lookup("", model)?;
    Some(ProviderPrice {
        currency: matched.currency,
        input: matched.input,
        cached_input: matched.cached_input,
        output: matched.output,
        ..ProviderPrice::default()
    })
}

/// 按每百万 token 的价格估算费用：未命中缓存的输入、命中缓存的输入、输出分别计价。
fn add_cost(costs: &mut Vec<UsageCost>, price: &ProviderPrice, counts: &UsageCounts) {
    let uncached = counts
        .input_tokens
        .saturating_sub(counts.cached_tokens)
        .saturating_sub(counts.cache_write_tokens) as f64;
    let amount = (uncached * price.input
        + counts.cached_tokens as f64 * price.cached_input
        // ProviderPrice has no cache-write rate yet. Keep the existing input
        // rate for this component so adding the new telemetry does not change
        // existing cost estimates.
        + counts.cache_write_tokens as f64 * price.input
        + counts.output_tokens as f64 * price.output)
        / 1_000_000.0;
    let currency = if price.currency.trim().is_empty() {
        "USD".to_string()
    } else {
        price.currency.trim().to_ascii_uppercase()
    };
    match costs.iter_mut().find(|cost| cost.currency == currency) {
        Some(cost) => cost.amount += amount,
        None => costs.push(UsageCost { currency, amount }),
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageDay {
    pub date: String,
    #[serde(flatten)]
    pub counts: UsageCounts,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageGroup {
    pub key: String,
    pub label: String,
    /// 登录账号仍在时供总览归并到当前供应商，历史账号继续单独显示。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_provider_id: Option<String>,
    #[serde(flatten)]
    pub counts: UsageCounts,
    /// 这一组里填了价格的部分估算出的费用。
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub costs: Vec<UsageCost>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageCost {
    pub currency: String,
    pub amount: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageRouteDay {
    pub date: String,
    pub agent: String,
    pub provider_id: String,
    pub provider: String,
    pub model: String,
    #[serde(flatten)]
    pub counts: UsageCounts,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct UsageDateRange {
    pub first: String,
    pub last: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct UsageHour {
    pub hour: u8,
    #[serde(flatten)]
    pub counts: UsageCounts,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageSummary {
    pub totals: UsageCounts,
    pub days: Vec<UsageDay>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hours: Option<Vec<UsageHour>>,
    pub by_agent: Vec<UsageGroup>,
    pub by_provider: Vec<UsageGroup>,
    pub by_model: Vec<UsageGroup>,
    /// 只统计填了价格的网关供应商。
    pub costs: Vec<UsageCost>,
    pub daily_routes: Vec<UsageRouteDay>,
    /// Bounds of observed rows, not a claim of uninterrupted capture.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observed_date_range: Option<UsageDateRange>,
}

fn local_day_and_hour(timestamp_ms: u64) -> rusqlite::Result<(String, u8)> {
    rusqlite::Connection::open_in_memory()?.query_row(
        "SELECT date(?1 / 1000, 'unixepoch', 'localtime'), CAST(strftime('%H', ?1 / 1000, 'unixepoch', 'localtime') AS INTEGER)",
        [i64::try_from(timestamp_ms).unwrap_or(i64::MAX)],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
}

/// 本地日期（`YYYY-MM-DD`）。
pub fn local_day(timestamp_ms: u64) -> String {
    local_day_and_hour(timestamp_ms)
        .map(|(day, _)| day)
        .unwrap_or_else(|_| UNDATED_USAGE_DAY.to_string())
}

/// 统计截止日（含）和天数。按本地日历回退，避免夏令时切换日偏移一小时。
pub fn usage_range(today: &str, range: &str) -> (String, Option<u32>) {
    let days = match range {
        "yesterday" => return (shift_day(today, -1), Some(1)),
        "today" => Some(1),
        "7d" => Some(7),
        "all" => None,
        _ => Some(30),
    };
    (today.to_string(), days)
}

/// 日期加减天数。
pub fn shift_day(day: &str, delta: i64) -> String {
    rusqlite::Connection::open_in_memory()
        .and_then(|connection| {
            connection.query_row(
                "SELECT date(?1, ?2 || ' days')",
                rusqlite::params![day, delta],
                |row| row.get::<_, String>(0),
            )
        })
        .unwrap_or_else(|_| day.to_string())
}

struct PendingUsage {
    store: UsageStore,
    timestamp_ms: u64,
    row: UsageRow,
    pending: Option<PendingLock>,
}

impl PendingUsage {
    fn write(self) {
        if let Err(error) = record_row_in(&self.store, self.timestamp_ms, self.row) {
            let _ = crate::diagnostic_log::append_diagnostic_log(
                "gateway.usage_write_failed",
                serde_json::json!({ "error": error.to_string() }),
            );
        }
    }
}

struct UsageWriter {
    listeners: usize,
    sender: mpsc::SyncSender<PendingUsage>,
    thread: std::thread::JoinHandle<()>,
}

static WRITER: Mutex<Option<UsageWriter>> = Mutex::new(None);

/// 进程内的 helper 共用一个有界队列。最后一个监听器退出时等待已取到发送端的请求和队列排空。
pub(crate) struct UsageWriterGuard(());

pub(crate) fn start_writer() -> Option<UsageWriterGuard> {
    let mut current = WRITER.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(writer) = current.as_mut() {
        writer.listeners += 1;
        return Some(UsageWriterGuard(()));
    }
    let (sender, receiver) = mpsc::sync_channel::<PendingUsage>(128);
    let thread = std::thread::Builder::new()
        .name("codex-plus-usage".into())
        .spawn(move || {
            for job in receiver {
                job.write();
            }
        })
        .ok()?;
    *current = Some(UsageWriter {
        listeners: 1,
        sender,
        thread,
    });
    Some(UsageWriterGuard(()))
}

impl Drop for UsageWriterGuard {
    fn drop(&mut self) {
        let mut current = WRITER.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(writer) = current.as_mut() else { return };
        writer.listeners -= 1;
        if writer.listeners == 0 && let Some(writer) = current.take() {
            drop(current);
            drop(writer.sender);
            let _ = writer.thread.join();
        }
    }
}

/// 单线程 helper 把整份文件的重写与 fsync 交给后台；短命令和收尾阶段直接写完再返回。
pub fn record_entry(entry: &RequestLogEntry) {
    let Some(row) = usage_row(entry) else { return };
    let store = UsageStore::default();
    let sender = WRITER
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .as_ref()
        .map(|writer| writer.sender.clone());
    // 后台只持有统计字段，不保留整条日志。登记失败时也同步写完，避免清空后出现迟到的旧账。
    let job = PendingUsage {
        pending: store.pending_lock(false).ok(),
        store,
        timestamp_ms: entry.usage_timestamp_ms(),
        row,
    };
    if let Some(sender) = sender && job.pending.is_some() {
        if let Err(mpsc::SendError(job)) = sender.send(job) {
            job.write();
        }
    } else {
        job.write();
    }
}

pub fn record_entry_in(store: &UsageStore, entry: &RequestLogEntry) -> anyhow::Result<()> {
    let Some(row) = usage_row(entry) else { return Ok(()) };
    record_row_in(store, entry.usage_timestamp_ms(), row)
}

fn usage_row(entry: &RequestLogEntry) -> Option<UsageRow> {
    if entry.state.as_deref() == Some("running") {
        return None;
    }
    let usage = entry.usage.clone().unwrap_or_default();
    Some(UsageRow {
        agent: entry.agent_id().to_string(),
        provider_id: entry.relay_id.clone(),
        account_identity: entry.account_identity.clone(),
        provider: entry.relay_name.clone(),
        model: entry.usage_model().to_string(),
        service_tier: usage.service_tier.unwrap_or_default(),
        counts: UsageCounts {
            calls: 1,
            errors: u64::from(!entry.success),
            input_tokens: usage.input_tokens,
            output_tokens: usage.output_tokens,
            cached_tokens: usage.cached_tokens,
            cache_write_tokens: usage.cache_write_tokens,
            cached_tokens_known_calls: u64::from(usage.cached_tokens_known),
            cached_tokens_known_input_tokens: if usage.cached_tokens_known {
                input_including_cache(usage.input_tokens, usage.cached_tokens)
            } else {
                0
            },
            cache_write_known_calls: u64::from(usage.cache_write_tokens_known),
            reasoning_tokens: usage.reasoning_tokens,
            duration_ms: entry.duration_ms,
            timed_calls: u64::from(entry.duration_ms > 0),
            images: u64::from(entry.success && entry.is_image()),
            token_metered_calls: Some(u64::from(entry.usage.is_some())),
        },
        extra: Default::default(),
    })
}

fn record_row_in(store: &UsageStore, timestamp: u64, row: UsageRow) -> anyhow::Result<()> {
    if timestamp == 0 {
        return store.record_at(UNDATED_USAGE_DAY, None, row);
    }
    match local_day_and_hour(timestamp) {
        Ok((day, hour)) => store.record_at(&day, Some(hour), row),
        Err(_) => store.record_at(UNDATED_USAGE_DAY, None, row),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gateway::store::GatewayProvider;
    use crate::request_log::RequestUsage;
    use crate::settings::RelayProfile;

    #[test]
    fn all_time_totals_are_independent_of_unknown_dates_and_chart_limits() {
        let dir = tempfile::tempdir().unwrap();
        let store = UsageStore::at(dir.path().join(USAGE_FILE));
        let gateway = GatewaySettings::default();
        let record = |date, calls| {
            let mut row = UsageRow::default();
            row.counts.calls = calls;
            store.record(date, row).unwrap();
        };
        let today = "2026-12-02";
        record("1969-12-31", 1);
        record("1970-01-01", 4);
        record("2026-02-30", 2);
        record("2026-11-30", 5);
        record(today, 8);
        record("2040-01-02", 16);
        let original = std::fs::read(&store.path).unwrap();

        let all = store.summary(today, None, &gateway).unwrap();
        assert_eq!(all.totals.calls, 20);
        assert_eq!(all.by_provider[0].counts.calls, 20);
        assert_eq!(all.days.len(), 3);
        assert_eq!(all.days[0].date, "2026-11-30");
        assert_eq!(all.days[1].counts.calls, 0);
        assert_eq!(all.days[2].counts.calls, 8);
        assert_eq!(all.daily_routes.len(), 2);
        assert_eq!(all.observed_date_range.unwrap().first, "2026-11-30");

        let recent = store.summary(today, Some(7), &gateway).unwrap();
        assert_eq!(recent.totals.calls, 13);
        assert_eq!(recent.days[0].date, "2026-11-26");
        assert_eq!(std::fs::read(&store.path).unwrap(), original);

        record("2010-01-01", 11);
        let mut file = store.load().unwrap();
        file.days.insert("2039-12-31".into(), Vec::new());
        store.save(&file).unwrap();
        let query_day = "2040-01-01";
        let all = store.summary(query_day, None, &gateway).unwrap();
        assert_eq!(all.totals.calls, 31);
        assert_eq!(all.days.len(), MAX_CHART_DAYS as usize);
        assert_eq!(all.days.last().unwrap().date, today);
        assert_eq!(all.days.last().unwrap().counts.calls, 8);
        assert_eq!(all.daily_routes[0].date, "2010-01-01");
        let recent = store.summary(query_day, Some(7), &gateway).unwrap();
        assert_eq!(recent.days.last().unwrap().date, query_day);
        assert_eq!(recent.totals.calls, 0);
    }

    #[test]
    fn yesterday_limits_totals_groups_and_hours_to_previous_calendar_day() {
        let dir = tempfile::tempdir().unwrap();
        let store = UsageStore::at(dir.path().join(USAGE_FILE));
        for (day, hour, calls) in [
            ("2024-02-28", 22, 10),
            ("2024-02-29", 0, 2),
            ("2024-02-29", 23, 3),
            ("2024-03-01", 0, 20),
        ] {
            let mut row = UsageRow::default();
            row.counts.calls = calls;
            row.model = day.into();
            store.record_at(day, Some(hour), row).unwrap();
        }
        let (end, days) = usage_range("2024-03-01", "yesterday");
        let summary = store.summary(&end, days, &GatewaySettings::default()).unwrap();
        assert_eq!(summary.totals.calls, 5);
        for groups in [&summary.by_agent, &summary.by_model, &summary.by_provider] {
            assert_eq!(groups.len(), 1);
            assert_eq!(groups[0].counts.calls, 5);
        }
        assert_eq!(summary.days.len(), 1);
        assert_eq!(summary.days[0].date, "2024-02-29");
        assert_eq!(summary.daily_routes[0].date, "2024-02-29");
        let hours = summary.hours.unwrap();
        assert_eq!(hours.len(), 2);
        assert_eq!((hours[0].hour, hours[1].hour), (0, 23));
    }

    #[test]
    fn today_returns_observed_hours_without_allocating_legacy_daily_rows() {
        let dir = tempfile::tempdir().unwrap();
        let store = UsageStore::at(dir.path().join(USAGE_FILE));
        let mut request = entry(Some("codex"), "relay", 30, 15, 10);
        let (local_day, local_hour) = local_day_and_hour(request.timestamp_ms).unwrap();
        let gateway = GatewaySettings::default();

        store
            .record(
                &local_day,
                UsageRow {
                    counts: UsageCounts {
                        calls: 1,
                        input_tokens: 20,
                        ..UsageCounts::default()
                    },
                    ..UsageRow::default()
                },
            )
            .unwrap();
        request.state = Some("running".into());
        record_entry_in(&store, &request).unwrap();
        request.state = None;
        record_entry_in(&store, &request).unwrap();
        record_entry_in(&store, &request).unwrap();

        let summary = store.summary(&local_day, Some(1), &gateway).unwrap();
        assert_eq!(summary.totals.calls, 3);
        let hours = summary.hours.unwrap();
        assert_eq!(hours.len(), 1);
        assert_eq!(hours[0].hour, local_hour);
        assert_eq!(hours[0].counts.calls, 2);
        assert_eq!(hours[0].counts.input_tokens, 60);
        assert!(
            store
                .summary(&local_day, Some(7), &gateway)
                .unwrap()
                .hours
                .is_none()
        );
        store.clear().unwrap();
        assert!(
            store
                .summary(&local_day, Some(1), &gateway)
                .unwrap()
                .hours
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn costs_survive_provider_deletion_via_forgotten_prices() {
        let temp = tempfile::tempdir().unwrap();
        let store = UsageStore::at(temp.path().join("usage.json"));
        record_entry_in(&store, &entry(Some("claude"), "ds", 1_000_000, 200_000, 400_000)).unwrap();

        let day = local_day(1_790_000_000_000);
        let mut gateway = GatewaySettings::default();
        let mut provider = GatewayProvider::new(
            RelayProfile {
                id: "ds".to_string(),
                ..RelayProfile::default()
            },
            "",
        );
        provider.price = Some(ProviderPrice {
            currency: "cny".to_string(),
            input: 2.0,
            cached_input: 0.5,
            output: 8.0,
            ..ProviderPrice::default()
        });
        gateway.providers.push(provider);
        let summary = store.summary(&day, Some(7), &gateway).unwrap();
        assert_eq!(summary.costs.len(), 1);
        assert!((summary.costs[0].amount - 3.0).abs() < 1e-9);

        // 供应商被删（如账号退出登录）后，旧记录仍按存档的原价估算费用。
        assert!(super::super::apply::forget_provider_in(&mut gateway, "ds"));
        assert!(gateway.provider("ds").is_none());
        assert!(gateway.forgotten_price_for("ds", "deepseek-v4-pro").is_some());
        let summary = store.summary(&day, Some(7), &gateway).unwrap();
        assert_eq!(summary.costs.len(), 1);
        assert_eq!(summary.costs[0].currency, "CNY");
        assert!((summary.costs[0].amount - 3.0).abs() < 1e-9);
        // 没存档的供应商（没填过价格）照旧没有费用。
        assert!(gateway.forgotten_price_for("codex-relay", "gpt-6.1-sol").is_none());
    }

    #[test]
    fn recreated_subscription_keeps_prior_prices_rows_and_request_detail_separate() {
        use crate::gateway::{apply, credentials, subscriptions};
        use crate::request_log::RequestLogFilter;
        use serde_json::json;

        let dir = tempfile::tempdir().unwrap();
        let gateway = GatewayStore::at(dir.path().join("gateway.json"));
        let usage = UsageStore::at(dir.path().join(USAGE_FILE));
        let day = local_day(1_790_000_000_000);
        let add = |account: &str, rate: f64| {
            let relay = subscriptions::relay_for(
                subscriptions::get("kiro").unwrap(),
                &subscriptions::LoginDone { account: account.into(), credentials: json!({"revision": 1}) },
                &["text-m".into()],
            );
            let (_, id) = apply::add_provider(&gateway, relay, "login:sub:kiro", None).unwrap();
            let (saved, ()) = gateway.update(|settings| {
                settings.providers[0].price = Some(ProviderPrice {
                    input: rate,
                    currency: "USD".into(),
                    ..Default::default()
                });
                Ok(())
            }).unwrap();
            let relay = &saved.provider(&id).unwrap().relay;
            let mut request = entry(Some("codex"), &id, 1_000_000, 0, 0);
            request.upstream_model = "text-m".into();
            request.relay_name.clone_from(&relay.name);
            request.account_identity = credentials::account_fingerprint(relay);
            request
        };
        let record = |request: &RequestLogEntry| {
            // 无请求上下文的日统计入口也要在记账时补齐身份。
            usage.record(&day, UsageRow {
                agent: "codex".into(),
                provider_id: request.relay_id.clone(),
                provider: request.relay_name.clone(),
                model: "text-m".into(),
                counts: UsageCounts { calls: 1, input_tokens: 1_000_000, ..Default::default() },
                ..Default::default()
            }).unwrap();
        };
        let summary = || usage.summary(&day, None, &gateway.load().unwrap()).unwrap();
        let a = add("alpha", 2.0);
        record(&a);
        apply::delete_provider(&gateway, &a.relay_id).unwrap();
        assert_eq!(summary().costs[0].amount, 2.0);
        let b = add("beta", 20.0);
        assert_eq!(a.relay_id, b.relay_id);
        assert_ne!(a.account_identity, b.account_identity);
        assert_eq!(summary().costs[0].amount, 2.0);
        record(&b);
        let both = summary();
        assert_eq!(both.costs[0].amount, 22.0);
        assert_eq!(both.by_provider.len(), 2);
        assert_eq!(both.daily_routes.len(), 2);
        for (request, other, expected, active) in [(&a, &b, 2.0, false), (&b, &a, 20.0, true)] {
            let group = both.by_provider.iter().find(|group| group.label == request.relay_name).unwrap();
            assert_eq!(group.active_provider_id.is_some(), active);
            assert_eq!(group.costs[0].amount, expected);
            assert_eq!(entry_cost(request, &gateway.load().unwrap()).unwrap().amount, expected);
            let filter = RequestLogFilter { relay_id: Some(group.key.clone()), ..Default::default() };
            assert!(filter.matches(request));
            assert!(!filter.matches(other));
            assert!(both.daily_routes.iter().any(|route| route.provider_id == group.key));
        }
        apply::delete_provider(&gateway, &b.relay_id).unwrap();
        assert_eq!(summary().costs[0].amount, 22.0);
        // 异步排队的 A 记录直到 B 删除后才落盘，必须仍回到 A 的组。
        record_entry_in(&usage, &a).unwrap();
        let late = summary();
        assert_eq!(late.by_provider.len(), 2);
        assert_eq!(late.costs[0].amount, 24.0);
        assert!(late.by_provider.iter().all(|group| group.active_provider_id.is_none()));
    }

    #[test]
    fn costs_fall_back_to_public_price_catalog_without_archive() {
        let temp = tempfile::tempdir().unwrap();
        let store = UsageStore::at(temp.path().join("usage.json"));
        record_entry_in(&store, &entry(Some("claude"), "ds", 1_000_000, 0, 0)).unwrap();

        let day = local_day(1_790_000_000_000);
        // 旧版（2.9.5 之前）就退出登录的账号：供应商不在了，也没有价格存档。
        let gateway = GatewaySettings::default();
        assert!(store.summary(&day, Some(7), &gateway).unwrap().costs.is_empty());

        // 传入公开价格表后按 models.dev 的美元价兜底估算。
        let catalog = crate::model_pricing::PriceCatalog::parse(
            r#"{"ds": {"id": "ds", "name": "DS", "models": {"deepseek-v4-pro": {"id": "deepseek-v4-pro", "cost": {"input": 1.0, "output": 4.0, "cache_read": 0.2}, "limit": {"context": 128000}}}}}"#,
        )
        .unwrap();
        let summary = store
            .summary_with_catalog(&day, Some(7), &gateway, Some(&catalog))
            .unwrap();
        assert_eq!(summary.costs.len(), 1);
        assert_eq!(summary.costs[0].currency, "USD");
        assert!((summary.costs[0].amount - 1.0).abs() < 1e-9);
    }

    #[test]
    fn fallback_provider_is_resolved_lazily_once_per_summary() {
        let temp = tempfile::tempdir().unwrap();
        let store = UsageStore::at(temp.path().join("usage.json"));
        record_entry_in(&store, &entry(Some("claude"), "ds", 1_000_000, 0, 0)).unwrap();
        let day = local_day(1_790_000_000_000);
        let gateway = GatewaySettings::default();

        // 窗口内没有「已删除且无价格存档」的行时，fallback 闭包一次都不该被调用。
        let mut gateway_active = GatewaySettings::default();
        gateway_active.providers.push(GatewayProvider::new(
            RelayProfile {
                id: "ds".to_string(),
                ..RelayProfile::default()
            },
            "",
        ));
        let mut calls = 0;
        let summary = store
            .summary_with_fallback(&day, Some(7), &gateway_active, || {
                calls += 1;
                None
            })
            .unwrap();
        assert!(summary.costs.is_empty());
        assert_eq!(calls, 0, "没有兜底需求就不该碰价格表");

        // 窗口内有兜底行时：多行同模型只调用一次 fallback，且结果被缓存复用。
        // 两条记录用不同 agent：record 会合并相同 (agent, provider, model) 的行，
        // 同 agent 的两条会折叠成一行，凑不出「多行同模型」的场景。
        let catalog = crate::model_pricing::PriceCatalog::parse(
            r#"{"ds": {"id": "ds", "name": "DS", "models": {"deepseek-v4-pro": {"id": "deepseek-v4-pro", "cost": {"input": 1.0, "output": 4.0, "cache_read": 0.2}, "limit": {"context": 128000}}}}}"#,
        )
        .unwrap();
        record_entry_in(&store, &entry(Some("codex"), "ds", 500_000, 0, 0)).unwrap();
        let summary = store
            .summary_with_fallback(&day, Some(7), &gateway, || {
                calls += 1;
                Some(std::sync::Arc::new(catalog.clone()))
            })
            .unwrap();
        assert_eq!(calls, 1, "fallback 整个汇总过程最多调用一次");
        // add_cost 按币种合并：两行同模型的美元估算汇总成一条 USD 费用。
        assert_eq!(summary.costs.len(), 1);
        assert_eq!(summary.costs[0].currency, "USD");
        // 1M + 500k 输入 × 公开价 input 1.0/M（输出与缓存均为 0）= 1.5 USD。
        assert!((summary.costs[0].amount - 1.5).abs() < 1e-9);
    }

    #[test]
    fn public_price_fallback_skips_active_provider_and_keeps_archive() {
        let temp = tempfile::tempdir().unwrap();
        let store = UsageStore::at(temp.path().join("usage.json"));
        record_entry_in(&store, &entry(Some("claude"), "relay", 1_000_000, 0, 0)).unwrap();
        let day = local_day(1_790_000_000_000);
        let catalog = crate::model_pricing::PriceCatalog::parse(
            r#"{"ds": {"id": "ds", "name": "DS", "models": {"deepseek-v4-pro": {"id": "deepseek-v4-pro", "cost": {"input": 1.0, "output": 4.0, "cache_read": 0.2}, "limit": {"context": 128000}}}}}"#,
        )
        .unwrap();

        // 在用供应商刻意不配价：不按公开价兜底，用户可通过清空单价关闭估算。
        let mut gateway = GatewaySettings::default();
        gateway.providers.push(GatewayProvider::new(
            RelayProfile {
                id: "relay".to_string(),
                ..RelayProfile::default()
            },
            "",
        ));
        let summary = store
            .summary_with_catalog(&day, Some(7), &gateway, Some(&catalog))
            .unwrap();
        assert!(summary.costs.is_empty());

        // 已删除且有价格存档：按存档原价估算，不被公开价覆盖。
        let mut provider = GatewayProvider::new(
            RelayProfile {
                id: "relay".to_string(),
                ..RelayProfile::default()
            },
            "",
        );
        provider.price = Some(ProviderPrice {
            currency: "cny".to_string(),
            input: 2.0,
            cached_input: 0.5,
            output: 8.0,
            ..ProviderPrice::default()
        });
        gateway.providers.clear();
        gateway.providers.push(provider);
        assert!(super::super::apply::forget_provider_in(&mut gateway, "relay"));
        assert!(gateway.provider("relay").is_none());
        let summary = store
            .summary_with_catalog(&day, Some(7), &gateway, Some(&catalog))
            .unwrap();
        assert_eq!(summary.costs.len(), 1);
        assert_eq!(summary.costs[0].currency, "CNY");
        // 1M 输入 × 存档价 input 2.0/M（输出与缓存均为 0）= 2.0 CNY。
        assert!((summary.costs[0].amount - 2.0).abs() < 1e-9);
    }

    fn entry(
        agent: Option<&str>,
        relay: &str,
        input: u64,
        output: u64,
        cached: u64,
    ) -> RequestLogEntry {
        RequestLogEntry {
            route: None,
            purpose: None,
            locally_rejected: false,
            context_summary: None,
            id: "id".to_string(),
            timestamp_ms: 1_790_000_000_000,
            started_at_ms: 0,
            duration_ms: 1200,
            method: "POST".to_string(),
            path: "/v1/messages".to_string(),
            status_code: 200,
            success: true,
            stream: true,
            model: "claude-sonnet-5".to_string(),
            thread_id: None,
            upstream_model: "deepseek-v4-pro".to_string(),
            relay_id: relay.to_string(),
            relay_name: relay.to_uppercase(),
            account_identity: None,
            wire_api: "ChatCompletions".to_string(),
            attempts: 1,
            auto_retries: 0,
            retry_reasons: Vec::new(),
            attempt_details: Vec::new(),
            state: None,
            first_token_ms: None,
            upstream_started_at_ms: None,
            estimated_output_tokens: None,
            phase: None,
            error: None,
            stream_outcome: None,
            request_body_bytes: None,
            inline_image_count: None,
            inline_image_bytes: None,
            payload_shrunk: None,
            usage: Some(RequestUsage {
                input_tokens: input,
                output_tokens: output,
                cached_tokens: cached,
                cached_tokens_known: true,
                cache_write_tokens: 0,
                cache_write_tokens_known: false,
                reasoning_tokens: 1,
                service_tier: None,
            }),
            cache_hit_ratio: None,
            final_response_evidence: None,
            final_response_id: None,
            agent: agent.map(str::to_string),
        }
    }

    #[test]
    fn writers_drain_on_exit_and_clear_waits_for_queued_usage() {
        const CHILD: &str = "CODEX_PLUS_USAGE_WRITER_TEST";
        let sample = entry(None, "relay", 7, 3, 1);
        let day = local_day(sample.timestamp_ms);
        if let Ok(mode) = std::env::var(CHILD) {
            let store = UsageStore::default();
            crate::request_log::set_request_log_path_for_tests(Some(
                store.path.with_extension("test-log"),
            ));
            let _writer = (mode != "direct").then(|| start_writer().unwrap());
            if mode == "queued" {
                // 另一个监听器先退出，留下的监听器仍应能把请求交给同一个后台队列。
                drop(start_writer().unwrap());
            }
            for _ in 0..8 {
                crate::request_log::finish_request(&sample);
            }
            if mode == "clear" {
                store.clear().unwrap();
            } else if mode == "queued" {
                std::fs::write(store.path.with_extension("queued"), []).unwrap();
            }
            return;
        }

        let temp = tempfile::tempdir().unwrap();
        let store = UsageStore::at(temp.path().join(USAGE_FILE));
        let spawn = |mode: &str| {
            std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "gateway::usage::tests::writers_drain_on_exit_and_clear_waits_for_queued_usage",
                ])
                .env(CHILD, mode)
                .env("CODEX_PLUS_STATE_DIR", temp.path())
                .spawn()
                .unwrap()
        };
        let totals = || store.summary(&day, None, &GatewaySettings::default()).unwrap().totals;
        let workers = ["helper", "direct", "helper", "direct"].map(spawn);
        for mut worker in workers {
            assert!(worker.wait().unwrap().success());
        }
        let logs = crate::request_log::read_request_logs_at(&store.path.with_extension("test-log"), 40).unwrap();
        assert_eq!(logs.len(), 32);
        assert_eq!(totals().calls, 32);
        assert_eq!(totals().input_tokens, 32 * 7);
        assert!(spawn("clear").wait().unwrap().success());
        assert_eq!(totals().calls, 0);

        // 父进程暂时阻止写盘，确认子进程已经入队并登记共享锁，再跨进程清空。
        let writing = crate::settings::lock_json_file(&store.path).unwrap();
        let mut queued = spawn("queued");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !store.path.with_extension("queued").exists() {
            assert!(queued.try_wait().unwrap().is_none() && std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(store.path.with_added_extension("pending.lock"))
            .unwrap();
        let error = fs2::FileExt::try_lock_exclusive(&lock).unwrap_err();
        assert_eq!(error.raw_os_error(), fs2::lock_contended_error().raw_os_error());
        drop(writing);
        store.clear().unwrap();
        assert!(queued.wait().unwrap().success());
        assert_eq!(totals().calls, 0);
        assert!(spawn("helper").wait().unwrap().success());
        assert_eq!(totals().calls, 8);
    }

    #[test]
    fn days_shift_and_format() {
        assert_eq!(shift_day("2026-10-01", -1), "2026-09-30");
        assert_eq!(shift_day("2026-12-31", 1), "2027-01-01");
        assert_eq!(local_day(0).len(), 10);
    }

    #[test]
    fn separate_cache_reads_are_repaired_before_costs_and_aggregation() {
        let temp = tempfile::tempdir().unwrap();
        let store = UsageStore::at(temp.path().join("gateway-usage.json"));
        let request = entry(Some("opencode"), "ds", 117_609, 3155, 433_920);
        let (day, hour) = local_day_and_hour(request.timestamp_ms).unwrap();
        let mut provider = GatewayProvider::new(RelayProfile {
            id: "ds".into(), ..RelayProfile::default()
        }, "");
        provider.price = Some(ProviderPrice {
            input: 2.0, cached_input: 0.5, output: 8.0, ..ProviderPrice::default()
        });
        let mut gateway = GatewaySettings::default();
        gateway.providers.push(provider);
        let expected_cost = (117_609.0 * 2.0 + 433_920.0 * 0.5 + 3155.0 * 8.0) / 1_000_000.0;
        assert!((entry_cost(&request, &gateway).unwrap().amount - expected_cost).abs() < 1e-9);

        let legacy = serde_json::json!({
            "days": {day.clone(): [{
                "agent": "opencode", "providerId": "ds", "provider": "DS",
                "model": request.usage_model(), "calls": 9, "inputTokens": 117609,
                "outputTokens": 3155, "cachedTokens": 433920, "futureField": 11
            }]},
            "hourly": {day.clone(): {hour.to_string(): {
                "calls": 9, "inputTokens": 117609, "outputTokens": 3155, "cachedTokens": 433920
            }}}
        }).to_string();
        std::fs::write(&store.path, &legacy).unwrap();
        for days in [None, Some(30), Some(1)] {
            let summary = store.summary(&day, days, &gateway).unwrap();
            assert_eq!(summary.totals.input_tokens, 551_529);
            assert_eq!(summary.totals.cached_tokens, 433_920);
            assert_eq!(summary.daily_routes[0].counts.input_tokens, 551_529);
            assert_eq!(summary.by_model[0].counts.input_tokens, 551_529);
            assert!((summary.costs[0].amount - expected_cost).abs() < 1e-9);
            if let Some(hours) = summary.hours {
                assert_eq!(hours[0].counts.input_tokens, 551_529);
            }
        }
        assert_eq!(std::fs::read_to_string(&store.path).unwrap(), legacy);
        // 追加正常的大请求后，旧行的异常会被总量掩盖，必须在相加前逐行修复。
        record_entry_in(&store, &entry(Some("opencode"), "ds", 900_000, 10, 20)).unwrap();
        record_entry_in(&store, &request).unwrap();
        let total = 551_529 * 2 + 900_000;
        let summary = store.summary(&day, Some(1), &gateway).unwrap();
        assert_eq!(summary.totals.input_tokens, total);
        assert_eq!(summary.hours.unwrap()[0].counts.input_tokens, total);
        let saved: serde_json::Value = serde_json::from_slice(&std::fs::read(&store.path).unwrap()).unwrap();
        assert_eq!(saved["days"][&day][0]["inputTokens"], total);
        assert_eq!(saved["days"][&day][0]["futureField"], 11);
        assert_eq!(saved["hourly"][&day][hour.to_string()]["inputTokens"], total);
    }

    #[test]
    fn legacy_known_cache_calls_backfill_the_new_input_denominator() {
        let temp = tempfile::tempdir().unwrap();
        let store = UsageStore::at(temp.path().join("gateway-usage.json"));
        let request = entry(Some("opencode"), "ds", 117_609, 3155, 433_920);
        let (day, hour) = local_day_and_hour(request.timestamp_ms).unwrap();
        let legacy = serde_json::json!({
            "days": {day.clone(): [{
                "agent": "opencode", "providerId": "ds", "provider": "DS",
                "model": request.usage_model(), "calls": 9, "inputTokens": 117609,
                "outputTokens": 3155, "cachedTokens": 433920,
                "cachedTokensKnownCalls": 9
            }]},
            "hourly": {day.clone(): {hour.to_string(): {
                "calls": 9, "inputTokens": 117609, "outputTokens": 3155,
                "cachedTokens": 433920, "cachedTokensKnownCalls": 9
            }}}
        });
        std::fs::write(&store.path, legacy.to_string()).unwrap();

        let summary = store.summary(&day, Some(1), &GatewaySettings::default()).unwrap();
        let expected_input = 117_609 + 433_920;
        assert_eq!(summary.totals.input_tokens, expected_input);
        assert_eq!(summary.totals.cached_tokens_known_calls, 9);
        assert_eq!(summary.totals.cached_tokens_known_input_tokens, expected_input);
        assert_eq!(summary.hours.unwrap()[0].counts.cached_tokens_known_input_tokens, expected_input);

        // The in-memory migration is idempotent and a subsequent request keeps
        // the repaired denominator instead of losing the old calls.
        record_entry_in(&store, &request).unwrap();
        let summary = store.summary(&day, Some(1), &GatewaySettings::default()).unwrap();
        assert_eq!(summary.totals.cached_tokens_known_calls, 10);
        assert_eq!(summary.totals.cached_tokens_known_input_tokens, expected_input * 2);
        assert!(summary.totals.cached_tokens <= summary.totals.cached_tokens_known_input_tokens);
    }

    #[test]
    fn records_accumulate_per_day_and_summarize_with_costs() {
        let temp = tempfile::tempdir().unwrap();
        let store = UsageStore::at(temp.path().join("usage.json"));
        record_entry_in(
            &store,
            &entry(Some("claude"), "ds", 1_000_000, 200_000, 400_000),
        )
        .unwrap();
        record_entry_in(&store, &entry(Some("claude"), "ds", 1_000_000, 0, 0)).unwrap();
        record_entry_in(&store, &entry(None, "codex-relay", 10, 5, 0)).unwrap();
        let mut failed = entry(Some("grok"), "ds", 0, 0, 0);
        failed.success = false;
        failed.usage = None;
        record_entry_in(&store, &failed).unwrap();
        let mut image = entry(None, "img", 0, 0, 0);
        image.wire_api = "imageGenerations".to_string();
        image.usage = None;
        record_entry_in(&store, &image).unwrap();

        let day = local_day(1_790_000_000_000);
        let mut gateway = GatewaySettings::default();
        gateway.providers.push(GatewayProvider {
            linked_codex_relay: None,
            owner: String::new(),
            enabled: true,
            source: String::new(),
            model_prices: Default::default(),
            model_windows: Default::default(),
            context_window: None,
            max_output_tokens: None,
            model_max_output_tokens: Default::default(),
            proxy: String::new(), proxy_profile_id: String::new(),
            key_rpm: None,
            key_concurrency: None,
            price: Some(ProviderPrice {
                currency: "cny".to_string(),
                input: 2.0,
                cached_input: 0.5,
                output: 8.0,
                ..ProviderPrice::default()
            }),
            upstream_new: Vec::new(),
            upstream_gone: Vec::new(),
            models_checked_at_ms: 0,
            newapi_access: None,
            subscription_policy: None,
            upstream_meta: Default::default(),
            upstream_reasoning: None,
            auto_compact: Default::default(),
            relay: RelayProfile {
                id: "ds".to_string(),
                ..RelayProfile::default()
            },
            extra: Default::default(),
            credentials: Default::default(),
        });
        let summary = store.summary(&day, Some(7), &gateway).unwrap();
        assert_eq!(summary.days.len(), 7);
        assert_eq!(summary.days.last().unwrap().date, day);
        assert_eq!(summary.totals.calls, 5);
        assert_eq!(summary.totals.errors, 1);
        assert_eq!(summary.totals.images, 1, "成功的生图按次数记");
        assert_eq!(summary.totals.input_tokens, 2_000_010);
        assert_eq!(summary.totals.cached_tokens, 400_000);
        let agents = summary
            .by_agent
            .iter()
            .map(|group| (group.key.as_str(), group.counts.calls))
            .collect::<Vec<_>>();
        assert_eq!(agents, vec![("claude", 2), ("codex", 2), ("grok", 1)]);
        // (2M - 0.4M) × 2 + 0.4M × 0.5 + 0.2M × 8 = 3.2 + 0.2 + 1.6 = 5.0 元
        assert_eq!(summary.costs.len(), 1);
        assert_eq!(summary.costs[0].currency, "CNY");
        assert!((summary.costs[0].amount - 5.0).abs() < 1e-9);
        let ds = summary
            .by_provider
            .iter()
            .find(|group| group.key == "ds")
            .unwrap();
        assert!((ds.costs[0].amount - 5.0).abs() < 1e-9, "每组也算出费用");
        assert!(
            summary
                .by_provider
                .iter()
                .find(|group| group.key == "codex-relay")
                .unwrap()
                .costs
                .is_empty()
        );
        assert_eq!(summary.totals.timed_calls, 5);
        assert_eq!(summary.totals.duration_ms, 5 * 1200);

        // 每条请求的费用按同样的价格算：1M 输入（无缓存）× 2 = 2 元。
        let cost = entry_cost(&entry(Some("claude"), "ds", 1_000_000, 0, 0), &gateway).unwrap();
        assert_eq!(cost.currency, "CNY");
        assert!((cost.amount - 2.0).abs() < 1e-9);
        assert!(
            entry_cost(&entry(None, "codex-relay", 10, 5, 0), &gateway).is_none(),
            "没填价格不算"
        );

        let all = store.summary(&day, None, &gateway).unwrap();
        assert_eq!(all.days.len(), 1);
        store.clear().unwrap();
        assert_eq!(store.summary(&day, None, &gateway).unwrap().totals.calls, 0);
    }

    /// 更新版本加的统计项、顶层字段：这一版继续记账时原样保留。
    #[test]
    fn unknown_fields_survive_recording() {
        let temp = tempfile::tempdir().unwrap();
        let store = UsageStore::at(temp.path().join("gateway-usage.json"));
        let day = local_day(1_790_000_000_000);
        let text = serde_json::json!({
            "version": 9,
            "futureTop": "keep",
            "days": { day.clone(): [{
                "agent": "claude", "providerId": "ds", "provider": "DS",
                "model": "deepseek-v4-pro", "calls": 2, "cacheWriteTokens": 77
            }]}
        });
        std::fs::write(&store.path, text.to_string()).unwrap();
        record_entry_in(&store, &entry(Some("claude"), "ds", 10, 5, 0)).unwrap();
        let saved: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&store.path).unwrap()).unwrap();
        assert_eq!(saved["futureTop"], "keep");
        let row = &saved["days"][&day][0];
        assert_eq!(row["calls"], 3);
        assert_eq!(row["cacheWriteTokens"], 77);
    }

    #[test]
    fn fast_service_tier_bills_by_fast_rate_and_never_silently_uses_standard() {
        let mut gateway = GatewaySettings::default();
        let mut provider = GatewayProvider::new(
            RelayProfile {
                id: "p1".to_string(),
                name: "P1".to_string(),
                ..RelayProfile::default()
            },
            "",
        );
        provider.price = Some(ProviderPrice {
            currency: "USD".to_string(),
            input: 10.0,
            cached_input: 5.0,
            output: 30.0,
            ..ProviderPrice::default()
        });
        gateway.providers.push(provider.clone());

        // 未配置 Fast 价格时，priority 档位返回 None（不静默按标准价误算）
        let mut fast_entry = entry(Some("codex"), "p1", 1_000_000, 1_000_000, 0);
        fast_entry.usage.as_mut().unwrap().service_tier = Some("priority".to_string());
        assert!(entry_cost(&fast_entry, &gateway).is_none());

        // 自动降级回 default 档位时按标准价计费（10 + 30 = 40）
        let mut downgraded = fast_entry.clone();
        downgraded.usage.as_mut().unwrap().service_tier = Some("default".to_string());
        let std_cost = entry_cost(&downgraded, &gateway).unwrap();
        assert!((std_cost.amount - 40.0).abs() < 1e-9);

        // 配置 fast_multiplier = 2.0 后按 2 倍计费（80）
        provider.price.as_mut().unwrap().fast_multiplier = Some(2.0);
        gateway.providers[0] = provider;
        let fast_cost = entry_cost(&fast_entry, &gateway).unwrap();
        assert!((fast_cost.amount - 80.0).abs() < 1e-9);
    }

    #[test]
    fn summary_resolves_current_provider_name_and_falls_back_for_deleted_provider() {
        let temp = tempfile::tempdir().unwrap();
        let store = UsageStore::at(temp.path().join("gateway-usage.json"));
        let day = local_day(1_790_000_000_000);
        let text = serde_json::json!({
            "version": 1,
            "days": {
                day.clone(): [
                    {
                        "agent": "codex",
                        "providerId": "old-provider",
                        "provider": "旧供应商名",
                        "model": "gpt-6-sol",
                        "calls": 3,
                        "inputTokens": 300,
                        "outputTokens": 100
                    },
                    {
                        "agent": "codex",
                        "providerId": "gone-provider",
                        "provider": "已删旧站",
                        "model": "gpt-6-sol",
                        "calls": 1,
                        "inputTokens": 100,
                        "outputTokens": 50
                    }
                ]
            }
        });
        std::fs::write(&store.path, text.to_string()).unwrap();

        let mut gateway = GatewaySettings::default();
        gateway.providers.push(GatewayProvider::new(
            RelayProfile {
                id: "old-provider".to_string(),
                name: "新供应商名".to_string(),
                ..RelayProfile::default()
            },
            "custom",
        ));

        let summary = store.summary(&day, None, &gateway).unwrap();
        let renamed = summary
            .by_provider
            .iter()
            .find(|group| group.key == "old-provider")
            .unwrap();
        assert_eq!(renamed.label, "新供应商名");
        let gone = summary
            .by_provider
            .iter()
            .find(|group| group.key == "gone-provider")
            .unwrap();
        assert_eq!(gone.label, "已删旧站");
        let renamed_route = summary
            .daily_routes
            .iter()
            .find(|route| route.provider_id == "old-provider")
            .unwrap();
        assert_eq!(renamed_route.provider, "新供应商名");

        // 登录账号的短 ID 可在删除后复用，历史账单不能套用新账号名。
        gateway.providers[0].source = "login:chatgpt".into();
        let history = store.summary(&day, None, &gateway).unwrap();
        let previous = history.by_provider.iter().find(|group| group.key == "old-provider").unwrap();
        assert_eq!(previous.label, "旧供应商名");
    }
}
