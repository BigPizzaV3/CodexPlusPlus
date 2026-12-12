use std::collections::HashSet;

use anyhow::ensure;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::session_sources::{SessionSourceRule, format_source_display, validate_source_group_key};

pub use crate::session_sources::session_source_rules_match_digest;

pub const MIN_RETENTION_DAYS: u32 = 1;
pub const MAX_RETENTION_DAYS: u32 = 36_500;
pub const MIN_KEEP_LATEST_COUNT: u32 = 1;
pub const MAX_KEEP_LATEST_COUNT: u32 = 1_000_000;
pub const DEFAULT_RETENTION_QUIET_MS: i64 = 24 * 60 * 60 * 1000;
pub const DEFAULT_UNDO_PROTECTION_MS: i64 = 7 * 24 * 60 * 60 * 1000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionRetentionPolicy {
    pub group_key: String,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub older_than_days: Option<u32>,
    #[serde(default)]
    pub keep_latest_count: Option<u32>,
    #[serde(default)]
    pub include_archived: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approved_rules_digest: Option<String>,
}

fn is_known_source(value: &str) -> bool {
    value.trim() != "unknown" && format_source_display(value).is_some()
}

pub fn validate_session_retention_policies(
    policies: &[SessionRetentionPolicy],
    rules: &[SessionSourceRule],
) -> anyhow::Result<()> {
    let digest = session_source_rules_match_digest(rules);
    let conditions = rule_conditions(rules);
    let mut groups = HashSet::new();
    for policy in policies {
        validate_source_group_key(&policy.group_key)?;
        let parts: Vec<Value> = serde_json::from_str(&policy.group_key)?;
        ensure!(groups.insert(parts.clone()), "duplicate retention groupKey");
        match parts.as_slice() {
            [kind] if kind == "unknown" => {
                anyhow::bail!("unknown source cannot have a retention policy")
            }
            [kind, Value::String(field), Value::String(value)] if kind == "rule" => {
                ensure!(
                    conditions.contains(&(field.as_str(), value.as_str()))
                        && is_known_source(value),
                    "retention policy must reference an existing rule for a known source"
                );
            }
            [kind, source, Value::Null] if kind == "auto" => ensure!(
                source.as_str().is_some_and(is_known_source),
                "unknown source cannot have a retention policy"
            ),
            _ => {}
        }
        if let Some(days) = policy.older_than_days {
            ensure!(
                (MIN_RETENTION_DAYS..=MAX_RETENTION_DAYS).contains(&days),
                "olderThanDays is out of range"
            );
        }
        if let Some(count) = policy.keep_latest_count {
            ensure!(
                (MIN_KEEP_LATEST_COUNT..=MAX_KEEP_LATEST_COUNT).contains(&count),
                "keepLatestCount is out of range"
            );
        }
        if policy.enabled {
            ensure!(
                policy.older_than_days.is_some() || policy.keep_latest_count.is_some(),
                "an enabled retention policy needs at least one retention condition"
            );
            ensure!(
                policy.approved_rules_digest.as_deref() == Some(digest.as_str()),
                "retention policy has no approval for the current source rules"
            );
        }
    }
    Ok(())
}

fn rule_conditions(rules: &[SessionSourceRule]) -> HashSet<(&str, &str)> {
    rules
        .iter()
        .map(|rule| (rule.field.as_str(), rule.value.as_str()))
        .collect()
}

fn is_orphaned_rule(key: &str, conditions: &HashSet<(&str, &str)>) -> bool {
    let Ok(parts) = serde_json::from_str::<Vec<Value>>(key) else {
        return false;
    };
    matches!(
        parts.as_slice(),
        [kind, Value::String(field), Value::String(value)] if kind == "rule"
            && !conditions.contains(&(field.as_str(), value.as_str()))
    )
}

pub(crate) fn remove_orphaned_rule_policies(
    policies: &mut Vec<SessionRetentionPolicy>,
    rules: &[SessionSourceRule],
) {
    let conditions = rule_conditions(rules);
    policies.retain(|policy| !is_orphaned_rule(&policy.group_key, &conditions));
}

/// 标记失效策略。持久化层同时移除孤立策略；切片本身不能缩短。
pub fn disable_enabled_policies_on_rule_change(
    policies: &mut [SessionRetentionPolicy],
    previous_rules: &[SessionSourceRule],
    next_rules: &[SessionSourceRule],
) -> Vec<String> {
    if session_source_rules_match_digest(previous_rules)
        == session_source_rules_match_digest(next_rules)
    {
        return Vec::new();
    }

    let conditions = rule_conditions(next_rules);
    policies
        .iter_mut()
        .filter_map(|policy| {
            if !policy.enabled && !is_orphaned_rule(&policy.group_key, &conditions) {
                return None;
            }
            policy.enabled = false;
            policy.approved_rules_digest = None;
            Some(policy.group_key.clone())
        })
        .collect()
}
