//! Codex 的原生模型 ID 可单独固定到某个供应商或登录账号（#3974）。
//! 选择与自动组分开保存。每次求解都重新检查账号、模型和接入范围，失效时拒绝改派。

use anyhow::{Context, ensure};

use super::store::{
    AgentBinding, DefaultModelSelection, GROUP_MODEL_PREFIX, GatewayProvider, GatewaySettings,
    GatewayStore, NativeModelDefault,
};
use super::{credentials, key_pool, route};
use crate::settings::RelayProfile;
use crate::tools::ToolId;

/// 请求改写之前就要识别绑定，避免父回合继承、动态路由先替换掉用户指定的原生 ID。
pub(super) fn is_pinned(gateway: &GatewaySettings, agent: &ToolId, requested: &str) -> bool {
    if *agent != ToolId::Codex {
        return false;
    }
    let Some(binding) = gateway.active_binding(agent) else {
        return false;
    };
    if binding.native_model_defaults.is_empty() {
        return false;
    }
    let requested = if requested.trim().is_empty() {
        &binding.model
    } else {
        requested
    };
    let (slug, _) = crate::model_suffix::parse_model_suffix(requested.trim());
    let logical = route::codex_alias_target(gateway, binding, &slug);
    binding
        .native_model_default(logical.as_deref().unwrap_or(&slug))
        .is_some()
}

/// 仅接受上游列出的对话模型。组、内部别名和专用模型各有独立的分派规则。
pub fn is_candidate(model: &str) -> bool {
    let key = model.trim().to_ascii_lowercase();
    !key.is_empty()
        && !key.starts_with(GROUP_MODEL_PREFIX)
        && !key.starts_with(route::CODEX_TRANSPORT_ALIAS_PREFIX)
        && !route::is_pattern(&key)
        && !crate::aggregate_catalog::is_aggregate_memory_model(&key)
        && key != crate::aggregate_catalog::CODEX_AUTO_REVIEW_MODEL
        && !super::images::is_image_model(&key)
        && !route::is_non_chat_model(&key)
}

/// 只修改指定模型。清除时允许目标已经移除，旧窗口回写整份 Agent 绑定也不会覆盖新选择。
pub fn save_default(
    store: &GatewayStore,
    model: &str,
    provider_id: Option<&str>,
    credential_id: Option<&str>,
) -> anyhow::Result<()> {
    let (model, _) = crate::model_suffix::parse_model_suffix(model.trim());
    let key = model.to_ascii_lowercase();
    ensure!(!key.is_empty(), "请选择原生模型 ID");
    let _guard = super::apply::AGENT_CONFIG_LOCK
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    store.update(|gateway| {
        let Some(id) = provider_id else {
            if let Some(binding) = gateway.bindings.get_mut(ToolId::Codex.as_str()) {
                binding.native_model_defaults.remove(&key);
            }
            return Ok(());
        };
        ensure!(is_candidate(&key), "请选择供应商实际提供的对话模型");
        let provider = gateway.provider(id).context("所选供应商已移除")?;
        let binding = gateway.binding(&ToolId::Codex);
        ensure!(
            !binding.is_some_and(
                |b| b.native_model_default(&key).is_none() && b.selection_for(&key).is_some()
            ),
            "该原生模型 ID 与已保存的带前缀模型冲突，请先重新选择模型"
        );
        let credential_id = credential_id.unwrap_or_default();
        let (_, upstream_model, account_fingerprint) =
            target(provider, binding, &model, credential_id)?;
        let choice = NativeModelDefault {
            selection: DefaultModelSelection {
                provider_id: provider.relay.id.clone(),
                upstream_model,
                provider_source: provider.source.clone(),
                provider_removed: false,
            },
            credential_id: credential_id.to_owned(),
            account_fingerprint,
        };
        let codex = gateway
            .bindings
            .entry(ToolId::Codex.as_str().into())
            .or_default();
        codex.native_model_defaults.insert(key, choice);
        Ok(())
    })?;
    Ok(())
}

pub(super) fn resolve(
    gateway: &GatewaySettings,
    binding: &AgentBinding,
    model: &str,
    choice: &NativeModelDefault,
) -> anyhow::Result<(RelayProfile, String)> {
    let selection = &choice.selection;
    let provider = gateway
        .provider(&selection.provider_id)
        .filter(|provider| {
            !selection.provider_removed
                && provider.source == selection.provider_source
                && selection.upstream_model.eq_ignore_ascii_case(model)
        })
        .context("固定的供应商或账号已移除或来源发生变化")?;
    let (relay, upstream, fingerprint) =
        target(provider, Some(binding), model, &choice.credential_id)?;
    ensure!(
        fingerprint == choice.account_fingerprint,
        "固定账号已变更，请重新选择账号"
    );
    Ok((relay, upstream))
}

fn target(
    provider: &GatewayProvider,
    binding: Option<&AgentBinding>,
    model: &str,
    credential_id: &str,
) -> anyhow::Result<(RelayProfile, String, String)> {
    ensure!(
        provider.enabled && !binding.is_some_and(|b| b.pool_exclude.contains(&provider.relay.id)),
        "所选供应商已停用或未接入 Codex"
    );
    let upstream = route::relay_models(&provider.relay)
        .into_iter()
        .find(|name| name.eq_ignore_ascii_case(model) && is_candidate(name))
        .context("所选供应商未提供该模型")?;
    if credential_id.is_empty() {
        ensure!(
            credentials::login_kind(&provider.relay).is_none()
                && !crate::official_login::is_official_login_profile(&provider.relay)
                && provider.relay.accounts.is_empty(),
            "请指定该模型使用的登录账号"
        );
        ensure!(
            key_pool::expand_keys(&provider.relay)
                .iter()
                .any(|candidate| {
                    provider
                        .credentials
                        .settings_for(&candidate.key.key_id)
                        .is_none_or(|settings| {
                            !settings.disabled && settings.allows_model(&upstream)
                        })
                }),
            "所选供应商没有分配给该模型的可用 Key"
        );
        return Ok((provider.relay.clone(), upstream, String::new()));
    }
    let candidate = key_pool::expand_keys(&provider.relay)
        .into_iter()
        .find(|candidate| candidate.key.key_id == credential_id)
        .context("所选账号已移除")?;
    let fingerprint =
        credentials::account_fingerprint(&candidate.relay).context("所选账号需要重新登录")?;
    if let Some(settings) = provider.credentials.settings_for(credential_id) {
        ensure!(
            !settings.disabled && settings.allows_model(&upstream),
            "所选账号已停用或未分配该模型"
        );
    }
    // 展开后的账号视图没有兄弟账号，后面的额度检查、Key 排序和重试都只会看到它。
    Ok((candidate.relay, upstream, fingerprint))
}
