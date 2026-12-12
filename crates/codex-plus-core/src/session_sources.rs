use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SessionSourceRuleField {
    Source,
    Originator,
}

impl SessionSourceRuleField {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Source => "source",
            Self::Originator => "originator",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", try_from = "Map<String, Value>")]
pub struct SessionSourceRule {
    pub field: SessionSourceRuleField,
    pub value: String,
    #[serde(default)]
    pub label: String,
}

impl TryFrom<Map<String, Value>> for SessionSourceRule {
    type Error = anyhow::Error;

    fn try_from(mut fields: Map<String, Value>) -> anyhow::Result<Self> {
        let field = match fields.get("field").and_then(Value::as_str) {
            Some("source") => SessionSourceRuleField::Source,
            Some("originator") => SessionSourceRuleField::Originator,
            _ => anyhow::bail!("sessionSourceRules field must be source or originator"),
        };
        let Some(Value::String(value)) = fields.remove("value") else {
            anyhow::bail!("sessionSourceRules value must be a string");
        };
        let label = match fields.remove("label") {
            Some(Value::String(label)) => label,
            None => String::new(),
            _ => anyhow::bail!("sessionSourceRules label must be a string"),
        };
        Ok(Self {
            field,
            value,
            label,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SessionSourceGroupKind {
    Auto,
    Rule,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedSessionSourceGroup {
    pub key: String,
    pub kind: SessionSourceGroupKind,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub originator: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule_field: Option<SessionSourceRuleField>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule_value: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_display: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionSourceGroupSummary {
    pub key: String,
    pub kind: SessionSourceGroupKind,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub originator: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule_field: Option<SessionSourceRuleField>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule_value: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_display: Option<String>,
    pub count: usize,
}

impl SessionSourceGroupSummary {
    pub fn from_resolved(resolved: ResolvedSessionSourceGroup, count: usize) -> Self {
        Self {
            key: resolved.key,
            kind: resolved.kind,
            label: resolved.label,
            source: resolved.source,
            originator: resolved.originator,
            rule_field: resolved.rule_field,
            rule_value: resolved.rule_value,
            source_display: resolved.source_display,
            count,
        }
    }
}

pub fn auto_group_key(source: Option<&str>, originator: Option<&str>) -> String {
    serde_json::to_string(&("auto", source, originator)).expect("serialize auto group key")
}

pub fn rule_group_key(field: SessionSourceRuleField, value: &str) -> String {
    serde_json::to_string(&("rule", field, value)).expect("serialize rule group key")
}

pub fn unknown_group_key() -> String {
    serde_json::to_string(&["unknown"]).expect("serialize unknown group key")
}

pub fn validate_source_group_key(key: &str) -> anyhow::Result<()> {
    let parts: Vec<Value> = serde_json::from_str(key)?;
    let valid = match parts.as_slice() {
        [Value::String(kind)] => kind == "unknown",
        [Value::String(kind), source, originator] if kind == "auto" => {
            (source.is_null() || non_blank(source.as_str()).is_some())
                && (originator.is_null() || non_blank(originator.as_str()).is_some())
                && !(source.is_null() && originator.is_null())
        }
        [
            Value::String(kind),
            Value::String(field),
            Value::String(value),
        ] if kind == "rule" => {
            matches!(field.as_str(), "source" | "originator") && non_blank(Some(value)).is_some()
        }
        _ => false,
    };
    anyhow::ensure!(valid, "invalid session source group key");
    Ok(())
}

fn non_blank(value: Option<&str>) -> Option<&str> {
    value.filter(|value| !value.trim().is_empty())
}

pub fn format_source_display(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "null" {
        return None;
    }
    if !trimmed.starts_with(['{', '[']) {
        return Some(raw.to_owned());
    }

    let parsed = serde_json::from_str::<Value>(raw).ok()?;
    let object = parsed.as_object()?;
    if object.is_empty() {
        return None;
    }
    if object.len() == 1
        && let Some((field, value)) = object.iter().next()
        && matches!(field.as_str(), "custom" | "internal" | "subagent")
    {
        return Some(value.as_str().map_or_else(
            || format!("{field}: {value}"),
            |text| format!("{field}: {text}"),
        ));
    }
    Some(parsed.to_string())
}

pub fn resolve_session_source_group(
    source: Option<&str>,
    originator: Option<&str>,
    rules: &[SessionSourceRule],
) -> ResolvedSessionSourceGroup {
    let source = non_blank(source);
    let originator = non_blank(originator);
    for (field, raw) in [
        (SessionSourceRuleField::Originator, originator),
        (SessionSourceRuleField::Source, source),
    ] {
        if let Some(rule) = rules
            .iter()
            .find(|rule| rule.field == field && Some(rule.value.as_str()) == raw)
        {
            return ResolvedSessionSourceGroup {
                key: rule_group_key(field, &rule.value),
                kind: SessionSourceGroupKind::Rule,
                label: if rule.label.is_empty() {
                    rule.value.clone()
                } else {
                    rule.label.clone()
                },
                source: None,
                originator: None,
                rule_field: Some(field),
                rule_value: Some(rule.value.clone()),
                source_display: None,
            };
        }
    }

    let source_display = source.and_then(format_source_display);
    let source = source.filter(|_| source_display.is_some());
    if originator.is_none() && (source.is_none() || source == Some("unknown")) {
        return ResolvedSessionSourceGroup {
            key: unknown_group_key(),
            kind: SessionSourceGroupKind::Unknown,
            label: String::new(),
            source: None,
            originator: None,
            rule_field: None,
            rule_value: None,
            source_display: None,
        };
    }

    ResolvedSessionSourceGroup {
        key: auto_group_key(source, originator),
        kind: SessionSourceGroupKind::Auto,
        label: originator
            .map(str::to_owned)
            .or_else(|| source_display.clone())
            .expect("auto group has a displayable source or originator"),
        source: source.map(str::to_owned),
        originator: originator.map(str::to_owned),
        rule_field: None,
        rule_value: None,
        source_display,
    }
}

pub fn validate_session_source_rules(rules: &[SessionSourceRule]) -> anyhow::Result<()> {
    let mut conditions = HashSet::new();
    for (index, rule) in rules.iter().enumerate() {
        anyhow::ensure!(
            non_blank(Some(&rule.value)).is_some(),
            "sessionSourceRules[{index}].value must not be blank"
        );
        anyhow::ensure!(
            conditions.insert((rule.field, rule.value.as_str())),
            "sessionSourceRules[{index}] has a duplicate field/value condition"
        );
    }
    Ok(())
}

pub fn session_source_rules_revision(rules: &[SessionSourceRule]) -> String {
    let bytes = serde_json::to_vec(rules).expect("serialize session source rules");
    format!("{:x}", Sha256::digest(bytes))
}

pub fn session_source_rules_match_digest(rules: &[SessionSourceRule]) -> String {
    let mut conditions: Vec<_> = rules
        .iter()
        .map(|rule| (rule.field.as_str(), rule.value.as_str()))
        .collect();
    conditions.sort_unstable();
    let bytes = serde_json::to_vec(&conditions).expect("serialize rule match conditions");
    format!("{:x}", Sha256::digest(bytes))
}
