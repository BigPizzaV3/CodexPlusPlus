//! 动态路由配置与规则试跑命令（确定性规则 + 可选轻量模型意图分类）。
//!
//! 单命令按 `action` 分发（与 `config_doctor_commands` 一致）：
//! - `"load"`：读取 `gateway.json` 中的 `dynamicRouting` 配置；
//! - `"save"`：校验并补全规则 ID 后写入 `GatewayStore`；
//! - `"dryRun"`：构造请求特征并纯函数评估确定性规则命中结果，不产生网络 I/O。

use std::collections::HashSet;
use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hash, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use codex_plus_core::gateway::dynamic_route::{
    self, DynamicRouteCondition, DynamicRoutingSettings, RequestSignals,
};
use codex_plus_core::gateway::store::GatewayStore;
use serde_json::{Value, json};

/// 生成形如 `rule-<uuid>` 的唯一规则 ID（仅依赖标准库，不额外引入 crate）。
fn generate_rule_id() -> String {
    static RULE_ID_SEQ: AtomicU64 = AtomicU64::new(1);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let seq = RULE_ID_SEQ.fetch_add(1, Ordering::Relaxed);

    let mut hasher_a = RandomState::new().build_hasher();
    nanos.hash(&mut hasher_a);
    seq.hash(&mut hasher_a);
    let hi = hasher_a.finish();

    let mut hasher_b = RandomState::new().build_hasher();
    seq.wrapping_mul(0x9e37_79b9_7f4a_7c15).hash(&mut hasher_b);
    hi.hash(&mut hasher_b);
    let lo = hasher_b.finish();

    let a = (hi >> 32) as u32;
    let b = ((hi >> 16) & 0xffff) as u16;
    let c = ((hi & 0x0fff) as u16) | 0x4000;
    let d = (((lo >> 48) as u16) & 0x3fff) | 0x8000;
    let e = lo & 0x0000_ffff_ffff_ffff;
    format!("rule-{a:08x}-{b:04x}-{c:04x}-{d:04x}-{e:012x}")
}

/// 清洗并补全待保存的动态路由配置：为空或重复的规则 ID 自动分配 `rule-<uuid>`，
/// 并将意图分类器的超时与最大字符数钳位到核心允许范围。
fn normalize_settings(mut settings: DynamicRoutingSettings) -> DynamicRoutingSettings {
    let mut seen_ids = HashSet::with_capacity(settings.rules.len());
    for rule in &mut settings.rules {
        let trimmed_id = rule.id.trim();
        if trimmed_id.is_empty() || !seen_ids.insert(trimmed_id.to_string()) {
            let mut next_id = generate_rule_id();
            while !seen_ids.insert(next_id.clone()) {
                next_id = generate_rule_id();
            }
            rule.id = next_id;
        } else {
            rule.id = trimmed_id.to_string();
        }

        rule.name = rule.name.trim().to_string();
        rule.target_model = rule.target_model.trim().to_string();
        rule.agents = rule
            .agents
            .iter()
            .map(|agent| agent.trim().to_string())
            .filter(|agent| !agent.is_empty())
            .collect();
        rule.source_models = rule
            .source_models
            .iter()
            .map(|pattern| pattern.trim().to_string())
            .filter(|pattern| !pattern.is_empty())
            .collect();

        match &mut rule.condition {
            DynamicRouteCondition::HasTools { min_tools } => {
                *min_tools = min_tools.map(|count| count.max(1));
            }
            DynamicRouteCondition::KeywordMatch { keywords, .. } => {
                *keywords = keywords
                    .iter()
                    .map(|keyword| keyword.trim().to_string())
                    .filter(|keyword| !keyword.is_empty())
                    .collect();
            }
            DynamicRouteCondition::ContextTokensOver { .. }
            | DynamicRouteCondition::ThinkingEnabled
            | DynamicRouteCondition::HasImages
            | DynamicRouteCondition::BackgroundTask => {}
        }
    }

    settings.intent.classifier_model = settings.intent.classifier_model.trim().to_string();
    settings.intent.timeout_ms = settings.intent.effective_timeout_ms();
    settings.intent.max_prompt_chars = settings.intent.effective_max_prompt_chars();
    settings.intent.agents = settings
        .intent
        .agents
        .iter()
        .map(|agent| agent.trim().to_string())
        .filter(|agent| !agent.is_empty())
        .collect();
    for entry in &mut settings.intent.routes {
        entry.intent = entry.intent.trim().to_string();
        entry.description = entry.description.trim().to_string();
        entry.target_model = entry.target_model.trim().to_string();
    }

    settings
}

/// 从 `save` 载荷中提取 `DynamicRoutingSettings`（兼容 `{ dynamicRouting: ... }` 或直接传入配置对象）。
fn parse_save_settings(payload: &Value) -> Result<DynamicRoutingSettings, String> {
    let source = match payload.get("dynamicRouting") {
        Some(value) if !value.is_null() => value,
        _ => payload,
    };
    serde_json::from_value::<DynamicRoutingSettings>(source.clone())
        .map(normalize_settings)
        .map_err(|error| format!("动态路由配置格式无效：{error}"))
}

/// 从 `dryRun` 载荷中构造 `RequestSignals`。
fn build_dry_run_signals(payload: &Value) -> RequestSignals {
    let estimated_tokens = payload
        .get("estimatedTokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let thinking_enabled = payload
        .get("thinkingEnabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let tool_count = payload
        .get("toolCount")
        .and_then(Value::as_u64)
        .and_then(|count| u32::try_from(count).ok())
        .unwrap_or(0);
    let has_images = payload
        .get("hasImages")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let is_background = payload
        .get("isBackground")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let last_user_text = payload
        .get("prompt")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();

    RequestSignals {
        estimated_tokens,
        thinking_enabled,
        tool_count,
        has_images,
        is_background,
        last_user_text,
    }
}

#[tauri::command]
pub async fn dynamic_route_request(action: String, payload: Option<Value>) -> Result<Value, String> {
    let payload = payload.unwrap_or(Value::Null);
    match action.as_str() {
        "load" => {
            let gateway = tauri::async_runtime::spawn_blocking(|| GatewayStore::default().load())
                .await
                .map_err(|error| format!("读取动态路由任务异常：{error}"))?
                .map_err(|error| format!("读取动态路由配置失败：{error}"))?;
            Ok(json!({
                "status": "ok",
                "dynamicRouting": gateway.dynamic_routing,
            }))
        }
        "save" => {
            let incoming = parse_save_settings(&payload)?;
            let saved = tauri::async_runtime::spawn_blocking(move || {
                GatewayStore::default().update(|gw| {
                    gw.dynamic_routing = incoming.clone();
                    Ok(())
                })
            })
            .await
            .map_err(|error| format!("保存动态路由任务异常：{error}"))?
            .map_err(|error| format!("保存动态路由配置失败：{error}"))?
            .0;
            Ok(json!({
                "status": "ok",
                "dynamicRouting": saved.dynamic_routing,
            }))
        }
        "dryRun" => {
            let cfg = match payload.get("dynamicRouting") {
                Some(value) if !value.is_null() => {
                    serde_json::from_value::<DynamicRoutingSettings>(value.clone())
                        .map_err(|error| format!("试跑配置格式无效：{error}"))?
                }
                _ => tauri::async_runtime::spawn_blocking(|| GatewayStore::default().load())
                    .await
                    .map_err(|error| format!("读取动态路由任务异常：{error}"))?
                    .map_err(|error| format!("读取动态路由配置失败：{error}"))?
                    .dynamic_routing,
            };
            let agent = payload
                .get("agent")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let source_model = payload
                .get("sourceModel")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let signals = build_dry_run_signals(&payload);
            let matched = dynamic_route::evaluate_rules(&cfg, agent, source_model, &signals);
            Ok(json!({
                "status": "ok",
                "matched": matched,
                "signals": signals,
            }))
        }
        other => Err(format!("未知的动态路由动作：{other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use codex_plus_core::gateway::dynamic_route::DynamicRouteRule;

    #[test]
    fn normalize_assigns_unique_rule_ids_when_empty_or_duplicate() {
        let settings = DynamicRoutingSettings {
            enabled: true,
            rules: vec![
                DynamicRouteRule {
                    id: String::new(),
                    name: "  大上下文  ".to_string(),
                    enabled: true,
                    agents: vec![" codex ".to_string(), "".to_string()],
                    source_models: vec![" claude-* ".to_string()],
                    condition: DynamicRouteCondition::ContextTokensOver { min_tokens: 80_000 },
                    target_model: " group/long ".to_string(),
                },
                DynamicRouteRule {
                    id: "rule-fixed".to_string(),
                    name: "规则 A".to_string(),
                    enabled: true,
                    agents: Vec::new(),
                    source_models: Vec::new(),
                    condition: DynamicRouteCondition::ThinkingEnabled,
                    target_model: "openai/o3".to_string(),
                },
                DynamicRouteRule {
                    id: "rule-fixed".to_string(),
                    name: "规则 B".to_string(),
                    enabled: true,
                    agents: Vec::new(),
                    source_models: Vec::new(),
                    condition: DynamicRouteCondition::HasImages,
                    target_model: "openai/gpt-4o".to_string(),
                },
            ],
            intent: Default::default(),
        };

        let normalized = normalize_settings(settings);
        assert!(normalized.rules[0].id.starts_with("rule-"));
        assert_eq!(normalized.rules[0].name, "大上下文");
        assert_eq!(normalized.rules[0].target_model, "group/long");
        assert_eq!(normalized.rules[0].agents, vec!["codex"]);
        assert_eq!(normalized.rules[1].id, "rule-fixed");
        assert!(normalized.rules[2].id.starts_with("rule-"));
        assert_ne!(normalized.rules[2].id, "rule-fixed");
        assert_ne!(normalized.rules[0].id, normalized.rules[2].id);
    }

    #[test]
    fn dry_run_signal_builder_reads_optional_fields() {
        let signals = build_dry_run_signals(&json!({
            "prompt": "请翻译这段代码注释",
            "estimatedTokens": 92000,
            "thinkingEnabled": true,
            "toolCount": 3,
            "hasImages": true,
            "isBackground": false
        }));
        assert_eq!(signals.estimated_tokens, 92_000);
        assert!(signals.thinking_enabled);
        assert_eq!(signals.tool_count, 3);
        assert!(signals.has_images);
        assert!(!signals.is_background);
        assert_eq!(signals.last_user_text, "请翻译这段代码注释");
    }
}
