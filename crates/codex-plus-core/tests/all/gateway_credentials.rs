//! 一家供应商里的多个凭据：多个登录账号 / 多个 Key 的展开、分法、单个凭据的设置，以及加账号、移除账号。
//!
//! Key 池的状态是进程级的：每个用例用自己的供应商 id，互不干扰。

use std::collections::BTreeMap;
use std::time::Instant;

use codex_plus_core::gateway::credentials;
use codex_plus_core::gateway::key_pool;
use codex_plus_core::gateway::quota::{self, ProviderQuota, QuotaWindow};
use codex_plus_core::gateway::store::{
    CredentialRotation, CredentialSettings, GatewayProvider, GatewaySettings, GatewayStore,
    KeyRotationMode, ProviderCredentials,
};
use codex_plus_core::settings::{RelayAccount, RelayApiKey, RelayMode, RelayProfile, RelayProtocol};
use serde_json::json;

/// 一份 Copilot 登录（token 远未过期，请求前不用换新）。
fn copilot_auth(login: &str) -> String {
    json!({
        "codex_plus_account": "copilot",
        "login": login,
        "github_token": format!("gh-{login}"),
        "copilot_token": format!("cp-{login}"),
        "expires_at_ms": u64::MAX / 2,
        "api_base": "https://api.example.test",
        "sku": "",
    })
    .to_string()
}

fn copilot_relay(id: &str, logins: &[&str]) -> RelayProfile {
    RelayProfile {
        id: id.to_string(),
        name: format!("Copilot · {}", logins[0]),
        relay_mode: RelayMode::PureApi,
        protocol: RelayProtocol::ChatCompletions,
        base_url: "https://api.example.test#".to_string(),
        api_key: format!("cp-{}", logins[0]),
        auth_contents: copilot_auth(logins[0]),
        model_list: "gpt-a\ngpt-b".to_string(),
        accounts: logins[1..]
            .iter()
            .enumerate()
            .map(|(index, login)| RelayAccount {
                id: format!("account-{}", index + 2),
                name: format!("Copilot · {login}"),
                auth_contents: copilot_auth(login),
            })
            .collect(),
        ..RelayProfile::default()
    }
}

fn keyed_relay(id: &str, keys: &[&str]) -> RelayProfile {
    RelayProfile {
        id: id.to_string(),
        name: id.to_string(),
        relay_mode: RelayMode::PureApi,
        protocol: RelayProtocol::Responses,
        base_url: "https://api.example.test/v1".to_string(),
        api_key: keys[0].to_string(),
        api_keys: keys
            .iter()
            .enumerate()
            .map(|(index, key)| RelayApiKey {
                id: format!("key-{}", index + 1),
                name: format!("Key {}", index + 1),
                api_key: key.to_string(),
            })
            .collect(),
        active_api_key_id: "key-1".to_string(),
        ..RelayProfile::default()
    }
}

fn store_with(providers: Vec<GatewayProvider>) -> (tempfile::TempDir, GatewayStore) {
    let directory = tempfile::tempdir().unwrap();
    let store = GatewayStore::at(directory.path().join("gateway.json"));
    let mut gateway = GatewaySettings::default();
    gateway.providers = providers;
    store.save(&gateway).unwrap();
    (directory, store)
}

fn order(
    relay: &RelayProfile,
    model: &str,
    credentials: &ProviderCredentials,
    conversation: Option<&str>,
) -> Vec<String> {
    key_pool::order_credentials(
        relay,
        model,
        credentials,
        KeyRotationMode::Sticky,
        conversation,
        Instant::now(),
        true,
    )
    .available
    .into_iter()
    .map(|candidate| candidate.key.key_id)
    .collect()
}

#[test]
fn single_account_stays_exactly_as_before() {
    let relay = copilot_relay("cred-single", &["alice"]);
    let keys = key_pool::expand_keys(&relay);
    assert_eq!(keys.len(), 1);
    assert_eq!(keys[0].key.key_id, key_pool::PRIMARY_KEY_ID);
    assert_eq!(keys[0].relay, relay, "只有一个账号时候选就是供应商本身");
    let saved = serde_json::to_value(&relay).unwrap();
    assert!(saved.get("accounts").is_none(), "没有其余账号时不写 accounts");
    let provider = GatewayProvider::new(relay, "login:copilot");
    let saved = serde_json::to_value(&provider).unwrap();
    assert!(saved.get("credentials").is_none(), "没设过时不写 credentials");
}

#[test]
fn every_account_becomes_its_own_candidate() {
    let relay = copilot_relay("cred-expand", &["alice", "bob", "carol"]);
    let keys = key_pool::expand_keys(&relay);
    let ids = keys.iter().map(|key| key.key.key_id.as_str()).collect::<Vec<_>>();
    assert_eq!(ids, ["primary", "account-2", "account-3"]);
    assert_eq!(keys[0].relay.auth_contents, copilot_auth("alice"));
    assert_eq!(keys[1].relay.auth_contents, copilot_auth("bob"));
    assert_eq!(keys[1].relay.account_id, "account-2");
    assert!(keys[1].relay.api_key.is_empty(), "其余账号不沿用第一个账号的 token");
    assert!(keys.iter().all(|key| key.relay.accounts.is_empty()), "候选不再带账号列表");
    assert_eq!(keys[2].relay.credential_ref(), "cred-expand~account-3");
    assert_ne!(keys[0].key.fingerprint, keys[1].key.fingerprint);
}

#[tokio::test]
async fn other_accounts_get_their_token_from_their_own_login() {
    let relay = copilot_relay("cred-prepare", &["alice", "bob"]);
    let bob = key_pool::expand_keys(&relay).remove(1).relay;
    let prepared = codex_plus_core::gateway::accounts::prepare_relay(&bob).await.unwrap();
    assert_eq!(prepared.api_key, "cp-bob");
    assert_eq!(prepared.base_url, "https://api.example.test#");
}

#[test]
fn disabled_and_model_limited_credentials_are_skipped() {
    let relay = copilot_relay("cred-filter", &["alice", "bob", "carol"]);
    let mut settings = BTreeMap::new();
    settings.insert(
        "primary".to_string(),
        CredentialSettings {
            disabled: true,
            ..Default::default()
        },
    );
    settings.insert(
        "account-2".to_string(),
        CredentialSettings {
            models: vec!["GPT-A".to_string()],
            ..Default::default()
        },
    );
    let credentials = ProviderCredentials {
        rotation: None,
        settings,
        order: Vec::new(),
    };
    assert_eq!(order(&relay, "gpt-a", &credentials, None), ["account-2", "account-3"]);
    assert_eq!(order(&relay, "gpt-b", &credentials, None), ["account-3"]);
}

#[test]
fn rotate_spreads_new_conversations_but_a_conversation_stays_put() {
    let relay = copilot_relay("cred-rotate", &["alice", "bob", "carol"]);
    let credentials = ProviderCredentials {
        rotation: Some(CredentialRotation::Rotate),
        settings: BTreeMap::new(),
        order: Vec::new(),
    };
    let firsts = (0..3)
        .map(|_| order(&relay, "gpt-a", &credentials, None)[0].clone())
        .collect::<Vec<_>>();
    assert_eq!(firsts, ["primary", "account-2", "account-3"]);

    let key = key_pool::expand_keys(&relay)
        .into_iter()
        .find(|key| key.key.key_id == "account-2")
        .unwrap()
        .key;
    key_pool::record_success(&key, "gpt-a", Some("conv-r"));
    for _ in 0..3 {
        assert_eq!(order(&relay, "gpt-a", &credentials, Some("conv-r"))[0], "account-2");
    }
}

#[test]
fn weighted_follows_the_weights() {
    let relay = copilot_relay("cred-weighted", &["alice", "bob"]);
    let mut settings = BTreeMap::new();
    settings.insert(
        "account-2".to_string(),
        CredentialSettings {
            weight: Some(3),
            ..Default::default()
        },
    );
    let credentials = ProviderCredentials {
        rotation: Some(CredentialRotation::Weighted),
        settings,
        order: Vec::new(),
    };
    let picks = (0..8)
        .map(|_| order(&relay, "gpt-a", &credentials, None)[0].clone())
        .collect::<Vec<_>>();
    assert_eq!(picks.iter().filter(|id| *id == "primary").count(), 2);
    assert_eq!(picks.iter().filter(|id| *id == "account-2").count(), 6);
}

#[test]
fn drain_returns_to_the_first_credential_once_it_recovers() {
    let relay = copilot_relay("cred-drain", &["alice", "bob"]);
    let credentials = ProviderCredentials {
        rotation: Some(CredentialRotation::Drain),
        settings: BTreeMap::new(),
        order: Vec::new(),
    };
    let keys = key_pool::expand_keys(&relay);
    // 会话落到第二个账号上（比如第一个刚被限流）：用完再换不粘，第一个可用时仍排第一。
    key_pool::record_success(&keys[1].key, "gpt-a", Some("conv-d"));
    assert_eq!(order(&relay, "gpt-a", &credentials, Some("conv-d"))[0], "primary");
    // 第一个额度用完：换第二个。
    key_pool::record_failure(
        &keys[0].key,
        "gpt-a",
        &key_pool::FailureClass::QuotaExhausted { reset_after: None },
        Instant::now(),
    );
    assert_eq!(order(&relay, "gpt-a", &credentials, Some("conv-d")), ["account-2"]);
}

#[test]
fn usage_prefers_the_account_with_most_left_and_caps_stop_an_account() {
    let relay = copilot_relay("cred-usage", &["alice", "bob"]);
    let views = relay.credential_views();
    let reading = |used: f64| ProviderQuota {
        windows: vec![QuotaWindow {
            window_minutes: None,
            used_percent: used,
            resets_at_ms: None,
            observed_at_ms: None,
        }],
        updated_at_ms: 1,
        windows_complete: true,
        ..Default::default()
    };
    quota::record_for_relay(&views[0], reading(80.0));
    quota::record_for_relay(&views[1], reading(20.0));
    assert_eq!(quota::used_percent_for_relay(&views[1]), Some(20.0), "额度按账号分开记");

    let usage = ProviderCredentials {
        rotation: Some(CredentialRotation::Usage),
        settings: BTreeMap::new(),
        order: Vec::new(),
    };
    assert_eq!(order(&relay, "gpt-a", &usage, None), ["account-2", "primary"]);

    let mut settings = BTreeMap::new();
    settings.insert(
        "primary".to_string(),
        CredentialSettings {
            used_percent_limit: Some(75),
            ..Default::default()
        },
    );
    let capped = ProviderCredentials {
        rotation: None,
        settings,
        order: Vec::new(),
    };
    assert_eq!(order(&relay, "gpt-a", &capped, None), ["account-2"], "用到上限的账号先不用");
    quota::forget("cred-usage");
    assert!(quota::used_percent_for_relay(&views[1]).is_none(), "删供应商时其余账号的额度一起清");
}

#[test]
fn keys_use_the_providers_own_rotation() {
    let relay = keyed_relay("cred-keys", &["sk-one-aaaaaaaa", "sk-two-bbbbbbbb"]);
    let credentials = ProviderCredentials {
        rotation: Some(CredentialRotation::Rotate),
        settings: BTreeMap::new(),
        order: Vec::new(),
    };
    let first = order(&relay, "m", &credentials, None)[0].clone();
    let second = order(&relay, "m", &credentials, None)[0].clone();
    assert_ne!(first, second, "全局是会话粘性，这家单独设成轮换");
}

#[test]
fn credential_refs_find_and_update_the_right_account() {
    let mut gateway = GatewaySettings::default();
    gateway.providers.push(GatewayProvider::new(
        copilot_relay("cred-ref", &["alice", "bob"]),
        "login:copilot",
    ));
    assert_eq!(
        gateway.credential("cred-ref~account-2").unwrap().auth_contents,
        copilot_auth("bob")
    );
    assert_eq!(gateway.credential("cred-ref").unwrap().auth_contents, copilot_auth("alice"));
    assert!(gateway.credential("cred-ref~nope").is_none());
    assert!(gateway.set_credential_auth("cred-ref~account-2", copilot_auth("bob2")));
    let relay = &gateway.provider("cred-ref").unwrap().relay;
    assert_eq!(relay.accounts[0].auth_contents, copilot_auth("bob2"));
    assert_eq!(relay.auth_contents, copilot_auth("alice"), "第一个账号不动");
}

#[test]
fn chatgpt_card_relogin_preserves_other_accounts_and_rejects_wrong_workspace() {
    use base64::Engine;
    let primary = "one@example.test";
    let other = "two@example.test";
    let claims = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(r#"{"sub":"person"}"#);
    let mut original = chatgpt_relay("selected", &[primary, other]);
    let mut auth: serde_json::Value = serde_json::from_str(&original.auth_contents).unwrap();
    auth["tokens"]["id_token"] = json!(format!("test.{claims}.test"));
    original.auth_contents = auth.to_string();
    let (_dir, store) = store_with(vec![GatewayProvider::new(
        original, "login:chatgpt",
    )]);
    let mut login = chatgpt_relay("ignored", &[primary]);
    let refreshed = auth.to_string().replace("tok-", "refreshed-");
    login.auth_contents = refreshed.clone();
    credentials::relogin(&store, "selected", &login).unwrap();
    login.auth_contents = login.auth_contents.replace("acct-", "different-workspace-");
    assert!(credentials::relogin(&store, "selected", &login).is_err());
    let gateway = store.load().unwrap();
    let relay = &gateway.provider("selected").unwrap().relay;
    assert_eq!(relay.auth_contents, refreshed);
    assert_eq!(relay.accounts[0].auth_contents, chatgpt_auth(other));
}

#[test]
fn card_relogin_only_updates_the_selected_primary() {
    let (_dir, store) = store_with(vec![
        GatewayProvider::new(copilot_relay("one", &["alice"]), "login:copilot"),
        GatewayProvider::new(copilot_relay("two", &["alice"]), "login:copilot"),
    ]);
    let mut login = copilot_relay("ignored", &["alice"]);
    login.auth_contents = login.auth_contents.replace("cp-alice", "cp-new");
    credentials::relogin(&store, "two", &login).unwrap();
    assert!(credentials::relogin(&store, "two", &copilot_relay("wrong", &["bob"])).is_err());
    assert!(credentials::relogin(&store, "missing", &login).is_err());
    let gateway = store.load().unwrap();
    assert_eq!(gateway.provider("one").unwrap().relay.auth_contents, copilot_auth("alice"));
    assert_eq!(gateway.provider("two").unwrap().relay.auth_contents, login.auth_contents);
    assert!(gateway.provider("two").unwrap().relay.accounts.is_empty());
}

#[test]
fn adding_an_account_joins_the_provider_and_relogin_only_updates() {
    let (_dir, store) = store_with(vec![
        GatewayProvider::new(copilot_relay("cred-add", &["alice"]), "login:copilot"),
        GatewayProvider::new(keyed_relay("cred-add-keys", &["sk-aaaaaaaaaaaa"]), "custom"),
    ]);
    let bob = copilot_relay("ignored", &["bob"]);
    let message = credentials::add_account(&store, "cred-add", &bob).unwrap();
    assert!(message.contains("2 个账号"), "{message}");
    let relay = store.load().unwrap().provider("cred-add").unwrap().relay.clone();
    assert_eq!(relay.accounts.len(), 1);
    assert_eq!(relay.accounts[0].id, "account-2");
    assert_eq!(relay.accounts[0].name, "Copilot · bob");

    // 同一个人再登录：只换 token。
    let mut again = copilot_relay("ignored", &["bob"]);
    again.auth_contents = again.auth_contents.replace("cp-bob", "cp-bob-new");
    let message = credentials::add_account(&store, "cred-add", &again).unwrap();
    assert!(message.starts_with("已更新"), "{message}");
    let relay = store.load().unwrap().provider("cred-add").unwrap().relay.clone();
    assert_eq!(relay.accounts.len(), 1);
    assert!(relay.accounts[0].auth_contents.contains("cp-bob-new"));

    // 第一个账号本人再登录也只换 token。
    let alice = copilot_relay("ignored", &["alice"]);
    assert!(credentials::add_account(&store, "cred-add", &alice).unwrap().starts_with("已更新"));

    // 种类不同的不能加进去。
    let error = credentials::add_account(&store, "cred-add-keys", &bob).unwrap_err();
    assert!(error.to_string().contains("不是同一种账号"), "{error}");
}

#[test]
fn removing_the_first_account_promotes_the_next_with_its_settings() {
    let mut provider = GatewayProvider::new(
        copilot_relay("cred-remove", &["alice", "bob", "carol"]),
        "login:copilot",
    );
    provider.credentials.settings.insert(
        "account-2".to_string(),
        CredentialSettings {
            weight: Some(5),
            ..Default::default()
        },
    );
    let (_dir, store) = store_with(vec![provider]);
    let gateway = credentials::remove_account(&store, "cred-remove", "primary").unwrap();
    let provider = gateway.provider("cred-remove").unwrap();
    assert_eq!(provider.relay.auth_contents, copilot_auth("bob"));
    assert_eq!(provider.relay.accounts.len(), 1);
    assert_eq!(provider.relay.accounts[0].id, "account-3");
    assert_eq!(
        provider.credentials.settings_for("primary").and_then(|settings| settings.weight),
        Some(5),
        "顶上来的账号带着自己的设置"
    );

    let gateway = credentials::remove_account(&store, "cred-remove", "account-3").unwrap();
    assert!(gateway.provider("cred-remove").unwrap().relay.accounts.is_empty());
    let error = credentials::remove_account(&store, "cred-remove", "primary").unwrap_err();
    assert!(error.to_string().contains("只有一个账号"), "{error}");
}

#[test]
fn promoted_account_keeps_limits_cooldowns_and_only_its_own_late_results() {
    use key_pool::{FailureClass, KeyLimitState, KeyLimits};
    use std::time::Duration;

    let id = "cred-promoted-limits";
    let relay = copilot_relay(id, &["alice", "bob"]);
    let (_dir, store) = store_with(vec![GatewayProvider::new(relay, "login:copilot")]);
    let before = key_pool::expand_keys(&store.load().unwrap().providers[0].relay);
    let now = Instant::now();
    let limits = KeyLimits { concurrency: Some(1), rpm: Some(1) };
    let held = key_pool::try_acquire(&before[1].key, limits, now).unwrap();
    let rate_limit = FailureClass::RateLimited { retry_after: Some(Duration::from_secs(120)) };
    key_pool::record_failure(&before[1].key, "gpt-a", &rate_limit, now);

    let saved = credentials::remove_account(&store, id, "primary").unwrap();
    let key = &key_pool::expand_keys(&saved.providers[0].relay)[0].key;
    for old in &before {
        assert_eq!(key_pool::retry_blocked(&old.key, "gpt-a", now), Some("key_removed"));
    }
    let concurrency = KeyLimits { rpm: None, ..limits };
    assert_eq!(key_pool::limit_state(key, concurrency, now), KeyLimitState::Full { retry_in: None });
    drop(held);
    assert_eq!(key_pool::limit_state(key, concurrency, now), KeyLimitState::Free);
    assert!(matches!(key_pool::limit_state(key, limits, now), KeyLimitState::Full { retry_in: Some(_) }));
    assert_eq!(key_pool::retry_blocked(key, "gpt-a", now), Some("cooling"));
    key_pool::record_failure(&before[0].key, "gpt-b", &rate_limit, now);
    assert_eq!(key_pool::retry_blocked(key, "gpt-b", now), None);
    key_pool::record_failure(&before[1].key, "gpt-b", &rate_limit, now);
    assert_eq!(key_pool::retry_blocked(key, "gpt-b", now), Some("cooling"));
    assert_eq!(key_pool::retry_blocked(key, "gpt-b", now + Duration::from_secs(121)), None);
}

#[test]
fn promotion_retains_the_account_quota_and_rejects_late_former_primary_readings() {
    let id = "cred-promoted-quota";
    let mut provider = GatewayProvider::new(copilot_relay(id, &["alice", "bob"]), "login:copilot");
    provider.credentials.settings.insert("account-2".into(), CredentialSettings {
        used_percent_limit: Some(70),
        ..Default::default()
    });
    let (_dir, store) = store_with(vec![provider]);
    let before = store.load().unwrap().providers[0].relay.credential_views();
    let reading = |used_percent, updated_at_ms| ProviderQuota {
        updated_at_ms,
        windows_complete: true,
        windows: vec![QuotaWindow {
            window_minutes: Some(60),
            resets_at_ms: Some(u64::MAX),
            used_percent,
            observed_at_ms: None,
        }],
        ..Default::default()
    };
    quota::record_for_relay(&before[0], reading(10.0, 1));
    quota::record_for_relay(&before[1], reading(90.0, 1));
    let saved = credentials::remove_account(&store, id, "primary").unwrap();
    let current = &saved.providers[0];
    let key = &key_pool::expand_keys(&current.relay)[0].key;
    quota::record_for_relay(&before[0], reading(5.0, 2));
    assert_eq!(quota::used_percent_for_relay(&current.relay), Some(90.0));
    assert_eq!(quota::get(id).unwrap().windows[0].used_percent, 90.0);
    assert_eq!(key_pool::retry_blocked(key, "gpt-a", Instant::now()), Some("credential_quota"));
    assert!(order(&current.relay, "gpt-a", &current.credentials, None).is_empty());
    quota::record_for_relay(&before[1], reading(35.0, 3));
    assert_eq!(key_pool::retry_blocked(key, "gpt-a", Instant::now()), None);
}

#[test]
fn promotion_preserves_the_new_accounts_label_and_rejects_the_old_dialog() {
    let id = "cred-promoted-dialog";
    let mut provider = GatewayProvider::new(copilot_relay(id, &["alice", "bob", "carol"]), "login:copilot");
    let settings = CredentialSettings {
        disabled: true,
        weight: Some(3),
        models: vec!["gpt-a".into()],
        used_percent_limit: Some(80),
    };
    provider.credentials.settings.insert("account-2".into(), settings.clone());
    let (_dir, store) = store_with(vec![provider]);
    let original = store.load().unwrap().providers.remove(0);
    let before = credentials::views(&original);
    let keys = key_pool::expand_keys(&original.relay);
    credentials::remove_account_if_current(&store, id, "primary", Some(&before[0].revision)).unwrap();
    let current = store.load().unwrap().providers.remove(0);
    let promoted = credentials::views(&current);
    assert_eq!(promoted[0].label, before[1].label);
    assert_eq!(promoted[0].settings, settings);
    assert_ne!(promoted[0].revision, before[0].revision);
    assert_eq!(promoted[1].revision, before[2].revision);
    for candidate in &keys[..2] {
        assert_eq!(key_pool::retry_blocked(&candidate.key, "gpt-a", Instant::now()), Some("key_removed"));
    }
    assert_eq!(key_pool::retry_blocked(&keys[2].key, "gpt-a", Instant::now()), None);
    assert!(credentials::remove_account_if_current(&store, id, "primary", Some(&before[0].revision)).is_err());
    let stale = credentials::CredentialChanges {
        expected: vec![before[0].revision.clone(), before[2].revision.clone()],
        order: None,
        rotation: None,
        settings: [("primary".into(), CredentialSettings::default())].into(),
    };
    assert!(credentials::save_credentials(&store, id, stale).is_err());
    let saved = store.load().unwrap().providers.remove(0);
    assert_eq!(saved.relay.accounts.len(), 1);
    assert_eq!(saved.credentials.settings_for("primary"), Some(&settings));
}

#[test]
fn promotion_preserves_a_custom_provider_name_and_binds_the_label_to_the_new_login() {
    let id = "cred-promoted-custom-name";
    let mut relay = copilot_relay(id, &["alice", "bob"]);
    relay.name = "团队 · 研发".into();
    let (_dir, store) = store_with(vec![GatewayProvider::new(relay, "login:copilot")]);
    let before = credentials::views(&store.load().unwrap().providers[0]);
    credentials::remove_account(&store, id, "primary").unwrap();
    let mut current = store.load().unwrap().providers.remove(0);
    assert_eq!(current.relay.name, "团队 · 研发");
    assert_eq!(credentials::views(&current)[0].label, before[1].label);
    current.relay.auth_contents = copilot_auth("carol");
    assert_ne!(credentials::views(&current)[0].label, before[1].label);
}

#[test]
fn login_refresh_preserves_slots_but_reuse_and_same_slot_replacement_retire_them() {
    let id = "cred-login-generation";
    let provider = GatewayProvider::new(copilot_relay(id, &["alice", "bob"]), "login:copilot");
    let (_dir, store) = store_with(vec![provider]);
    let current = || store.load().unwrap().providers.remove(0);
    let original = current();
    let before = credentials::views(&original);
    let keys = key_pool::expand_keys(&original.relay);
    let limits = key_pool::KeyLimits { concurrency: Some(1), rpm: None };
    let held = key_pool::try_acquire(&keys[1].key, limits, Instant::now()).unwrap();
    let mut refreshed = copilot_relay(id, &["bob"]);
    refreshed.auth_contents = refreshed.auth_contents.replace("cp-bob", "fixture-refreshed");
    credentials::add_account(&store, id, &refreshed).unwrap();
    let updated = current();
    assert_eq!(credentials::views(&updated)[1].revision, before[1].revision);
    let fresh = key_pool::expand_keys(&updated.relay);
    assert_eq!(key_pool::retry_blocked(&keys[1].key, "gpt-a", Instant::now()), None);
    assert!(key_pool::try_acquire(&fresh[1].key, limits, Instant::now()).is_none());
    drop(held);
    credentials::remove_account(&store, id, "account-2").unwrap();
    credentials::add_account(&store, id, &refreshed).unwrap();
    assert_ne!(credentials::views(&current())[1].revision, before[1].revision);
    assert_eq!(key_pool::retry_blocked(&keys[1].key, "gpt-a", Instant::now()), Some("key_removed"));
    store.update(|gateway| {
        gateway.providers[0].relay.auth_contents = copilot_auth("carol");
        Ok(())
    }).unwrap();
    assert_eq!(key_pool::retry_blocked(&keys[0].key, "gpt-a", Instant::now()), Some("key_removed"));
    assert_ne!(credentials::views(&current())[0].revision, before[0].revision);
}

#[test]
fn credential_dialog_commits_rotation_order_and_enabled_switch_as_one_update() {
    let id = "cred-dialog-atomic";
    let mut provider = GatewayProvider::new(keyed_relay(id, &["first", "second"]), "custom");
    let disabled = CredentialSettings { disabled: true, ..Default::default() };
    provider.credentials.settings.insert("key-2".into(), disabled);
    let (_dir, store) = store_with(vec![provider]);
    let original = store.load().unwrap().providers.remove(0);
    let revisions = credentials::views(&original).into_iter().map(|view| view.revision).collect::<Vec<_>>();
    // 使用和管理器弹窗相同的提交结构，验证全量顺序与稀疏设置一起反序列化。
    let edit = || serde_json::from_value::<credentials::CredentialChanges>(json!({
        "expected": revisions,
        "order": ["key-2", "key-1"],
        "rotation": "rotate",
        "settings": {
            "key-1": { "disabled": true, "models": [], "weight": null, "usedPercentLimit": null },
            "key-2": { "disabled": false, "models": [], "weight": null, "usedPercentLimit": null }
        }
    })).unwrap();
    let mut invalid = edit();
    invalid.settings.remove("key-2");
    assert!(credentials::save_credentials(&store, id, invalid).is_err());
    let mut duplicate = edit();
    duplicate.order = Some(vec!["key-1".into(), "key-1".into()]);
    assert!(credentials::save_credentials(&store, id, duplicate).is_err());
    assert_eq!(store.load().unwrap().providers[0].credentials, original.credentials);
    credentials::save_credentials(&store, id, edit()).unwrap();
    assert!(credentials::save_credentials(&store, id, edit()).is_err());
    let saved = store.load().unwrap().providers.remove(0);
    assert_eq!(saved.credentials.rotation, Some(CredentialRotation::Rotate));
    assert_eq!(saved.credentials.order, ["key-2", "key-1"]);
    assert_eq!(order(&saved.relay, "gpt-a", &saved.credentials, None), ["key-2"]);
}

#[test]
fn remaining_key_can_clear_restrictions_and_rejects_concurrent_edits() {
    let id = "cred-dialog-single";
    let mut provider = GatewayProvider::new(keyed_relay(id, &["first", "second"]), "custom");
    let restricted = CredentialSettings { models: vec!["gpt-a".into()], ..Default::default() };
    provider.credentials.settings.insert("key-1".into(), restricted);
    let (_dir, store) = store_with(vec![provider]);
    let gateway = codex_plus_core::gateway::apply::delete_provider_key(&store, id, "key-2").unwrap();
    let current = gateway.provider(id).unwrap();
    assert!(order(&current.relay, "gpt-b", &current.credentials, None).is_empty());
    let clear = |provider| credentials::CredentialChanges {
        expected: vec![credentials::views(provider)[0].revision.clone()],
        order: None,
        rotation: None,
        settings: [("primary".into(), CredentialSettings::default())].into(),
    };
    let changed = CredentialSettings { models: vec!["gpt-c".into()], ..Default::default() };
    let latest = credentials::set_credential_settings(&store, id, "primary", changed).unwrap();
    assert!(credentials::save_credentials(&store, id, clear(current)).is_err());
    credentials::save_credentials(&store, id, clear(latest.provider(id).unwrap())).unwrap();
    let saved = store.load().unwrap().providers.remove(0);
    assert!(saved.credentials.settings.is_empty());
    assert_eq!(order(&saved.relay, "gpt-b", &saved.credentials, None), ["primary"]);
}

#[test]
fn credential_settings_are_cleaned_and_one_must_stay_enabled() {
    let (_dir, store) = store_with(vec![GatewayProvider::new(
        copilot_relay("cred-settings", &["alice", "bob"]),
        "login:copilot",
    )]);
    let gateway = credentials::set_credential_settings(
        &store,
        "cred-settings",
        "account-2",
        CredentialSettings {
            disabled: true,
            weight: Some(0),
            models: vec![" gpt-a ".to_string(), String::new()],
            used_percent_limit: Some(150),
        },
    )
    .unwrap();
    let saved = gateway
        .provider("cred-settings")
        .unwrap()
        .credentials
        .settings_for("account-2")
        .cloned()
        .unwrap();
    assert_eq!(saved.weight, Some(1));
    assert_eq!(saved.models, ["gpt-a"]);
    assert_eq!(saved.used_percent_limit, Some(100));

    let error = credentials::set_credential_settings(
        &store,
        "cred-settings",
        "primary",
        CredentialSettings {
            disabled: true,
            ..Default::default()
        },
    )
    .unwrap_err();
    assert!(error.to_string().contains("至少要留一个"), "{error}");

    // 恢复成默认就不留这一项。
    let gateway = credentials::set_credential_settings(
        &store,
        "cred-settings",
        "account-2",
        CredentialSettings::default(),
    )
    .unwrap();
    assert!(gateway.provider("cred-settings").unwrap().credentials.is_empty());

    let gateway =
        credentials::set_rotation(&store, "cred-settings", Some(CredentialRotation::Drain)).unwrap();
    let provider = gateway.provider("cred-settings").unwrap();
    assert_eq!(credentials::rotation(provider, &gateway), CredentialRotation::Drain);
    let views = credentials::views(provider);
    assert_eq!(views.len(), 2);
    assert_eq!(views[1].kind, "account");
    assert_eq!(views[1].id, "account-2");
}

#[test]
fn dragged_order_decides_who_goes_first() {
    let relay = copilot_relay("cred-order", &["alice", "bob", "carol"]);
    let credentials = ProviderCredentials {
        order: vec!["account-3".to_string(), "primary".to_string()],
        ..Default::default()
    };
    assert_eq!(
        order(&relay, "gpt-a", &credentials, None),
        ["account-3", "primary", "account-2"],
        "排过的在前，没排到的照原顺序跟在后面"
    );

    let mut provider = GatewayProvider::new(relay, "login:copilot");
    provider.credentials = credentials;
    let ids = credentials::views(&provider).into_iter().map(|view| view.id).collect::<Vec<_>>();
    assert_eq!(ids, ["account-3", "primary", "account-2"], "弹窗里的顺序和请求时一样");
}

#[test]
fn saving_an_order_must_name_every_credential_and_removal_keeps_it_tidy() {
    let (_dir, store) = store_with(vec![GatewayProvider::new(
        copilot_relay("cred-order-save", &["alice", "bob", "carol"]),
        "login:copilot",
    )]);
    let ids = |list: &[&str]| list.iter().map(|id| id.to_string()).collect::<Vec<_>>();
    assert!(credentials::set_order(&store, "cred-order-save", &ids(&["account-2", "primary"])).is_err());
    assert!(credentials::set_order(&store, "cred-order-save", &ids(&["account-2", "primary", "primary"])).is_err());
    let gateway = credentials::set_order(&store, "cred-order-save", &ids(&["account-2", "account-3", "primary"])).unwrap();
    assert_eq!(gateway.provider("cred-order-save").unwrap().credentials.order, ids(&["account-2", "account-3", "primary"]));

    // 移除第一个账号：bob（account-2）顶上来成为第一个账号，排序里它的位置不变、改叫 primary。
    let gateway = credentials::remove_account(&store, "cred-order-save", "primary").unwrap();
    assert_eq!(gateway.provider("cred-order-save").unwrap().credentials.order, ids(&["primary", "account-3"]));
    let gateway = credentials::remove_account(&store, "cred-order-save", "account-3").unwrap();
    assert_eq!(gateway.provider("cred-order-save").unwrap().credentials.order, ids(&["primary"]));
}

#[test]
fn key_credential_views_carry_custom_notes_but_omit_generated_defaults() {
    use codex_plus_core::settings::RelayApiKey;

    let mut relay = RelayProfile {
        id: "key-notes".to_string(),
        name: "Key Notes".to_string(),
        base_url: "https://api.example.test/v1".to_string(),
        api_key: "sk-alpha-1111111111111111".to_string(),
        api_keys: vec![
            RelayApiKey {
                id: "key-1".to_string(),
                name: "146".to_string(),
                api_key: "sk-alpha-1111111111111111".to_string(),
            },
            RelayApiKey {
                id: "key-2".to_string(),
                name: "Key 2".to_string(),
                api_key: "sk-bravo-2222222222222222".to_string(),
            },
            RelayApiKey {
                id: "key-3".to_string(),
                name: "默认".to_string(),
                api_key: "sk-charlie-33333333333333".to_string(),
            },
        ],
        active_api_key_id: "key-1".to_string(),
        ..RelayProfile::default()
    };
    relay.relay_mode = codex_plus_core::settings::RelayMode::PureApi;
    let provider = GatewayProvider::new(relay, "manual");
    let views = credentials::views(&provider);
    assert_eq!(views.len(), 3);
    assert_eq!(views[0].note, "146");
    assert!(views[0].label.contains("…"));
    assert_eq!(views[1].note, "");
    assert_eq!(views[2].note, "");
}

fn chatgpt_auth(email: &str) -> String {
    json!({
        "auth_mode": "chatgpt",
        "tokens": {
            "account_id": format!("acct-{email}"),
            "access_token": format!("tok-{email}"),
        }
    })
    .to_string()
}

fn chatgpt_relay(id: &str, emails: &[&str]) -> RelayProfile {
    RelayProfile {
        id: id.to_string(),
        name: format!("ChatGPT Plus · {}", emails[0]),
        relay_mode: RelayMode::Official,
        protocol: RelayProtocol::Responses,
        auth_contents: chatgpt_auth(emails[0]),
        model_list: "gpt-a".to_string(),
        accounts: emails[1..]
            .iter()
            .enumerate()
            .map(|(index, email)| RelayAccount {
                id: format!("account-{}", index + 2),
                name: format!("ChatGPT Plus · {email}"),
                auth_contents: chatgpt_auth(email),
            })
            .collect(),
        ..RelayProfile::default()
    }
}

#[test]
fn removing_the_only_enabled_account_reenables_the_remaining_one() {
    // 场景 1：ChatGPT 官方账号被停用，移除唯一启用的第二个账号后，剩下的 official 必须恢复启用。
    let mut chatgpt = GatewayProvider::new(
        chatgpt_relay("cred-remove-official", &["a@example.test", "b@example.test"]),
        "login:chatgpt",
    );
    chatgpt.credentials.settings.insert(
        key_pool::OFFICIAL_KEY_ID.to_string(),
        CredentialSettings {
            disabled: true,
            ..Default::default()
        },
    );
    let (_dir, store) = store_with(vec![chatgpt]);
    let gateway = credentials::remove_account(&store, "cred-remove-official", "account-2").unwrap();
    let provider = gateway.provider("cred-remove-official").unwrap();
    assert!(provider.relay.accounts.is_empty());
    assert!(
        provider.credentials.settings.is_empty(),
        "仅剩一个账号且原先只有 disabled 标记时应清理掉默认值条目"
    );
    assert_eq!(
        order(&provider.relay, "gpt-a", &provider.credentials, None),
        [key_pool::OFFICIAL_KEY_ID]
    );

    // 场景 2：移除主账号，顶替上来的副账号原本被停用且带权重；顶替后应取消停用但保留权重。
    let mut promote = GatewayProvider::new(
        copilot_relay("cred-remove-promote", &["alice", "bob"]),
        "login:copilot",
    );
    promote.credentials.settings.insert(
        "account-2".to_string(),
        CredentialSettings {
            disabled: true,
            weight: Some(5),
            ..Default::default()
        },
    );
    let (_dir, store) = store_with(vec![promote]);
    let gateway = credentials::remove_account(&store, "cred-remove-promote", "primary").unwrap();
    let provider = gateway.provider("cred-remove-promote").unwrap();
    let promoted = provider.credentials.settings_for("primary").unwrap();
    assert!(!promoted.disabled, "唯一剩下的账号不能保持停用");
    assert_eq!(promoted.weight, Some(5), "其余自定义设置应保留");
    assert_eq!(order(&provider.relay, "gpt-a", &provider.credentials, None), ["primary"]);

    // 场景 3：3 个账号里 2 个停用，移除唯一启用的那个后，按用户排序恢复排在最前的账号。
    let mut three = GatewayProvider::new(
        copilot_relay("cred-remove-order", &["alice", "bob", "carol"]),
        "login:copilot",
    );
    three.credentials.order = vec![
        "account-2".to_string(),
        "primary".to_string(),
        "account-3".to_string(),
    ];
    three.credentials.settings.insert(
        "primary".to_string(),
        CredentialSettings {
            disabled: true,
            ..Default::default()
        },
    );
    three.credentials.settings.insert(
        "account-2".to_string(),
        CredentialSettings {
            disabled: true,
            ..Default::default()
        },
    );
    let (_dir, store) = store_with(vec![three]);
    let gateway = credentials::remove_account(&store, "cred-remove-order", "account-3").unwrap();
    let provider = gateway.provider("cred-remove-order").unwrap();
    assert!(
        provider.credentials.settings_for("account-2").is_none(),
        "排在前面的 account-2 应恢复启用"
    );
    assert!(
        provider
            .credentials
            .settings_for("primary")
            .is_some_and(|settings| settings.disabled),
        "其余账号维持原本的停用设置"
    );
    assert_eq!(order(&provider.relay, "gpt-a", &provider.credentials, None), ["account-2"]);
}

#[test]
fn deleting_the_only_enabled_api_key_reenables_the_first_remaining_key() {
    let mut provider = GatewayProvider::new(
        keyed_relay("cred-delete-key", &["sk-one-11111111", "sk-two-22222222", "sk-three-33333333"]),
        "custom",
    );
    provider.credentials.order = vec![
        "key-1".to_string(),
        "key-3".to_string(),
        "key-2".to_string(),
    ];
    provider.credentials.settings.insert(
        "key-1".to_string(),
        CredentialSettings {
            weight: Some(2),
            ..Default::default()
        },
    );
    provider.credentials.settings.insert(
        "key-2".to_string(),
        CredentialSettings {
            disabled: true,
            ..Default::default()
        },
    );
    provider.credentials.settings.insert(
        "key-3".to_string(),
        CredentialSettings {
            disabled: true,
            ..Default::default()
        },
    );
    let (_dir, store) = store_with(vec![provider]);
    let gateway =
        codex_plus_core::gateway::apply::delete_provider_key(&store, "cred-delete-key", "key-1")
            .unwrap();
    let provider = gateway.provider("cred-delete-key").unwrap();
    assert!(provider.credentials.settings_for("key-1").is_none());
    assert!(!provider.credentials.order.iter().any(|id| id == "key-1"));
    assert!(
        provider.credentials.settings_for("key-3").is_none(),
        "按排序最前的剩余 key-3 应恢复启用"
    );
    assert!(
        provider
            .credentials
            .settings_for("key-2")
            .is_some_and(|settings| settings.disabled),
        "另一个 Key 维持原本的停用设置"
    );
    assert_eq!(order(&provider.relay, "m", &provider.credentials, None), ["key-3"]);
}

#[test]
fn api_key_settings_follow_the_key_through_deletion_addition_and_reordering() {
    use codex_plus_core::gateway::apply::{
        ProviderInput, add_provider_key, delete_provider_key, replace_provider_key, update_provider,
    };
    use codex_plus_core::gateway::{route, store::AgentBinding};
    use codex_plus_core::tools::ToolId;

    let id = "cred-key-migration";
    let mut provider = GatewayProvider::new(keyed_relay(id, &["alpha", "beta"]), "custom");
    provider.relay.model_list = "m1\nm2".into();
    let policy = CredentialSettings {
        disabled: false,
        weight: Some(7),
        models: vec!["m1".into()],
        used_percent_limit: Some(80),
    };
    provider.credentials.rotation = Some(CredentialRotation::InOrder);
    provider.credentials.order = vec!["key-2".into(), "key-1".into()];
    provider
        .credentials
        .settings
        .insert("key-1".into(), policy.clone());
    provider.credentials.settings.insert(
        "key-2".into(),
        CredentialSettings {
            disabled: true,
            ..Default::default()
        },
    );
    let (_dir, store) = store_with(vec![provider]);

    let mut gateway = delete_provider_key(&store, id, "key-2").unwrap();
    let single = gateway.provider(id).unwrap();
    assert_eq!(single.credentials.settings_for("primary"), Some(&policy));
    assert_eq!(single.credentials.order, ["primary"]);
    assert_eq!(
        order(&single.relay, "m1", &single.credentials, None),
        ["primary"]
    );
    assert!(order(&single.relay, "m2", &single.credentials, None).is_empty());
    gateway.bindings.insert("claude".into(), AgentBinding {
        enabled: true,
        token: "fixture".into(),
        ..Default::default()
    });
    let plan = |model| route::resolve_plan(&gateway, &ToolId::Claude, &format!("{id}/{model}"), None).unwrap();
    assert_eq!(plan("m1").candidates.len(), 1);
    assert!(plan("m2").candidates.is_empty());
    let disk: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&store.path).unwrap()).unwrap();
    assert_eq!(
        disk["providers"][0]["credentials"]["settings"],
        json!({"primary": policy})
    );
    assert_eq!(
        disk["providers"][0]["credentials"]["order"],
        json!(["primary"])
    );

    // 新 Key 复用删掉的 key-2，不能继承它的停用和顺序。
    let gateway = add_provider_key(&store, id, "gamma").unwrap();
    let pair = gateway.provider(id).unwrap();
    assert_eq!(pair.credentials.settings_for("key-1"), Some(&policy));
    assert_eq!(pair.credentials.order, ["key-1"]);
    assert_eq!(order(&pair.relay, "m2", &pair.credentials, None), ["key-2"]);

    // 整表保存时标识会按位置重编，保留的凭据跟着实际 Key 走。
    let disabled = CredentialSettings {
        disabled: true,
        ..policy
    };
    credentials::set_credential_settings(&store, id, "key-1", disabled.clone()).unwrap();
    let gateway = update_provider(
        &store,
        id,
        &ProviderInput {
            name: id.into(),
            base_url: "https://api.example.test/v1".into(),
            keys: vec!["gamma".into(), "alpha".into()],
            model: "m1".into(),
            ..Default::default()
        },
    )
    .unwrap();
    let reordered = gateway.provider(id).unwrap();
    assert_eq!(reordered.credentials.settings_for("key-2"), Some(&disabled));
    assert_eq!(reordered.credentials.order, ["key-2"]);
    assert_eq!(
        order(&reordered.relay, "m1", &reordered.credentials, None),
        ["key-1"]
    );
    let gateway = replace_provider_key(&store, id, "key-2", "delta").unwrap();
    let replaced = gateway.provider(id).unwrap();
    assert!(replaced.credentials.settings.is_empty());
    assert!(replaced.credentials.order.is_empty());
    assert_eq!(
        replaced.credentials.rotation,
        Some(CredentialRotation::InOrder)
    );
}

#[test]
fn duplicate_key_values_keep_only_the_retained_ids_policy() {
    let id = "cred-duplicate-value";
    let mut provider = GatewayProvider::new(keyed_relay(id, &["same", "same"]), "custom");
    for (slot, model) in [("key-1", "m1"), ("key-2", "m2")] {
        provider.credentials.settings.insert(
            slot.into(),
            CredentialSettings {
                models: vec![model.into()],
                ..Default::default()
            },
        );
    }
    provider.credentials.order = vec!["key-2".into()];
    let (_dir, store) = store_with(vec![provider]);
    let gateway =
        codex_plus_core::gateway::apply::delete_provider_key(&store, id, "key-2").unwrap();
    let retained = &gateway.provider(id).unwrap().credentials;
    assert_eq!(retained.settings_for("primary").unwrap().models, ["m1"]);
    assert!(retained.order.is_empty());
}

#[test]
fn duplicate_values_do_not_let_a_deleted_slot_reuse_the_survivors_identity() {
    use codex_plus_core::gateway::apply::delete_provider_key;
    use key_pool::{FailureClass, KeyLimits};

    for (id, removed) in [("cred-duplicate-first", 0), ("cred-duplicate-last", 1)] {
        let provider = GatewayProvider::new(keyed_relay(id, &["same", "same"]), "custom");
        let (_dir, store) = store_with(vec![provider]);
        let before = store.load().unwrap().providers.remove(0).relay;
        let original = key_pool::expand_keys(&before);
        let old = &original[removed].key;
        let survivor = &original[1 - removed].key;
        let limits = KeyLimits {
            rpm: Some(1),
            concurrency: Some(1),
        };
        let now = Instant::now();
        let held = key_pool::try_acquire(survivor, limits, now).unwrap();
        let gateway = delete_provider_key(&store, id, &old.key_id).unwrap();
        let current = key_pool::expand_keys(&gateway.providers[0].relay)
            .remove(0)
            .key;
        assert_eq!(current.key_id, "primary");
        assert_eq!(current.fingerprint, survivor.fingerprint);
        assert_eq!(key_pool::retry_blocked(old, "m1", now), Some("key_removed"));
        assert_eq!(
            order(&before, "m1", &Default::default(), None),
            [survivor.key_id.clone()]
        );
        key_pool::record_failure(old, "m1", &FailureClass::AuthInvalid, now);
        assert_eq!(key_pool::retry_blocked(&current, "m1", now), None);
        drop(held);
        assert!(key_pool::try_acquire(&current, limits, now).is_none());
    }
}

#[tokio::test]
async fn switching_to_an_account_or_no_auth_retires_the_api_key() {
    for (id, login, count) in [
        ("cred-api-to-login", true, 1),
        ("cred-api-to-local", false, 1),
        ("cred-multi-to-login", true, 2),
        ("cred-multi-to-local", false, 2),
    ] {
        let original = keyed_relay(id, &["original", "second"][..count]);
        let provider = GatewayProvider::new(original.clone(), "custom");
        let (_dir, store) = store_with(vec![provider]);
        let old = key_pool::expand_keys(&store.load().unwrap().providers[0].relay);
        let mut replacement = if login {
            let mut account = copilot_relay(id, &["alice"]);
            account.api_keys = original.api_keys;
            account
        } else {
            original
        };
        replacement.no_auth = !login;
        store
            .update(|gateway| {
                gateway.providers[0].relay = replacement;
                Ok(())
            })
            .unwrap();
        let current = key_pool::expand_keys(&store.load().unwrap().providers[0].relay);
        assert_eq!(current.len(), 1);
        assert_eq!(current[0].key.key_id, "primary");
        assert!(current[0].relay.api_keys.is_empty());
        assert!(!current[0].relay.auth_contents.contains("original"));
        assert!(current[0].relay.api_key != "original");
        let prepared = codex_plus_core::gateway::accounts::prepare_relay(&current[0].relay)
            .await
            .unwrap();
        assert!(prepared.api_key == if login { "cp-alice" } else { "" });
        for candidate in old {
            assert!(
                key_pool::try_acquire(&candidate.key, Default::default(), Instant::now()).is_none()
            );
        }
        assert!(
            key_pool::try_acquire(&current[0].key, Default::default(), Instant::now()).is_some()
        );
    }
}

#[test]
fn rejected_store_write_keeps_the_original_key_and_allows_nested_reads() {
    use codex_plus_core::tools::ToolId;

    let id = "cred-rejected-write";
    let provider = GatewayProvider::new(keyed_relay(id, &["alpha"]), "custom");
    let (_dir, store) = store_with(vec![provider]);
    store
        .set_key_temporarily_disabled(id, "key-1", true)
        .unwrap();
    let original = std::fs::read(&store.path).unwrap();
    let result = store.update(|gateway| {
        gateway.providers[0].relay = keyed_relay(id, &["beta"]);
        assert_eq!(store.load()?.provider(id).unwrap().relay.api_key, "alpha");
        // 只读的 Agent 视图会在写盘时被拒绝。
        gateway.groups_mut_for(Some("claude"));
        *gateway = gateway.for_agent(&ToolId::Claude).into_owned();
        Ok(())
    });
    assert!(result.is_err());
    assert!(key_pool::is_key_manually_disabled(id, "primary"));
    assert!(std::fs::read(&store.path).unwrap() == original);
    key_pool::reset(id);
}

#[test]
fn loading_repairs_legacy_api_key_settings_and_order_before_enabling_a_survivor() {
    let mut single = GatewayProvider::new(keyed_relay("cred-legacy-one", &["one"]), "custom");
    let mut multi =
        GatewayProvider::new(keyed_relay("cred-legacy-pair", &["two", "three"]), "custom");
    let policy = CredentialSettings {
        disabled: true,
        weight: Some(4),
        models: vec!["m1".into()],
        used_percent_limit: Some(90),
    };
    single
        .credentials
        .settings
        .insert("key-1".into(), policy.clone());
    single.credentials.order = vec!["key-1".into(), "primary".into()];
    multi
        .credentials
        .settings
        .insert("primary".into(), policy.clone());
    multi.credentials.order = vec!["key-2".into(), "primary".into()];
    let (_dir, store) = store_with(vec![single, multi]);
    let gateway = store.load().unwrap();
    let single = gateway.provider("cred-legacy-one").unwrap();
    let multi = gateway.provider("cred-legacy-pair").unwrap();
    assert_eq!(single.credentials.order, ["primary"]);
    assert_eq!(multi.credentials.order, ["key-2", "key-1"]);
    assert_eq!(multi.credentials.settings_for("key-1"), Some(&policy));
    let enabled = CredentialSettings {
        disabled: false,
        ..policy
    };
    assert_eq!(single.credentials.settings_for("primary"), Some(&enabled));
    assert!(order(&single.relay, "m2", &single.credentials, None).is_empty());
    assert_eq!(
        order(&multi.relay, "m1", &multi.credentials, None),
        ["key-2"]
    );
    let disk: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&store.path).unwrap()).unwrap();
    assert_eq!(
        disk["providers"][0]["credentials"]["settings"],
        json!({"primary": enabled})
    );
    assert_eq!(
        disk["providers"][1]["credentials"]["order"],
        json!(["key-2", "key-1"])
    );
}

#[test]
fn deleting_and_recreating_an_api_provider_retires_the_old_requests() {
    use codex_plus_core::gateway::apply::{add_provider, delete_provider};

    let id = "cred-recreated-provider";
    let relay = keyed_relay(id, &["alpha"]);
    let (_dir, store) = store_with(vec![GatewayProvider::new(relay.clone(), "custom")]);
    let current = || {
        let gateway = store.load().unwrap();
        key_pool::expand_keys(&gateway.provider(id).unwrap().relay)
            .remove(0)
            .key
    };
    let old = current();
    let now = Instant::now();
    let limits = key_pool::KeyLimits {
        rpm: Some(1),
        concurrency: Some(1),
    };
    let active = key_pool::try_acquire(&old, limits, now).unwrap();
    store
        .set_key_temporarily_disabled(id, "key-1", true)
        .unwrap();
    delete_provider(&store, id).unwrap();
    assert!(key_pool::try_acquire(&old, Default::default(), now).is_none());

    // 同名供应商、相同 Key 也属于一次新添加。旧请求既不能再发，也不能影响它的状态。
    let (_, replacement_id) = add_provider(&store, relay, "custom", None).unwrap();
    assert_eq!(replacement_id, id);
    let replacement = current();
    assert_ne!(old.fingerprint, replacement.fingerprint);
    assert!(key_pool::try_acquire(&old, Default::default(), now).is_none());
    key_pool::record_failure(&old, "m1", &key_pool::FailureClass::AuthInvalid, now);
    assert_eq!(key_pool::retry_blocked(&replacement, "m1", now), None);
    let _new = key_pool::try_acquire(&replacement, limits, now).unwrap();
    drop(active);
    let concurrency = key_pool::KeyLimits {
        rpm: None,
        ..limits
    };
    assert!(key_pool::try_acquire(&replacement, concurrency, now).is_none());
}

#[test]
fn loading_a_store_heals_all_disabled_credentials_from_older_versions() {
    let mut broken = GatewayProvider::new(
        chatgpt_relay("cred-heal-load", &["a@example.test"]),
        "login:chatgpt",
    );
    broken.credentials.settings.insert(
        key_pool::OFFICIAL_KEY_ID.to_string(),
        CredentialSettings {
            disabled: true,
            ..Default::default()
        },
    );
    let (_dir, store) = store_with(vec![broken]);
    assert!(
        std::fs::read_to_string(&store.path)
            .unwrap()
            .contains("\"disabled\": true"),
        "模拟旧版写坏的 gateway.json"
    );

    let loaded = store.load().unwrap();
    let provider = loaded.provider("cred-heal-load").unwrap();
    assert!(provider.credentials.settings.is_empty());
    assert_eq!(
        order(&provider.relay, "gpt-a", &provider.credentials, None),
        [key_pool::OFFICIAL_KEY_ID]
    );
    assert!(
        !std::fs::read_to_string(&store.path)
            .unwrap()
            .contains("\"disabled\": true"),
        "加载自愈后应写回磁盘，避免残留坏状态"
    );
}
