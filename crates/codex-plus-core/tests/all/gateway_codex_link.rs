//! Codex 直连供应商在共享供应商里是「引用」不是复制：地址、Key、模型这些每次读取时从 settings.json 现取
//! （gateway.json 里的兼容快照只用于旧版降级和匹配旧凭据设置）；删掉直连供应商，共享里的这一项连同引用一起去掉。

use std::collections::BTreeMap;

use codex_plus_core::gateway::apply::{
    ProviderInput, add_provider, add_provider_key, create_provider, create_provider_owned,
    delete_provider, save_group, set_pool_member, set_provider_enabled, set_provider_extras,
    set_provider_limits, set_provider_metadata, set_provider_windows, update_provider, GroupInput,
};
use codex_plus_core::gateway::codex_link::{self, owner_of};
use codex_plus_core::gateway::{credentials, key_pool};
use codex_plus_core::gateway::model_sync::{apply_upstream_sync, set_provider_models};
use codex_plus_core::gateway::route;
use codex_plus_core::gateway::store::{
    AgentBinding, CredentialSettings, DefaultModelSelection, GatewayProvider, GatewayStore,
    GroupMember, ProviderPrice,
};
use codex_plus_core::settings::{RelayApiKey, RelayMode, RelayProfile, RelayProtocol, SettingsStore};
use codex_plus_core::tools::ToolId;

struct Fixture {
    _temp: tempfile::TempDir,
    gateway: GatewayStore,
    settings: SettingsStore,
}

/// gateway.json 与 settings.json 放在同一个临时目录：非默认位置的 gateway.json 读同目录的 settings.json。
fn empty_fixture() -> Fixture {
    let temp = tempfile::tempdir().unwrap();
    Fixture {
        gateway: GatewayStore::at(temp.path().join("gateway.json")),
        settings: SettingsStore::new(temp.path().join("settings.json")),
        _temp: temp,
    }
}

fn fixture() -> Fixture {
    let fixture = empty_fixture();
    // 池里先放一个本地服务页加的供应商，gateway.json 就存在了。
    create_provider(&fixture.gateway, &pool_input("Kimi", "https://api.kimi.test/v1", "kimi-k3"), "preset:kimi", None)
        .unwrap();
    fixture
}

fn pool_input(name: &str, base_url: &str, model: &str) -> ProviderInput {
    ProviderInput {
        name: name.into(),
        base_url: base_url.into(),
        protocol: RelayProtocol::ChatCompletions,
        keys: vec!["sk-pool".into()],
        model: model.into(),
        model_list: model.into(),
        ..ProviderInput::default()
    }
}

fn direct(id: &str, name: &str, key: &str, models: &[&str]) -> RelayProfile {
    RelayProfile {
        id: id.into(),
        name: name.into(),
        relay_mode: RelayMode::PureApi,
        protocol: RelayProtocol::ChatCompletions,
        base_url: format!("https://{id}.direct.test/v1"),
        api_key: key.into(),
        model: models[0].into(),
        model_list: models.join("\n"),
        ..RelayProfile::default()
    }
}

fn save_profiles(fixture: &Fixture, profiles: Vec<RelayProfile>) {
    let mut settings = fixture.settings.load().unwrap();
    settings.relay_profiles = profiles;
    fixture.settings.save(&settings).unwrap();
}

fn edit_profile(fixture: &Fixture, id: &str, edit: impl FnOnce(&mut RelayProfile)) {
    let mut settings = fixture.settings.load().unwrap();
    edit(settings.relay_profiles.iter_mut().find(|relay| relay.id == id).unwrap());
    fixture.settings.save(&settings).unwrap();
}

fn linked_id(store: &GatewayStore, relay_id: &str) -> String {
    store
        .load()
        .unwrap()
        .providers
        .iter()
        .find(|provider| provider.linked_codex_relay.as_deref() == Some(relay_id))
        .unwrap_or_else(|| panic!("{relay_id} 没有出现在共享供应商里"))
        .relay
        .id
        .clone()
}

fn gateway_text(fixture: &Fixture) -> String {
    std::fs::read_to_string(&fixture.gateway.path).unwrap()
}

fn enable_claude(store: &GatewayStore) {
    store
        .update(|gateway| {
            gateway.bindings.insert(
                ToolId::Claude.as_str().to_string(),
                AgentBinding { enabled: true, token: "t".into(), ..AgentBinding::default() },
            );
            Ok(())
        })
        .unwrap();
}

#[test]
fn eligible_direct_profiles_are_shared_by_reference_not_copied() {
    let fixture = fixture();
    save_profiles(&fixture, vec![direct("relay-a", "中转 A", "sk-direct-a", &["model-a", "model-b"])]);

    let gateway = fixture.gateway.load().unwrap();
    let id = linked_id(&fixture.gateway, "relay-a");
    assert_eq!(id, "中转-a", "新引用的 id 和旧版复制时一样按名字取");
    let provider = gateway.provider(&id).unwrap();
    assert_eq!(provider.source, "codex:relay-a");
    assert_eq!(owner_of(provider), Some("codex"));
    assert_eq!(provider.relay.base_url, "https://relay-a.direct.test/v1");
    assert_eq!(provider.relay.api_key, "sk-direct-a");
    assert_eq!(route::relay_models(&provider.relay), vec!["model-a", "model-b"]);

    // 读一次就写回了引用记录（id 从此固定），连带一份给旧版降级用的连接资料快照（#3358）。
    let text = gateway_text(&fixture);
    assert!(text.contains("\"linkedCodexRelay\": \"relay-a\""), "{text}");
    for field in ["sk-direct-a", "relay-a.direct.test", "model-b"] {
        assert!(text.contains(field), "gateway.json 的兼容快照里该有 {field}：{text}");
    }
    // 再写别的设置，快照照旧留着。
    set_provider_enabled(&fixture.gateway, "kimi", false).unwrap();
    assert!(gateway_text(&fixture).contains("sk-direct-a"));
}

/// #3358：2.9.0 把引用记录剥成只剩 id 和名字，不认识 `linkedCodexRelay` 的 2.8.0 降级后地址、Key 全空。
/// 现在落盘带一份旧版格式的连接资料快照；这一版读回时不用它，仍以 settings.json 为准。
#[test]
fn linked_entries_keep_a_snapshot_for_older_versions_but_read_settings() {
    let fixture = fixture();
    save_profiles(&fixture, vec![direct("relay-a", "Relay A", "sk-a", &["model-a", "model-b"])]);
    let id = linked_id(&fixture.gateway, "relay-a");

    // 落盘的引用记录里有地址、Key、模型列表。
    let text = gateway_text(&fixture);
    let value: serde_json::Value = serde_json::from_str(&text).unwrap();
    let record = value["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|provider| provider["linkedCodexRelay"] == "relay-a")
        .unwrap();
    let relay = record["relay"].to_string();
    for field in ["https://relay-a.direct.test/v1", "sk-a", "model-b"] {
        assert!(relay.contains(field), "快照里该有 {field}：{relay}");
    }

    // 模拟 2.8.0：不认识 `linkedCodexRelay`（当作普通供应商）、也没有直连供应商可查，照样拿到地址和 Key。
    let old = tempfile::tempdir().unwrap();
    let mut legacy = value.clone();
    for provider in legacy["providers"].as_array_mut().unwrap() {
        provider.as_object_mut().unwrap().remove("linkedCodexRelay");
    }
    std::fs::write(old.path().join("gateway.json"), legacy.to_string()).unwrap();
    let legacy = GatewayStore::at(old.path().join("gateway.json")).load().unwrap();
    let provider = legacy.provider(&id).unwrap();
    assert_eq!(provider.relay.base_url, "https://relay-a.direct.test/v1");
    assert_eq!(provider.relay.api_key, "sk-a");
    assert_eq!(route::relay_models(&provider.relay), vec!["model-a", "model-b"]);

    // 在 Codex 里换了 Key：读回的是新 Key，快照也顺手刷新成新 Key。
    edit_profile(&fixture, "relay-a", |relay| {
        // 同编辑页：清掉 config / auth 快照，保存时按字段重新生成。
        relay.config_contents.clear();
        relay.auth_contents.clear();
        relay.api_key = "sk-b".into();
        relay.api_keys.clear();
        relay.active_api_key_id.clear();
    });
    let gateway = fixture.gateway.load().unwrap();
    assert_eq!(gateway.provider(&id).unwrap().relay.api_key, "sk-b");
    let text = gateway_text(&fixture);
    assert!(text.contains("sk-b") && !text.contains("sk-a"), "{text}");

    // 快照被改成别的值（例如旧版降级时改过）：读回仍以 settings.json 为准，并刷新回现值。
    std::fs::write(&fixture.gateway.path, text.replace("sk-b", "sk-stale")).unwrap();
    let gateway = fixture.gateway.load().unwrap();
    assert_eq!(gateway.provider(&id).unwrap().relay.api_key, "sk-b");
    let text = gateway_text(&fixture);
    assert!(text.contains("sk-b") && !text.contains("sk-stale"), "{text}");

    // 现值没变时只读不写。
    let before = std::fs::metadata(&fixture.gateway.path).unwrap().modified().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    fixture.gateway.load().unwrap();
    assert_eq!(std::fs::metadata(&fixture.gateway.path).unwrap().modified().unwrap(), before);
    assert_eq!(gateway_text(&fixture), text);
}

#[test]
fn edits_to_the_direct_profile_reach_routing_and_model_lists_immediately() {
    let fixture = fixture();
    // 真正选路会查询进程内的 Key 池，使用独立的共享供应商 id。
    save_profiles(
        &fixture,
        vec![direct("relay-a", "Linked routing", "sk-old", &["model-a"])],
    );
    enable_claude(&fixture.gateway);
    let id = linked_id(&fixture.gateway, "relay-a");

    let gateway = fixture.gateway.load().unwrap();
    let plan = route::resolve_plan(&gateway, &ToolId::Claude, &format!("{id}/model-a"), None).unwrap();
    assert_eq!(plan.candidates[0].relay.base_url, "https://relay-a.direct.test/v1");
    assert_eq!(plan.candidates[0].relay.api_key, "sk-old");

    // 在 Codex「连接与供应商」里换了地址、Key 和模型。
    edit_profile(&fixture, "relay-a", |relay| {
        // 编辑页改字段时连带重写 config / auth 快照；这里清掉快照，保存时按字段重新生成。
        relay.config_contents.clear();
        relay.auth_contents.clear();
        relay.base_url = "https://moved.direct.test/v1".into();
        relay.upstream_base_url = relay.base_url.clone();
        relay.api_key = "sk-new".into();
        relay.api_keys.clear();
        relay.active_api_key_id.clear();
        relay.model = "model-z".into();
        relay.model_list = "model-z".into();
        relay.model_windows = r#"{"model-z":"256K"}"#.into();
        relay.local_compaction_prompt_at_end = true;
        relay.anthropic_max_tokens = 224_000;
    });
    let gateway = fixture.gateway.load().unwrap();
    assert_eq!(linked_id(&fixture.gateway, "relay-a"), id, "改了直连供应商，id 不变");
    let plan = route::resolve_plan(&gateway, &ToolId::Claude, &format!("{id}/model-z"), None).unwrap();
    assert_eq!(plan.candidates[0].relay.base_url, "https://moved.direct.test/v1");
    assert_eq!(plan.candidates[0].relay.api_key, "sk-new");
    assert_eq!(plan.candidates[0].window, Some(256_000), "窗口也跟着直连供应商");
    assert!(plan.candidates[0].relay.local_compaction_prompt_at_end_enabled());
    assert_eq!(plan.candidates[0].max_output_tokens, Some(224_000));
    let binding = gateway.binding(&ToolId::Claude).unwrap();
    let exposed = route::binding_exposed_models(&gateway, binding);
    assert!(exposed.iter().any(|model| model.ends_with("model-z")), "{exposed:?}");
    assert!(!exposed.iter().any(|model| model.ends_with("model-a")), "{exposed:?}");
    let pool = route::pool_models(&gateway, binding);
    assert!(pool.iter().any(|model| model.ends_with("model-z")), "{pool:?}");
    // gateway.json 里的兼容快照跟着刷新成现值（#3358）。
    let text = gateway_text(&fixture);
    assert!(text.contains("sk-new") && !text.contains("sk-old"), "{text}");
}

fn edit_keys(fixture: &Fixture, relay_id: &str, keys: &[(&str, &str)]) {
    edit_profile(fixture, relay_id, |relay| {
        relay.api_keys = keys
            .iter()
            .map(|&(id, value)| RelayApiKey {
                id: id.into(),
                name: id.into(),
                api_key: value.into(),
            })
            .collect();
        relay.active_api_key_id = keys[0].0.into();
        relay.api_key = keys[0].1.into();
        relay.config_contents.clear();
        relay.auth_contents.clear();
    });
}

#[test]
fn converting_an_auth_only_copy_matches_the_original_key_before_hydration() {
    let fixture = fixture();
    let store = &fixture.gateway;
    let source = "old-direct";
    let id = "legacy-copy";
    let mut relay = direct(id, "Legacy copy", "", &["m1"]);
    relay.auth_contents = serde_json::json!({"OPENAI_API_KEY": "alpha"}).to_string();
    let mut copy = GatewayProvider::new(relay, "codex:old-direct");
    let policy = CredentialSettings {
        models: vec!["m1".into()],
        ..Default::default()
    };
    copy.credentials
        .settings
        .insert("primary".into(), policy.clone());
    copy.credentials.order = vec!["primary".into()];
    let mut gateway = store.load().unwrap();
    gateway.providers.push(copy);
    store.save(&gateway).unwrap();

    save_profiles(
        &fixture,
        vec![direct(source, "Direct", "alpha", &["m1", "m2"])],
    );
    edit_keys(
        &fixture,
        source,
        &[("added", "beta"), ("retained", "alpha")],
    );
    let gateway = store.load().unwrap();
    let linked = gateway.provider(id).unwrap();
    assert_eq!(linked.linked_codex_relay.as_deref(), Some(source));
    assert_eq!(linked.credentials.settings_for("retained"), Some(&policy));
    assert_eq!(linked.credentials.order, ["retained"]);
    assert!(linked.credentials.settings_for("added").is_none());
}

#[test]
fn linked_key_policies_and_temporary_disable_follow_direct_edits_on_load_and_update() {
    let fixture = fixture();
    let store = &fixture.gateway;
    let source = "direct-key-migration";
    save_profiles(
        &fixture,
        vec![direct(
            source,
            "Linked key migration",
            "alpha",
            &["m1", "m2"],
        )],
    );
    let id = linked_id(store, source);
    let policy = CredentialSettings {
        weight: Some(3),
        models: vec!["m1".into()],
        used_percent_limit: Some(85),
        ..Default::default()
    };
    credentials::set_credential_settings(store, &id, "primary", policy.clone()).unwrap();
    credentials::set_order(store, &id, &["primary".into()]).unwrap();
    store
        .set_key_temporarily_disabled(&id, "default", true)
        .unwrap();

    // 直连编辑器重排并重命名了旧 Key，当前选中的是新增的 Key。
    edit_keys(&fixture, source, &[("second", "beta"), ("first", "alpha")]);
    let gateway = store.load().unwrap();
    let pair = gateway.provider(&id).unwrap();
    assert_eq!(pair.credentials.settings_for("first"), Some(&policy));
    assert_eq!(pair.credentials.order, ["first"]);
    let options = key_pool::order_credentials(
        &pair.relay,
        "m1",
        &pair.credentials,
        gateway.key_policy.mode,
        None,
        std::time::Instant::now(),
        false,
    );
    assert_eq!(options.available.len(), 1);
    assert_eq!(options.available[0].key.key_id, "second");
    assert!(key_pool::is_key_manually_disabled(&id, "first"));
    assert!(!key_pool::is_key_manually_disabled(&id, "primary"));

    // 直连编辑后第一个读者也可能是 update。回调执行时就该看到匹配的策略。
    edit_keys(&fixture, source, &[("first", "alpha")]);
    store
        .update(|gateway| {
            let single = gateway.provider(&id).unwrap();
            assert_eq!(single.credentials.settings_for("primary"), Some(&policy));
            assert_eq!(single.credentials.order, ["primary"]);
            Ok(())
        })
        .unwrap();
    assert!(key_pool::is_key_manually_disabled(&id, "primary"));
    assert!(!key_pool::is_key_manually_disabled(&id, "first"));
    let disk: serde_json::Value = serde_json::from_str(&gateway_text(&fixture)).unwrap();
    let linked = disk["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|record| record["linkedCodexRelay"] == source)
        .unwrap();
    assert_eq!(
        linked["credentials"]["settings"],
        serde_json::json!({"primary": policy})
    );
    assert_eq!(
        linked["credentials"]["order"],
        serde_json::json!(["primary"])
    );

    // 相同 ID 下换了 Key，新值从默认策略开始。
    edit_keys(&fixture, source, &[("first", "gamma")]);
    let gateway = store.load().unwrap();
    let replaced = gateway.provider(&id).unwrap();
    assert!(replaced.credentials.is_empty());
    assert!(!key_pool::is_key_manually_disabled(&id, "primary"));
    key_pool::reset(&id);
}

#[test]
fn linked_key_toggle_before_snapshot_refresh_is_not_replayed_by_later_loads() {
    let fixture = fixture();
    let store = &fixture.gateway;
    let source = "direct-toggle";
    save_profiles(
        &fixture,
        vec![direct(source, "Linked toggle", "alpha", &["m1"])],
    );
    let id = linked_id(store, source);
    store
        .set_key_temporarily_disabled(&id, "default", true)
        .unwrap();
    edit_keys(&fixture, source, &[("first", "alpha"), ("second", "beta")]);
    store
        .set_key_temporarily_disabled(&id, "second", true)
        .unwrap();
    assert!(key_pool::is_key_manually_disabled(&id, "first"));
    assert!(key_pool::is_key_manually_disabled(&id, "second"));
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                store.load().unwrap();
                assert!(key_pool::is_key_manually_disabled(&id, "first"));
                assert!(key_pool::is_key_manually_disabled(&id, "second"));
            });
        }
    });
    key_pool::reset(&id);
}

#[test]
fn linked_keys_are_observed_even_without_a_gateway_file_and_retired_on_source_reuse() {
    let fixture = empty_fixture();
    let store = &fixture.gateway;
    let name = "Linked without snapshot";
    save_profiles(&fixture, vec![direct("original", name, "alpha", &["m1"])]);
    let id = linked_id(store, "original");
    let current = || {
        let gateway = store.load().unwrap();
        key_pool::expand_keys(&gateway.provider(&id).unwrap().relay)
            .remove(0)
            .key
    };
    let old = current();
    store
        .set_key_temporarily_disabled(&id, "default", true)
        .unwrap();
    edit_keys(
        &fixture,
        "original",
        &[("first", "alpha"), ("second", "beta")],
    );
    assert_eq!(current().key_id, "first");
    assert!(key_pool::is_key_manually_disabled(&id, "first"));

    // 上次状态可能只有进程内的观察记录。相同短名、相同 Key，但来自新建的另一家供应商。
    save_profiles(
        &fixture,
        vec![direct("replacement", name, "alpha", &["m1"])],
    );
    assert_eq!(linked_id(store, "replacement"), id);
    let replacement = current();
    assert_ne!(old.fingerprint, replacement.fingerprint);
    assert!(!key_pool::is_key_manually_disabled(&id, "primary"));
    assert!(key_pool::try_acquire(&old, Default::default(), std::time::Instant::now()).is_none());
    assert!(!store.path.exists());
}

#[test]
fn clearing_the_direct_key_retires_old_requests_while_the_reference_remains() {
    let fixture = fixture();
    let store = &fixture.gateway;
    let source = "direct-clear";
    let save_key = |value| save_profiles(&fixture, vec![direct(source, "Linked clear", value, &["m1"])]);
    save_key("alpha");
    let id = linked_id(store, source);
    let policy = CredentialSettings {
        models: vec!["m1".into()],
        ..Default::default()
    };
    credentials::set_credential_settings(store, &id, "primary", policy).unwrap();
    credentials::set_order(store, &id, &["primary".into()]).unwrap();
    let current = || {
        let gateway = store.load().unwrap();
        key_pool::expand_keys(&gateway.provider(&id).unwrap().relay)
            .remove(0)
            .key
    };
    let old = current();
    let acquire = |key: &key_pool::KeyRef| {
        key_pool::try_acquire(key, Default::default(), std::time::Instant::now())
    };
    assert!(acquire(&old).is_some());

    save_key("");
    let (gateway, ()) = store.update(|_| Ok(())).unwrap();
    let empty = gateway.provider(&id).unwrap();
    assert!(empty.relay.base_url.is_empty());
    assert!(empty.credentials.is_empty());
    assert!(acquire(&old).is_none());
    assert!(
        store
            .set_key_temporarily_disabled(&id, "primary", true)
            .is_err()
    );
    assert!(
        store
            .load()
            .unwrap()
            .provider(&id)
            .unwrap()
            .credentials
            .is_empty()
    );

    // 重新填回相同的值也属于一次新添加。
    save_key("alpha");
    let restored = current();
    assert!(acquire(&old).is_none());
    assert!(acquire(&restored).is_some());
    assert!(
        store
            .load()
            .unwrap()
            .provider(&id)
            .unwrap()
            .credentials
            .is_empty()
    );
}

#[test]
fn deleting_the_direct_profile_removes_the_entry_and_its_references() {
    let fixture = fixture();
    save_profiles(
        &fixture,
        vec![
            direct("relay-a", "Relay A", "sk-a", &["model-a"]),
            direct("relay-b", "Relay B", "sk-b", &["model-b"]),
        ],
    );
    let id = linked_id(&fixture.gateway, "relay-a");
    save_group(
        &fixture.gateway,
        &GroupInput {
            name: "Fast".into(),
            members: vec![
                GroupMember { model: format!("{id}/model-a"), weight: 1 },
                GroupMember { model: "kimi/kimi-k3".into(), weight: 1 },
            ],
            ..GroupInput::default()
        },
    )
    .unwrap();
    fixture
        .gateway
        .update(|gateway| {
            let binding = gateway.bindings.entry("claude".into()).or_default();
            binding.model = format!("{id}/model-a");
            binding.extra_models = vec![format!("{id}/model-a"), "kimi/kimi-k3".into()];
            binding.default_model_selection = Some(DefaultModelSelection {
                provider_id: id.clone(),
                upstream_model: "model-a".into(),
                provider_source: "codex:relay-a".into(),
                provider_removed: false,
            });
            binding.pool_exclude = vec![id.clone()];
            Ok(())
        })
        .unwrap();

    // 在 Codex 里删掉 relay-a。
    let mut settings = fixture.settings.load().unwrap();
    settings.relay_profiles.retain(|relay| relay.id != "relay-a");
    fixture.settings.save(&settings).unwrap();

    let gateway = fixture.gateway.load().unwrap();
    assert!(gateway.provider(&id).is_none());
    assert!(gateway.providers.iter().any(|provider| provider.linked_codex_relay.as_deref() == Some("relay-b")));
    let group = gateway.groups.iter().find(|group| group.name == "Fast").unwrap();
    assert_eq!(group.members.iter().map(|member| member.model.as_str()).collect::<Vec<_>>(), vec!["kimi/kimi-k3"]);
    let binding = gateway.binding(&ToolId::Claude).unwrap();
    assert!(binding.model.is_empty());
    assert_eq!(binding.extra_models, vec!["kimi/kimi-k3".to_string()]);
    assert!(binding.default_model_selection.is_none());
    assert!(binding.pool_exclude.is_empty());
    // 清理写回了文件。
    assert!(!gateway_text(&fixture).contains("relay-a"), "{}", gateway_text(&fixture));
}

#[test]
fn existing_copies_turn_into_references_in_place() {
    let fixture = fixture();
    // 旧版「加入共享供应商」复制的：直连供应商还没写进 settings.json 时它就是个普通复制品。
    let copy = direct("relay-a", "Relay A", "sk-stale-copy", &["model-a"]);
    let (_, id) = add_provider(&fixture.gateway, copy, "codex:relay-a", None).unwrap();
    set_provider_extras(
        &fixture.gateway,
        &id,
        Some(ProviderPrice { currency: "USD".into(), input: 1.0, cached_input: 0.1, output: 2.0, ..Default::default() }),
        None,
        "",
    )
    .unwrap();
    save_group(
        &fixture.gateway,
        &GroupInput {
            name: "Fast".into(),
            members: vec![GroupMember { model: format!("{id}/model-a"), weight: 1 }],
            ..GroupInput::default()
        },
    )
    .unwrap();
    assert!(fixture.gateway.load().unwrap().provider(&id).unwrap().linked_codex_relay.is_none());

    save_profiles(&fixture, vec![direct("relay-a", "Relay A", "sk-live", &["model-a"])]);
    let gateway = fixture.gateway.load().unwrap();
    let provider = gateway.provider(&id).unwrap();
    assert_eq!(provider.linked_codex_relay.as_deref(), Some("relay-a"), "原地转成引用，id 不变");
    assert_eq!(provider.relay.api_key, "sk-live");
    assert_eq!(provider.price.as_ref().unwrap().input, 1.0, "价格这些共享供应商自己的设置留着");
    assert_eq!(
        gateway.providers.iter().filter(|provider| provider.source == "codex:relay-a").count(),
        1,
        "不多出一条"
    );
    assert_eq!(gateway.groups[0].members[0].model, format!("{id}/model-a"));
    let text = gateway_text(&fixture);
    assert!(!text.contains("sk-stale-copy"), "复制品的连接资料从 gateway.json 里去掉：{text}");
}

#[test]
fn profiles_that_cannot_be_shared_are_not_linked() {
    let fixture = fixture();
    let aggregate = RelayProfile {
        id: "agg".into(),
        name: "聚合".into(),
        relay_mode: RelayMode::Aggregate,
        ..RelayProfile::default()
    };
    let official = RelayProfile {
        id: "official".into(),
        name: "ChatGPT".into(),
        relay_mode: RelayMode::Official,
        protocol: RelayProtocol::Responses,
        ..RelayProfile::default()
    };
    let gateway_managed = RelayProfile {
        id: codex_plus_core::gateway::apply::CODEX_GATEWAY_RELAY_ID.into(),
        ..direct("managed", "本地服务", "cpx-gw-codex-x", &["group/fast"])
    };
    let mut self_loop = direct("loop", "环回", "sk-loop", &["m"]);
    self_loop.base_url = "http://127.0.0.1:57400/gw/codex/v1".into();
    let mut official_mix = direct("mix", "官方混合", "sk-mix", &["gpt-6"]);
    official_mix.relay_mode = RelayMode::Official;
    official_mix.official_mix_api_key = true;
    official_mix.protocol = RelayProtocol::Responses;
    save_profiles(
        &fixture,
        vec![aggregate.clone(), official.clone(), gateway_managed.clone(), self_loop.clone(), official_mix.clone()],
    );
    for relay in [&aggregate, &official, &gateway_managed, &self_loop] {
        assert!(!codex_link::linkable(relay), "{} 不该能共享", relay.id);
    }
    assert!(codex_link::rejection(&official).unwrap().contains("API Key"));

    let gateway = fixture.gateway.load().unwrap();
    let linked: Vec<&str> = gateway
        .providers
        .iter()
        .filter_map(|provider| provider.linked_codex_relay.as_deref())
        .collect();
    assert_eq!(linked, vec!["mix"], "只有带 API Key 的官方混合供应商能共享（旧规则）");
}

#[test]
fn linked_connection_fields_are_read_only_in_the_pool() {
    let fixture = fixture();
    save_profiles(&fixture, vec![direct("relay-a", "Relay A", "sk-a", &["model-a"])]);
    let id = linked_id(&fixture.gateway, "relay-a");
    let store = &fixture.gateway;
    let rejected: Vec<(&str, anyhow::Result<()>)> = vec![
        ("编辑", update_provider(store, &id, &pool_input("X", "https://x.test/v1", "x")).map(drop)),
        ("加 Key", add_provider_key(store, &id, "sk-extra").map(drop)),
        ("改窗口", set_provider_windows(store, &id, BTreeMap::new(), Some(1_000)).map(drop)),
        ("改模型资料", set_provider_metadata(store, &id, "{}").map(drop)),
        ("改模型列表", set_provider_models(store, &id, &["y".to_string()], None).map(drop)),
        ("同步模型", apply_upstream_sync(store, &id, &[], &["y".to_string()]).map(drop)),
    ];
    for (what, result) in rejected {
        let error = format!("{:#}", result.expect_err(what));
        assert!(error.contains("连接与供应商"), "{what}：{error}");
    }
    let error = format!("{:#}", delete_provider(store, &id).unwrap_err());
    assert!(error.contains("不能在这里删除"), "{error}");

    // 共享供应商自己的设置照常能改，写进引用记录。
    set_provider_extras(
        store,
        &id,
        Some(ProviderPrice { currency: "USD".into(), input: 3.0, cached_input: 0.0, output: 9.0, ..Default::default() }),
        None,
        "http://127.0.0.1:7890",
    )
    .unwrap();
    set_provider_limits(store, &id, Some(5), None).unwrap();
    set_pool_member(store, &[ToolId::Claude], &id, false).unwrap();
    set_provider_enabled(store, &id, false).unwrap();
    let gateway = store.load().unwrap();
    let provider = gateway.provider(&id).unwrap();
    assert_eq!(provider.price.as_ref().unwrap().output, 9.0);
    assert_eq!(provider.proxy, "http://127.0.0.1:7890");
    assert_eq!(provider.key_rpm, Some(5));
    assert!(!provider.enabled);
    assert_eq!(provider.relay.api_key, "sk-a", "连接资料没被改动");
    assert!(gateway.binding(&ToolId::Claude).unwrap().pool_exclude.contains(&id));
}

#[test]
fn new_links_respect_agents_that_do_not_auto_join() {
    let fixture = fixture();
    fixture
        .gateway
        .update(|gateway| {
            gateway.bindings.insert(
                "claude".into(),
                AgentBinding { auto_join_providers: false, ..AgentBinding::default() },
            );
            Ok(())
        })
        .unwrap();
    save_profiles(&fixture, vec![direct("relay-a", "Relay A", "sk-a", &["model-a"])]);
    let id = linked_id(&fixture.gateway, "relay-a");
    let gateway = fixture.gateway.load().unwrap();
    assert_eq!(gateway.binding(&ToolId::Claude).unwrap().pool_exclude, vec![id]);
    // 再读多少次也只记一次。
    let again = fixture.gateway.load().unwrap();
    assert_eq!(again.binding(&ToolId::Claude).unwrap().pool_exclude.len(), 1);
}

#[test]
fn owners_come_from_links_the_claude_page_and_sources() {
    let provider = |source: &str, owner: &str| {
        let mut provider = GatewayProvider::new(RelayProfile::default(), source);
        provider.owner = owner.into();
        provider
    };
    assert_eq!(owner_of(&GatewayProvider::linked("a", "relay-a")), Some("codex"));
    assert_eq!(owner_of(&provider("codex:relay-x", "")), Some("codex"), "旧版复制品也算 Codex 的");
    for source in ["claude:p", "ccswitch:p", "claudemom:p", "magpie:@gateway"] {
        assert_eq!(owner_of(&provider(source, "")), Some("claude"), "{source}");
    }
    assert_eq!(owner_of(&provider("preset:deepseek", "claude")), Some("claude"));
    assert_eq!(owner_of(&provider("preset:deepseek", "")), None, "本地服务页加的两边都列");
    assert_eq!(owner_of(&provider("login:chatgpt", "")), None);

    // Claude 页加的记下归属；别的页面传什么都不记。
    let fixture = fixture();
    let (_, claude) = create_provider_owned(
        &fixture.gateway,
        &pool_input("Anthropic", "https://api.anthropic.test", "claude-x"),
        "custom",
        Some("claude"),
        None,
    )
    .unwrap();
    let (_, other) = create_provider_owned(
        &fixture.gateway,
        &pool_input("Other", "https://other.test/v1", "o"),
        "custom",
        Some("codex"),
        None,
    )
    .unwrap();
    let gateway = fixture.gateway.load().unwrap();
    assert_eq!(gateway.provider(&claude).unwrap().owner, "claude");
    assert_eq!(owner_of(gateway.provider(&other).unwrap()), None);
    assert!(gateway_text(&fixture).contains("\"owner\": \"claude\""));
}

#[test]
fn unreadable_settings_leave_links_alone() {
    let fixture = fixture();
    save_profiles(&fixture, vec![direct("relay-a", "Relay A", "sk-a", &["model-a"])]);
    let id = linked_id(&fixture.gateway, "relay-a");
    // settings.json 写坏了（不是删掉）：这次不同步，引用和模型组都不动。
    std::fs::write(fixture.gateway.path.with_file_name("settings.json"), "{ broken").unwrap();
    let gateway = fixture.gateway.load().unwrap();
    assert_eq!(gateway.provider(&id).unwrap().linked_codex_relay.as_deref(), Some("relay-a"));
    assert!(gateway_text(&fixture).contains("linkedCodexRelay"));
}

#[test]
fn temporarily_unshareable_profiles_keep_their_link_and_references() {
    let fixture = fixture();
    save_profiles(&fixture, vec![direct("relay-a", "Relay A", "sk-a", &["model-a"])]);
    let id = linked_id(&fixture.gateway, "relay-a");
    save_group(
        &fixture.gateway,
        &GroupInput {
            name: "Fast".into(),
            members: vec![GroupMember { model: format!("{id}/model-a"), weight: 1 }],
            ..GroupInput::default()
        },
    )
    .unwrap();
    fixture
        .gateway
        .update(|gateway| {
            gateway.bindings.entry("claude".into()).or_default().model = format!("{id}/model-a");
            Ok(())
        })
        .unwrap();

    // 在 Codex 里改成聚合：暂时不能共享，但引用、模型组、默认模型都留着，只是没有模型。
    edit_profile(&fixture, "relay-a", |relay| relay.relay_mode = RelayMode::Aggregate);
    let gateway = fixture.gateway.load().unwrap();
    let provider = gateway.provider(&id).expect("引用留着");
    assert_eq!(provider.linked_codex_relay.as_deref(), Some("relay-a"));
    assert!(provider.relay.base_url.is_empty() && provider.relay.model_list.is_empty(), "不填连接资料");
    assert_eq!(gateway.groups[0].members[0].model, format!("{id}/model-a"));
    assert_eq!(gateway.binding(&ToolId::Claude).unwrap().model, format!("{id}/model-a"));

    // 改回直连就恢复，id 不变。
    edit_profile(&fixture, "relay-a", |relay| relay.relay_mode = RelayMode::PureApi);
    let gateway = fixture.gateway.load().unwrap();
    assert_eq!(gateway.provider(&id).unwrap().relay.api_key, "sk-a");
    assert_eq!(linked_id(&fixture.gateway, "relay-a"), id);

    // 已填上连接资料的不能删；空引用可以删。
    assert!(delete_provider(&fixture.gateway, &id).is_err());
    edit_profile(&fixture, "relay-a", |relay| relay.relay_mode = RelayMode::Aggregate);
    delete_provider(&fixture.gateway, &id).unwrap();
    assert!(fixture.gateway.load().unwrap().provider(&id).is_none());
}

#[test]
fn missing_settings_file_leaves_links_alone() {
    let fixture = fixture();
    save_profiles(&fixture, vec![direct("relay-a", "Relay A", "sk-a", &["model-a"])]);
    let id = linked_id(&fixture.gateway, "relay-a");
    std::fs::remove_file(fixture.gateway.path.with_file_name("settings.json")).unwrap();
    let gateway = fixture.gateway.load().unwrap();
    assert_eq!(gateway.provider(&id).unwrap().linked_codex_relay.as_deref(), Some("relay-a"));
}

/// #3343：官方登录供应商带 `officialAccountRef`（指向本地服务里的账号）时，判断能不能共享要查凭据，
/// 查凭据又读默认位置的 gateway.json。以前这层嵌套读取又去同步引用，无限递归，2.9.0 一启动就栈溢出。
#[test]
fn official_account_ref_does_not_recurse_while_syncing_links() {
    let _state = crate::common::IsolatedTestState::new();
    let gateway = GatewayStore::default();
    let _ = std::fs::remove_file(&gateway.path);
    create_provider(&gateway, &pool_input("Kimi", "https://api.kimi.test/v1", "kimi-k3"), "preset:kimi", None)
        .unwrap();
    let settings = SettingsStore::new(codex_plus_core::paths::default_settings_path());
    let mut state = settings.load().unwrap();
    state.relay_profiles = vec![
        RelayProfile {
            id: "relay-official".into(),
            name: "OpenAI Official".into(),
            relay_mode: RelayMode::Official,
            protocol: RelayProtocol::Responses,
            // 用户机器上写进去的是 auth.json 的 `auth_mode` 值，不是本地服务里的账号 id。
            official_account_ref: "chatgpt".into(),
            ..RelayProfile::default()
        },
        direct("relay-a", "Relay A", "sk-a", &["model-a"]),
    ];
    settings.save(&state).unwrap();

    let loaded = gateway.load().unwrap();
    let linked: Vec<&str> = loaded
        .providers
        .iter()
        .filter_map(|provider| provider.linked_codex_relay.as_deref())
        .collect();
    assert_eq!(linked, vec!["relay-a"], "官方登录供应商照旧不共享，其余照常引用");
    std::fs::remove_file(&gateway.path).unwrap();
}
