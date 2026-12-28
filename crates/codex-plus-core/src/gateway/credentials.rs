//! 一家供应商里的多个凭据：多个 API Key，或登录进同一家的多个账号。
//!
//! 第一个账号仍放在 `relay.auth_contents`，其余账号放在 `relay.accounts`，只有一个账号时和以前完全一样。
//! 请求时每个凭据各是一个候选（见 [`crate::gateway::key_pool::expand_keys`]），按这家设的分法排先后，
//! 每个凭据可以单独停用、设权重、限定模型，账号还能设额度上限
//! （见 [`crate::gateway::store::ProviderCredentials`]）。
//!
//! 在列表外面登录是新建一家；在一家里面「添加账号」才进这里的 [`add_account`]。

use std::collections::{BTreeMap, HashMap, HashSet};

use anyhow::bail;
use serde::{Deserialize, Serialize};

use crate::gateway::key_pool;
use crate::gateway::quota::ProviderQuota;
use crate::gateway::store::{
    CredentialRotation, CredentialSettings, GatewayProvider, GatewaySettings, GatewayStore,
    ProviderCredentials,
};
use crate::settings::{RelayAccount, RelayProfile};

/// 自定义的供应商名和主账号标签可以不同。晋升时只保留与该登录身份绑定的打码标签。
const PRIMARY_ACCOUNT_LABEL: &str = "primaryAccountLabel";

/// 登录型账号的种类：`chatgpt`（官方通道），或凭据里记的种类（`copilot` / `grok` / `chatgpt-api` /
/// 订阅的 `sub:<id>`）。API Key 供应商返回 None。
pub fn login_kind(relay: &RelayProfile) -> Option<String> {
    if crate::official_login::member_uses_official_login_transport(relay) {
        return Some("chatgpt".to_string());
    }
    crate::gateway::accounts::relay_account_kind(relay)
}

/// 凭据里认人的字段：同一个人再登录一次时只换 token，不重复加。
fn identity_field(kind: &str) -> &'static str {
    match kind {
        "copilot" => "login",
        "grok" => "email",
        "chatgpt-api" => "subject",
        _ => "account",
    }
}

/// 原生模型 ID 固定账号时只留身份摘要。同一账号正常刷新 token 后仍可用；
/// 旧凭据缺少稳定身份时，凭据变化后需重新确认，避免同一槽位被新账号接管。
pub fn account_fingerprint(relay: &RelayProfile) -> Option<String> {
    use sha2::{Digest, Sha256};

    let kind = login_kind(relay)?;
    let identity = if kind == "chatgpt" {
        crate::native_auth::account_scope(&relay.auth_contents)
    } else {
        login_identity(&kind, &relay.auth_contents)
    };
    let mut hash = Sha256::new();
    hash.update(kind.as_bytes());
    hash.update([0]);
    hash.update(identity.as_deref().unwrap_or(&relay.auth_contents).as_bytes());
    Some(format!("{:x}", hash.finalize()))
}

/// 槽位变化不改变账号的统计键。供应商前缀用于只清理这一家的读数和历史价格。
pub(super) fn account_usage_key(provider_id: &str, identity: &str) -> String {
    format!("{provider_id}{}identity:{identity}", crate::settings::ACCOUNT_REF_SEPARATOR)
}

pub(crate) fn usage_identity<'a>(provider_id: &str, key: &'a str) -> Option<&'a str> {
    key.strip_prefix(provider_id)?
        .strip_prefix(crate::settings::ACCOUNT_REF_SEPARATOR)?
        .strip_prefix("identity:")
}

fn login_identity(kind: &str, contents: &str) -> Option<String> {
    serde_json::from_str::<serde_json::Value>(contents)
        .ok()?
        .get(identity_field(kind))?
        .as_str()
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

/// 两份登录凭据是不是同一个人的同一个账号。
pub fn same_login(kind: &str, left: &str, right: &str) -> bool {
    if kind == "chatgpt" {
        return crate::gateway::accounts::same_chatgpt_login(left, right);
    }
    login_identity(kind, left).is_some_and(|left| Some(left) == login_identity(kind, right))
}

/// 卡片上的重新登录只更新当前主账号，不能意外新增或改到另一家。
pub fn relogin(store: &GatewayStore, provider_id: &str, login: &RelayProfile) -> anyhow::Result<String> {
    let Some(kind) = login_kind(login) else { bail!("没有拿到订阅账号") };
    let (_, name) = store.update(|gateway| {
        let Some(provider) = gateway.providers.iter_mut().find(|p| p.relay.id == provider_id)
            else { bail!("重新登录的供应商已移除") };
        let matches = if kind == "chatgpt" {
            crate::gateway::accounts::refreshes_chatgpt_login(provider, &login.auth_contents)
        } else {
            same_login(&kind, &provider.relay.auth_contents, &login.auth_contents)
        };
        if !matches || provider.linked_codex_relay.is_some()
            || login_kind(&provider.relay).as_deref() != Some(kind.as_str()) {
            bail!("登录身份与当前订阅不匹配，请使用原账号和工作区重新登录");
        }
        provider.relay.auth_contents.clone_from(&login.auth_contents);
        Ok(provider.relay.name.clone())
    })?;
    key_pool::forget_key(provider_id, if kind == "chatgpt" {
        key_pool::OFFICIAL_KEY_ID
    } else {
        key_pool::PRIMARY_KEY_ID
    });
    crate::gateway::quota::forget_credential(provider_id);
    Ok(format!("已更新「{name}」的登录。"))
}

/// 把一次登录得到的账号加进 `provider_id` 这一家。
///
/// 账号种类要和这家一样（ChatGPT 账号只能加进 ChatGPT 那家）。同一个人已经在这家里（第一个账号或其余账号）时
/// 只换它的 token。返回给界面看的一句话。
pub fn add_account(
    store: &GatewayStore,
    provider_id: &str,
    login: &RelayProfile,
) -> anyhow::Result<String> {
    let Some(kind) = login_kind(login) else {
        bail!("这次登录没有拿到账号凭据");
    };
    let (_, message) = store.update(|gateway| {
        let Some(provider) = gateway
            .providers
            .iter_mut()
            .find(|provider| provider.relay.id == provider_id)
        else {
            bail!("供应商不存在：{provider_id}");
        };
        let relay = &mut provider.relay;
        if login_kind(relay).as_deref() != Some(kind.as_str()) {
            bail!("「{}」不是同一种账号，不能加进去；要单独用请在列表里添加", relay.name);
        }
        if same_login(&kind, &relay.auth_contents, &login.auth_contents) {
            relay.auth_contents = login.auth_contents.clone();
            return Ok(format!("已更新「{}」的登录。", relay.name));
        }
        if let Some(account) = relay
            .accounts
            .iter_mut()
            .find(|account| same_login(&kind, &account.auth_contents, &login.auth_contents))
        {
            account.auth_contents = login.auth_contents.clone();
            if !login.name.trim().is_empty() {
                account.name = login.name.clone();
            }
            return Ok(format!("已更新「{}」的登录。", account.name));
        }
        let number = (relay.accounts.len() + 2..)
            .find(|number| {
                let candidate = format!("account-{number}");
                !relay.accounts.iter().any(|account| account.id == candidate)
            })
            .unwrap_or_default();
        // ChatGPT 的附加账号可被直连配置和原生登录引用。删除后再添加不得复用旧引用。
        let id = if kind == "chatgpt" {
            format!("account-{}", uuid::Uuid::new_v4().simple())
        } else {
            format!("account-{number}")
        };
        relay.accounts.push(RelayAccount {
            id: id.clone(),
            name: login.name.clone(),
            auth_contents: login.auth_contents.clone(),
        });
        // 新账号可能用到早先删掉的同名账号的额度设置：清掉。
        provider.credentials.settings.remove(&id);
        let total = provider.relay.accounts.len() + 1;
        Ok(format!("已把「{}」加进「{}」，这家现在有 {total} 个账号。", login.name, provider.relay.name))
    })?;
    Ok(message)
}

fn ensure_login_not_displaced(
    relay: &RelayProfile,
    credential_id: &str,
    settings: &crate::settings::BackendSettings,
) -> anyhow::Result<()> {
    let primary = is_primary_credential(credential_id);
    let affected = |reference: &str| {
        if reference == relay.id { return primary; }
        let Some((provider, slot)) = crate::gateway::store::split_credential_ref(reference) else { return false };
        provider == relay.id && if primary {
            relay.accounts.first().is_some_and(|next| next.id == slot)
        } else { slot == credential_id }
    };
    if crate::native_auth::selection_account_ref(settings).is_some_and(affected)
        || settings.relay_profiles.iter().any(|p| affected(p.official_account_ref.trim()))
    {
        bail!("移除此账号会改变正在使用的登录身份，请先切换 Codex 登录身份或解除供应商账号绑定");
    }
    Ok(())
}

/// 从一家里移除一个账号。`credential_id` 是凭据 id（第一个账号是 `primary` / `official`）。
/// 只剩一个账号时不能移除（要不用了就删掉这家）。移除第一个账号时下一个账号顶上来。
pub fn remove_account(
    store: &GatewayStore,
    provider_id: &str,
    credential_id: &str,
) -> anyhow::Result<GatewaySettings> {
    remove_account_if_current(store, provider_id, credential_id, None)
}

/// 弹窗确认期间账号仍可能被其他入口移除或替换。在同一次存储更新中核对当前身份。
pub fn remove_account_if_current(
    store: &GatewayStore,
    provider_id: &str,
    credential_id: &str,
    revision: Option<&str>,
) -> anyhow::Result<GatewaySettings> {
    // 与原生登录选择串行，避免确认到写入之间发生账号替换。测试用的独立 store 不读默认设置。
    let is_native_store = store.path == GatewayStore::default_path()
        && store.load()?.provider(provider_id).is_some_and(|p| login_kind(&p.relay).as_deref() == Some("chatgpt"));
    let _guard = is_native_store.then(crate::official_login::native_auth_selection_write_guard).transpose()?;
    let settings = is_native_store.then(|| crate::settings::SettingsStore::default().load()).transpose()?;
    let (gateway, ()) = store.update(|gateway| {
        let Some(provider) = gateway
            .providers
            .iter_mut()
            .find(|provider| provider.relay.id == provider_id)
        else {
            bail!("供应商不存在：{provider_id}");
        };
        if provider.relay.accounts.is_empty() {
            bail!("这家只有一个账号；不用了请直接删除这家供应商");
        }
        if let Some(expected) = revision
            && !key_pool::expand_keys(&provider.relay).iter().any(|candidate| {
                candidate.key.key_id == credential_id && credential_revision(provider, &candidate.key) == expected
            })
        {
            bail!("账号或分配设置有变化，请刷新后再移除");
        }
        if let Some(settings) = &settings {
            ensure_login_not_displaced(&provider.relay, credential_id, settings)?;
        }
        let primary = is_primary_credential(credential_id);
        super::store::ProviderPriceArchive::remember(
            &mut gateway.forgotten_prices,
            provider,
            Some(if primary { "" } else { credential_id }),
        );
        // 主账号移除后第二个账号会接替它的槽位。跟随被提升的账号，保留被移除账号的失效记录。
        let promoted = primary.then(|| provider.relay.accounts[0].id.clone());
        if primary {
            if crate::official_login::is_lent_to_codex(&provider.relay) {
                bail!("这个账号正借给 Codex 登录，先在 Codex 里换掉它再移除");
            }
            let next = provider.relay.accounts.remove(0);
            if login_kind(&provider.relay).as_deref() == Some("chatgpt") {
                let baseline = provider.extra.remove(&crate::native_auth::projection_key(&next.id));
                let key = crate::native_auth::projection_key("");
                provider.extra.remove(&key);
                if let Some(baseline) = baseline { provider.extra.insert(key, baseline); }
            }
            provider.relay.auth_contents = next.auth_contents;
            provider.relay.api_key.clear();
            let name = provider.relay.name.trim();
            let automatic_name = name.is_empty() || name == "主账号"
                || ["ChatGPT", "Copilot", "GitHub Copilot", "SuperGrok", "ChatGPT API"]
                    .iter()
                    .any(|prefix| name == *prefix || (name.starts_with(prefix) && name.contains(" · ")));
            let label = if next.name.trim().is_empty() {
                "主账号".to_string()
            } else {
                next.name
            };
            provider.extra.remove(PRIMARY_ACCOUNT_LABEL);
            if automatic_name {
                provider.relay.name = label;
            } else if let Some(identity) = account_fingerprint(&provider.relay) {
                provider.extra.insert(PRIMARY_ACCOUNT_LABEL.into(), serde_json::json!({
                    "identity": identity,
                    "label": crate::gateway::accounts::mask_account_name(&label),
                }));
            }
            // 顶上来的账号换成第一个账号的凭据 id，它的设置跟着走；被移除的第一个账号的设置不留。
            let primary_id = primary_credential_id(&provider.relay);
            provider.credentials.settings.remove(key_pool::PRIMARY_KEY_ID);
            provider.credentials.settings.remove(key_pool::OFFICIAL_KEY_ID);
            if let Some(settings) = provider.credentials.settings.remove(&next.id) {
                provider.credentials.settings.insert(primary_id.clone(), settings);
            }
            // 排过的先后里：被移除的第一个账号去掉，顶上来的那个换成第一个账号的 id、位置不变。
            let order = &mut provider.credentials.order;
            order.retain(|id| id != key_pool::PRIMARY_KEY_ID && id != key_pool::OFFICIAL_KEY_ID);
            if let Some(slot) = order.iter_mut().find(|id| **id == next.id) {
                *slot = primary_id;
            }
        } else {
            let Some(position) = provider
                .relay
                .accounts
                .iter()
                .position(|account| account.id == credential_id)
            else {
                bail!("这个账号已经不在了，刷新后再试");
            };
            provider.relay.accounts.remove(position);
            provider.extra.remove(&crate::native_auth::projection_key(credential_id));
            provider.credentials.settings.remove(credential_id);
            provider.credentials.order.retain(|id| id != credential_id);
        }
        ensure_enabled_credential(provider);
        let primary_id = primary_credential_id(&provider.relay);
        for binding in gateway.bindings.values_mut() {
            for target in binding.native_model_defaults.values_mut() {
                if target.selection.provider_id != provider_id || target.credential_id.is_empty() {
                    continue;
                }
                if target.credential_id == credential_id || (primary && is_primary_credential(&target.credential_id)) {
                    target.selection.provider_removed = true;
                } else if promoted.as_deref() == Some(&target.credential_id) {
                    target.credential_id = primary_id.clone();
                }
            }
        }
        Ok(())
    })?;
    Ok(gateway)
}

fn is_primary_credential(credential_id: &str) -> bool {
    credential_id == key_pool::PRIMARY_KEY_ID || credential_id == key_pool::OFFICIAL_KEY_ID
}

fn primary_credential_id(relay: &RelayProfile) -> String {
    if crate::official_login::member_uses_official_login_transport(relay) {
        key_pool::OFFICIAL_KEY_ID.to_string()
    } else {
        key_pool::PRIMARY_KEY_ID.to_string()
    }
}

/// 用配置里的标识和实际值匹配凭据。只借用本次读写中的数据，不另存 Key。
pub(super) fn api_keys(relay: &RelayProfile) -> Vec<(&str, &str)> {
    let mut keys: Vec<_> = relay
        .api_keys
        .iter()
        .filter(|entry| !entry.api_key.trim().is_empty())
        .map(|entry| (entry.id.as_str(), entry.api_key.trim()))
        .collect();
    if keys.is_empty() && !relay.api_key.trim().is_empty() {
        keys.push((super::apply::DEFAULT_KEY_ID, relay.api_key.trim()));
    }
    keys
}

/// 导入的数据可能包含同值不同 id 的 Key。先保留同名同值项，再按原顺序一一匹配其余同值项。
/// 持久策略用实际值匹配，运行时只保留值的指纹，两者使用相同的迁移顺序。
pub(super) fn match_api_keys<'old, 'new, V: Copy + Eq + std::hash::Hash>(
    previous: &[(&'old str, V)],
    current: &[(&'new str, V)],
) -> Vec<(&'old str, &'new str)> {
    let old: HashSet<_> = previous.iter().copied().collect();
    let mut retained = HashSet::new();
    let mut renamed: HashMap<_, Vec<_>> = HashMap::new();
    for &(id, value) in current.iter().rev() {
        if old.contains(&(id, value)) {
            retained.insert(id);
        } else {
            renamed.entry(value).or_default().push(id);
        }
    }
    previous
        .iter()
        .filter_map(|&(id, value)| {
            let target = retained
                .get(id)
                .copied()
                .or_else(|| renamed.get_mut(&value).and_then(Vec::pop))?;
            Some((id, target))
        })
        .collect()
}

/// 设置和排序都用运行时 id（单 Key 为 primary）。先根据旧表找到原来的 Key，再按值查新表，
/// 避免重编号、互换位置或复用已删标识时串用设置。没有旧表时只修复历史遗留的标识。
pub(super) fn reconcile_api_key_settings(
    previous: &[(&str, &str)],
    relay: &RelayProfile,
    credentials: &mut ProviderCredentials,
) -> bool {
    if (credentials.settings.is_empty() && credentials.order.is_empty())
        || !super::apply::manages_api_keys(relay)
    {
        return false;
    }
    let current = api_keys(relay);
    if current.is_empty() {
        if previous.is_empty() {
            return false;
        }
        credentials.settings.clear();
        credentials.order.clear();
        return true;
    }
    let previous = if previous.is_empty() {
        &current
    } else {
        previous
    };
    let primary = key_pool::PRIMARY_KEY_ID;
    if previous == current {
        // 绝大多数加载只需确认没有遗留的别名或已删除的标识。
        let valid: HashSet<_> = if current.len() == 1 {
            HashSet::from([primary])
        } else {
            current.iter().map(|entry| entry.0).collect()
        };
        let mut ordered = HashSet::new();
        if credentials
            .settings
            .keys()
            .all(|id| valid.contains(id.as_str()))
            && credentials
                .order
                .iter()
                .all(|id| valid.contains(id.as_str()) && ordered.insert(id))
        {
            return false;
        }
    }
    // 旧版从单 Key 添加第二把时，原先的 primary 仍指向原有的第一把（旧版默认名 default）。
    // 反过来删到只剩一把时，也可能还写着它原有的命名 id。两份都在时优先使用当前生效的设置。
    let original = previous
        .iter()
        .find(|(id, _)| *id == super::apply::DEFAULT_KEY_ID)
        .unwrap_or(&previous[0])
        .0;
    let has_named_primary = previous.iter().any(|(id, _)| *id == primary);
    let mut moved = HashMap::new();
    let mut settings = BTreeMap::new();
    for (id, name) in match_api_keys(previous, &current) {
        let target = if current.len() == 1 { primary } else { name };
        let source = if previous.len() == 1 { primary } else { id };
        moved.insert(source, target);
        let alias = if previous.len() == 1 {
            Some(id)
        } else if !has_named_primary && id == original {
            Some(primary)
        } else {
            None
        };
        if let Some(alias) = alias {
            moved.insert(alias, target);
        }
        if let Some(policy) = credentials
            .settings_for(source)
            .or_else(|| alias.and_then(|name| credentials.settings_for(name)))
        {
            settings.insert(target.to_string(), policy.clone());
        }
    }
    let mut seen = HashSet::new();
    let order: Vec<_> = credentials
        .order
        .iter()
        .filter_map(|id| moved.get(id.as_str()).copied())
        .filter(|id| seen.insert(*id))
        .map(str::to_owned)
        .collect();
    if credentials.settings == settings && credentials.order == order {
        return false;
    }
    credentials.settings = settings;
    credentials.order = order;
    true
}

/// 保证一家供应商至少有一个凭据未被停用。
///
/// 移除账号、删减 Key 或加载已被旧版写坏的配置后，可能出现剩余凭据全部为 `disabled: true`。
/// 按当前顺序恢复第一个凭据的启用状态，避免整家报 502。
pub(crate) fn ensure_enabled_credential(provider: &mut GatewayProvider) -> bool {
    if provider.credentials.settings.is_empty() {
        return false;
    }
    let mut candidates = key_pool::expand_keys(&provider.relay);
    if candidates.is_empty() {
        return false;
    }
    provider
        .credentials
        .sort_by_order(&mut candidates, |candidate| candidate.key.key_id.as_str());
    let all_disabled = candidates.iter().all(|candidate| {
        provider
            .credentials
            .settings_for(&candidate.key.key_id)
            .is_some_and(|settings| settings.disabled)
    });
    if !all_disabled {
        return false;
    }
    let first_id = candidates[0].key.key_id.clone();
    if let Some(settings) = provider.credentials.settings.get_mut(&first_id) {
        settings.disabled = false;
        if settings.is_default() {
            provider.credentials.settings.remove(&first_id);
        }
    }
    true
}

/// 设这家的分法；None 表示跟全局的 Key 策略。
pub fn set_rotation(
    store: &GatewayStore,
    provider_id: &str,
    rotation: Option<CredentialRotation>,
) -> anyhow::Result<GatewaySettings> {
    let (gateway, ()) = store.update(|gateway| {
        provider_mut(gateway, provider_id)?.credentials.rotation = rotation;
        Ok(())
    })?;
    Ok(gateway)
}

/// 设这家各个 Key / 账号的先后（拖动排序）。`ids` 要恰好是这家现有的全部凭据 id。
pub fn set_order(
    store: &GatewayStore,
    provider_id: &str,
    ids: &[String],
) -> anyhow::Result<GatewaySettings> {
    let (gateway, ()) = store.update(|gateway| {
        let provider = provider_mut(gateway, provider_id)?;
        let current = key_pool::expand_keys(&provider.relay);
        apply_order(&mut provider.credentials, &current, ids.to_vec())
    })?;
    Ok(gateway)
}

fn apply_order(
    credentials: &mut ProviderCredentials,
    current: &[key_pool::KeyCandidate],
    ids: Vec<String>,
) -> anyhow::Result<()> {
    let mut known: HashSet<_> = current.iter().map(|candidate| &candidate.key.key_id).collect();
    if current.len() != ids.len() || !ids.iter().all(|id| known.remove(id)) {
        bail!("Key / 账号有变化，刷新后再排");
    }
    credentials.order = ids;
    Ok(())
}

/// 设一个凭据的单独设置；全是默认值时删掉这一项。权重限 1–1000，额度上限限 1–100%。
pub fn set_credential_settings(
    store: &GatewayStore,
    provider_id: &str,
    credential_id: &str,
    settings: CredentialSettings,
) -> anyhow::Result<GatewaySettings> {
    let (gateway, ()) = store.update(|gateway| {
        let provider = provider_mut(gateway, provider_id)?;
        let current = key_pool::expand_keys(&provider.relay);
        apply_settings(&mut provider.credentials, &current, credential_id, settings)?;
        validate_enabled(&provider.credentials, &current)
    })?;
    Ok(gateway)
}

fn apply_settings(
    credentials: &mut ProviderCredentials,
    current: &[key_pool::KeyCandidate],
    credential_id: &str,
    mut settings: CredentialSettings,
) -> anyhow::Result<()> {
    if !current.iter().any(|candidate| candidate.key.key_id == credential_id) {
        bail!("这个 Key / 账号已经不在了，刷新后再试");
    }
    settings.weight = settings.weight.map(|weight| weight.clamp(1, 1000));
    settings.used_percent_limit = settings.used_percent_limit.map(|limit| limit.clamp(1, 100));
    settings.models = settings
        .models
        .iter()
        .map(|model| model.trim().to_string())
        .filter(|model| !model.is_empty())
        .collect();
    settings.models.dedup();
    if settings.is_default() {
        credentials.settings.remove(credential_id);
    } else {
        credentials.settings.insert(credential_id.to_string(), settings);
    }
    Ok(())
}

fn validate_enabled(credentials: &ProviderCredentials, current: &[key_pool::KeyCandidate]) -> anyhow::Result<()> {
    if current.iter().all(|candidate| {
        credentials.settings_for(&candidate.key.key_id).is_some_and(|settings| settings.disabled)
    }) {
        bail!("至少要留一个 Key / 账号不停用；整家不用请关掉这家供应商");
    }
    Ok(())
}

fn ordered_candidates(provider: &GatewayProvider) -> Vec<key_pool::KeyCandidate> {
    let mut candidates = key_pool::expand_keys(&provider.relay);
    provider.credentials.sort_by_order(&mut candidates, |candidate| &candidate.key.key_id);
    candidates
}

/// 进程内的编辑版本。只向界面给出随机种子生成的摘要，正常刷新 token 和额度不影响编辑。
fn credential_revision(provider: &GatewayProvider, key: &key_pool::KeyRef) -> String {
    use std::hash::{BuildHasher, RandomState};
    static STATE: std::sync::OnceLock<RandomState> = std::sync::OnceLock::new();
    let settings = provider.credentials.settings_for(&key.key_id);
    let version = STATE.get_or_init(RandomState::new).hash_one((key, provider.credentials.rotation, settings));
    format!("{version:016x}")
}

/// 弹窗一次提交。expected 是原列表按显示顺序排列的编辑版本，order 只在调整了顺序时传入。
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CredentialChanges {
    pub expected: Vec<String>,
    pub order: Option<Vec<String>>,
    pub rotation: Option<CredentialRotation>,
    pub settings: BTreeMap<String, CredentialSettings>,
}

pub fn save_credentials(
    store: &GatewayStore,
    provider_id: &str,
    changes: CredentialChanges,
) -> anyhow::Result<GatewaySettings> {
    let (gateway, ()) = store.update(|gateway| {
        let provider = provider_mut(gateway, provider_id)?;
        let current = ordered_candidates(provider);
        if !current.iter().map(|candidate| credential_revision(provider, &candidate.key)).eq(changes.expected)
        {
            bail!("Key / 账号或分配设置有变化，请刷新后再保存");
        }
        let credentials = &mut provider.credentials;
        if let Some(order) = changes.order {
            apply_order(credentials, &current, order)?;
        }
        credentials.rotation = changes.rotation;
        for (id, settings) in changes.settings {
            apply_settings(credentials, &current, &id, settings)?;
        }
        // 唯一启用的凭据可在一次提交中换人，只验证全部修改应用后的最终集合。
        validate_enabled(credentials, &current)
    })?;
    Ok(gateway)
}

fn provider_mut<'a>(
    gateway: &'a mut GatewaySettings,
    provider_id: &str,
) -> anyhow::Result<&'a mut GatewayProvider> {
    gateway
        .providers
        .iter_mut()
        .find(|provider| provider.relay.id == provider_id)
        .ok_or_else(|| anyhow::anyhow!("供应商不存在：{provider_id}"))
}

/// 界面上的一个凭据（Key 原文、token 不出后端）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CredentialView {
    /// 凭据 id：设置、移除按它找。
    pub id: String,
    pub revision: String,
    /// `account`（登录账号）或 `key`（API Key）。
    pub kind: &'static str,
    /// 打码后的账号名或 Key。
    pub label: String,
    /// 用户给 API Key 填写的备注名（#3367）；无自定义备注或登录账号时为空。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub note: String,
    /// 订阅账号的套餐；Key 为空。
    pub plan: String,
    pub quota: Option<ProviderQuota>,
    pub settings: CredentialSettings,
}

/// 这家的全部凭据，按请求时的书写顺序（第一个账号 / 当前 Key 在前）。
pub fn views(provider: &GatewayProvider) -> Vec<CredentialView> {
    let relay = &provider.relay;
    let masked_keys = crate::gateway::apply::provider_keys(relay);
    ordered_candidates(provider)
        .into_iter()
        .map(|candidate| {
            let view = &candidate.relay;
            let account = login_kind(view).is_some();
            let (label, note) = if account {
                let name = if view.account_id.is_empty() {
                    provider.extra.get(PRIMARY_ACCOUNT_LABEL)
                        .filter(|entry| entry["identity"].as_str().is_some_and(|identity| {
                            account_fingerprint(view).as_deref() == Some(identity)
                        }))
                        .and_then(|entry| entry["label"].as_str())
                        .unwrap_or(&relay.name)
                        .to_string()
                } else {
                    relay
                        .accounts
                        .iter()
                        .find(|entry| entry.id == view.account_id)
                        .map(|entry| entry.name.clone())
                        .unwrap_or_default()
                };
                (crate::gateway::accounts::mask_account_name(&name), String::new())
            } else {
                let key_view = masked_keys
                    .iter()
                    .find(|entry| entry.id == candidate.key.key_id)
                    .or(masked_keys.first().filter(|_| masked_keys.len() == 1));
                let label = key_view
                    .map(|entry| entry.masked.clone())
                    .unwrap_or_else(|| crate::gateway::apply::mask_api_key(&view.api_key));
                let note = key_view.map(|entry| entry.name.clone()).unwrap_or_default();
                (label, note)
            };
            CredentialView {
                id: candidate.key.key_id.clone(),
                revision: credential_revision(provider, &candidate.key),
                kind: if account { "account" } else { "key" },
                label,
                note,
                plan: if account {
                    crate::gateway::accounts::account_plan(view)
                } else {
                    String::new()
                },
                quota: account
                    .then(|| crate::gateway::quota::quota_for_relay(view))
                    .flatten(),
                settings: provider
                    .credentials
                    .settings_for(&candidate.key.key_id)
                    .cloned()
                    .unwrap_or_default(),
            }
        })
        .collect()
}

/// 这家实际用的分法（界面显示用）。
pub fn rotation(provider: &GatewayProvider, gateway: &GatewaySettings) -> CredentialRotation {
    provider.credentials.rotation_or(gateway.key_policy.mode)
}

#[cfg(test)]
mod native_login_reference_tests {
    use super::*;
    use crate::settings::{BackendSettings, NativeAuthSelection};

    #[test]
    fn removing_a_login_cannot_silently_retarget_a_saved_selection() {
        let relay = RelayProfile {
            id: "pool".into(),
            accounts: ["second", "third"].into_iter().map(|id| RelayAccount {
                id: id.into(), name: id.into(), auth_contents: String::new(),
            }).collect(),
            ..Default::default()
        };
        let mut settings = BackendSettings::default();
        settings.native_auth_selection = Some(NativeAuthSelection::Account {account_ref: "pool~second".into()});
        assert!(ensure_login_not_displaced(&relay, "second", &settings).is_err());
        assert!(ensure_login_not_displaced(&relay, key_pool::OFFICIAL_KEY_ID, &settings).is_err());
        assert!(ensure_login_not_displaced(&relay, "third", &settings).is_ok());
        settings.native_auth_selection = None;
        settings.relay_profiles = vec![RelayProfile { official_account_ref: "pool".into(), ..Default::default() }];
        assert!(ensure_login_not_displaced(&relay, key_pool::OFFICIAL_KEY_ID, &settings).is_err());
        assert!(ensure_login_not_displaced(&relay, "second", &settings).is_ok());
    }
}
