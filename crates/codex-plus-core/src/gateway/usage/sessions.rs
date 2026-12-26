//! 从本机会话快照生成管理器用量。一次记录可能合并多次请求，和网关统计分开显示。

use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap};

use anyhow::ensure;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{
    GatewaySettings, ProviderPrice, UsageCost, UsageCounts, UsageProvider, add_cost,
    public_price_for,
};
use crate::model_pricing::PriceCatalog;

#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionUsage {
    enabled: bool,
    processing: bool,
    pending_files: u64,
    complete: bool,
    totals: Totals,
    rows: Vec<SessionRow>,
}

#[derive(Debug, Serialize)]
struct SessionRow {
    date: String,
    role: Role,
    model: String,
    #[serde(flatten)]
    totals: Totals,
}

#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct Totals {
    record_count: u64,
    input_tokens: u64,
    output_tokens: u64,
    cached_tokens: Option<u64>,
    priced_tokens: u64,
    costs: Vec<UsageCost>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum Role {
    Main,
    Subagent,
    #[serde(other)]
    Unknown,
}

#[derive(Deserialize)]
struct Day {
    date: String,
    breakdowns: Vec<Breakdown>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Breakdown {
    role: Role,
    model: String,
    provider: String,
    account_identity: Option<String>,
    #[serde(default)]
    provider_conflict: bool,
    #[serde(default)]
    provider_inferred: bool,
    classification_evidence: Option<String>,
    supplier_classification_evidence: Option<String>,
    record_count: u64,
    usage: Tokens,
    priceable_usage: Option<Tokens>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Tokens {
    input_tokens: u64,
    output_tokens: u64,
    cached_input_tokens: u64,
    #[serde(default)]
    cached_known: bool,
}

impl Breakdown {
    fn price_provider(&self) -> &str {
        // 直连的通用配置名可能与网关短名相同，不能据此套用那家供应商的价格。
        let generic = matches!(
            self.provider.as_str(),
            "custom" | "openai" | "codex_plus_managed" | "codex-plus-gateway" | "unknown"
        );
        if self.provider_inferred
            || self.provider_conflict
            || (generic
                && self.classification_evidence.is_none()
                && self.supplier_classification_evidence.is_none())
        {
            return "";
        }
        &self.provider
    }
}

impl<'a> UsageProvider<'a> {
    fn for_session(gateway: &'a GatewaySettings, id: &str, identity: Option<&str>) -> Self {
        let mut provider = Self::resolve(gateway, id, identity);
        // 本机会话可合并多笔请求。短 id 被复用且没有身份时，不能把整组按某一任账号计价。
        if identity.is_none()
            && provider.key != id
            && let Some(archive) = provider.archive
        {
            let reused = gateway.provider(id).is_some()
                || gateway.forgotten_prices.iter().any(|(key, price)| {
                    crate::gateway::credentials::usage_identity(id, key).is_some()
                        && price != archive
                });
            if reused {
                provider.archive = None;
            }
        }
        provider
    }
}

impl Totals {
    fn add(&mut self, row: &Breakdown, price: Option<&ProviderPrice>) {
        let usage = &row.usage;
        // 有一笔缺缓存计数，就不能用已知子集算全组命中率。
        self.cached_tokens = if !usage.cached_known {
            None
        } else if self.record_count == 0 {
            Some(usage.cached_input_tokens)
        } else {
            self.cached_tokens
                .map(|v| v.saturating_add(usage.cached_input_tokens))
        };
        self.record_count = self.record_count.saturating_add(row.record_count);
        self.input_tokens = self.input_tokens.saturating_add(usage.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(usage.output_tokens);

        // priceableUsage 已包含在 usage 中，仅在计价时使用。
        let priced = if usage.cached_known {
            Some(usage)
        } else {
            row.priceable_usage.as_ref()
        };
        if let (Some(price), Some(tokens)) = (price, priced) {
            self.priced_tokens = self
                .priced_tokens
                .saturating_add(tokens.input_tokens)
                .saturating_add(tokens.output_tokens);
            add_cost(
                &mut self.costs,
                price,
                &UsageCounts {
                    input_tokens: tokens.input_tokens,
                    output_tokens: tokens.output_tokens,
                    cached_tokens: tokens.cached_input_tokens,
                    ..UsageCounts::default()
                },
            );
        }
    }
}

impl SessionUsage {
    /// 只消费 v2 日分组，避免把日总量、累计水位、旧版摘要或活动明细重复计入。
    pub fn from_history(
        mut history: Value,
        gateway: &GatewaySettings,
        catalog: Option<&PriceCatalog>,
    ) -> anyhow::Result<Self> {
        if history["enabled"] == false {
            return Ok(Self::default());
        }
        let scan = &history["scan"];
        let processing = scan["processing"] == true;
        let pending_files =
            if scan["storageBlocked"] == true || scan["failedSources"].as_u64().unwrap_or(0) > 0 {
                0
            } else {
                scan["pendingFiles"].as_u64().unwrap_or(0)
            };
        let mut result = Self {
            enabled: true,
            processing,
            pending_files,
            complete: history["complete"] == true && history["status"] == "ok",
            ..Default::default()
        };
        if processing && history["status"] == "partial" && history["days"].is_null() {
            return Ok(result);
        }
        ensure!(
            matches!(history["status"].as_str(), Some("ok" | "partial"))
                && history["accountingVersion"] == 2
                && history["source"] == "persistent-local-rollout",
            "本机用量历史暂不可用。"
        );
        let days: Vec<Day> = serde_json::from_value(history["days"].take())?;
        let mut groups = BTreeMap::new();
        let mut public_prices = HashMap::new();
        let mut providers = HashMap::new();
        for day in days {
            for row in day.breakdowns {
                let key = (
                    row.price_provider().to_owned(),
                    row.account_identity.clone(),
                );
                let provider = providers.entry(key).or_insert_with_key(|(id, identity)| {
                    UsageProvider::for_session(gateway, id, identity.as_deref())
                });
                let price = provider.price_for(&row.model, || {
                    public_prices
                        .entry(row.model.clone())
                        .or_insert_with(|| public_price_for(catalog, &row.model))
                        .clone()
                });
                let key = (Reverse(day.date.clone()), row.role, row.model.clone());
                groups
                    .entry(key)
                    .or_insert_with(Totals::default)
                    .add(&row, price.as_ref());
                result.totals.add(&row, price.as_ref());
            }
        }
        result.rows = groups
            .into_iter()
            .map(|((Reverse(date), role, model), totals)| SessionRow {
                date,
                role,
                model,
                totals,
            })
            .collect();
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn session_totals_use_only_daily_breakdowns_and_price_only_known_usage() {
        let gateway = serde_json::from_value(json!({"providers": [
            {"relay":{"id":"relay","name":"Relay"},"price":{"input":2,"cachedInput":0.5,"output":8,"currency":"CNY"}},
            {"relay":{"id":"custom","name":"Custom"},"price":{"input":999,"currency":"EUR"}},
            {"relay":{"id":"unpriced","name":"Unpriced"}}
        ]})).unwrap();
        let catalog = PriceCatalog::parse(
            r#"{"api":{"models":{"alpha":{"cost":{"input":1,"cache_read":0.5,"output":2}}}}}"#,
        )
        .unwrap();
        let usage = json!({"inputTokens":1_000_000,"outputTokens":200_000,"cachedInputTokens":400_000,"cachedKnown":true});
        let main =
            json!({"model":"alpha","role":"main","provider":"relay","recordCount":1,"usage":usage});
        let mut direct = main.clone();
        direct["provider"] = json!("custom");
        let mut mixed = main.clone();
        mixed["usage"]["cachedKnown"] = json!(false);
        mixed["priceableUsage"] =
            json!({"inputTokens":500_000,"outputTokens":100_000,"cachedInputTokens":200_000});
        mixed["recordCount"] = json!(2);
        let mut child = main.clone();
        child["role"] = json!("subagent");
        child["provider"] = json!("unpriced");
        let mut other = main.clone();
        other["role"] = json!("future");
        other["model"] = json!("beta");
        other["providerConflict"] = json!(true);
        let history = json!({
            "status":"partial", "complete":false,"source":"persistent-local-rollout","accountingVersion":2,
            "days":[
                {"date":"2026-12-23","breakdowns":[other]},
                {"date":"2026-12-24","usage":usage,"breakdowns":[main, direct, mixed, child]}
            ],
            "legacyDays":[{"usage":usage}],"activityRecords":[{"title":"private fixture"}],
            "sessionInfo":{"fixture":"private fixture"}
        });
        let result = SessionUsage::from_history(history, &gateway, Some(&catalog)).unwrap();
        assert!(result.enabled && !result.complete && !result.processing);
        assert_eq!(result.rows.len(), 3);
        assert_eq!(result.rows[0].date, "2026-12-24");
        let main = &result.rows[0].totals;
        assert_eq!(
            (main.record_count, main.input_tokens, main.output_tokens),
            (4, 3_000_000, 600_000)
        );
        assert_eq!(main.cached_tokens, None);
        assert_eq!(main.priced_tokens, 3_000_000);
        assert_eq!(main.costs.len(), 2);
        assert_eq!(main.costs[0].currency, "CNY");
        assert!((main.costs[0].amount - 4.5).abs() < 1e-9);
        assert_eq!(main.costs[1].currency, "USD");
        assert!((main.costs[1].amount - 1.2).abs() < 1e-9);
        assert_eq!(result.rows[1].role, Role::Subagent);
        assert_eq!(result.rows[1].totals.cached_tokens, Some(400_000));
        assert_eq!(result.rows[1].totals.priced_tokens, 0);
        assert_eq!(result.rows[2].role, Role::Unknown);
        assert_eq!(result.totals.record_count, 6);
        assert_eq!(result.totals.input_tokens, 5_000_000);
        assert_eq!(result.totals.cached_tokens, None);
        assert_eq!(result.totals.costs, main.costs);
        assert!(
            !serde_json::to_string(&result)
                .unwrap()
                .contains("private fixture")
        );
    }

    #[test]
    fn session_pricing_uses_account_evidence_and_skips_ambiguous_reused_ids() {
        use crate::gateway::{apply, credentials, store::GatewayProvider};
        use crate::settings::RelayProfile;

        let mut gateway = GatewaySettings::default();
        let login = |account: &str, input| {
            let relay = RelayProfile {
                id: "session-reused".into(),
                auth_contents: json!({"codex_plus_account":"copilot","login":account}).to_string(),
                ..Default::default()
            };
            let mut provider = GatewayProvider::new(relay, "login:copilot");
            provider.price = Some(ProviderPrice {
                input,
                ..Default::default()
            });
            provider
        };
        let a = login("alpha", 2.0);
        let b = login("beta", 20.0);
        let identity_a = credentials::account_fingerprint(&a.relay).unwrap();
        let identity_b = credentials::account_fingerprint(&b.relay).unwrap();
        gateway.providers.push(a);
        assert!(apply::forget_provider_in(&mut gateway, "session-reused"));
        gateway.providers.push(b);
        let row = |identity: Option<&str>| {
            json!({
                "role":"main", "model":"text-m", "provider":"session-reused", "accountIdentity":identity,
                "recordCount":1, "usage":{"inputTokens":1_000_000, "outputTokens":0, "cachedInputTokens":0, "cachedKnown":true},
            })
        };
        let history = json!({
            "status":"ok","accountingVersion":2,"source":"persistent-local-rollout",
            "days":[{"date":"2026-12-24","breakdowns":[row(Some(&identity_a)),row(Some(&identity_b)),row(None)]}]
        });
        for archived in [false, true] {
            if archived {
                assert!(apply::forget_provider_in(&mut gateway, "session-reused"));
            }
            let usage = SessionUsage::from_history(history.clone(), &gateway, None).unwrap();
            assert_eq!(usage.totals.input_tokens, 3_000_000);
            assert_eq!(usage.totals.priced_tokens, 2_000_000);
            assert_eq!(usage.totals.costs[0].amount, 22.0);
        }
    }

    #[test]
    fn initial_scan_and_revocation_are_distinct_from_invalid_snapshots() {
        let read =
            |snapshot| SessionUsage::from_history(snapshot, &GatewaySettings::default(), None);
        let pending = read(json!({"status":"partial","scan":{"processing":true}})).unwrap();
        assert!(
            pending.enabled && pending.processing && !pending.complete && pending.rows.is_empty()
        );
        assert!(
            !read(json!({"status":"unavailable","enabled":false}))
                .unwrap()
                .enabled
        );
        assert!(read(json!({"status":"unavailable"})).is_err());
        assert!(read(json!({"status":"ok","accountingVersion":1,"days":[]})).is_err());
        let mut partial = json!({
            "source":"persistent-local-rollout", "status":"partial", "accountingVersion":2,
            "scan":{"processing":false,"pendingFiles":3},"days":[]
        });
        assert_eq!(read(partial.clone()).unwrap().pending_files, 3);
        partial["scan"]["storageBlocked"] = json!(true);
        assert_eq!(read(partial).unwrap().pending_files, 0);
    }
}
