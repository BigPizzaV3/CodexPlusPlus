//! Explicit native ChatGPT identity selection and canonical gateway account binding.

use std::path::Path;

use anyhow::Context;
use serde_json::Value;

use crate::gateway::store::{GatewayProvider, GatewayStore};
use crate::settings::{BackendSettings, NativeAuthSelection, RelayProfile, SettingsStore};

fn jwt_claims(token: &str) -> Option<Value> {
    let payload = token.split('.').nth(1)?;
    use base64::Engine;
    let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload.as_bytes())
        .ok()
        .or_else(|| {
            base64::engine::general_purpose::URL_SAFE
                .decode(payload.as_bytes())
                .ok()
        })?;
    serde_json::from_slice(&decoded).ok()
}

fn token_claim(auth: &Value, key: &str) -> Option<String> {
    let tokens = auth.get("tokens")?;
    for name in ["id_token", "access_token"] {
        if let Some(token) = tokens.get(name).and_then(Value::as_str) {
            if let Some(claims) = jwt_claims(token) {
                let value = claims
                    .get(key)
                    .or_else(|| claims.pointer(key))
                    .and_then(Value::as_str);
                if let Some(value) = value {
                    if !value.trim().is_empty() {
                        return Some(value.trim().to_string());
                    }
                }
            }
        }
    }
    None
}

/// Stable, opaque account scope used for sharing official quota readings.
/// An incomplete identity deliberately returns None and is never merged with another account.
pub fn account_scope(auth_contents: &str) -> Option<String> {
    let auth: Value = serde_json::from_str(auth_contents).ok()?;
    let tokens = auth.get("tokens")?;
    let workspace = tokens
        .get("account_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .or_else(|| token_claim(&auth, "/https:~1~1api.openai.com~1auth/chatgpt_account_id"))?;
    let subject = token_claim(&auth, "sub")
        .or_else(|| token_claim(&auth, "/https:~1~1api.openai.com~1auth/chatgpt_user_id"))?;
    let issuer = token_claim(&auth, "iss").unwrap_or_else(|| "https://auth.openai.com".to_string());
    Some(format!("{issuer}|{subject}|{workspace}"))
}

fn token_pair(auth_contents: &str) -> Option<(String, String, String)> {
    let auth: Value = serde_json::from_str(auth_contents).ok()?;
    let tokens = auth.get("tokens")?;
    Some((
        tokens
            .get("account_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_string(),
        tokens
            .get("access_token")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_string(),
        tokens
            .get("refresh_token")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_string(),
    ))
}

/// Strict account equality. Complete subject/workspace identity wins; otherwise only
/// the exact same token generation is accepted as a conservative legacy fallback.
pub fn same_account(left: &str, right: &str) -> bool {
    match (account_scope(left), account_scope(right)) {
        (Some(left), Some(right)) => return left == right,
        (Some(_), None) | (None, Some(_)) => return false,
        (None, None) => {}
    }
    let Some((left_account, left_access, left_refresh)) = token_pair(left) else {
        return false;
    };
    let Some((right_account, right_access, right_refresh)) = token_pair(right) else {
        return false;
    };
    !left_account.is_empty()
        && left_account == right_account
        && !left_access.is_empty()
        && left_access == right_access
        && !left_refresh.is_empty()
        && left_refresh == right_refresh
        && serde_json::from_str::<Value>(left)
            .ok()
            .and_then(|value| value.pointer("/tokens/id_token").cloned())
            == serde_json::from_str::<Value>(right)
                .ok()
                .and_then(|value| value.pointer("/tokens/id_token").cloned())
}

pub fn same_credential_generation(current: &str, expected: &str) -> bool {
    same_account(current, expected)
        && token_pair(current)
            .zip(token_pair(expected))
            .is_some_and(|(current, expected)| current.1 == expected.1 && current.2 == expected.2)
}

const NATIVE_GENERATION: &str = "nativeAuthGeneration";

fn credential_generation(auth: &str) -> anyhow::Result<String> {
    use sha2::{Digest, Sha256};
    let pair = token_pair(auth).context("ChatGPT 登录缺少 tokens")?;
    Ok(format!("{:x}", Sha256::digest(serde_json::to_vec(&pair)?)))
}

pub fn is_default_home(home: &Path) -> bool {
    let default = crate::codex_home::default_codex_home_dir();
    home == default
        || std::fs::canonicalize(home)
            .ok()
            .zip(std::fs::canonicalize(default).ok())
            .is_some_and(|(home, default)| home == default)
}

fn read_auth(home: &Path) -> anyhow::Result<Option<String>> {
    let path = home.join("auth.json");
    match std::fs::read_to_string(&path) {
        Ok(contents) => {
            auth_object(&contents).with_context(|| format!("无法解析 {}", path.display()))?;
            Ok(Some(contents))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("无法读取 {}", path.display())),
    }
}

fn auth_object(contents: &str) -> anyhow::Result<serde_json::Map<String, Value>> {
    if contents.trim().is_empty() {
        return Ok(serde_json::Map::new());
    }
    serde_json::from_str::<Value>(contents)?
        .as_object()
        .cloned()
        .context("auth.json 必须是 JSON 对象")
}

// 每个已登录账号单独记录最后一次写给 Codex 的凭据代次，首账号沿用旧键。
pub(crate) fn projection_key(slot: &str) -> String {
    if slot.is_empty() { NATIVE_GENERATION.into() } else { format!("{NATIVE_GENERATION}~{slot}") }
}

fn projection_slot(gateway: &crate::gateway::store::GatewaySettings, reference: &str) -> Option<(usize, String)> {
    // 与 GatewaySettings::credential 一致：完整供应商 ID 优先，随后才解析多账号引用。
    if let Some(i) = gateway.providers.iter().position(|provider| provider.relay.id == reference) {
        return Some((i, String::new()));
    }
    let (id, slot) = crate::gateway::store::split_credential_ref(reference)?;
    let i = gateway.providers.iter().position(|p| p.relay.id == id && p.relay.account_auth(slot).is_some())?;
    Some((i, slot.to_owned()))
}

fn preserve_auth(
    store: &GatewayStore,
    settings: &BackendSettings,
    live: &str,
) -> anyhow::Result<Option<String>> {
    if crate::official_login::official_login_from_auth_contents(live).is_none() {
        return Ok(None);
    }
    let generation = credential_generation(live)?;
    let (_, account_ref) = store.update(|gateway| {
        let selected = selection_account_ref(settings);
        let existing = selected.and_then(|reference| projection_slot(gateway, reference))
            .filter(|(i, slot)| gateway.providers[*i].relay.account_auth(slot)
                .is_some_and(|stored| same_account(stored, live)))
            .or_else(|| gateway.providers.iter().enumerate().find_map(|(i, provider)| {
                if same_credential_generation(&provider.relay.auth_contents, live) {
                    return Some((i, String::new()));
                }
                provider.relay.accounts.iter().find(|item| !item.id.is_empty()
                    && same_credential_generation(&item.auth_contents, live))
                    .map(|item| (i, item.id.clone()))
            }));
        if let Some((index, slot)) = existing {
            let provider = &mut gateway.providers[index];
            let reference = if slot.is_empty() { provider.relay.id.clone() } else {
                format!("{}~{slot}", provider.relay.id)
            };
            let stored = provider.relay.account_auth(&slot).context("所选 ChatGPT 账号已被删除")?;
            let current = credential_generation(stored)?;
            let key = projection_key(&slot);
            let baseline = provider.extra.get(&key).and_then(Value::as_str);
            // A completed gateway rotation must not be replaced by its old native projection.
            if current != generation && baseline == Some(generation.as_str()) {
                return Ok(Some(reference));
            }
            if current != generation && baseline.is_some_and(|baseline| baseline != current) {
                anyhow::bail!("原生登录与保存凭据同时更新，已停止切换以保留两边的新凭据");
            }
            let merged = merge_selected_auth(stored, Some(live))?;
            anyhow::ensure!(provider.relay.set_account_auth(&slot, merged), "所选 ChatGPT 账号已被删除");
            provider.extra.insert(key, Value::String(generation.clone()));
            return Ok(Some(reference));
        }
        // A preserved native session remains a backup, not a separately rotating gateway login.
        let mut stored_auth = auth_object(live)?;
        stored_auth.insert(
            crate::official_login::GATEWAY_OWNED_MARKER.to_string(),
            Value::Bool(true),
        );
        stored_auth.insert(
            crate::official_login::NATIVE_OWNED_MARKER.to_string(),
            Value::Bool(true),
        );
        stored_auth.remove(crate::official_login::LENT_TO_CODEX_MARKER);
        let relay = RelayProfile {
            id: format!("native-{}", uuid::Uuid::new_v4()),
            name: token_claim(&Value::Object(stored_auth.clone()), "email")
                .map(|email| format!("ChatGPT {email}"))
                .unwrap_or_else(|| "ChatGPT".to_string()),
            relay_mode: crate::settings::RelayMode::Official,
            base_url: String::new(),
            auth_contents: serde_json::to_string_pretty(&stored_auth)?,
            ..RelayProfile::default()
        };
        let account_ref = relay.id.clone();
        let mut provider: GatewayProvider = serde_json::from_value(serde_json::json!({
            "enabled": false,
            "source": "native:external",
            "relay": relay,
        }))?;
        provider.extra.insert(
            NATIVE_GENERATION.to_string(),
            Value::String(generation.clone()),
        );
        gateway.providers.push(provider);
        Ok(Some(account_ref))
    })?;
    Ok(account_ref)
}

/// Ingest the native login before a caller replaces or clears any auth fields.
/// Isolated homes must never import synthetic or unrelated credentials into the main pool.
pub fn preserve_live_auth(home: &Path) -> anyhow::Result<Option<String>> {
    if !is_default_home(home) {
        return Ok(None);
    }
    let settings = SettingsStore::default().load()?;
    if settings.native_auth_selection.is_none() {
        return Ok(None);
    }
    let live = read_auth(home)?;
    preserve_auth(
        &GatewayStore::default(),
        &settings,
        live.as_deref().unwrap_or_default(),
    )
}

fn project_with_selection(
    live: &str,
    proposed: &str,
    selection: Option<&NativeAuthSelection>,
    selected_auth: Option<&str>,
    preserve_local_login: bool,
) -> anyhow::Result<String> {
    let mut proposed = auth_object(proposed)?;
    let live_object = auth_object(live)?;
    // Non-login fields remain live-owned unless the caller intentionally changes them.
    for (key, value) in &live_object {
        if !["tokens", "auth_mode", "last_refresh"].contains(&key.as_str()) {
            proposed.entry(key.clone()).or_insert_with(|| value.clone());
        }
    }
    let proposed = serde_json::to_string(&proposed)?;
    let live_serialized = serde_json::to_string(&live_object)?;
    let keep_local_login =
        preserve_local_login && crate::chatgpt_compat_apply::auth_has_local_login(&live_serialized);
    match selection {
        Some(NativeAuthSelection::None) if keep_local_login => {
            merge_selected_auth(&proposed, Some(&live_serialized))
        }
        Some(NativeAuthSelection::None) => merge_selected_auth(&proposed, None),
        Some(NativeAuthSelection::Account { .. }) => merge_selected_auth(
            &proposed,
            Some(selected_auth.context("所选 ChatGPT 账号不存在")?),
        ),
        None if keep_local_login => merge_selected_auth(&proposed, Some(&live_serialized)),
        None if crate::official_login::official_login_from_auth_contents(&live_serialized)
            .is_some() =>
        {
            merge_selected_auth(&proposed, Some(&live_serialized))
        }
        None => Ok(proposed),
    }
}

/// Final native auth projection. Callers must still compare live bytes before publishing.
pub fn project_native_auth(home: &Path, proposed: &str) -> anyhow::Result<String> {
    project_native_auth_with_local_login(home, proposed, true)
}

pub(crate) fn project_native_auth_with_local_login(
    home: &Path,
    proposed: &str,
    allow_local_login: bool,
) -> anyhow::Result<String> {
    if !is_default_home(home) {
        return Ok(proposed.to_string());
    }
    let settings = SettingsStore::default().load()?;
    let preserve_local_login = allow_local_login
        && settings.chatgpt_compat_enabled
        && crate::chatgpt_compat_apply::written_for(home);
    if settings.native_auth_selection.is_none() && !preserve_local_login {
        return Ok(proposed.to_string());
    }
    let live = read_auth(home)?;
    let store = GatewayStore::default();
    preserve_auth(&store, &settings, live.as_deref().unwrap_or_default())?;
    let selected = selected_account_ref(&settings)
        .map(|account_ref| {
            let auth = gateway_auth(&account_ref)?;
            remember_projection(&store, &account_ref, &auth)?;
            Ok::<_, anyhow::Error>(auth)
        })
        .transpose()?;
    project_with_selection(
        live.as_deref().unwrap_or_default(),
        proposed,
        settings.native_auth_selection.as_ref(),
        selected.as_deref(),
        preserve_local_login,
    )
}

/// 当前 live `config.toml` 生效的供应商是否认可 `auth.json` 里的 ChatGPT 登录态：
/// 内置 `openai` 供应商始终认可；自定义供应商在声明 `requires_openai_auth = true` 时认可。
pub fn config_accepts_openai_login(config_contents: &str) -> bool {
    let Ok(doc) = config_contents.parse::<toml_edit::DocumentMut>() else {
        return false;
    };
    let Some(provider) = doc
        .get("model_provider")
        .and_then(toml_edit::Item::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return true;
    };
    if provider == "openai" {
        return true;
    }
    doc.get("model_providers")
        .and_then(|providers| providers.get(provider))
        .and_then(|table| table.get("requires_openai_auth"))
        .and_then(toml_edit::Item::as_bool)
        == Some(true)
}

fn project_native_auth_config_with(
    config_contents: &str,
    selection: Option<&NativeAuthSelection>,
    wsl_codex: bool,
    local_login_owns_files: bool,
) -> anyhow::Result<String> {
    let Some(selection) = selection else {
        return Ok(config_contents.to_string());
    };
    if local_login_owns_files || config_contents.trim().is_empty() {
        return Ok(config_contents.to_string());
    }
    let Ok(mut doc) = config_contents.parse::<toml_edit::DocumentMut>() else {
        return Ok(config_contents.to_string());
    };
    let Some(provider) = doc
        .get("model_provider")
        .and_then(toml_edit::Item::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty() && *value != "openai")
        .map(str::to_string)
    else {
        return Ok(config_contents.to_string());
    };
    let Some(table) = doc
        .get("model_providers")
        .and_then(|providers| providers.get(&provider))
    else {
        return Ok(config_contents.to_string());
    };
    // 只有自带凭据（experimental_bearer_token / env_key）的自定义供应商才按外层登录身份调整
    // `requires_openai_auth`：模型请求仍带它自己的凭据，Codex 仅据此决定是否读取 auth.json 的登录态。
    let has_own_key = ["experimental_bearer_token", "env_key"].iter().any(|key| {
        table
            .get(*key)
            .and_then(toml_edit::Item::as_str)
            .is_some_and(|value| !value.trim().is_empty())
    });
    if !has_own_key {
        return Ok(config_contents.to_string());
    }
    let current = table
        .get("requires_openai_auth")
        .and_then(toml_edit::Item::as_bool);
    let desired = match selection {
        NativeAuthSelection::Account { .. } if !wsl_codex => Some(true),
        NativeAuthSelection::None if current == Some(true) => Some(false),
        _ => None,
    };
    let Some(desired) = desired else {
        return Ok(config_contents.to_string());
    };
    if current == Some(desired) {
        return Ok(config_contents.to_string());
    }
    doc["model_providers"][provider.as_str()]["requires_openai_auth"] = toml_edit::value(desired);
    let mut rendered = doc.to_string();
    if !rendered.ends_with('\n') {
        rendered.push('\n');
    }
    Ok(rendered)
}

/// 按外层「Codex 登录身份」把默认主目录下直连自定义供应商的 `requires_openai_auth` 对齐：
/// 选真实 ChatGPT 账号时设为 true，选「不登录」时收回 false，不再依赖每个供应商内部切换接入方式。
pub fn project_native_auth_config(home: &Path, config_contents: &str) -> anyhow::Result<String> {
    if !is_default_home(home) {
        return Ok(config_contents.to_string());
    }
    let settings = SettingsStore::default().load()?;
    project_native_auth_config_with(
        config_contents,
        settings.native_auth_selection.as_ref(),
        crate::wsl_network::codex_runs_in_wsl(home),
        crate::chatgpt_compat_apply::owns_files(&settings),
    )
}

/// 在外层切换「Codex 登录身份」后，同步直连模式下 live `config.toml` 的 `requires_openai_auth`。
pub fn sync_direct_provider_login_declaration(home: &Path) -> anyhow::Result<bool> {
    if !is_default_home(home) {
        return Ok(false);
    }
    let _guard = crate::official_login::native_auth_write_guard(home)?;
    let path = home.join("config.toml");
    let live = match std::fs::read_to_string(&path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error).with_context(|| format!("无法读取 {}", path.display())),
    };
    let next = project_native_auth_config(home, &live)?;
    if next == live {
        return Ok(false);
    }
    crate::settings::atomic_write_secret(&path, next.as_bytes())
        .with_context(|| format!("写入 {} 失败", path.display()))?;
    Ok(true)
}

fn remember_projection(store: &GatewayStore, account_ref: &str, auth: &str) -> anyhow::Result<()> {
    let generation = credential_generation(auth)?;
    store.update(|gateway| {
        let (i, slot) = projection_slot(gateway, account_ref).context("所选 ChatGPT 账号已被删除")?;
        let provider = &mut gateway.providers[i];
        let current = provider.relay.account_auth(&slot).context("所选 ChatGPT 账号已被删除")?;
        if !same_credential_generation(current, auth) {
            anyhow::bail!("所选 ChatGPT 凭据已更新，请重试");
        }
        provider.extra.insert(projection_key(&slot), Value::String(generation));
        Ok(())
    })?;
    Ok(())
}

pub(crate) fn gateway_auth(account_ref: &str) -> anyhow::Result<String> {
    gateway_auth_optional(account_ref)?
        .with_context(|| format!("找不到本地服务账号凭证：{account_ref}"))
}

pub(crate) fn gateway_auth_optional(account_ref: &str) -> anyhow::Result<Option<String>> {
    let gateway = GatewayStore::default().load()?;
    // `account_ref` 也可以是 `<供应商 id>~<账号 id>`（一家里登录的其余账号）。
    let provider_id = match gateway.provider(account_ref) {
        Some(_) => account_ref,
        None => crate::gateway::store::split_credential_ref(account_ref)
            .map_or(account_ref, |(provider_id, _)| provider_id),
    };
    Ok(gateway
        .provider(provider_id)
        .zip(gateway.credential(account_ref))
        .map(|(provider, latest)| {
            let mut auth = latest.auth_contents;
            if provider.source == "native:external"
                && let Ok(mut value) = serde_json::from_str::<Value>(&auth)
            {
                value[crate::official_login::NATIVE_OWNED_MARKER] = Value::Bool(true);
                auth = value.to_string();
            }
            auth
        })
        .filter(|contents| !contents.trim().is_empty()))
}

/// Resolve a profile's canonical account reference without changing persisted state.
pub fn resolve_profile_credentials(profile: &RelayProfile) -> anyhow::Result<RelayProfile> {
    if profile.official_account_ref.trim().is_empty() {
        return Ok(profile.clone());
    }
    let mut resolved = profile.clone();
    resolved.auth_contents = gateway_auth(profile.official_account_ref.trim())?;
    Ok(resolved)
}

/// Persist a rotated gateway credential only when the expected generation is still current.
pub fn persist_gateway_rotation(
    account_ref: &str,
    expected_auth: &str,
    updated_auth: &str,
) -> anyhow::Result<bool> {
    persist_gateway_rotation_with(
        &GatewayStore::default(),
        account_ref,
        expected_auth,
        updated_auth,
    )
}

fn persist_gateway_rotation_with(
    store: &GatewayStore,
    account_ref: &str,
    expected_auth: &str,
    updated_auth: &str,
) -> anyhow::Result<bool> {
    let account_ref = account_ref.trim();
    if account_ref.is_empty() || !same_account(expected_auth, updated_auth) {
        return Ok(false);
    }
    // 复用网关对主账号与附加账号相同的原子代次检查。
    crate::official_login::persist_gateway_login(store, account_ref, expected_auth, updated_auth)
}

/// Return whether a refreshed login may be projected into the native auth store.
pub fn native_write_allowed(home: &Path, auth_contents: &str) -> bool {
    if !is_default_home(home) {
        return false;
    }
    let Ok(settings) = SettingsStore::default().load() else {
        return false;
    };
    let selection = settings.native_auth_selection;
    match selection {
        Some(NativeAuthSelection::None) => false,
        Some(NativeAuthSelection::Account { account_ref }) => {
            gateway_auth(&account_ref).is_ok_and(|stored| same_account(&stored, auth_contents))
        }
        None => {
            // Legacy installations have no explicit choice. The caller still performs
            // an expected-generation check against the live auth file.
            let _ = home;
            true
        }
    }
}

pub fn selected_account_ref(settings: &BackendSettings) -> Option<String> {
    match settings.native_auth_selection.as_ref()? {
        NativeAuthSelection::None => None,
        NativeAuthSelection::Account { account_ref } => {
            (!account_ref.trim().is_empty()).then(|| account_ref.trim().to_string())
        }
    }
}

pub fn selection_allows_auto_lend(settings: &BackendSettings) -> bool {
    settings.native_auth_selection.is_none() && !settings.chatgpt_compat_enabled
}

pub fn selection_account_ref(settings: &BackendSettings) -> Option<&str> {
    match settings.native_auth_selection.as_ref()? {
        NativeAuthSelection::None => None,
        NativeAuthSelection::Account { account_ref } => Some(account_ref.as_str()),
    }
}

pub(crate) fn merge_selected_auth(live: &str, selected: Option<&str>) -> anyhow::Result<String> {
    let mut object = auth_object(live)?;
    for key in ["tokens", "auth_mode", "last_refresh"] {
        object.remove(key);
    }
    match selected {
        Some(selected_raw) => {
            let selected = auth_object(selected_raw).context("选中的 ChatGPT 凭证格式无效")?;
            for key in ["tokens", "auth_mode", "last_refresh"] {
                if let Some(value) = selected.get(key)
                    && !value.is_null()
                {
                    object.insert(key.to_string(), value.clone());
                }
            }
            if crate::official_login::official_login_from_auth_contents(selected_raw).is_some() {
                crate::official_login::ensure_chatgpt_auth_metadata(&mut object);
            }
        }
        None => {
            for key in ["tokens", "auth_mode", "last_refresh"] {
                object.remove(key);
            }
        }
    }
    Ok(format!(
        "{}\n",
        serde_json::to_string_pretty(&Value::Object(object))?
    ))
}

/// #3852：只对用户已明确选中的聚合账号提供修复，不尝试把其他来源的 Key 切换成 OAuth。
pub fn can_repair_chatgpt_metadata(
    settings: &BackendSettings, live: &str, actual_ref: Option<&str>,
) -> bool {
    !settings.chatgpt_compat_enabled
        && settings.active_relay_id == crate::gateway::apply::CODEX_GATEWAY_RELAY_ID
        && actual_ref.is_some()
        && selection_account_ref(settings) == actual_ref
        && serde_json::from_str::<Value>(live)
            .is_ok_and(|auth| crate::official_login::chatgpt_auth_metadata_needs_repair(&auth))
}

/// 仅修复当前磁盘上的标记，不能把保存的旧 token 覆盖到桌面端刚刷新的 token 上。
pub fn repair_selected_chatgpt_metadata(expected_ref: &str) -> anyhow::Result<()> {
    let _guard = crate::official_login::native_auth_selection_write_guard()?;
    let settings = SettingsStore::default().load()?;
    anyhow::ensure!(
        !expected_ref.is_empty() && selection_account_ref(&settings) == Some(expected_ref),
        "登录选择已变化，请刷新后重试"
    );
    let home = crate::codex_home::default_codex_home_dir();
    let selected = gateway_auth(expected_ref)?;
    repair_metadata_in(&home, &settings, expected_ref, &selected, || {
        let current = SettingsStore::default().load()?;
        anyhow::ensure!(
            selection_account_ref(&current) == Some(expected_ref)
                && !current.chatgpt_compat_enabled
                && current.active_relay_id == settings.active_relay_id
                && same_account(&selected, &gateway_auth(expected_ref)?),
            "登录选择已变化，请刷新后重试"
        );
        Ok(())
    })
}

fn repair_metadata_in(
    home: &Path, settings: &BackendSettings, expected_ref: &str, selected: &str,
    check_selection: impl FnOnce() -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let live = read_auth(home)?.context("当前没有原生登录")?;
    anyhow::ensure!(
        crate::official_login::official_login_from_auth_contents(selected).is_some()
            && same_account(&live, selected)
            && can_repair_chatgpt_metadata(settings, &live, Some(expected_ref)),
        "当前登录已变化或无需修复，请刷新后重试"
    );
    let mut object = auth_object(&live)?;
    crate::official_login::ensure_chatgpt_auth_metadata(&mut object);
    let updated = format!("{}\n", serde_json::to_string_pretty(&object)?);
    check_selection()?;
    anyhow::ensure!(
        read_auth(home)?.as_deref() == Some(live.as_str()),
        "原生登录已被其他进程更新，已停止修复，请重试"
    );
    crate::settings::atomic_write_secret(&home.join("auth.json"), updated.as_bytes())
}

/// 只给可识别的本机真实账号一个进程内版本号。不给 UI 发送凭据或持久指纹。
pub fn current_login_revision(live: &str) -> Option<String> {
    use std::hash::{BuildHasher, RandomState};
    static STATE: std::sync::OnceLock<RandomState> = std::sync::OnceLock::new();
    crate::official_login::official_login_from_auth_contents(live)?;
    if !same_account(live, live) { return None; }
    Some(format!("{:016x}", STATE.get_or_init(RandomState::new).hash_one(live)))
}

fn preserve_current_login(
    store: &GatewayStore, settings: &BackendSettings, live: &str, revision: &str,
) -> anyhow::Result<String> {
    anyhow::ensure!(
        !settings.chatgpt_compat_enabled && current_login_revision(live).as_deref() == Some(revision),
        "当前桌面登录已变化或无法识别，请刷新账号后重试"
    );
    // 用户只授权保存桌面登录。将 OAuth 字段投影到空对象，避免把中转 Key 和第三方字段带入账号库。
    let oauth = merge_selected_auth("{}", Some(live))?;
    preserve_auth(store, settings, &oauth)?.context("未发现可保存的真实 ChatGPT 登录")
}

/// 明确点击「应用」后才收录本机登录。与普通账号选择共用同一把锁与写前校验。
pub fn select_current_native_login(revision: &str) -> anyhow::Result<()> {
    set_native_auth_selection_inner(None, Some(revision))
}

pub fn set_native_auth_selection(account_ref: Option<&str>) -> anyhow::Result<()> {
    set_native_auth_selection_inner(account_ref, None)
}

fn set_native_auth_selection_inner(account_ref: Option<&str>, revision: Option<&str>) -> anyhow::Result<()> {
    let home = crate::codex_home::default_codex_home_dir();
    let _guard = crate::official_login::native_auth_selection_write_guard()?;
    let settings_store = SettingsStore::default();
    let mut settings = settings_store.load()?;
    let auth_path = home.join("auth.json");
    let previous_auth = read_auth(&home)?;
    let gateway = GatewayStore::default();
    let live = previous_auth.as_deref().unwrap_or_default();
    let current_ref = if let Some(revision) = revision {
        Some(preserve_current_login(&gateway, &settings, live, revision)?)
    } else {
        preserve_auth(&gateway, &settings, live)?;
        None
    };
    let account_ref = current_ref.as_deref().or(account_ref);
    let selected_auth = account_ref
        .map(|account_ref| gateway_auth(account_ref.trim()))
        .transpose()?;
    if selected_auth.as_deref().is_some_and(|auth| {
        crate::official_login::official_login_from_auth_contents(auth).is_none()
    }) {
        anyhow::bail!("所选供应商没有可用的 ChatGPT 登录凭据");
    }
    let next_auth = merge_selected_auth(
        previous_auth.as_deref().unwrap_or_default(),
        selected_auth.as_deref(),
    )?;
    if let Some((account_ref, auth)) = account_ref.zip(selected_auth.as_deref()) {
        remember_projection(&gateway, account_ref.trim(), auth)?;
    }
    settings.native_auth_selection = Some(match account_ref {
        Some(account_ref) => NativeAuthSelection::Account {
            account_ref: account_ref.trim().to_string(),
        },
        None => NativeAuthSelection::None,
    });
    settings_store.save_with_commit(&settings, |_| {
        if read_auth(&home)? != previous_auth {
            anyhow::bail!("原生登录已被其他进程更新，已停止切换，请重试");
        }
        crate::settings::atomic_write_secret(&auth_path, next_auth.as_bytes())
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn jwt(claims: Value) -> String {
        use base64::Engine;
        format!(
            "e30.{}.",
            base64::engine::general_purpose::URL_SAFE_NO_PAD
                .encode(serde_json::to_vec(&claims).unwrap())
        )
    }

    fn auth(subject: &str, generation: u8) -> String {
        json!({
            "auth_mode": "chatgpt",
            "last_refresh": "2026-11-05T00:00:00Z",
            "tokens": {
                "account_id": "shared-workspace",
                "id_token": jwt(json!({"sub": subject, "iss": "https://auth.openai.com"})),
                "access_token": format!("{subject}-access-{generation}"),
                "refresh_token": format!("{subject}-refresh-{generation}"),
            }
        })
        .to_string()
    }

    fn selected_gateway_settings() -> BackendSettings {
        BackendSettings {
            active_relay_id: crate::gateway::apply::CODEX_GATEWAY_RELAY_ID.into(),
            native_auth_selection: Some(NativeAuthSelection::Account { account_ref: "account".into() }),
            chatgpt_compat_enabled: false,
            ..Default::default()
        }
    }

    fn old_login() -> Value {
        let mut live: Value = serde_json::from_str(&auth("person", 3)).unwrap();
        live["auth_mode"] = json!("apikey");
        live["OPENAI_API_KEY"] = json!("proxy-only");
        live["unrelated"] = json!({"hello": 1});
        live.as_object_mut().unwrap().remove("last_refresh");
        live
    }

    #[test]
    fn repairs_only_metadata_preserving_live_tokens_proxy_and_other_fields() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("auth.json");
        let mut live = old_login();
        let settings = selected_gateway_settings();
        std::fs::write(&path, live.to_string()).unwrap();
        assert!(can_repair_chatgpt_metadata(&settings, &live.to_string(), Some("account")));
        repair_metadata_in(tmp.path(), &settings, "account", &auth("person", 1), || Ok(())).unwrap();
        let result = read_auth(tmp.path()).unwrap().unwrap();
        assert!(!can_repair_chatgpt_metadata(&settings, &result, Some("account")));
        let updated: Value = serde_json::from_str(&result).unwrap();
        assert!(!updated["last_refresh"].as_str().unwrap().is_empty());
        live["auth_mode"] = json!("chatgpt");
        live["last_refresh"] = updated["last_refresh"].clone();
        assert_eq!(updated, live);
    }

    #[test]
    fn metadata_repair_rejects_other_identity_non_oauth_and_unmanaged_states() {
        let mut settings = selected_gateway_settings();
        let live = old_login().to_string();
        for actual in [None, Some("other")] {
            assert!(!can_repair_chatgpt_metadata(&settings, &live, actual));
        }
        let mut other_mode = old_login();
        other_mode["auth_mode"] = json!("externalToken");
        for invalid in [other_mode, json!({"OPENAI_API_KEY":"api-only"}), json!({})] {
            assert!(!can_repair_chatgpt_metadata(&settings, &invalid.to_string(), Some("account")));
        }
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("auth.json"), &live).unwrap();
        assert!(repair_metadata_in(tmp.path(), &settings, "account", &auth("other", 2), || Ok(())).is_err());
        assert_eq!(read_auth(tmp.path()).unwrap().unwrap(), live);
        settings.chatgpt_compat_enabled = true;
        assert!(!can_repair_chatgpt_metadata(&settings, &live, Some("account")));
        settings.chatgpt_compat_enabled = false;
        settings.active_relay_id.clear();
        assert!(!can_repair_chatgpt_metadata(&settings, &live, Some("account")));
    }

    #[test]
    fn metadata_repair_aborts_if_file_changed_while_confirming_selection() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("auth.json");
        let fresh = auth("person", 4);
        std::fs::write(&path, old_login().to_string()).unwrap();
        let result = repair_metadata_in(tmp.path(), &selected_gateway_settings(), "account", &auth("person", 1), || {
            std::fs::write(&path, &fresh)?;
            Ok(())
        });
        assert!(result.is_err());
        assert_eq!(read_auth(tmp.path()).unwrap().unwrap(), fresh);
    }

    #[test]
    fn account_scope_reads_nested_user_and_workspace_from_access_jwt() {
        let contents = json!({"tokens": {
            "access_token": jwt(json!({
                "iss": "https://auth.openai.com",
                "https://api.openai.com/auth": {
                    "chatgpt_user_id": "person",
                    "chatgpt_account_id": "workspace",
                }
            })),
            "refresh_token": "refresh"
        }})
        .to_string();
        assert_eq!(
            account_scope(&contents).as_deref(),
            Some("https://auth.openai.com|person|workspace")
        );
        assert!(!same_account(&auth("alice", 0), &auth("bob", 0)));
        assert!(same_account(&auth("alice", 0), &auth("alice", 1)));
        assert!(!same_credential_generation(
            &auth("alice", 0),
            &auth("alice", 1)
        ));
        let incomplete = |email: &str| {
            json!({"tokens": {
                "account_id": "workspace",
                "access_token": "same-access",
                "refresh_token": "same-refresh",
                "id_token": jwt(json!({"email": email})),
            }})
            .to_string()
        };
        assert!(!same_account(
            &incomplete("alice@example.test"),
            &incomplete("bob@example.test")
        ));
        assert!(same_account(
            &incomplete("alice@example.test"),
            &incomplete("alice@example.test")
        ));
    }

    #[test]
    fn secondary_native_account_keeps_its_own_projection_and_rotation() {
        let temp = tempfile::tempdir().unwrap();
        let store = GatewayStore::at(temp.path().join("gateway.json"));
        let first = auth("first", 0);
        let second = auth("second", 0);
        let mut settings = BackendSettings::default();
        let primary = preserve_auth(&store, &settings, &first).unwrap().unwrap();
        let reference = format!("{primary}~account-2");
        store.update(|gateway| {
            let provider = &mut gateway.providers[0];
            provider.source = "login:chatgpt".into();
            provider.relay.accounts.push(crate::settings::RelayAccount {
                id: "account-2".into(), name: "Second".into(), auth_contents: second.clone(),
            });
            Ok(())
        }).unwrap();
        let saved = store.load().unwrap();
        let baseline = saved.providers[0].extra[NATIVE_GENERATION].clone();
        assert!(remember_projection(&store, &reference, &first).is_err());
        remember_projection(&store, &reference, &second).unwrap();
        settings.native_auth_selection = Some(NativeAuthSelection::Account { account_ref: reference.clone() });
        assert!(persist_gateway_rotation_with(&store, &reference, &second, &auth("second", 1)).unwrap());
        assert!(!persist_gateway_rotation_with(&store, &reference, &second, &auth("second", 2)).unwrap());
        assert_eq!(preserve_auth(&store, &settings, &second).unwrap(), Some(reference.clone()));
        let saved = store.load().unwrap();
        assert_eq!(saved.providers.len(), 1);
        assert!(same_credential_generation(&saved.credential(&reference).unwrap().auth_contents, &auth("second", 1)));
        assert!(same_credential_generation(&saved.credential(&primary).unwrap().auth_contents, &first));
        assert_eq!(saved.providers[0].extra[NATIVE_GENERATION], baseline);
        assert!(remember_projection(&store, &format!("{primary}~removed"), &first).is_err());
        remember_projection(&store, &reference, &auth("second", 1)).unwrap();
        assert_eq!(preserve_auth(&store, &settings, &auth("second", 2)).unwrap(), Some(reference.clone()));
        let saved = store.load().unwrap();
        assert!(same_credential_generation(&saved.credential(&reference).unwrap().auth_contents, &auth("second", 2)));
        assert_eq!(saved.providers[0].extra[NATIVE_GENERATION], baseline);
    }

    #[test]
    fn rotation_rejects_stale_generation_of_same_account() {
        let temp = tempfile::tempdir().unwrap();
        let store = GatewayStore::at(temp.path().join("gateway.json"));
        let settings = BackendSettings::default();
        let original = auth("alice", 0);
        let account_ref = preserve_auth(&store, &settings, &original)
            .unwrap()
            .unwrap();
        assert!(
            persist_gateway_rotation_with(&store, &account_ref, &original, &auth("alice", 1))
                .unwrap()
        );
        assert!(
            !persist_gateway_rotation_with(&store, &account_ref, &original, &auth("alice", 2))
                .unwrap()
        );
        let gateway = store.load().unwrap();
        assert!(same_credential_generation(
            &gateway.provider(&account_ref).unwrap().relay.auth_contents,
            &auth("alice", 1)
        ));
    }

    #[test]
    fn saving_a_desktop_login_requires_the_same_live_revision_and_omits_relay_keys() {
        let temp = tempfile::tempdir().unwrap();
        let store = GatewayStore::at(temp.path().join("gateway.json"));
        let settings = BackendSettings::default();
        let live = old_login().to_string();
        let revision = current_login_revision(&live).unwrap();
        assert_eq!(revision.len(), 16);
        assert!(current_login_revision(r#"{"OPENAI_API_KEY":"only"}"#).is_none());
        assert!(preserve_current_login(&store, &settings, &auth("person", 4), &revision).is_err());
        assert!(preserve_current_login(&store, &settings, &auth("other", 3), &revision).is_err());
        assert!(store.load().unwrap().providers.is_empty());
        let id = preserve_current_login(&store, &settings, &live, &revision).unwrap();
        let repeated = preserve_current_login(&store, &settings, &live, &revision).unwrap();
        assert_eq!(id, repeated);
        let gateway = store.load().unwrap();
        assert_eq!(gateway.providers.len(),1);
        let provider = gateway.provider(&id).unwrap();
        assert!(!provider.enabled);
        let stored = &provider.relay.auth_contents;
        assert!(same_credential_generation(&live,stored));
        assert!(!stored.contains("OPENAI_API_KEY"));
        assert!(!stored.contains("proxy-only"));
        assert!(!stored.contains("unrelated"));
        let projected = merge_selected_auth(&live,Some(stored)).unwrap();
        let updated: Value = serde_json::from_str(&projected).unwrap();
        assert_eq!(updated["OPENAI_API_KEY"],"proxy-only");
        assert_eq!(updated["auth_mode"],"chatgpt");
    }

    #[test]
    fn explicit_switch_preserves_native_sessions_as_non_refreshable_backups() {
        let temp = tempfile::tempdir().unwrap();
        let store = GatewayStore::at(temp.path().join("gateway.json"));
        let mut settings = BackendSettings::default();
        let first = preserve_auth(&store, &settings, &auth("alice", 0))
            .unwrap()
            .unwrap();
        let second = preserve_auth(&store, &settings, &auth("bob", 0))
            .unwrap()
            .unwrap();
        assert_ne!(first, second);
        settings.native_auth_selection = Some(NativeAuthSelection::Account {
            account_ref: first.clone(),
        });
        assert_eq!(
            preserve_auth(&store, &settings, &auth("alice", 1))
                .unwrap()
                .as_deref(),
            Some(first.as_str())
        );
        let gateway = store.load().unwrap();
        assert_eq!(gateway.providers.len(), 2);
        for provider in &gateway.providers {
            assert!(!provider.enabled);
            assert!(provider.subscription_policy.is_none());
            assert!(crate::official_login::is_native_owned_login(&provider.relay));
            assert!(!crate::official_login::is_gateway_owned_login(&provider.relay));
        }
        assert!(same_credential_generation(
            &gateway.provider(&second).unwrap().relay.auth_contents,
            &auth("bob", 0)
        ));
    }

    #[test]
    fn old_native_projection_does_not_revert_gateway_rotation() {
        let temp = tempfile::tempdir().unwrap();
        let store = GatewayStore::at(temp.path().join("gateway.json"));
        let mut settings = BackendSettings::default();
        let original = auth("alice", 0);
        let account_ref = preserve_auth(&store, &settings, &original)
            .unwrap()
            .unwrap();
        settings.native_auth_selection = Some(NativeAuthSelection::Account {
            account_ref: account_ref.clone(),
        });
        assert!(
            persist_gateway_rotation_with(&store, &account_ref, &original, &auth("alice", 1))
                .unwrap()
        );
        preserve_auth(&store, &settings, &original).unwrap();
        let gateway = store.load().unwrap();
        assert!(same_credential_generation(
            &gateway.provider(&account_ref).unwrap().relay.auth_contents,
            &auth("alice", 1)
        ));
    }

    #[test]
    fn unselected_same_account_sessions_are_saved_separately() {
        let temp = tempfile::tempdir().unwrap();
        let store = GatewayStore::at(temp.path().join("gateway.json"));
        let settings = BackendSettings::default();
        let first = preserve_auth(&store, &settings, &auth("alice", 0))
            .unwrap()
            .unwrap();
        let second = preserve_auth(&store, &settings, &auth("alice", 1))
            .unwrap()
            .unwrap();
        assert_ne!(first, second);
        let gateway = store.load().unwrap();
        assert!(same_credential_generation(
            &gateway.provider(&first).unwrap().relay.auth_contents,
            &auth("alice", 0)
        ));
    }

    #[test]
    fn explicit_none_and_account_override_stale_profile_login_only() {
        let mut live: Value = serde_json::from_str(&auth("alice", 0)).unwrap();
        live["custom"] = json!({"keep": true});
        live["OPENAI_API_KEY"] = json!("old-api");
        let mut proposed: Value = serde_json::from_str(&auth("bob", 0)).unwrap();
        proposed["OPENAI_API_KEY"] = json!("new-api");
        let none = project_with_selection(
            &live.to_string(),
            &proposed.to_string(),
            Some(&NativeAuthSelection::None),
            None,
            false,
        )
        .unwrap();
        let none: Value = serde_json::from_str(&none).unwrap();
        assert!(none.get("tokens").is_none());
        assert!(none.get("auth_mode").is_none());
        assert_eq!(none["custom"]["keep"], true);
        assert_eq!(none["OPENAI_API_KEY"], "new-api");
        // #3807：启用虚拟账号时保留本地假登录，但仍清掉真实 ChatGPT 账号。
        let stripped_real = project_with_selection(
            &live.to_string(),
            &proposed.to_string(),
            Some(&NativeAuthSelection::None),
            None,
            true,
        )
        .unwrap();
        let stripped_real: Value = serde_json::from_str(&stripped_real).unwrap();
        assert!(stripped_real.get("tokens").is_none());
        let fake_live = crate::chatgpt_compat::fake_auth_json(Some(r#"{"OPENAI_API_KEY":"old-api"}"#));
        let preserved_local = project_with_selection(
            &fake_live,
            r#"{"OPENAI_API_KEY":"new-api"}"#,
            Some(&NativeAuthSelection::None),
            None,
            true,
        )
        .unwrap();
        let preserved_local: Value = serde_json::from_str(&preserved_local).unwrap();
        assert_eq!(preserved_local["auth_mode"], "chatgpt");
        assert_eq!(
            preserved_local["tokens"]["account_id"],
            crate::chatgpt_compat_apply::account_id()
        );
        assert_eq!(preserved_local["OPENAI_API_KEY"], "new-api");
        let selection = NativeAuthSelection::Account {
            account_ref: "alice".to_string(),
        };
        let selected = project_with_selection(
            &live.to_string(),
            &proposed.to_string(),
            Some(&selection),
            Some(&auth("alice", 1)),
            false,
        )
        .unwrap();
        assert!(same_credential_generation(&selected, &auth("alice", 1)));
        let selected: Value = serde_json::from_str(&selected).unwrap();
        assert_eq!(selected["custom"]["keep"], true);
        assert_eq!(selected["OPENAI_API_KEY"], "new-api");
    }

    #[test]
    fn malformed_live_auth_is_rejected_and_isolated_home_is_untouched() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("auth.json"), b"{broken").unwrap();
        assert!(read_auth(temp.path()).is_err());
        assert!(merge_selected_auth("{broken", Some(&auth("alice", 0))).is_err());
        assert_eq!(
            project_native_auth(temp.path(), "unchanged").unwrap(),
            "unchanged"
        );
    }

    #[test]
    fn direct_provider_config_follows_native_auth_selection() {
        let pure_api = concat!(
            "model_provider = \"custom\"\n",
            "model = \"gpt-5.4\"\n\n",
            "[model_providers.custom]\n",
            "name = \"Magpie\"\n",
            "wire_api = \"responses\"\n",
            "base_url = \"http://127.0.0.1:3425/v1\"\n",
            "experimental_bearer_token = \"sk-demo\"\n",
        );
        assert!(!config_accepts_openai_login(pure_api));
        assert!(config_accepts_openai_login("model = \"gpt-5.4\"\n"));
        assert!(config_accepts_openai_login("model_provider = \"openai\"\n"));

        let account = NativeAuthSelection::Account {
            account_ref: "chatgpt-1".to_string(),
        };
        let with_account =
            project_native_auth_config_with(pure_api, Some(&account), false, false).unwrap();
        assert!(config_accepts_openai_login(&with_account));
        assert!(with_account.contains("requires_openai_auth = true"));
        assert!(with_account.contains("experimental_bearer_token = \"sk-demo\""));

        // 切回「不登录」时把 requires_openai_auth 收回 false。
        let with_none = project_native_auth_config_with(
            &with_account,
            Some(&NativeAuthSelection::None),
            false,
            false,
        )
        .unwrap();
        assert!(!config_accepts_openai_login(&with_none));
        assert!(with_none.contains("requires_openai_auth = false"));

        // WSL、本地账号（chatgpt_compat_enabled）或未显式选择时不动。
        assert_eq!(
            project_native_auth_config_with(pure_api, Some(&account), true, false).unwrap(),
            pure_api
        );
        assert_eq!(
            project_native_auth_config_with(&with_account, Some(&NativeAuthSelection::None), false, true)
                .unwrap(),
            with_account
        );
        assert_eq!(
            project_native_auth_config_with(pure_api, None, false, false).unwrap(),
            pure_api
        );

        // 不带自带凭据的自定义供应商不改成 requires_openai_auth = true。
        let no_key = concat!(
            "model_provider = \"custom\"\n\n",
            "[model_providers.custom]\n",
            "name = \"NoKey\"\n",
            "base_url = \"https://example.test/v1\"\n",
        );
        assert_eq!(
            project_native_auth_config_with(no_key, Some(&account), false, false).unwrap(),
            no_key
        );
    }

    #[test]
    fn merge_selected_auth_backfills_chatgpt_auth_mode_and_last_refresh_for_real_tokens() {
        let issued_at = 1_793_750_400_u64;
        let legacy_selected = json!({
            "tokens": {
                "account_id": "acct-team-1",
                "id_token": jwt(json!({"sub": "user-1", "iss": "https://auth.openai.com"})),
                "access_token": jwt(json!({"sub": "user-1", "iat": issued_at})),
                "refresh_token": "rt-team-1",
            }
        })
        .to_string();
        let merged = merge_selected_auth(
            r#"{"OPENAI_API_KEY":"cpx-gw-token"}"#,
            Some(&legacy_selected),
        )
        .unwrap();
        let parsed: Value = serde_json::from_str(&merged).unwrap();
        assert_eq!(parsed["OPENAI_API_KEY"], "cpx-gw-token");
        assert_eq!(parsed["auth_mode"], "chatgpt");
        assert_eq!(parsed["last_refresh"], "2026-11-04T00:00:00.000Z");
        assert_eq!(parsed["tokens"]["account_id"], "acct-team-1");

        // 即使旧快照里残留了 auth_mode = "apikey"，包含真实 ChatGPT tokens 时也必须归一化为 "chatgpt"。
        let polluted_selected = json!({
            "auth_mode": "apikey",
            "tokens": {
                "account_id": "acct-team-1",
                "id_token": jwt(json!({"sub": "user-1", "iss": "https://auth.openai.com"})),
                "access_token": jwt(json!({"sub": "user-1", "iat": issued_at})),
                "refresh_token": "rt-team-1",
            }
        })
        .to_string();
        let normalized = merge_selected_auth(
            r#"{"OPENAI_API_KEY":"cpx-gw-token"}"#,
            Some(&polluted_selected),
        )
        .unwrap();
        let normalized: Value = serde_json::from_str(&normalized).unwrap();
        assert_eq!(normalized["auth_mode"], "chatgpt");
        assert_eq!(normalized["last_refresh"], "2026-11-04T00:00:00.000Z");

        // 显式清空登录身份时不补 auth_mode 或 last_refresh。
        let cleared = merge_selected_auth(&merged, None).unwrap();
        let cleared: Value = serde_json::from_str(&cleared).unwrap();
        assert_eq!(cleared["OPENAI_API_KEY"], "cpx-gw-token");
        assert!(cleared.get("tokens").is_none());
        assert!(cleared.get("auth_mode").is_none());
        assert!(cleared.get("last_refresh").is_none());
    }
}
