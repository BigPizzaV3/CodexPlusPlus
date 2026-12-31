//! 订阅账号 100% 额度等价 API 美元估算（#3624）。
//!
//! 把三块本地数据按同一额度窗口周期对齐：
//! 1. 额度采样历史（[`super::quota_history`]）与当前实时额度（[`super::quota`]）里的百分比消耗增量；
//! 2. 同一时间区间内经本地服务发往该账号的成功请求 token 明细（[`crate::request_log`]）；
//! 3. 参考单价（优先供应商自定义的 USD 单价 → `models.dev` 本地缓存价目表 → 主流模型官方 API 基准价兜底）。
//!
//! 推算公式：`equivalent_full_usd = observed_cost_usd * (100.0 / delta_percent)`。
//! 当采样百分比增量过小、请求样本较少、存在未计价模型，或只能按单点整周期推算（无法排除账号在其他设备上的消耗）时，
//! 明确给出置信度等级与说明，避免误导用户。

use serde::Serialize;

use crate::model_pricing::PriceCatalog;
use crate::request_log::RequestLogEntry;

use super::quota::ProviderQuota;
use super::quota_history::QuotaObservation;
use super::store::{GatewayProvider, ProviderPrice};

/// 同一额度周期重置时间对齐容差（15 分钟）。
const RESET_TOLERANCE_MS: u64 = 15 * 60 * 1000;
/// 参与推算的最小百分比消耗增量（低于此值误差会被放大百倍以上）。
const MIN_DELTA_PERCENT: f64 = 0.5;
/// 估算读取的最大近期请求日志条数（覆盖常见 5h / 7d 活跃窗口）。
const REQUEST_LOG_SCAN_LIMIT: usize = 5000;

/// 估算置信度等级。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum QuotaValueConfidence {
    High,
    Medium,
    Low,
}

/// 推算区间依据。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum QuotaValueBasis {
    /// 累加同一周期内有本机请求的相邻采样区间。
    Interval,
    /// 基于当前周期起点（0%）到最新采样点（若账号在别处使用过会偏低）。
    Cycle,
}

/// 单个额度窗口（如 5 小时 / 7 天）的 100% 等价美元估算结果。
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowQuotaValue {
    pub window_minutes: Option<u64>,
    pub used_percent: f64,
    pub delta_percent: f64,
    pub observed_cost_usd: f64,
    pub equivalent_full_usd: f64,
    pub remaining_usd: f64,
    pub request_count: u64,
    pub unpriced_requests: u64,
    pub confidence: QuotaValueConfidence,
    pub basis: QuotaValueBasis,
    pub from_ms: u64,
    pub to_ms: u64,
    pub note: String,
}

/// 一个订阅供应商全部额度窗口的等价美元汇总。
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaValueSummary {
    pub provider_id: String,
    pub windows: Vec<WindowQuotaValue>,
    /// 含本机成功请求的相邻采样区间，按窗口、起点和终点匹配，不传递请求内容。
    pub local_intervals: Vec<(Option<u64>, u64, u64)>,
}

/// 主流订阅模型官方 API 基准价兜底表（每百万 token，美元：input, cached_input, output）。
/// 仅在供应商未配 USD 单价且本机尚无 `models.dev` 缓存时启用。
const FALLBACK_USD_PRICES: &[(&str, f64, f64, f64)] = &[
    ("gpt-5.4-pro", 15.0, 1.5, 120.0),
    ("gpt-5.4", 2.5, 0.25, 15.0),
    ("gpt-5.3-codex", 1.75, 0.175, 14.0),
    ("gpt-5.2-codex", 1.75, 0.175, 14.0),
    ("gpt-5.2", 1.75, 0.175, 14.0),
    ("gpt-5.1-codex-mini", 0.25, 0.025, 2.0),
    ("gpt-5.1-codex", 1.25, 0.125, 10.0),
    ("gpt-5.1", 1.25, 0.125, 10.0),
    ("gpt-5-codex", 1.25, 0.125, 10.0),
    ("gpt-5-mini", 0.25, 0.025, 2.0),
    ("gpt-5-nano", 0.05, 0.005, 0.4),
    ("gpt-5", 1.25, 0.125, 10.0),
    ("o4-mini", 1.1, 0.275, 4.4),
    ("o3-mini", 1.1, 0.55, 4.4),
    ("o3", 2.0, 0.5, 8.0),
    ("gpt-4.1-mini", 0.4, 0.1, 1.6),
    ("gpt-4.1-nano", 0.1, 0.025, 0.4),
    ("gpt-4.1", 2.0, 0.5, 8.0),
    ("gpt-4o-mini", 0.15, 0.075, 0.6),
    ("gpt-4o", 2.5, 1.25, 10.0),
    ("claude-opus-4", 15.0, 1.5, 75.0),
    ("claude-sonnet-4", 3.0, 0.3, 15.0),
    ("claude-haiku-4", 0.8, 0.08, 4.0),
    ("claude-3-7-sonnet", 3.0, 0.3, 15.0),
    ("claude-3-5-sonnet", 3.0, 0.3, 15.0),
    ("gemini-2.5-pro", 1.25, 0.125, 10.0),
    ("gemini-2.5-flash", 0.3, 0.03, 2.5),
    ("grok-4", 3.0, 0.75, 15.0),
    ("grok-3-mini", 0.3, 0.075, 0.5),
    ("grok-3", 3.0, 0.75, 15.0),
];

fn normalize_model_key(model: &str) -> String {
    let (without_suffix, _) = crate::model_suffix::parse_model_suffix(model.trim());
    let base = without_suffix
        .trim()
        .rsplit('/')
        .next()
        .unwrap_or(without_suffix.trim());
    base.to_ascii_lowercase()
}

fn fallback_usd_price(model: &str) -> Option<ProviderPrice> {
    let key = normalize_model_key(model);
    if key.is_empty() {
        return None;
    }
    FALLBACK_USD_PRICES
        .iter()
        .find(|(prefix, _, _, _)| key == *prefix || key.starts_with(&format!("{prefix}-")))
        .map(|(_, input, cached_input, output)| ProviderPrice {
            currency: "USD".to_string(),
            input: *input,
            cached_input: *cached_input,
            output: *output,
            ..ProviderPrice::default()
        })
}

fn usd_price_for_model(
    provider: &GatewayProvider,
    catalog: Option<&PriceCatalog>,
    model: &str,
) -> Option<ProviderPrice> {
    if let Some(custom) = provider.price_for(model) {
        let cur = custom.currency.trim();
        if (cur.is_empty() || cur.eq_ignore_ascii_case("USD"))
            && (custom.input > 0.0 || custom.output > 0.0 || custom.cached_input > 0.0)
        {
            return Some(custom.clone());
        }
    }
    if let Some(matched) = catalog.and_then(|c| c.lookup(&provider.relay.base_url, model)) {
        if matched.currency.is_empty() || matched.currency.eq_ignore_ascii_case("USD") {
            return Some(ProviderPrice {
                currency: "USD".to_string(),
                input: matched.input,
                cached_input: matched.cached_input,
                output: matched.output,
                ..ProviderPrice::default()
            });
        }
    }
    fallback_usd_price(model)
}

fn entry_cost_usd(
    provider: &GatewayProvider,
    catalog: Option<&PriceCatalog>,
    entry: &RequestLogEntry,
) -> Option<f64> {
    let usage = entry.usage.as_ref()?;
    let model = entry.usage_model();
    let price = usd_price_for_model(provider, catalog, model)?;
    let input_total = usage.input_tokens;
    let cached = usage.cached_tokens.min(input_total);
    let uncached = input_total.saturating_sub(cached);
    let usd = (uncached as f64 * price.input
        + cached as f64 * price.cached_input
        + usage.output_tokens as f64 * price.output)
        / 1_000_000.0;
    usd.is_finite().then_some(usd)
}

fn same_reset(a: Option<u64>, b: Option<u64>) -> bool {
    match (a, b) {
        (Some(x), Some(y)) => x.abs_diff(y) <= RESET_TOLERANCE_MS,
        (None, None) => true,
        _ => false,
    }
}

fn round2(value: f64) -> f64 {
    (value * 100.0).round() / 100.0
}

#[derive(Default, Clone)]
struct LocalSpend {
    usd: f64,
    count: u64,
    unpriced: u64,
}

impl LocalSpend {
    fn add(&mut self, other: &Self) {
        self.usd += other.usd;
        self.count += other.count;
        self.unpriced += other.unpriced;
    }
}

/// 纯函数估算：给定供应商、实时额度、历史观测点、请求日志与可选公开价目表，输出各窗口的 100% 等价美元估算。
pub fn estimate(
    provider: &GatewayProvider,
    quota: Option<&ProviderQuota>,
    observations: &[QuotaObservation],
    logs: &[RequestLogEntry],
    catalog: Option<&PriceCatalog>,
) -> QuotaValueSummary {
    let account = super::credentials::account_fingerprint(&provider.relay);
    // 合并历史采样点与最新实时窗口（同一 window_minutes 归组）。
    let mut all_points: Vec<QuotaObservation> = observations.to_vec();
    if let Some(quota) = quota {
        for window in &quota.windows {
            let observed = window.observed_at_ms.unwrap_or(quota.updated_at_ms);
            if observed == 0 || !(0.0..=100.0).contains(&window.used_percent) {
                continue;
            }
            all_points.push(QuotaObservation {
                card_reset_at_ms: None,
                window_minutes: window.window_minutes,
                resets_at_ms: window.resets_at_ms,
                observed_at_ms: observed,
                used_percent: window.used_percent,
            });
        }
    }

    // 收集出现过的窗口列表（按时长升序：5h 在前、7d 在后）。
    let mut window_keys: Vec<Option<u64>> = all_points
        .iter()
        .map(|point| point.window_minutes)
        .collect();
    window_keys.sort_by_key(|minutes| minutes.unwrap_or(u64::MAX));
    window_keys.dedup();

    let mut windows = Vec::new();
    let mut local_intervals = Vec::new();
    for window_minutes in window_keys {
        let mut points: Vec<&QuotaObservation> = all_points
            .iter()
            .filter(|point| point.window_minutes == window_minutes)
            .collect();
        // 同一刷新可能同时出现在数据库和实时快照，时间相同时以实时读数为准。
        points.reverse();
        points.sort_by_key(|point| point.observed_at_ms);
        points.dedup_by_key(|point| point.observed_at_ms);
        let Some(latest) = points.last().copied() else {
            continue;
        };

        // 只保留与最新点属于同一重置周期的采样点。
        let cycle_start = window_minutes.and_then(|minutes| {
            let duration_ms = minutes.saturating_mul(60_000);
            latest
                .resets_at_ms
                .map(|reset| reset.saturating_sub(duration_ms))
                .or_else(|| Some(latest.observed_at_ms.saturating_sub(duration_ms)))
        });
        let same_cycle: Vec<&QuotaObservation> = points
            .into_iter()
            .filter(|point| {
                if latest.resets_at_ms.is_some() && point.resets_at_ms.is_some() {
                    same_reset(point.resets_at_ms, latest.resets_at_ms)
                } else if let Some(start) = cycle_start {
                    point.observed_at_ms >= start
                } else {
                    true
                }
            })
            .collect();
        // 读数回落后重新取样，避免把回充前的成本计到新一轮额度里。
        let start = same_cycle
            .windows(2)
            .rposition(|pair| pair[1].used_percent < pair[0].used_percent)
            .map_or(0, |index| index + 1);
        let samples = &same_cycle[start..];
        let Some(first) = samples.first() else {
            continue;
        };
        let to_ms = latest.observed_at_ms;
        let (basis, from_ms) = if first.observed_at_ms < to_ms {
            (QuotaValueBasis::Interval, first.observed_at_ms)
        } else if start == 0 {
            // 只在确实缺少第二次读数时退回整周期，不能把已排除的非本机消耗加回来。
            let Some(start) = cycle_start.filter(|start| *start < to_ms) else {
                continue;
            };
            (QuotaValueBasis::Cycle, start)
        } else {
            continue;
        };

        // 第 i 桶对应 (samples[i-1], samples[i]]。先按完成时间定位，乱序日志也只计一次。
        let mut buckets = vec![LocalSpend::default(); samples.len()];
        for entry in logs {
            if !entry.success || entry.relay_id != provider.relay.id || entry.usage.is_none()
                || entry.account_identity.as_ref().is_some_and(|id| Some(id) != account.as_ref())
            {
                continue;
            }
            let ts = if entry.timestamp_ms > 0 {
                entry.timestamp_ms
            } else {
                entry.started_at_ms
            };
            if ts > to_ms || ts < from_ms || (basis == QuotaValueBasis::Interval && ts == from_ms) {
                continue;
            }
            let index = samples.partition_point(|sample| sample.observed_at_ms < ts);
            let bucket = &mut buckets[index];
            bucket.count += 1;
            match entry_cost_usd(provider, catalog, entry) {
                Some(usd) => bucket.usd += usd,
                None => bucket.unpriced += 1,
            }
        }
        let mut delta_percent = 0.0;
        let mut local = LocalSpend::default();
        let mut pending = LocalSpend::default();
        let mut excluded = false;
        let mut increases = 0;
        for (index, spend) in buckets.iter().enumerate() {
            let previous = if index == 0 {
                if basis == QuotaValueBasis::Interval {
                    continue;
                }
                0.0
            } else {
                samples[index - 1].used_percent
            };
            let delta = samples[index].used_percent - previous;
            if spend.count == 0 {
                excluded |= delta > 0.0;
                pending = LocalSpend::default();
                continue;
            }
            // 不依赖模型单价。其他设备引起的上升仍显示在实测曲线上，但不应算作本机速率。
            if index > 0 {
                local_intervals.push((window_minutes, samples[index - 1].observed_at_ms, samples[index].observed_at_ms));
            }
            // 供应商常按整数百分比计量。连续使用期间先累计费用，待读数变化后一起结算。
            pending.add(spend);
            if delta > 0.0 {
                delta_percent += delta;
                local.add(&pending);
                pending = LocalSpend::default();
                increases += 1;
            }
        }
        let LocalSpend {
            usd: observed_cost_usd,
            count: request_count,
            unpriced: unpriced_requests,
        } = local;
        if delta_percent < MIN_DELTA_PERCENT || observed_cost_usd <= 0.0 {
            continue;
        }

        let equivalent_full_usd = observed_cost_usd * (100.0 / delta_percent);
        if !equivalent_full_usd.is_finite() || equivalent_full_usd <= 0.0 {
            continue;
        }
        let remaining_ratio = (100.0 - latest.used_percent).clamp(0.0, 100.0) / 100.0;
        let remaining_usd = equivalent_full_usd * remaining_ratio;

        let (confidence, note) = if excluded {
            (
                if delta_percent < 3.0 || request_count < 3 {
                    QuotaValueConfidence::Low
                } else {
                    QuotaValueConfidence::Medium
                },
                "已排除无本机请求时的额度消耗。多台设备同时使用仍会影响估算".to_string(),
            )
        } else if delta_percent < 3.0 || request_count < 3 {
            (
                QuotaValueConfidence::Low,
                "区间消耗占比或请求样本较少，继续使用后估算会更稳定".to_string(),
            )
        } else if unpriced_requests > 0 {
            (
                QuotaValueConfidence::Medium,
                format!("区间内有 {unpriced_requests} 笔请求缺少参考单价，结果可能偏低"),
            )
        } else if basis == QuotaValueBasis::Cycle {
            (
                QuotaValueConfidence::Medium,
                "按本周期已用百分比与本机用量估算；若账号在别处消耗过会偏低".to_string(),
            )
        } else if increases >= 2 && delta_percent >= 10.0 && request_count >= 5 {
            (
                QuotaValueConfidence::High,
                "基于本机同区间实测百分比增量与 API 基准价推算".to_string(),
            )
        } else {
            (
                QuotaValueConfidence::Medium,
                "基于本机同区间实测百分比增量推算；如存在非本机消耗会有偏差".to_string(),
            )
        };

        windows.push(WindowQuotaValue {
            window_minutes,
            used_percent: round2(latest.used_percent),
            delta_percent: round2(delta_percent),
            observed_cost_usd: round2(observed_cost_usd),
            equivalent_full_usd: round2(equivalent_full_usd),
            remaining_usd: round2(remaining_usd),
            request_count,
            unpriced_requests,
            confidence,
            basis,
            from_ms,
            to_ms,
            note,
        });
    }

    QuotaValueSummary {
        provider_id: provider.relay.id.clone(),
        windows,
        local_intervals,
    }
}

/// 为指定供应商从本地额度历史、实时额度、请求日志和本地价格表计算 100% 额度等价美元。
pub fn compute_for_provider(provider: &GatewayProvider) -> anyhow::Result<QuotaValueSummary> {
    let observations = super::quota_history::for_relay(&provider.relay).unwrap_or_default();
    let quota = super::quota::quota_for_relay(&provider.relay);
    let logs = crate::request_log::read_request_logs(REQUEST_LOG_SCAN_LIMIT).unwrap_or_default();
    let catalog = crate::model_pricing::cached_catalog();
    Ok(estimate(
        provider,
        quota.as_ref(),
        &observations,
        &logs,
        catalog.as_ref(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::request_log::RequestUsage;
    use crate::settings::RelayProfile;

    fn make_provider(id: &str) -> GatewayProvider {
        let mut relay = RelayProfile::default();
        relay.id = id.into();
        relay.name = "ChatGPT Pro".into();
        GatewayProvider::new(relay, "")
    }

    fn make_log(
        relay_id: &str,
        ts: u64,
        model: &str,
        input: u64,
        cached: u64,
        output: u64,
    ) -> RequestLogEntry {
        RequestLogEntry {
            id: format!("req-{ts}"),
            timestamp_ms: ts,
            started_at_ms: ts.saturating_sub(500),
            duration_ms: 500,
            method: "POST".into(),
            path: "/gw/codex/v1/responses".into(),
            status_code: 200,
            success: true,
            stream: true,
            model: model.into(),
            thread_id: None,
            upstream_model: model.into(),
            relay_id: relay_id.into(),
            relay_name: "ChatGPT Pro".into(),
            account_identity: None,
            wire_api: "responses".into(),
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
                cached_tokens: cached,
                cached_tokens_known: true,
                cache_write_tokens: 0,
                cache_write_tokens_known: false,
                output_tokens: output,
                reasoning_tokens: 0,
                service_tier: None,
            }),
            purpose: None,
            locally_rejected: false,
            context_summary: None,
            route: None,
            cache_hit_ratio: None,
            final_response_evidence: None,
            final_response_id: None,
            agent: Some("codex".into()),
        }
    }

    #[test]
    fn interval_estimation_calculates_equivalent_100_percent_usd_with_high_confidence() {
        let provider = make_provider("acct-1");
        let reset = 20_000_000_u64;
        // 5h 窗口（300 分钟）：10% -> 30%（delta = 20%）。
        let observations = vec![
            QuotaObservation {
                card_reset_at_ms: None,
                window_minutes: Some(300),
                resets_at_ms: Some(reset),
                observed_at_ms: 10_000_000,
                used_percent: 10.0,
            },
            QuotaObservation {
                card_reset_at_ms: None,
                window_minutes: Some(300),
                resets_at_ms: Some(reset),
                observed_at_ms: 12_000_000,
                used_percent: 22.0,
            },
            QuotaObservation {
                card_reset_at_ms: None,
                window_minutes: Some(300),
                resets_at_ms: Some(reset),
                observed_at_ms: 15_000_000,
                used_percent: 30.0,
            },
        ];
        // gpt-5 兜底价：input $1.25/M, output $10.0/M。
        // 5 笔请求，每笔 800k input（$1.0）+ 100k output（$1.0）= $2.0，共 $10.0。
        // 20% 消耗 $10.0 → 100% 等价 $50.0，剩余 70% = $35.0。
        let logs: Vec<RequestLogEntry> = (0..5)
            .map(|i| make_log("acct-1", 11_000_000 + i * 500_000, "gpt-5", 800_000, 0, 100_000))
            .collect();

        let summary = estimate(&provider, None, &observations, &logs, None);
        assert_eq!(summary.windows.len(), 1);
        let w = &summary.windows[0];
        assert_eq!(w.basis, QuotaValueBasis::Interval);
        assert_eq!(w.confidence, QuotaValueConfidence::High);
        assert_eq!(w.delta_percent, 20.0);
        assert_eq!(w.observed_cost_usd, 10.0);
        assert_eq!(w.equivalent_full_usd, 50.0);
        assert_eq!(w.remaining_usd, 35.0);
        assert_eq!(w.request_count, 5);
        assert_eq!(w.unpriced_requests, 0);
    }

    #[test]
    fn account_only_intervals_reduce_remaining_but_do_not_dilute_local_value() {
        let provider = make_provider("acct");
        let observations = [10.0, 15.0, 45.0, 45.0, 50.0, 60.0]
            .into_iter()
            .enumerate()
            .map(|(i, used_percent)| QuotaObservation {
                card_reset_at_ms: None,
                window_minutes: Some(10_080),
                resets_at_ms: Some(610_000_000),
                observed_at_ms: 10_000_000 + i as u64 * 1_000_000,
                used_percent,
            })
            .collect::<Vec<_>>();
        let mut logs = vec![make_log("other", 11_500_000, "gpt-5", 800_000, 0, 0)];
        for ts in [10_000_000, 10_500_000, 11_000_000, 12_500_000, 13_500_000, 14_000_000] {
            logs.push(make_log("acct", ts, "gpt-5", 800_000, 0, 0));
        }
        let summary = estimate(&provider, None, &observations, &logs, None);
        let w = &summary.windows[0];
        assert_eq!(summary.local_intervals, vec![
            (Some(10_080), 10_000_000, 11_000_000),
            (Some(10_080), 12_000_000, 13_000_000),
            (Some(10_080), 13_000_000, 14_000_000),
        ]);
        assert_eq!(w.request_count, 5);
        assert_eq!(w.delta_percent, 10.0);
        assert_eq!(w.equivalent_full_usd, 50.0);
        assert_eq!(w.remaining_usd, 20.0);
        assert_eq!(w.confidence, QuotaValueConfidence::Medium);
        assert!(w.note.contains("已排除"));
        // 此段消耗只来自其它设备，不能把首个采样点之前的本机请求拿来整周期估算。
        assert!(estimate(&provider, None, &observations[1..3], &logs, None).windows.is_empty());
    }

    #[test]
    fn single_observation_falls_back_to_cycle_basis_with_medium_confidence() {
        let provider = make_provider("acct-2");
        let reset = 30_000_000_u64; // 5h = 18_000_000 ms -> cycle start = 12_000_000
        let observations = vec![QuotaObservation {
            card_reset_at_ms: None,
            window_minutes: Some(300),
            resets_at_ms: Some(reset),
            observed_at_ms: 15_000_000,
            used_percent: 25.0,
        }];
        // 3 笔请求共 $5.0 → 100% 等价 $20.0，剩余 75% = $15.0。
        let logs = vec![
            make_log("acct-2", 12_500_000, "gpt-5", 800_000, 0, 100_000), // $2.0
            make_log("acct-2", 13_000_000, "gpt-5", 800_000, 0, 100_000), // $2.0
            make_log("acct-2", 14_000_000, "gpt-5", 400_000, 0, 50_000),  // $1.0
        ];
        let summary = estimate(&provider, None, &observations, &logs, None);
        assert_eq!(summary.windows.len(), 1);
        let w = &summary.windows[0];
        assert_eq!(w.basis, QuotaValueBasis::Cycle);
        assert_eq!(w.confidence, QuotaValueConfidence::Medium);
        assert_eq!(w.equivalent_full_usd, 20.0);
        assert_eq!(w.remaining_usd, 15.0);
    }

    #[test]
    fn small_delta_marks_low_confidence() {
        let provider = make_provider("acct-3");
        let observations = vec![
            QuotaObservation {
                card_reset_at_ms: None,
                window_minutes: Some(300),
                resets_at_ms: Some(25_000_000),
                observed_at_ms: 10_000_000,
                used_percent: 1.0,
            },
            QuotaObservation {
                card_reset_at_ms: None,
                window_minutes: Some(300),
                resets_at_ms: Some(25_000_000),
                observed_at_ms: 12_000_000,
                used_percent: 2.0,
            },
        ];
        let logs = vec![make_log("acct-3", 11_000_000, "gpt-5", 400_000, 0, 50_000)];
        let summary = estimate(&provider, None, &observations, &logs, None);
        assert_eq!(summary.windows.len(), 1);
        assert_eq!(summary.windows[0].confidence, QuotaValueConfidence::Low);
    }
}
