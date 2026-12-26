use codex_plus_core::relay_switch::switch_relay_profile_in_home;
use codex_plus_core::settings::{
    AggregateRelayMember, AggregateRelayProfile, AggregateRelayStrategy, BackendSettings,
    RelayMode, RelayProfile, RelaySessionProvider, SettingsStore,
};

#[test]
fn switch_rolls_back_active_settings_when_live_write_fails() {
    let temp = tempfile::tempdir().unwrap();
    let store = SettingsStore::new(temp.path().join("settings.json"));
    let original = BackendSettings {
        active_relay_id: "a".to_string(),
        relay_profiles: vec![pure_profile("a", "https://a.example/v1", "sk-a")],
        ..BackendSettings::default()
    };
    store.save(&original).unwrap();
    std::fs::create_dir(temp.path().join("codex")).unwrap();
    std::fs::write(
        temp.path().join("codex").join("auth.json"),
        r#"{"OPENAI_API_KEY":"sk-a"}"#,
    )
    .unwrap();
    std::fs::write(
        temp.path().join("codex").join("config.toml"),
        r#"model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://a.example/v1"
"#,
    )
    .unwrap();
    let next = BackendSettings {
        active_relay_id: "b".to_string(),
        relay_profiles: vec![
            pure_profile("a", "https://a.example/v1", "sk-a"),
            RelayProfile {
                id: "b".to_string(),
                name: "B".to_string(),
                relay_mode: RelayMode::PureApi,
                config_contents: "model_provider = \"custom\"\n".to_string(),
                auth_contents: "{bad json".to_string(),
                ..RelayProfile::default()
            },
        ],
        ..BackendSettings::default()
    };

    let error = switch_current_relay_profile(&store, &temp.path().join("codex"), next, "a")
        .expect_err("invalid auth should fail switch");

    assert!(error.to_string().contains("auth.json"));
    assert_eq!(store.load().unwrap().active_relay_id, "a");
    assert!(
        std::fs::read_to_string(temp.path().join("codex").join("config.toml"))
            .unwrap()
            .contains("https://a.example/v1")
    );
    assert_eq!(
        std::fs::read_to_string(temp.path().join("codex").join("auth.json")).unwrap(),
        r#"{"OPENAI_API_KEY":"sk-a"}"#
    );
}

#[test]
fn switch_rolls_back_live_files_when_post_write_status_check_fails() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("codex");
    std::fs::create_dir(&home).unwrap();
    let original_auth = r#"{"OPENAI_API_KEY":"sk-a"}"#;
    let original_config = r#"model_provider = "custom"

[hooks.state."plugin-a@personal:hooks/hooks.json:pre_tool_use:0:0"]
trusted_hash = "live-a-hash"

[hooks.state."plugin-b@openai-bundled:hooks/hooks.json:user_prompt_submit:1:0"]
trusted_hash = "live-b-hash"

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://a.example/v1"
"#;
    std::fs::write(home.join("auth.json"), original_auth).unwrap();
    std::fs::write(home.join("config.toml"), original_config).unwrap();
    let store = SettingsStore::new(temp.path().join("settings.json"));
    let original = BackendSettings {
        active_relay_id: "a".to_string(),
        relay_profiles: vec![pure_profile("a", "https://a.example/v1", "sk-a")],
        ..BackendSettings::default()
    };
    store.save(&original).unwrap();
    let persisted_original = store.load().unwrap();
    let original_settings_bytes = std::fs::read(temp.path().join("settings.json")).unwrap();
    let next = BackendSettings {
        active_relay_id: "b".to_string(),
        relay_profiles: vec![
            pure_profile("a", "https://a.example/v1", "sk-a"),
            RelayProfile {
                id: "b".to_string(),
                name: "B".to_string(),
                relay_mode: RelayMode::PureApi,
                config_contents: r#"model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://b.example/v1"
"#
                .to_string(),
                auth_contents: "{}".to_string(),
                ..RelayProfile::default()
            },
        ],
        ..BackendSettings::default()
    };

    let error = switch_current_relay_profile(&store, &home, next, "a")
        .expect_err("missing api key should fail post-write status check");

    assert!(
        error
            .to_string()
            .contains("纯 API 配置写入后未检测到完整 custom provider")
    );
    assert_eq!(store.load().unwrap(), persisted_original);
    assert_eq!(
        std::fs::read(temp.path().join("settings.json")).unwrap(),
        original_settings_bytes
    );
    assert_eq!(
        std::fs::read_to_string(home.join("config.toml")).unwrap(),
        original_config
    );
    assert_eq!(
        std::fs::read_to_string(home.join("auth.json")).unwrap(),
        original_auth
    );
}

#[test]
fn failed_switch_restores_catalog_and_gate_until_successful_retry() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("codex");
    std::fs::create_dir(&home).unwrap();
    std::fs::write(home.join("config.toml"), "[features]\nmulti_agent_v2 = true\n").unwrap();
    let store = SettingsStore::new(temp.path().join("settings.json"));
    let mut profile = pure_profile("a", "https://a.example/v1", "fixture-a");
    profile.model_list = "original-one\noriginal-two".into();
    profile.context_window = "200000".into();
    profile.multi_agent = "v1".into();
    let initial = BackendSettings {
        active_relay_id: "a".into(),
        relay_profiles: vec![profile],
        ..BackendSettings::default()
    };
    switch_current_relay_profile(&store, &home, initial, "").unwrap();
    let catalog = home.join("model-catalogs/a.json");
    let gate = home.join("model-catalogs/multi-agent-gate.json");
    let paths = [home.join("config.toml"), home.join("auth.json"), catalog.clone(), gate.clone()];
    let snapshot = || paths.each_ref().map(|path| std::fs::read(path).unwrap());
    let original = snapshot();
    assert!(std::str::from_utf8(&original[2]).unwrap().contains("original-one"));

    let mut next = store.load().unwrap();
    let mut draft = pure_profile("a", "https://a.example/v1", "");
    draft.auth_contents = "{}".into();
    draft.model_list = "edited-one\nedited-two".into();
    draft.context_window = "300000".into();
    draft.multi_agent = "v2".into();
    next.relay_profiles[0] = draft;
    let error = switch_current_relay_profile(&store, &home, next.clone(), "a").unwrap_err();
    assert!(error.to_string().contains("纯 API 配置写入后未检测到完整"));
    assert!(snapshot() == original);
    assert_eq!(std::fs::read_dir(home.join("model-catalogs")).unwrap().count(), 2);

    next.relay_profiles[0].auth_contents = r#"{"OPENAI_API_KEY":"fixture-b"}"#.into();
    switch_current_relay_profile(&store, &home, next, "a").unwrap();
    let config = std::fs::read_to_string(home.join("config.toml")).unwrap();
    let config = config.parse::<toml_edit::DocumentMut>().unwrap();
    assert_eq!(config["features"]["multi_agent_v2"].as_bool(), Some(true));
    assert!(!gate.exists());
    let active = std::path::Path::new(config["model_catalog_json"].as_str().unwrap());
    assert_ne!(active, catalog);
    assert_eq!(std::fs::read(&catalog).unwrap(), original[2]);
    assert!(std::fs::read_to_string(active).unwrap().contains("edited-one"));
}

#[test]
fn catalog_rollback_protects_external_config_and_catalog_edits() {
    use codex_plus_core::relay_config::apply_relay_profile_with_preservation;

    for edit_config in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        let config_path = home.join("config.toml");
        let mut profile = pure_profile("a", "https://a.example/v1", "fixture");
        profile.context_window = "200000".into();
        profile.model_list = "original-one\noriginal-two".into();
        apply_relay_profile_with_preservation(home, &profile, "", 57321, false).unwrap();
        let original = std::fs::read_to_string(&config_path).unwrap();
        profile.model_list = "edited-one\nedited-two".into();
        let applied = apply_relay_profile_with_preservation(home, &profile, "", 57321, false).unwrap();
        let config = std::fs::read_to_string(&config_path).unwrap();
        let doc = config.parse::<toml_edit::DocumentMut>().unwrap();
        let active = std::path::Path::new(doc["model_catalog_json"].as_str().unwrap());
        assert!(std::fs::read_to_string(active).unwrap().contains("edited-one"));
        if edit_config {
            let newer = format!("# 外部改动\n{config}");
            std::fs::write(&config_path, &newer).unwrap();
            assert!(applied.rollback_live().is_err());
            assert_eq!(std::fs::read_to_string(&config_path).unwrap(), newer);
            assert!(std::fs::read_to_string(active).unwrap().contains("edited-one"));
        } else {
            let newer = r#"{"models":[{"slug":"external"}]}"#;
            std::fs::write(active, newer).unwrap();
            assert!(applied.rollback_live().is_err());
            assert_eq!(std::fs::read_to_string(&config_path).unwrap(), original);
            assert_eq!(std::fs::read_to_string(active).unwrap(), newer);
        }
    }
}

fn wait_for_pending_switch<T>(
    root: &std::path::Path,
    worker: &std::thread::ScopedJoinHandle<'_, T>,
) -> bool {
    use std::time::{Duration, Instant};

    let settings_lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(root.join("settings.json.lock"))
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !worker.is_finished() && Instant::now() < deadline {
        match fs2::FileExt::try_lock_shared(&settings_lock) {
            Ok(()) => fs2::FileExt::unlock(&settings_lock).unwrap(),
            Err(error) if error.kind() == fs2::lock_contended_error().kind() => return true,
            Err(error) => panic!("settings lock: {error}"),
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    false
}

#[test]
fn switch_failure_preserves_writes_made_before_the_lock_and_prior_migration() {
    use codex_plus_core::codex_sqlite::{
        peek_pending_thread_model_migration_to, record_pending_thread_model_migration,
    };
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("codex");
    std::fs::create_dir(&home).unwrap();
    let mut old = pure_profile("a", "https://a.example/v1", "fixture");
    old.config_contents.insert_str(0, "model = 'model-a'\n");
    std::fs::write(home.join("config.toml"), &old.config_contents).unwrap();
    std::fs::write(home.join("auth.json"), &old.auth_contents).unwrap();
    let store = SettingsStore::new(temp.path().join("settings.json"));
    store
        .save(&BackendSettings {
            active_relay_id: "a".to_string(),
            relay_profiles: vec![old.clone()],
            ..BackendSettings::default()
        })
        .unwrap();
    record_pending_thread_model_migration(&home, "prior", "model-a").unwrap();
    let pending_path = home.join("codex-plus-pending-thread-model-migration.json");
    let prior = std::fs::read(&pending_path).unwrap();
    let mut invalid = pure_profile("b", "https://b.example/v1", "");
    invalid.config_contents.insert_str(0, "model = 'model-b'\n");
    invalid.auth_contents = "{}".to_string();
    let edited_config = format!("# concurrent\n{}", old.config_contents);
    let edited_auth = r#"{"OPENAI_API_KEY":"fixture","concurrent":true}"#;
    let next = BackendSettings {
        active_relay_id: "b".into(),
        relay_profiles: vec![old, invalid],
        ..BackendSettings::default()
    };

    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(home.join(".codex-plus-config.lock"))
        .unwrap();
    fs2::FileExt::lock_exclusive(&lock).unwrap();
    let observed = std::thread::scope(|scope| {
        let worker = scope.spawn(|| switch_current_relay_profile(&store, &home, next, "a"));
        let observed = wait_for_pending_switch(temp.path(), &worker);
        let pending = store.load().unwrap();
        let config_result = std::fs::write(home.join("config.toml"), &edited_config);
        let auth_result = std::fs::write(home.join("auth.json"), edited_auth);
        drop(lock);
        assert_eq!(pending.active_relay_id, "a");
        config_result.unwrap();
        auth_result.unwrap();
        let error = worker.join().unwrap().unwrap_err();
        assert!(
            error.to_string().contains("未检测到完整 custom provider"),
            "{error:#}"
        );
        observed
    });
    assert!(observed);
    assert_eq!(store.load().unwrap().active_relay_id, "a");
    assert_eq!(
        std::fs::read_to_string(home.join("config.toml")).unwrap(),
        edited_config
    );
    assert_eq!(
        std::fs::read_to_string(home.join("auth.json")).unwrap(),
        edited_auth
    );
    assert_eq!(std::fs::read(pending_path).unwrap(), prior);
    assert_eq!(
        peek_pending_thread_model_migration_to(&home).as_deref(),
        Some("model-a")
    );
}

#[test]
fn switch_backfills_edits_made_while_waiting_for_the_live_lock() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("codex");
    std::fs::create_dir(&home).unwrap();
    let old = pure_profile("a", "https://a.example/v1", "fixture-a");
    let target = pure_profile("b", "https://b.example/v1", "fixture-b");
    std::fs::write(home.join("config.toml"), &old.config_contents).unwrap();
    std::fs::write(home.join("auth.json"), &old.auth_contents).unwrap();
    let store = SettingsStore::new(temp.path().join("settings.json"));
    store
        .save(&BackendSettings {
            active_relay_id: "a".into(),
            relay_profiles: vec![old.clone(), target],
            relay_preserve_nonprovider_settings: false,
            ..BackendSettings::default()
        })
        .unwrap();
    let mut next = store.load().unwrap();
    next.active_relay_id = "b".into();
    let live_lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(home.join(".codex-plus-config.lock"))
        .unwrap();
    fs2::FileExt::lock_exclusive(&live_lock).unwrap();
    let result = std::thread::scope(|scope| {
        let worker = scope.spawn(|| switch_relay_profile_in_home(&store, &home, next, "a"));
        let waiting = wait_for_pending_switch(temp.path(), &worker);
        let pending = store.load().unwrap();
        let edited = format!("model = 'concurrent-a'\n{}", old.config_contents);
        std::fs::write(home.join("config.toml"), edited).unwrap();
        drop(live_lock);
        assert!(waiting);
        assert_eq!(pending.active_relay_id, "a");
        worker.join().unwrap().unwrap()
    });
    let mut back = store.load().unwrap();
    assert_eq!(back, result.settings);
    assert_eq!(back.active_relay_id, "b");
    back.active_relay_id = "a".into();
    switch_relay_profile_in_home(&store, &home, back, "b").unwrap();
    let config = std::fs::read_to_string(home.join("config.toml")).unwrap();
    assert_eq!(config.parse::<toml_edit::DocumentMut>().unwrap()["model"].as_str(), Some("concurrent-a"));
}

#[test]
fn switch_backfills_previous_profile_from_live_before_selecting_target() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("codex");
    std::fs::create_dir(&home).unwrap();
    std::fs::write(
        home.join("config.toml"),
        r#"model = "edited-live-model"
model_provider = "manual_a"
model_context_window = 1000000
model_auto_compact_token_limit = 900000

[hooks.state."plugin-a@personal:hooks/hooks.json:pre_tool_use:0:0"]
trusted_hash = "live-a-hash"

[hooks.state."plugin-b@openai-bundled:hooks/hooks.json:user_prompt_submit:1:0"]
trusted_hash = "live-b-hash"

[model_providers.manual_a]
name = "manual_a"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://edited-a.example/v1"
"#,
    )
    .unwrap();
    std::fs::write(
        home.join("auth.json"),
        r#"{"OPENAI_API_KEY":"sk-edited-a"}"#,
    )
    .unwrap();
    let store = SettingsStore::new(temp.path().join("settings.json"));
    let original = BackendSettings {
        active_relay_id: "a".to_string(),
        relay_profiles: vec![
            pure_profile("a", "https://edited-a.example/v1", "sk-a"),
            pure_profile("b", "https://b.example/v1", "sk-b"),
        ],
        ..BackendSettings::default()
    };
    store.save(&original).unwrap();
    let next = BackendSettings {
        active_relay_id: "b".to_string(),
        relay_profiles: original.relay_profiles.clone(),
        ..BackendSettings::default()
    };

    switch_current_relay_profile(&store, &home, next, "a").unwrap();

    let stored = store.load().unwrap();
    let previous = stored
        .relay_profiles
        .iter()
        .find(|profile| profile.id == "a")
        .unwrap();
    assert!(previous.config_contents.contains("edited-live-model"));
    assert!(previous.config_contents.contains("manual_a"));
    assert_eq!(previous.context_window, "1000000");
    assert_eq!(previous.auto_compact_limit, "900000");
    assert_eq!(stored.active_relay_id, "b");
    assert!(
        serde_json::to_value(&stored)
            .unwrap()
            .get("launchMode")
            .is_none()
    );
    let live: toml::Value = std::fs::read_to_string(home.join("config.toml"))
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(
        live["hooks"]["state"]["plugin-a@personal:hooks/hooks.json:pre_tool_use:0:0"]
            ["trusted_hash"]
            .as_str(),
        Some("live-a-hash")
    );
    assert_eq!(
        live["hooks"]["state"]["plugin-b@openai-bundled:hooks/hooks.json:user_prompt_submit:1:0"]
            ["trusted_hash"]
            .as_str(),
        Some("live-b-hash")
    );
}

#[test]
fn switch_to_aggregate_relay_allows_empty_config_snapshot() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("codex");
    std::fs::create_dir(&home).unwrap();
    let store = SettingsStore::new(temp.path().join("settings.json"));
    let api = pure_profile("api", "https://api.example/v1", "sk-api");
    let aggregate = RelayProfile {
        id: "agg".to_string(),
        name: "聚合供应商 1".to_string(),
        relay_mode: RelayMode::Aggregate,
        config_contents: String::new(),
        auth_contents: String::new(),
        ..RelayProfile::default()
    };
    let original = BackendSettings {
        active_relay_id: "api".to_string(),
        relay_profiles: vec![api.clone(), aggregate.clone()],
        ..BackendSettings::default()
    };
    store.save(&original).unwrap();
    let next = BackendSettings {
        active_relay_id: "agg".to_string(),
        relay_profiles: vec![api, aggregate],
        aggregate_relay_profiles: vec![AggregateRelayProfile {
            id: "agg".to_string(),
            name: "聚合供应商 1".to_string(),
            session_provider: RelaySessionProvider::Custom,
            model_aggregation_enabled: false,
            strategy: AggregateRelayStrategy::Failover,
            members: vec![AggregateRelayMember {
                relay_id: "api".to_string(),
                weight: 1,
            }],
            routes: Vec::new(),
            default_relay_id: String::new(),
            sync_default_member_login: false,
            auto_review_relay_id: String::new(),
            memory_relay_id: String::new(),
            memory_extract_model: String::new(),
            memory_consolidation_model: String::new(),
            title_relay_id: String::new(),
            title_model: String::new(),
        }],
        active_aggregate_relay_id: "agg".to_string(),
        ..BackendSettings::default()
    };

    let result = switch_current_relay_profile(&store, &home, next, "api").unwrap();
    let live = std::fs::read_to_string(home.join("config.toml")).unwrap();

    assert!(result.configured);
    assert_eq!(store.load().unwrap().active_relay_id, "agg");
    assert!(live.contains(r#"base_url = "http://127.0.0.1:57321/v1""#));
}

#[test]
fn switch_returns_normalized_previous_official_profile_after_backfill() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("codex");
    std::fs::create_dir(&home).unwrap();
    std::fs::write(
        home.join("config.toml"),
        r#"model = "gpt-5.5"
model_reasoning_effort = "high"
model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://third-party.example/v1"

[features]
goals = true
"#,
    )
    .unwrap();
    std::fs::write(
        home.join("auth.json"),
        r#"{"OPENAI_API_KEY":"sk-third-party"}"#,
    )
    .unwrap();
    let store = SettingsStore::new(temp.path().join("settings.json"));
    let official = RelayProfile {
        id: "official".to_string(),
        name: "官方".to_string(),
        relay_mode: RelayMode::Official,
        official_mix_api_key: false,
        hide_official_usage_alert: false,
        auth_contents: r#"{"auth_mode":"chatgpt","tokens":{"access_token":"official"}}"#
            .to_string(),
        ..RelayProfile::default()
    };
    let pure = pure_profile("api", "https://third-party.example/v1", "sk-third-party");
    let original = BackendSettings {
        active_relay_id: "official".to_string(),
        relay_profiles: vec![official.clone(), pure.clone()],
        ..BackendSettings::default()
    };
    store.save(&original).unwrap();
    let next = BackendSettings {
        active_relay_id: "api".to_string(),
        relay_profiles: vec![official, pure],
        ..BackendSettings::default()
    };

    let result = switch_current_relay_profile(&store, &home, next, "official").unwrap();
    let returned = result
        .settings
        .relay_profiles
        .iter()
        .find(|profile| profile.id == "official")
        .unwrap();

    assert_eq!(returned.relay_mode, RelayMode::Official);
    assert!(!returned.official_mix_api_key);
    assert!(returned.config_contents.is_empty());
    assert!(returned.api_key.is_empty());
}

#[test]
fn switch_captures_safe_app_state_before_writing_provider_config() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("codex");
    std::fs::create_dir(&home).unwrap();
    std::fs::write(
        home.join(".codex-global-state.json"),
        serde_json::json!({
            "electron-saved-workspace-roots": ["C:/work/app"],
            "prompt-history": ["do-not-copy"],
            "electron-persisted-atom-state": {
                "default-service-tier": "priority",
                "provider-token-cache": "do-not-copy"
            }
        })
        .to_string(),
    )
    .unwrap();
    let store = SettingsStore::new(temp.path().join("settings.json"));
    let original = BackendSettings {
        active_relay_id: "a".to_string(),
        relay_profiles: vec![
            pure_profile("a", "https://a.example/v1", "sk-a"),
            pure_profile("b", "https://b.example/v1", "sk-b"),
        ],
        ..BackendSettings::default()
    };
    store.save(&original).unwrap();
    let next = BackendSettings {
        active_relay_id: "b".to_string(),
        relay_profiles: original.relay_profiles.clone(),
        ..BackendSettings::default()
    };

    switch_current_relay_profile(&store, &home, next, "a").unwrap();

    let snapshot: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(
            home.join("backups_state")
                .join("app-state-sync")
                .join("latest-safe-state.json"),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(
        snapshot["state"]["electron-saved-workspace-roots"],
        serde_json::json!(["C:\\work\\app"])
    );
    assert_eq!(
        snapshot["state"]["electron-persisted-atom-state"]["default-service-tier"],
        "priority"
    );
    assert!(snapshot["state"].get("prompt-history").is_none());
    assert!(
        snapshot["state"]["electron-persisted-atom-state"]
            .get("provider-token-cache")
            .is_none()
    );
}

/// 回归（issue #1604）：从聚合切回普通供应商时，backfill 必须把 live 里的聚合凭据
/// 存回聚合 profile，不能把认证状态写成空（否则再次切回聚合又丢凭据）。
#[test]
fn switch_from_aggregate_backfills_aggregate_auth_state() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("codex");
    std::fs::create_dir(&home).unwrap();
    std::fs::write(home.join("auth.json"), r#"{"OPENAI_API_KEY":"sk-old-api"}"#).unwrap();
    let store = SettingsStore::new(temp.path().join("settings.json"));
    let api = pure_profile("api", "https://api.example/v1", "sk-api");
    let aggregate = aggregate_profile("agg");
    let original = BackendSettings {
        active_relay_id: "api".to_string(),
        relay_profiles: vec![api.clone(), aggregate.clone()],
        ..BackendSettings::default()
    };
    store.save(&original).unwrap();

    // 先切到聚合，让 live auth.json 带上聚合代理凭据
    switch_current_relay_profile(
        &store,
        &home,
        aggregate_target_settings(api.clone(), aggregate.clone()),
        "api",
    )
    .unwrap();

    // 再从聚合切回普通供应商：这一步会 backfill 聚合 profile
    switch_current_relay_profile(
        &store,
        &home,
        BackendSettings {
            active_relay_id: "api".to_string(),
            relay_profiles: vec![api.clone(), aggregate.clone()],
            ..BackendSettings::default()
        },
        "agg",
    )
    .unwrap();

    let saved = store.load().unwrap();
    let backfilled = saved
        .relay_profiles
        .iter()
        .find(|profile| profile.id == "agg")
        .expect("聚合 profile 应仍在配置中");
    let value: serde_json::Value = serde_json::from_str(&backfilled.auth_contents)
        .expect("backfill 后聚合 auth_contents 必须是合法 JSON");
    assert_eq!(
        value.get("OPENAI_API_KEY").and_then(|item| item.as_str()),
        Some("codex-plus-aggregate"),
        "backfill 不能把聚合凭据写丢：{}",
        backfilled.auth_contents
    );

    // 切回普通供应商后，live auth.json 应是它自己的 key
    let live: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(home.join("auth.json")).unwrap()).unwrap();
    assert_eq!(
        live.get("OPENAI_API_KEY").and_then(|item| item.as_str()),
        Some("sk-api")
    );
}

/// 聚合供应商 profile：config_contents 故意留空，模拟从单供应商新建聚合后直接切换
/// 回归（issue #1604）：live auth.json 损坏，但聚合 profile 里有已验证的合法快照时，
/// 应该用快照修复 live（对应“或退回已验证的 profile 快照”），既不能中止也不能写空。
#[test]
fn switch_to_aggregate_restores_from_profile_snapshot_when_live_auth_is_corrupt() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("codex");
    std::fs::create_dir(&home).unwrap();
    std::fs::write(home.join("auth.json"), r#"{"OPENAI_API_KEY": "sk-broken""#).unwrap();

    let snapshot = r#"{"auth_mode":"chatgpt","tokens":{"access_token":"snapshot-token"}}"#;
    switch_api_to_aggregate_with(&home, &temp, aggregate_profile_with_auth("agg", snapshot))
        .unwrap();

    let auth: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(home.join("auth.json")).unwrap())
            .expect("应该用 profile 快照修复 live auth.json");
    assert_eq!(
        auth.get("tokens")
            .and_then(|tokens| tokens.get("access_token"))
            .and_then(|token| token.as_str()),
        Some("snapshot-token")
    );
    assert_eq!(
        auth.get("OPENAI_API_KEY").and_then(|item| item.as_str()),
        Some("codex-plus-aggregate")
    );
}

/// 回归（issue #1604）：live 合法时，profile 里损坏的快照不能阻断切换——
/// live 才是凭据的权威来源，损坏快照应被忽略。
#[test]
fn switch_to_aggregate_ignores_corrupt_profile_snapshot_when_live_is_valid() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("codex");
    std::fs::create_dir(&home).unwrap();
    std::fs::write(home.join("auth.json"), r#"{"OPENAI_API_KEY":"sk-old-api"}"#).unwrap();

    switch_api_to_aggregate_with(&home, &temp, aggregate_profile_with_auth("agg", "{oops"))
        .unwrap();

    let live: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(home.join("auth.json")).unwrap())
            .expect("live auth.json 必须保持合法");
    assert_eq!(
        live.get("OPENAI_API_KEY").and_then(|item| item.as_str()),
        Some("codex-plus-aggregate")
    );
}

/// 回归（issue #1604）：Codex 刚刷新过的 live OAuth token 不能被 profile 里的旧快照覆盖。
#[test]
fn switch_to_aggregate_keeps_fresh_live_tokens_over_stale_profile_snapshot() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("codex");
    std::fs::create_dir(&home).unwrap();
    std::fs::write(
        home.join("auth.json"),
        r#"{"auth_mode":"chatgpt","tokens":{"access_token":"fresh-token"}}"#,
    )
    .unwrap();

    let stale = r#"{"auth_mode":"chatgpt","tokens":{"access_token":"stale-token"}}"#;
    switch_api_to_aggregate_with(&home, &temp, aggregate_profile_with_auth("agg", stale)).unwrap();

    let live: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(home.join("auth.json")).unwrap()).unwrap();
    assert_eq!(
        live.get("tokens")
            .and_then(|tokens| tokens.get("access_token"))
            .and_then(|token| token.as_str()),
        Some("fresh-token"),
        "不能用 profile 旧快照覆盖 live 的新 token"
    );
    assert_eq!(
        live.get("OPENAI_API_KEY").and_then(|item| item.as_str()),
        Some("codex-plus-aggregate")
    );
}

/// 回归（issue #1604）：live 与 profile 快照都损坏时必须中止切换，不能改动 live。
#[test]
fn switch_to_aggregate_rejects_when_live_and_profile_auth_both_corrupt() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("codex");
    std::fs::create_dir(&home).unwrap();
    let corrupt_live = r#"{"OPENAI_API_KEY": "sk-broken""#;
    std::fs::write(home.join("auth.json"), corrupt_live).unwrap();

    let error =
        switch_api_to_aggregate_with(&home, &temp, aggregate_profile_with_auth("agg", "{oops"))
            .unwrap_err();

    assert!(
        format!("{error:#}").contains("auth.json"),
        "错误信息应指向 auth.json：{error:#}"
    );
    assert_eq!(
        std::fs::read_to_string(home.join("auth.json")).unwrap(),
        corrupt_live,
        "两份来源都不可用时不能改动 live"
    );
}

/// 回归（issue #1604）：官方 OAuth 登录态在「官方 → 聚合 → 官方」往返后必须完好。
/// 聚合切换写入代理 key 时不能弄丢 OAuth token，否则中途重启就会退到登录页。
#[test]
fn official_oauth_survives_aggregate_round_trip() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("codex");
    std::fs::create_dir(&home).unwrap();
    std::fs::write(
        home.join("auth.json"),
        r#"{"auth_mode":"chatgpt","tokens":{"access_token":"access-token","refresh_token":"refresh-token"},"last_refresh":"2026-09-23T00:00:00Z"}"#,
    )
    .unwrap();
    let store = SettingsStore::new(temp.path().join("settings.json"));
    let official = RelayProfile {
        id: "official".to_string(),
        name: "官方".to_string(),
        relay_mode: RelayMode::Official,
        ..RelayProfile::default()
    };
    let aggregate = aggregate_profile("agg");
    let round_trip_settings = |active: &str| BackendSettings {
        active_relay_id: active.to_string(),
        relay_profiles: vec![official.clone(), aggregate.clone()],
        aggregate_relay_profiles: vec![AggregateRelayProfile {
            id: "agg".to_string(),
            name: "聚合".to_string(),
            session_provider: RelaySessionProvider::Custom,
            model_aggregation_enabled: false,
            strategy: AggregateRelayStrategy::Failover,
            members: vec![AggregateRelayMember {
                relay_id: "official".to_string(),
                weight: 1,
            }],
            routes: Vec::new(),
            default_relay_id: String::new(),
            sync_default_member_login: false,
            auto_review_relay_id: String::new(),
            memory_relay_id: String::new(),
            memory_extract_model: String::new(),
            memory_consolidation_model: String::new(),
            title_relay_id: String::new(),
            title_model: String::new(),
        }],
        active_aggregate_relay_id: "agg".to_string(),
        ..BackendSettings::default()
    };
    store.save(&round_trip_settings("official")).unwrap();

    // 官方 → 聚合
    switch_current_relay_profile(&store, &home, round_trip_settings("agg"), "official").unwrap();
    let after_switch: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(home.join("auth.json")).unwrap()).unwrap();
    assert_eq!(
        after_switch
            .get("tokens")
            .and_then(|tokens| tokens.get("access_token"))
            .and_then(|token| token.as_str()),
        Some("access-token"),
        "切到聚合不能清掉官方 OAuth token"
    );
    assert_eq!(
        after_switch
            .get("OPENAI_API_KEY")
            .and_then(|item| item.as_str()),
        Some("codex-plus-aggregate")
    );

    // 聚合 → 官方
    switch_current_relay_profile(&store, &home, round_trip_settings("official"), "agg").unwrap();
    let final_auth: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(home.join("auth.json")).unwrap()).unwrap();
    assert_eq!(
        final_auth
            .get("tokens")
            .and_then(|tokens| tokens.get("access_token"))
            .and_then(|token| token.as_str()),
        Some("access-token"),
        "切回官方后 OAuth token 必须仍在"
    );
    assert!(
        final_auth.get("OPENAI_API_KEY").is_none(),
        "切回官方应清掉中转 key，实际：{final_auth}"
    );
}

fn aggregate_profile(id: &str) -> RelayProfile {
    RelayProfile {
        id: id.to_string(),
        name: "聚合供应商".to_string(),
        relay_mode: RelayMode::Aggregate,
        config_contents: String::new(),
        auth_contents: String::new(),
        ..RelayProfile::default()
    }
}

fn aggregate_profile_with_auth(id: &str, auth_contents: &str) -> RelayProfile {
    RelayProfile {
        auth_contents: auth_contents.to_string(),
        ..aggregate_profile(id)
    }
}

fn aggregate_target_settings(api: RelayProfile, aggregate: RelayProfile) -> BackendSettings {
    BackendSettings {
        active_relay_id: "agg".to_string(),
        relay_profiles: vec![api, aggregate],
        aggregate_relay_profiles: vec![AggregateRelayProfile {
            id: "agg".to_string(),
            name: "聚合供应商".to_string(),
            session_provider: RelaySessionProvider::Custom,
            model_aggregation_enabled: false,
            strategy: AggregateRelayStrategy::Failover,
            members: vec![AggregateRelayMember {
                relay_id: "api".to_string(),
                weight: 1,
            }],
            routes: Vec::new(),
            default_relay_id: String::new(),
            sync_default_member_login: false,
            auto_review_relay_id: String::new(),
            memory_relay_id: String::new(),
            memory_extract_model: String::new(),
            memory_consolidation_model: String::new(),
            title_relay_id: String::new(),
            title_model: String::new(),
        }],
        active_aggregate_relay_id: "agg".to_string(),
        ..BackendSettings::default()
    }
}

fn switch_api_to_aggregate(home: &std::path::Path, temp: &tempfile::TempDir) -> anyhow::Result<()> {
    switch_api_to_aggregate_with(home, temp, aggregate_profile("agg"))
}

fn switch_api_to_aggregate_with(
    home: &std::path::Path,
    temp: &tempfile::TempDir,
    aggregate: RelayProfile,
) -> anyhow::Result<()> {
    let store = SettingsStore::new(temp.path().join("settings.json"));
    let api = pure_profile("api", "https://api.example/v1", "sk-api");
    let original = BackendSettings {
        active_relay_id: "api".to_string(),
        relay_profiles: vec![api.clone(), aggregate.clone()],
        ..BackendSettings::default()
    };
    store.save(&original)?;
    switch_current_relay_profile(
        &store,
        home,
        aggregate_target_settings(api, aggregate),
        "api",
    )?;
    Ok(())
}

/// 回归（issue #1604）：live auth.json 里已有 API Key 时切换到聚合，
/// 不能把 key 删光——否则 auth.json 变成空文件/空对象，Codex 认为未登录而弹登录页。
#[test]
fn switch_to_aggregate_keeps_api_key_usable() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("codex");
    std::fs::create_dir(&home).unwrap();
    std::fs::write(home.join("auth.json"), r#"{"OPENAI_API_KEY":"sk-old-api"}"#).unwrap();

    switch_api_to_aggregate(&home, &temp).unwrap();

    let auth = std::fs::read_to_string(home.join("auth.json")).unwrap();
    assert!(
        !auth.trim().is_empty(),
        "auth.json 不能写成空文件：{auth:?}"
    );
    let value: serde_json::Value = serde_json::from_str(&auth).unwrap();
    assert_eq!(
        value.get("OPENAI_API_KEY").and_then(|item| item.as_str()),
        Some("codex-plus-aggregate")
    );
}

/// 回归（issue #1604）：auth.json 为空文件时切换到聚合，必须写入合法 JSON，
/// 不能留下 0 字节文件（Codex 解析会报 EOF while parsing）。
#[test]
fn switch_to_aggregate_from_empty_auth_writes_valid_json() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("codex");
    std::fs::create_dir(&home).unwrap();
    std::fs::write(home.join("auth.json"), "").unwrap();

    switch_api_to_aggregate(&home, &temp).unwrap();

    let auth = std::fs::read_to_string(home.join("auth.json")).unwrap();
    let value: serde_json::Value =
        serde_json::from_str(&auth).expect("聚合切换后 auth.json 必须是合法 JSON");
    assert_eq!(
        value.get("OPENAI_API_KEY").and_then(|item| item.as_str()),
        Some("codex-plus-aggregate")
    );
}

/// 回归（issue #1604）：官方 OAuth 登录态不能被聚合切换清掉（PR #1813 被拒的原因），
/// 同时要补上聚合代理所需的 API 模式凭据。
#[test]
fn switch_to_aggregate_preserves_chatgpt_oauth_tokens() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("codex");
    std::fs::create_dir(&home).unwrap();
    std::fs::write(
        home.join("auth.json"),
        r#"{"auth_mode":"chatgpt","tokens":{"access_token":"access-token","refresh_token":"refresh-token"},"last_refresh":"2026-09-23T00:00:00Z"}"#,
    )
    .unwrap();

    switch_api_to_aggregate(&home, &temp).unwrap();

    let auth = std::fs::read_to_string(home.join("auth.json")).unwrap();
    let value: serde_json::Value = serde_json::from_str(&auth).unwrap();
    assert_eq!(
        value
            .get("tokens")
            .and_then(|tokens| tokens.get("access_token"))
            .and_then(|token| token.as_str()),
        Some("access-token"),
        "聚合切换不能清掉官方 OAuth token"
    );
    assert_eq!(
        value.get("OPENAI_API_KEY").and_then(|item| item.as_str()),
        Some("codex-plus-aggregate")
    );
}

/// 回归（issue #1604）：live auth.json 非空但损坏时，切换必须失败并保留原文件，
/// 不能静默覆盖（否则用户的 OAuth/API Key 会被写没）。
#[test]
fn switch_to_aggregate_rejects_corrupt_auth_json() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("codex");
    std::fs::create_dir(&home).unwrap();
    let corrupt = r#"{"OPENAI_API_KEY": "sk-broken""#;
    std::fs::write(home.join("auth.json"), corrupt).unwrap();

    let error = switch_api_to_aggregate(&home, &temp).unwrap_err();
    assert!(
        format!("{error:#}").contains("auth.json"),
        "错误信息应指向 auth.json：{error:#}"
    );
    let live = std::fs::read_to_string(home.join("auth.json")).unwrap();
    assert_eq!(live, corrupt, "损坏的 auth.json 不能被静默覆盖");
}

fn pure_profile(id: &str, base_url: &str, key: &str) -> RelayProfile {
    RelayProfile {
        id: id.to_string(),
        name: id.to_uppercase(),
        relay_mode: RelayMode::PureApi,
        config_contents: format!(
            r#"model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "{base_url}"
"#
        ),
        auth_contents: format!(r#"{{"OPENAI_API_KEY":"{key}"}}"#),
        ..RelayProfile::default()
    }
}

/// issue #1097 问题 2 端到端回归：被污染的 live `model =`（整段转义后的供应商
/// 配置）在真实切换链路（backfill → save → load+normalize → apply）中逐轮转义
/// 放大。修复前每轮反斜杠翻倍、settings.json 膨胀；修复后首轮即被清洗且有界。
#[test]
fn switch_cycles_do_not_amplify_polluted_model() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("codex");
    std::fs::create_dir_all(&home).unwrap();
    let store = SettingsStore::new(temp.path().join("settings.json"));

    std::fs::write(
        home.join("config.toml"),
        r#"model = "gpt-5.6-sol\n\nmodel_provider = \"custom\"\nbase_url = \"https://a.example/v1\"\n"
model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://a.example/v1"
"#,
    )
    .unwrap();
    std::fs::write(home.join("auth.json"), r#"{"OPENAI_API_KEY":"sk-a"}"#).unwrap();

    let mut settings = BackendSettings {
        active_relay_id: "a".to_string(),
        relay_profiles: vec![
            pure_profile("a", "https://a.example/v1", "sk-a"),
            pure_profile("b", "https://b.example/v1", "sk-b"),
        ],
        ..BackendSettings::default()
    };
    store.save(&settings).unwrap();

    for cycle in 0..10 {
        let previous = settings.active_relay_id.clone();
        settings.active_relay_id = if cycle % 2 == 0 { "b" } else { "a" }.to_string();
        let result =
            switch_current_relay_profile(&store, &home, settings.clone(), &previous).unwrap();
        settings = result.settings;
    }

    let final_config = std::fs::read_to_string(home.join("config.toml")).unwrap();
    let final_settings_len = std::fs::read(temp.path().join("settings.json"))
        .unwrap()
        .len();
    assert!(
        !final_config.contains(r"\nmodel_provider"),
        "污染的 model 值残留于 live config:\n{final_config}"
    );
    assert!(
        final_settings_len < 20_000,
        "settings.json 经 10 轮切换膨胀到 {final_settings_len} 字节"
    );
    // 切换链路本身未被破坏：live config 仍是最后一个激活供应商（a）的合法配置
    assert!(final_config.contains(r#"base_url = "https://a.example/v1""#));
}

/// 回归（issue #1888）：上一个供应商已不在配置列表里时，错误里必须带上它的 id，
/// 用户才知道是哪一个没了（否则只看到「回填当前供应商配置失败」这一句无从下手）。
#[test]
fn switch_reports_previous_profile_id_when_it_is_missing() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("codex");
    std::fs::create_dir(&home).unwrap();
    let store = SettingsStore::new(temp.path().join("settings.json"));
    store
        .save(&BackendSettings {
            active_relay_id: "a".to_string(),
            relay_profiles: vec![pure_profile("a", "https://a.example/v1", "sk-a")],
            ..BackendSettings::default()
        })
        .unwrap();
    // 目标设置里只剩 b，上一个活跃的 a 已被删掉。
    let next = BackendSettings {
        active_relay_id: "b".to_string(),
        relay_profiles: vec![
            pure_profile("a", "https://a.example/v1", "sk-a"),
            pure_profile("b", "https://b.example/v1", "sk-b"),
        ],
        ..BackendSettings::default()
    };

    let error = switch_current_relay_profile(&store, &home, next, "deleted-id")
        .expect_err("上一个供应商不存在时必须中止切换");
    let message = error.to_string();

    assert!(
        message.contains("deleted-id"),
        "错误信息要带上缺失的供应商 id，实际：{message}"
    );
    assert!(
        message.contains("已不在配置列表中"),
        "错误信息要说明原因，实际：{message}"
    );
    // 中止切换后不能覆盖用户的磁盘配置。
    assert_eq!(store.load().unwrap().active_relay_id, "a");
    assert!(!home.join("config.toml").exists());
}

/// 回归：列表页按分页过滤后提交的子集设置（只带当前分页的聚合、成员供应商全丢）
/// 不能丢配置，也不能因成员不在请求里而拒绝切换。
#[test]
fn switch_restores_profiles_filtered_out_of_request() {
    let temp = tempfile::tempdir().unwrap();
    let store = SettingsStore::new(temp.path().join("settings.json"));
    let home = temp.path().join("codex");
    std::fs::create_dir_all(&home).unwrap();

    let aggregate_profile = RelayProfile {
        id: "agg".to_string(),
        name: "聚合".to_string(),
        relay_mode: RelayMode::Aggregate,
        ..RelayProfile::default()
    };
    let original = BackendSettings {
        active_relay_id: "deepseek".to_string(),
        relay_profiles: vec![
            RelayProfile {
                model_list: "deepseek-chat".to_string(),
                ..pure_profile("deepseek", "https://deepseek.example/v1", "sk-deepseek")
            },
            pure_profile("openai", "https://openai.example/v1", "sk-openai"),
            aggregate_profile.clone(),
        ],
        aggregate_relay_profiles: vec![AggregateRelayProfile {
            id: "agg".to_string(),
            name: "聚合".to_string(),
            session_provider: RelaySessionProvider::Custom,
            model_aggregation_enabled: true,
            strategy: AggregateRelayStrategy::Failover,
            members: vec![
                AggregateRelayMember {
                    relay_id: "deepseek".to_string(),
                    weight: 1,
                },
                AggregateRelayMember {
                    relay_id: "openai".to_string(),
                    weight: 1,
                },
            ],
            routes: Vec::new(),
            default_relay_id: "deepseek".to_string(),
            sync_default_member_login: false,
            auto_review_relay_id: String::new(),
            memory_relay_id: String::new(),
            memory_extract_model: String::new(),
            memory_consolidation_model: String::new(),
            title_relay_id: String::new(),
            title_model: String::new(),
        }],
        ..BackendSettings::default()
    };
    store.save(&original).unwrap();

    let filtered = BackendSettings {
        active_relay_id: "agg".to_string(),
        relay_profiles: vec![aggregate_profile],
        ..BackendSettings::default()
    };
    let result = switch_current_relay_profile(&store, &home, filtered, "deepseek").unwrap();
    assert_eq!(result.settings.active_relay_id, "agg");

    let saved = store.load().unwrap();
    let ids: Vec<String> = saved
        .relay_profiles
        .iter()
        .map(|profile| profile.id.clone())
        .collect();
    assert!(ids.contains(&"deepseek".to_string()), "{ids:?}");
    assert!(ids.contains(&"openai".to_string()), "{ids:?}");
    assert_eq!(
        saved.aggregate_relay_profiles.len(),
        1,
        "聚合成员配置不能被过滤请求吞掉"
    );
    assert_eq!(
        saved.aggregate_relay_profiles[0].default_relay_id, "deepseek",
        "默认供应商配置要跟着聚合一起回填"
    );
}

// 这些测试验证切换、回填和回滚；请求携带当前版本，避免先被并发保护拒绝。
fn switch_current_relay_profile(
    store: &SettingsStore,
    home: &std::path::Path,
    mut settings: BackendSettings,
    previous_active_relay_id: &str,
) -> anyhow::Result<codex_plus_core::relay_switch::RelaySwitchResult> {
    settings.settings_revision = store.revision()?;
    switch_relay_profile_in_home(store, home, settings, previous_active_relay_id)
}

/// issue #2601：live auth.json 是 Codex 自己写的 API Key 登录态
/// （`auth_mode = "apikey"`），当前供应商是内置的「默认中转」（官方登录、非混合）。
/// 切换前回填过去会把这份 API Key 认证原样吸进官方快照，随后存储校验判为
/// 「不支持的官方认证存档格式」，整次切换失败、config.toml 不再写入。
#[test]
fn switch_from_default_official_ignores_live_api_key_auth() {
    // 诊断日志路径是进程级状态，与其它测试模块串行。
    let _state = crate::common::global_state_lock();
    for saved_auth in [
        String::new(),
        r#"{"auth_mode":"chatgpt","tokens":{"access_token":"official"}}"#.to_string(),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("codex");
        std::fs::create_dir(&home).unwrap();
        std::fs::write(
            home.join("config.toml"),
            "model = \"gpt-5.5\"\nmodel_reasoning_effort = \"high\"\n",
        )
        .unwrap();
        std::fs::write(
            home.join("auth.json"),
            r#"{"auth_mode":"apikey","OPENAI_API_KEY":"sk-test"}"#,
        )
        .unwrap();
        let log_path = temp.path().join("diagnostic.log");
        codex_plus_core::diagnostic_log::set_diagnostic_log_path_for_tests(Some(log_path.clone()));
        let store = SettingsStore::new(temp.path().join("settings.json"));
        let official = RelayProfile {
            auth_contents: saved_auth.clone(),
            ..RelayProfile::default()
        };
        let pure = pure_profile("deepseek", "https://api.deepseek.example/v1", "sk-deepseek");
        let original = BackendSettings {
            active_relay_id: "default".to_string(),
            relay_profiles: vec![official.clone(), pure.clone()],
            ..BackendSettings::default()
        };
        store.save(&original).unwrap();
        let next = BackendSettings {
            active_relay_id: "deepseek".to_string(),
            relay_profiles: vec![official, pure],
            ..BackendSettings::default()
        };

        let result = switch_current_relay_profile(&store, &home, next, "default");
        codex_plus_core::diagnostic_log::set_diagnostic_log_path_for_tests(None);
        let result = result
            .unwrap_or_else(|error| panic!("切换不应失败（saved_auth={saved_auth}）：{error:#}"));
        let log = std::fs::read_to_string(&log_path).unwrap_or_default();
        assert!(
            log.contains("relay_backfill.official_auth.kept_snapshot") && !log.contains("sk-test"),
            "应记一条不含密钥的诊断日志：{log}"
        );

        let config = std::fs::read_to_string(home.join("config.toml")).unwrap();
        assert!(
            config.contains("https://api.deepseek.example/v1"),
            "目标供应商应写入 config.toml：{config}"
        );
        let stored = store.load().unwrap();
        assert_eq!(stored.active_relay_id, "deepseek");
        for settings in [&result.settings, &stored] {
            let default = settings
                .relay_profiles
                .iter()
                .find(|profile| profile.id == "default")
                .unwrap();
            assert!(
                !default.auth_contents.contains("sk-test")
                    && !default.auth_contents.contains("apikey"),
                "官方快照不应吸收 live 的 API Key 身份：{}",
                default.auth_contents
            );
            if !saved_auth.is_empty() {
                assert!(
                    default.auth_contents.contains("\"access_token\""),
                    "原有官方登录快照应保留：{}",
                    default.auth_contents
                );
            }
        }
    }
}
