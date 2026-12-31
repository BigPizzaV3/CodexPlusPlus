//! 网关模式开启 / 关闭对 Agent 配置文件的改写与恢复，以及网关自己的共享供应商、路由组。

use codex_plus_core::gateway::apply::{
    ApplyContext, GroupInput, ProviderInput, codex_gateway_profile_on, codex_importable,
    ensure_codex_linkable,
    copy_claude_provider, create_provider, delete_group, delete_provider,
    disable_binding, enable_binding, note_claude_switched, note_codex_switched, provider_reasoning,
    reapply_if_port_changed, refresh_enabled, reorder_providers, reset_model_selections, save_group,
    set_pool_member, set_provider_enabled, set_provider_metadata, set_provider_windows,
    update_provider,
};
use codex_plus_core::gateway::store::{
    AgentBinding, ClaudeRoleModels, DefaultModelSelection, GatewayStore, GroupMember, GroupMode,
    GroupSticky,
};
use codex_plus_core::settings::{BackendSettings, RelayMode, RelayProfile, RelayProtocol};
use codex_plus_core::tools::ToolId;
use codex_plus_core::tools::claude::{self, ClaudeContext, ClaudeProvider, GATEWAY_PROVIDER_ID};
use serde_json::{Value, json};

struct Fixture {
    _temp: tempfile::TempDir,
    ctx: ApplyContext,
}

fn fixture(port: u16) -> Fixture {
    let temp = tempfile::tempdir().unwrap();
    let state = temp.path().join("state");
    let ctx = ApplyContext {
        gateway: GatewayStore::at(state.join("gateway.json")),
        claude: ClaudeContext {
            store_path: state.join("claude-providers.json"),
            claude_home: temp.path().join("claude"),
            backup_root: state.join("backups"),
        },
        grok_home: temp.path().join("grok"),
        codex_home: temp.path().join("codex"),
        settings: codex_plus_core::settings::SettingsStore::new(state.join("settings.json")),
        backup_root: state.join("backups"),
        port,
        agent_env: codex_plus_core::gateway::agents::AgentEnv::at(temp.path().join("home")),
    };
    std::fs::create_dir_all(&ctx.claude.claude_home).unwrap();
    std::fs::create_dir_all(&ctx.grok_home).unwrap();
    // 网关池里放一个供应商；直连模式的 settings 与它无关。
    create_provider(&ctx.gateway, &deepseek_input(), "preset:deepseek", None).unwrap();
    Fixture { _temp: temp, ctx }
}

fn deepseek_input() -> ProviderInput {
    ProviderInput {
        name: "DeepSeek".into(),
        base_url: "https://api.deepseek.test/v1".into(),
        protocol: RelayProtocol::ChatCompletions,
        keys: vec!["sk-ds".into()],
        model: "deepseek-v4-pro".into(),
        model_list: "deepseek-v4-pro\ndeepseek-v4-flash".into(),
        price: None,
        model_prices: None,
        proxy: None,
        strip_image_generation_tool: None,
        subscription_policy: None,
        strip_responses_image_detail: None,
        strip_responses_output_encrypted_content: None,
        image_compress: None,
        zstd_request_compression: None,
        compaction_model: None,
        disable_tool_search: None,
        local_compaction_prompt_at_end: None,
        multi_agent: None,
        max_output_tokens: None,
        custom_headers: None,
    }
}

#[test]
fn provider_edit_rebases_untouched_models_and_prices_and_rejects_conflicting_changes() {
    use codex_plus_core::gateway::apply::update_provider_checked;
    use codex_plus_core::gateway::model_sync::set_provider_models;
    use codex_plus_core::gateway::store::ProviderPrice;

    let fixture = fixture(57428);
    let store = &fixture.ctx.gateway;
    let id = store.load().unwrap().providers[0].relay.id.clone();
    let original = ProviderInput {
        keys: vec![],
        ..deepseek_input()
    };
    let price = ProviderPrice {
        currency: "CNY".into(),
        input: 10.0,
        output: 20.0,
        fast_multiplier: Some(2.0),
        ..Default::default()
    };
    let latest = vec!["parallel".into(), "deepseek-v4-pro".into()];
    set_provider_models(store, &id, &latest, Some("parallel")).unwrap();
    store
        .update(|gateway| {
            gateway.providers[0].price = Some(price.clone());
            Ok(())
        })
        .unwrap();
    let renamed = ProviderInput {
        name: "Renamed".into(),
        ..original.clone()
    };
    update_provider_checked(store, &id, &renamed, Some(&original)).unwrap();
    let saved = store.load().unwrap();
    let provider = saved.provider(&id).unwrap();
    assert_eq!(provider.relay.name, "Renamed");
    assert_eq!(provider.price.as_ref(), Some(&price));
    assert_eq!(
        codex_plus_core::gateway::route::relay_models(&provider.relay),
        latest
    );
    assert_eq!(
        codex_plus_core::relay_config::relay_profile_model(&provider.relay),
        "parallel"
    );

    let stale = ProviderInput {
        name: "Stale".into(),
        model_list: "deepseek-v4-pro".into(),
        ..original.clone()
    };
    assert!(update_provider_checked(store, &id, &stale, Some(&original)).is_err());
    assert_eq!(
        store.load().unwrap().provider(&id).unwrap().relay.name,
        "Renamed"
    );
}

#[test]
fn provider_edit_rejects_keys_headers_and_models_from_a_previous_upstream() {
    use codex_plus_core::gateway::apply::update_provider_checked;

    let fixture = fixture(57428);
    let store = &fixture.ctx.gateway;
    let id = store.load().unwrap().providers[0].relay.id.clone();
    let original = ProviderInput {
        keys: vec![],
        ..deepseek_input()
    };
    let moved = ProviderInput {
        base_url: "https://second.invalid/v1".into(),
        ..original.clone()
    };
    update_provider(store, &id, &moved).unwrap();
    let renamed = ProviderInput {
        name: "Renamed".into(),
        ..original.clone()
    };
    update_provider_checked(store, &id, &renamed, Some(&original)).unwrap();
    for stale in [
        deepseek_input(),
        ProviderInput {
            custom_headers: Some(vec![]),
            ..original.clone()
        },
        ProviderInput {
            model_list: "deepseek-v4-pro".into(),
            ..original.clone()
        },
    ] {
        let error = update_provider_checked(store, &id, &stale, Some(&original)).unwrap_err();
        assert!(error.to_string().contains("版本已变化"));
    }
    let saved = store.load().unwrap();
    let provider = saved.provider(&id).unwrap();
    assert_eq!(provider.relay.base_url, moved.base_url);
    assert_eq!(provider.relay.name, renamed.name);
    assert_eq!(provider.relay.model_list, original.model_list);
}

#[test]
fn provider_edit_only_prunes_data_for_the_last_variant_of_a_removed_model() {
    use codex_plus_core::gateway::store::{ProviderPrice, SyncedReasoning};

    let fixture = fixture(57428);
    let store = &fixture.ctx.gateway;
    let id = store.load().unwrap().providers[0].relay.id.clone();
    let removed = "deepseek-v4-flash";
    store
        .update(|gateway| {
            let p = &mut gateway.providers[0];
            p.model_windows.insert(removed.into(), 32_000);
            p.model_windows.insert("deepseek-v4-pro".into(), 64_000);
            p.model_max_output_tokens.insert(removed.into(), 8192);
            p.auto_compact.models.insert(removed.into(), 75.0);
            p.model_prices.insert(
                removed.into(),
                ProviderPrice {
                    input: 1.0,
                    ..Default::default()
                },
            );
            p.relay.model_metadata = json!({ (removed): { "display_name": "Flash" } }).to_string();
            p.relay
                .model_protocols
                .insert(removed.into(), RelayProtocol::Responses);
            p.upstream_meta.windows.insert(removed.into(), 32_000);
            let reasoning = SyncedReasoning {
                levels: vec!["high".into()],
                default_level: None,
            };
            p.upstream_meta
                .reasoning
                .insert(removed.into(), reasoning.clone());
            p.upstream_reasoning = Some([(removed.into(), reasoning)].into());
            Ok(())
        })
        .unwrap();
    let mut edit = deepseek_input();
    edit.model_list = format!("deepseek-v4-pro\n{removed}[1M]");
    update_provider(store, &id, &edit).unwrap();
    assert!(
        store
            .load()
            .unwrap()
            .provider(&id)
            .unwrap()
            .model_prices
            .contains_key(removed)
    );
    edit.model_list = "deepseek-v4-pro".into();
    update_provider(store, &id, &edit).unwrap();
    update_provider(store, &id, &deepseek_input()).unwrap();
    let saved = store.load().unwrap();
    let provider = saved.provider(&id).unwrap();
    assert_eq!(provider.model_windows.get("deepseek-v4-pro"), Some(&64_000));
    assert!(!provider.model_windows.contains_key(removed));
    assert!(!provider.model_max_output_tokens.contains_key(removed));
    assert!(!provider.auto_compact.models.contains_key(removed));
    assert!(!provider.model_prices.contains_key(removed));
    assert!(!provider.relay.model_metadata.contains(removed));
    assert!(!provider.relay.model_protocols.contains_key(removed));
    assert!(!provider.upstream_meta.windows.contains_key(removed));
    assert!(!provider.upstream_meta.reasoning.contains_key(removed));
    assert!(
        !provider
            .upstream_reasoning
            .as_ref()
            .is_some_and(|saved| saved.contains_key(removed))
    );
}

#[test]
fn provider_edit_merges_window_columns_and_rejects_conflicts_atomically() {
    use codex_plus_core::gateway::apply::{
        ProviderWindowEdit, ProviderWindowSnapshot, save_provider_window_edit,
    };
    use codex_plus_core::gateway::meta_sync::WindowPick;
    use codex_plus_core::gateway::store::{ProviderAutoCompact, ProviderMaxOutputTokens};

    let fixture = fixture(57428);
    let store = &fixture.ctx.gateway;
    let id = store.load().unwrap().providers[0].relay.id.clone();
    let model = "deepseek-v4-pro";
    let original = || ProviderWindowSnapshot {
        models: vec![model.into()],
        windows: [(model.into(), 10_000)].into(),
        ..Default::default()
    };
    let live = [(model.into(), 20_000), ("parallel".into(), 30_000)].into();
    set_provider_windows(store, &id, live, Some(40_000)).unwrap();
    let edit = ProviderWindowEdit {
        windows: Some(original().windows),
        auto_compact: Some(ProviderAutoCompact {
            models: [(model.into(), 80.0)].into(),
            fallback: None,
        }),
        max_output_tokens: Some(ProviderMaxOutputTokens::default()),
        original: Some(original()),
        synced: vec![WindowPick {
            model: model.into(),
            window: 10_000,
        }],
        ..Default::default()
    };
    save_provider_window_edit(store, &id, edit).unwrap();
    let saved = store.load().unwrap();
    let provider = saved.provider(&id).unwrap();
    assert_eq!(provider.model_windows[model], 20_000);
    assert_eq!(provider.model_windows["parallel"], 30_000);
    assert_eq!(provider.context_window, Some(40_000));
    assert_eq!(provider.auto_compact.models[model], 80.0);
    assert!(provider.upstream_meta.windows.is_empty());

    let conflict = ProviderWindowEdit {
        windows: Some([(model.into(), 42_000)].into()),
        auto_compact: Some(ProviderAutoCompact {
            models: [(model.into(), 85.0)].into(),
            fallback: None,
        }),
        original: Some(ProviderWindowSnapshot {
            windows: provider.model_windows.clone(),
            ..original()
        }),
        ..Default::default()
    };
    assert!(save_provider_window_edit(store, &id, conflict).is_err());
    let saved = store.load().unwrap();
    assert_eq!(saved.provider(&id).unwrap().model_windows[model], 20_000);
    assert_eq!(
        saved.provider(&id).unwrap().auto_compact.models[model],
        80.0
    );
}

#[test]
fn provider_edit_sync_marks_only_the_final_reasoning_and_never_replaces_manual_default() {
    use codex_plus_core::gateway::apply::save_provider_metadata_edit;
    use codex_plus_core::gateway::meta_sync::ReasoningPick;

    let fixture = fixture(57428);
    let store = &fixture.ctx.gateway;
    let id = store.load().unwrap().providers[0].relay.id.clone();
    let model = "deepseek-v4-pro";
    let synced = [ReasoningPick {
        model: model.into(),
        levels: vec!["low".into(), "high".into()],
        default_level: Some("high".into()),
    }];
    let mut original = String::new();
    for desired in [Some("high"), Some("low"), None] {
        let mut entry =
            json!({ "supported_reasoning_levels": [{"effort": "low"}, {"effort": "high"}] });
        if let Some(default) = desired {
            entry["default_reasoning_level"] = json!(default);
        }
        let metadata = json!({ (model): entry }).to_string();
        save_provider_metadata_edit(store, &id, &metadata, Some(&original), &synced).unwrap();
        let saved = store.load().unwrap();
        let provider = saved.provider(&id).unwrap();
        let actual: Value = serde_json::from_str(&provider.relay.model_metadata).unwrap();
        assert_eq!(actual[model]["default_reasoning_level"].as_str(), desired);
        assert_eq!(
            provider.upstream_meta.reasoning.contains_key(model),
            desired == Some("high")
        );
        original = provider.relay.model_metadata.clone();
    }
    assert!(save_provider_metadata_edit(store, &id, "", Some("{}"), &[]).is_err());
    assert_eq!(
        store
            .load()
            .unwrap()
            .provider(&id)
            .unwrap()
            .relay
            .model_metadata,
        original
    );
}

#[test]
fn local_compaction_provider_option_is_opt_in_and_survives_older_editors() {
    let fixture = fixture(57428);
    let store = &fixture.ctx.gateway;
    let mut input = deepseek_input();
    input.name = "reuse".into();
    input.protocol = RelayProtocol::Responses;
    let (_, id) = create_provider(store, &input, "custom", None).unwrap();
    let enabled = || store.load().unwrap().provider(&id).unwrap().relay.local_compaction_prompt_at_end;
    assert!(!enabled());
    for (value, expected) in [(Some(true), true), (None, true), (Some(false), false)] {
        input.local_compaction_prompt_at_end = value;
        update_provider(store, &id, &input).unwrap();
        assert_eq!(enabled(), expected);
    }
}

/// #2871：网关路径下，池里有一家不认 tool_search 的上游（Kimi 官方 Responses）时，
/// 它服务的模型（单家那份和多家自动组）元数据都写 supports_search_tool=false。
#[test]
fn codex_metadata_disables_search_tool_for_kimi_and_auto_group() {
    let Fixture { ctx, .. } = fixture(29523);
    let kimi = ProviderInput {
        name: "Kimi".into(),
        base_url: "https://api.moonshot.cn/v1".into(),
        protocol: RelayProtocol::Responses,
        keys: vec!["sk-kimi".into()],
        model: "kimi-k3".into(),
        model_list: "kimi-k3\ndeepseek-v4-pro".into(),
        price: None,
        model_prices: None,
        proxy: None,
        strip_image_generation_tool: None,
        subscription_policy: None,
        strip_responses_image_detail: None,
        strip_responses_output_encrypted_content: None,
        image_compress: None,
        zstd_request_compression: None,
        compaction_model: None,
        disable_tool_search: None,
        local_compaction_prompt_at_end: None,
        multi_agent: None,
        max_output_tokens: None,
        custom_headers: None,
    };
    create_provider(&ctx.gateway, &kimi, "preset:kimi", None).unwrap();
    std::fs::create_dir_all(&ctx.codex_home).unwrap();
    let mut direct = codex_plus_core::provider_import::pool_relay_profile(
        "直连",
        "https://api.direct.test/v1",
        "sk-direct",
        RelayProtocol::Responses,
        "gpt-direct",
        "gpt-direct",
        &[],
    )
    .unwrap();
    direct.id = "direct".into();
    direct.relay_mode = RelayMode::PureApi;
    codex_plus_core::relay_config::normalize_relay_profile_for_storage(&mut direct).unwrap();
    let mut seeded = BackendSettings::default();
    seeded.relay_profiles_enabled = true;
    seeded.relay_profiles = vec![direct];
    seeded.active_relay_id = "direct".into();
    codex_plus_core::relay_switch::switch_relay_profile_in_home(
        &ctx.settings,
        &ctx.codex_home,
        seeded,
        "direct",
    )
    .unwrap();
    enable_binding(&ctx, &ToolId::Codex, binding()).unwrap();
    refresh_enabled(&ctx).unwrap();

    let settings = ctx.settings.load().unwrap();
    let profile = settings
        .relay_profiles
        .iter()
        .find(|profile| profile.id == "codex-plus-gateway")
        .unwrap();
    let metadata: Value = serde_json::from_str(&profile.model_metadata).unwrap();
    let object = metadata.as_object().unwrap();
    assert!(!object.is_empty());
    // deepseek-v4-pro 由 DeepSeek 和 Kimi 两家服务，是自动组入口；kimi-k3 只有 Kimi 一家。
    assert!(object.contains_key("deepseek-v4-pro"), "{object:?}");
    assert!(object.contains_key("kimi-k3"), "{object:?}");
    // 直连供应商默认以引用的方式在共享供应商里，它的模型也进了 Codex 的模型目录。
    assert!(object.keys().any(|key| key.contains("gpt-direct")), "{object:?}");
    // Kimi 不认 tool_search：它名下每个模型的元数据都带 supports_search_tool=false。
    for key in ["deepseek-v4-pro", "kimi-k3"] {
        assert_eq!(
            object[key]["supports_search_tool"],
            json!(false),
            "{key} 应由 Kimi 上游关掉 tool_search"
        );
    }
}

/// 直连模式的设置：只用于关闭网关时恢复 Grok 原来的供应商。
fn settings() -> BackendSettings {
    BackendSettings::default()
}

fn binding() -> AgentBinding {
    AgentBinding {
        model: "deepseek-v4-pro".into(),
        claude_roles: ClaudeRoleModels {
            haiku: "deepseek-v4-flash".into(),
            ..ClaudeRoleModels::default()
        },
        context_window: Some(1_000_000),
        ..AgentBinding::default()
    }
}

fn read_settings_json(ctx: &ApplyContext) -> Value {
    serde_json::from_str(
        &std::fs::read_to_string(ctx.claude.claude_home.join("settings.json")).unwrap(),
    )
    .unwrap()
}

fn seed_claude_provider(ctx: &ApplyContext) {
    claude::save_provider(
        &ctx.claude,
        ClaudeProvider {
            id: "kimi".into(),
            name: "Kimi".into(),
            website_url: String::new(),
            notes: String::new(),
            settings_config: json!({ "env": {
                "ANTHROPIC_BASE_URL": "https://api.kimi.test/anthropic",
                "ANTHROPIC_AUTH_TOKEN": "sk-kimi",
                "ANTHROPIC_MODEL": "kimi-k2.5"
            }}),
            created_at: 0,
            ccs_source_id: String::new(),
        },
    )
    .unwrap();
    claude::switch_provider(&ctx.claude, "kimi").unwrap();
}

#[test]
fn claude_enable_points_at_gateway_and_disable_restores_previous_provider() {
    let fixture = fixture(57399);
    let ctx = &fixture.ctx;
    // 用户自己的键：网关开关都不能动它。
    std::fs::write(
        ctx.claude.claude_home.join("settings.json"),
        r#"{ "permissions": { "allow": ["Bash(ls)"] }, "env": { "MY_FLAG": "1" } }"#,
    )
    .unwrap();
    seed_claude_provider(ctx);

    let gateway = enable_binding(ctx, &ToolId::Claude, binding()).unwrap();
    let saved = gateway.binding(&ToolId::Claude).unwrap();
    assert!(saved.enabled);
    assert!(saved.token.starts_with("cpx-gw-claude-"));
    assert_eq!(saved.restore.claude_previous_provider_id, "kimi");
    assert_eq!(saved.restore.applied_port, Some(57399));

    let live = read_settings_json(ctx);
    let env = &live["env"];
    assert_eq!(
        env["ANTHROPIC_BASE_URL"],
        "http://127.0.0.1:57399/gw/claude"
    );
    assert_eq!(env["ANTHROPIC_AUTH_TOKEN"], saved.token.as_str());
    assert_eq!(env["ANTHROPIC_MODEL"], "deepseek-v4-pro");
    assert_eq!(
        codex_plus_core::gateway::drift::check(ctx, &ToolId::Claude),
        None,
        "刚接入不算被改"
    );
    assert_eq!(env["ANTHROPIC_DEFAULT_SONNET_MODEL"], "deepseek-v4-pro");
    assert_eq!(env["ANTHROPIC_DEFAULT_HAIKU_MODEL"], "deepseek-v4-flash");
    assert_eq!(env["CLAUDE_CODE_MAX_CONTEXT_TOKENS"], "1000000");
    assert_eq!(env["MY_FLAG"], "1");
    assert_eq!(live["permissions"]["allow"][0], "Bash(ls)");
    assert_eq!(
        claude::current_provider_id(&ctx.claude).unwrap(),
        GATEWAY_PROVIDER_ID
    );

    // 再次保存（改模型）不换 token、不丢恢复现场。
    let mut updated = binding();
    updated.model = "deepseek-v4-flash".into();
    let gateway = enable_binding(ctx, &ToolId::Claude, updated).unwrap();
    let again = gateway.binding(&ToolId::Claude).unwrap();
    assert_eq!(again.token, saved.token);
    assert_eq!(again.restore.claude_previous_provider_id, "kimi");
    assert_eq!(
        read_settings_json(ctx)["env"]["ANTHROPIC_MODEL"],
        "deepseek-v4-flash"
    );

    let gateway = disable_binding(ctx, &settings(), &ToolId::Claude).unwrap();
    assert!(!gateway.binding(&ToolId::Claude).unwrap().enabled);
    let live = read_settings_json(ctx);
    assert_eq!(
        live["env"]["ANTHROPIC_BASE_URL"],
        "https://api.kimi.test/anthropic"
    );
    assert_eq!(live["env"]["ANTHROPIC_AUTH_TOKEN"], "sk-kimi");
    assert!(live["env"].get("ANTHROPIC_DEFAULT_HAIKU_MODEL").is_none());
    assert!(live["env"].get("CLAUDE_CODE_MAX_CONTEXT_TOKENS").is_none());
    assert_eq!(live["env"]["MY_FLAG"], "1");
    assert_eq!(live["permissions"]["allow"][0], "Bash(ls)");
    let payload = claude::load(&ctx.claude).unwrap();
    assert_eq!(payload.current_id, "kimi");
    assert!(
        payload
            .providers
            .iter()
            .all(|provider| provider.id != GATEWAY_PROVIDER_ID)
    );
}

#[test]
fn claude_without_previous_provider_snapshots_live_config_and_restores_it() {
    let fixture = fixture(57398);
    let ctx = &fixture.ctx;
    std::fs::write(
        ctx.claude.claude_home.join("settings.json"),
        r#"{ "env": { "ANTHROPIC_BASE_URL": "https://hand.test", "ANTHROPIC_AUTH_TOKEN": "sk-hand" } }"#,
    )
    .unwrap();
    let gateway = enable_binding(ctx, &ToolId::Claude, binding()).unwrap();
    assert!(
        !gateway
            .binding(&ToolId::Claude)
            .unwrap()
            .restore
            .claude_previous_provider_id
            .is_empty()
    );
    disable_binding(ctx, &settings(), &ToolId::Claude).unwrap();
    let live = read_settings_json(ctx);
    assert_eq!(live["env"]["ANTHROPIC_BASE_URL"], "https://hand.test");
    assert_eq!(live["env"]["ANTHROPIC_AUTH_TOKEN"], "sk-hand");
}

#[test]
fn claude_picker_tracks_exposed_models_preserves_roles_and_restores_user_lineup() {
    let fixture = fixture(57393);
    let ctx = &fixture.ctx;
    let original = json!({"replaceBuiltInOptions": true, "options": [{"model":"personal"}]});
    std::fs::write(
        ctx.claude.claude_home.join("settings.json"),
        json!({"modelPicker": original, "env": {"ANTHROPIC_BASE_URL": "https://hand.test"}}).to_string(),
    ).unwrap();
    let selected = binding();
    enable_binding(ctx, &ToolId::Claude, selected.clone()).unwrap();
    assert!(read_settings_json(ctx).get("modelPicker").is_none());

    let (_, group) = save_group(&ctx.gateway, &GroupInput {
        name: "Daily".into(),
        members: vec![GroupMember { model: "deepseek-v4-flash".into(), weight: 1 }],
        ..GroupInput::default()
    }).unwrap();
    let mut selected = selected;
    selected.claude_model_picker = true;
    let gateway = enable_binding(ctx, &ToolId::Claude, selected.clone()).unwrap();
    let live = read_settings_json(ctx);
    assert_eq!(live["env"]["ANTHROPIC_DEFAULT_HAIKU_MODEL"], "deepseek-v4-flash");
    assert_eq!(live["modelPicker"]["replaceBuiltInOptions"], false);
    let options = live["modelPicker"]["options"].as_array().unwrap();
    let scoped = gateway.for_agent(&ToolId::Claude);
    assert_eq!(
        options.iter().map(|entry| entry["model"].as_str().unwrap()).collect::<Vec<_>>(),
        codex_plus_core::gateway::route::binding_exposed_models(&scoped, scoped.binding(&ToolId::Claude).unwrap())
    );
    assert!(options.contains(&json!({"model": format!("group/{group}"), "label": "Daily"})));
    assert!(options.iter().any(|entry| entry["model"] == "deepseek-v4-flash"));
    delete_group(&ctx.gateway, &group).unwrap();
    refresh_enabled(ctx).unwrap();
    assert!(!read_settings_json(ctx)["modelPicker"].to_string().contains("group/"));
    selected.claude_model_picker = false;
    enable_binding(ctx, &ToolId::Claude, selected).unwrap();
    assert!(read_settings_json(ctx).get("modelPicker").is_none());
    disable_binding(ctx, &settings(), &ToolId::Claude).unwrap();
    assert_eq!(read_settings_json(ctx)["modelPicker"], original);
}

#[test]
fn claude_auto_mode_classifier_is_pinned_and_fails_closed_when_missing() {
    use codex_plus_core::gateway::route::resolve_plan;
    let fixture = fixture(57394);
    let ctx = &fixture.ctx;
    let mut judge = deepseek_input();
    judge.name = "Judge".into();
    judge.model = "reviewer".into();
    judge.model_list = "reviewer".into();
    let (_, id) = create_provider(&ctx.gateway, &judge, "custom", None).unwrap();
    let mut selected = binding();
    enable_binding(ctx, &ToolId::Claude, selected.clone()).unwrap();
    assert!(read_settings_json(ctx)["env"].get("CLAUDE_CODE_AUTO_MODE_MODEL").is_none());
    selected.claude_auto_mode_model = format!("{id}/reviewer");
    let gateway = enable_binding(ctx, &ToolId::Claude, selected.clone()).unwrap();
    let live = read_settings_json(ctx);
    let alias = live["env"]["CLAUDE_CODE_AUTO_MODE_MODEL"].as_str().unwrap();
    assert_eq!(live["env"]["CLAUDE_CODE_AUTO_MODE_SERVER"], "0");
    assert_eq!(live["env"]["ANTHROPIC_MODEL"], "deepseek-v4-pro");
    let plan = resolve_plan(&gateway, &ToolId::Claude, alias, None).unwrap();
    assert_eq!(plan.candidates.len(), 1);
    assert_eq!(plan.candidates[0].upstream_model, "reviewer");
    assert_eq!(plan.candidates[0].relay.id, id);
    assert!(plan.sticky_ttl.is_none());
    let disabled = set_provider_enabled(&ctx.gateway, &id, false).unwrap();
    assert!(resolve_plan(&disabled, &ToolId::Claude, alias, None).is_err());
    selected.claude_auto_mode_model.clear();
    let cleared = enable_binding(ctx, &ToolId::Claude, selected).unwrap();
    assert!(read_settings_json(ctx)["env"].get("CLAUDE_CODE_AUTO_MODE_MODEL").is_none());
    assert!(resolve_plan(&cleared, &ToolId::Claude, alias, None).is_err());
}

#[test]
fn claude_with_nothing_configured_is_cleared_on_disable() {
    let fixture = fixture(57397);
    let ctx = &fixture.ctx;
    enable_binding(ctx, &ToolId::Claude, binding()).unwrap();
    disable_binding(ctx, &settings(), &ToolId::Claude).unwrap();
    // 接入前没有 settings.json：还原成没有（之后有别的改动时才留下文件）。
    let path = ctx.claude.claude_home.join("settings.json");
    let live: Value = std::fs::read_to_string(&path)
        .ok()
        .map(|text| serde_json::from_str(&text).unwrap())
        .unwrap_or_else(|| json!({}));
    let env = live
        .get("env")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    assert!(
        env.keys().all(|key| !key.starts_with("ANTHROPIC_")),
        "{live}"
    );
    assert_eq!(claude::current_provider_id(&ctx.claude).unwrap(), "");
}

#[test]
fn switching_claude_provider_directly_turns_binding_off() {
    let fixture = fixture(57396);
    let ctx = &fixture.ctx;
    seed_claude_provider(ctx);
    enable_binding(ctx, &ToolId::Claude, binding()).unwrap();
    claude::switch_provider(&ctx.claude, "kimi").unwrap();
    note_claude_switched(&ctx.gateway, "kimi").unwrap();
    assert!(
        !ctx.gateway
            .load()
            .unwrap()
            .binding(&ToolId::Claude)
            .unwrap()
            .enabled
    );
}

#[test]
fn port_change_rewrites_enabled_agents() {
    let fixture = fixture(57395);
    enable_binding(&fixture.ctx, &ToolId::Claude, binding()).unwrap();
    let mut moved = fixture.ctx.clone();
    moved.port = 58001;
    assert_eq!(reapply_if_port_changed(&moved).unwrap(), 1);
    assert_eq!(
        read_settings_json(&moved)["env"]["ANTHROPIC_BASE_URL"],
        "http://127.0.0.1:58001/gw/claude"
    );
    assert_eq!(reapply_if_port_changed(&moved).unwrap(), 0);
}

#[test]
fn grok_enable_writes_gateway_endpoint_and_disable_restores_profile() {
    let fixture = fixture(57394);
    let ctx = &fixture.ctx;
    let mut settings = settings();
    let grok_profile = RelayProfile {
        id: "grok-direct".into(),
        name: "直连".into(),
        relay_mode: RelayMode::PureApi,
        protocol: RelayProtocol::ChatCompletions,
        upstream_base_url: "https://api.x.test/v1".into(),
        api_key: "sk-x".into(),
        model_list: "grok-5".into(),
        ..RelayProfile::default()
    };
    // Grok 页应用过这个供应商：接入前 config.toml 指向它。
    codex_plus_core::tools::grok::apply_profile_to_grok_at(
        &ctx.grok_home,
        &grok_profile,
        &ctx.backup_root,
    )
    .unwrap();
    let mut shard = settings.tool_config(&ToolId::Grok);
    shard.relay_profiles = vec![grok_profile];
    shard.active_relay_id = "grok-direct".into();
    settings.set_tool_config(&ToolId::Grok, shard);

    let gateway = enable_binding(ctx, &ToolId::Grok, binding()).unwrap();
    let token = gateway.binding(&ToolId::Grok).unwrap().token.clone();
    let config = std::fs::read_to_string(ctx.grok_home.join("config.toml")).unwrap();
    assert!(
        config.contains("http://127.0.0.1:57394/gw/grok/v1"),
        "{config}"
    );
    assert!(config.contains("api_backend = \"responses\""), "{config}");
    assert!(config.contains(&token), "{config}");
    assert!(config.contains("deepseek-v4-pro"), "{config}");
    assert_eq!(
        codex_plus_core::gateway::drift::check(ctx, &ToolId::Grok),
        None,
        "刚接入不算被改"
    );

    disable_binding(ctx, &settings, &ToolId::Grok).unwrap();
    let config = std::fs::read_to_string(ctx.grok_home.join("config.toml")).unwrap();
    assert!(config.contains("https://api.x.test/v1"), "{config}");
    assert!(!config.contains("/gw/grok"), "{config}");
}

/// Codex：走直连模式自己的切换流程，托管供应商进出列表，断开时切回原来的供应商。
#[test]
fn codex_enable_switches_to_managed_gateway_profile_and_disable_switches_back() {
    let fixture = fixture(57395);
    let ctx = &fixture.ctx;
    std::fs::create_dir_all(&ctx.codex_home).unwrap();
    let mut direct = codex_plus_core::provider_import::pool_relay_profile(
        "直连",
        "https://api.direct.test/v1",
        "sk-direct",
        RelayProtocol::Responses,
        "gpt-direct",
        "gpt-direct",
        &[],
    )
    .unwrap();
    direct.id = "direct".into();
    direct.relay_mode = RelayMode::PureApi;
    codex_plus_core::relay_config::normalize_relay_profile_for_storage(&mut direct).unwrap();
    let mut seeded = BackendSettings::default();
    seeded.relay_profiles_enabled = true;
    seeded.relay_profiles = vec![direct];
    seeded.active_relay_id = "direct".into();
    codex_plus_core::relay_switch::switch_relay_profile_in_home(
        &ctx.settings,
        &ctx.codex_home,
        seeded,
        "",
    )
    .unwrap();
    let config = || std::fs::read_to_string(ctx.codex_home.join("config.toml")).unwrap();
    assert!(config().contains("api.direct.test"), "{}", config());

    let gateway = enable_binding(ctx, &ToolId::Codex, binding()).unwrap();
    let saved = gateway.binding(&ToolId::Codex).unwrap();
    assert_eq!(saved.restore.codex_previous_relay_id, "direct");
    let settings = ctx.settings.load().unwrap();
    assert_eq!(settings.active_relay_id, "codex-plus-gateway");
    assert!(
        config().contains("http://127.0.0.1:57395/gw/codex/v1"),
        "{}",
        config()
    );
    assert!(
        settings
            .relay_profiles
            .iter()
            .any(|profile| profile.id == "direct"),
        "原来的供应商还在"
    );
    assert_eq!(
        codex_plus_core::gateway::drift::check(ctx, &ToolId::Codex),
        None,
        "刚接入不算被改"
    );

    // 池变了再写一次：仍在网关上，回填的是托管供应商自己。
    refresh_enabled(ctx).unwrap();
    assert_eq!(
        ctx.settings.load().unwrap().active_relay_id,
        "codex-plus-gateway"
    );

    disable_binding(ctx, &settings, &ToolId::Codex).unwrap();
    let settings = ctx.settings.load().unwrap();
    assert_eq!(settings.active_relay_id, "direct");
    assert!(
        !settings
            .relay_profiles
            .iter()
            .any(|profile| profile.id == "codex-plus-gateway"),
        "托管供应商已删除"
    );
    assert!(config().contains("api.direct.test"), "{}", config());
    assert!(!config().contains("/gw/codex"), "{}", config());

    // 在 Codex 供应商页直接切走：绑定随之断开。
    enable_binding(ctx, &ToolId::Codex, binding()).unwrap();
    note_codex_switched(&ctx.gateway, "direct", "codex-plus-gateway").unwrap();
    assert!(
        !ctx.gateway
            .load()
            .unwrap()
            .binding(&ToolId::Codex)
            .unwrap()
            .enabled
    );
    // 托管供应商还在列表里：在 Codex 供应商页选回它，等于重新接入。
    note_codex_switched(&ctx.gateway, "codex-plus-gateway", "direct").unwrap();
    let saved = ctx.gateway.load().unwrap();
    let binding = saved.binding(&ToolId::Codex).unwrap();
    assert!(binding.enabled);
    assert_eq!(binding.restore.codex_previous_relay_id, "direct");
}

#[test]
fn codex_connection_generation_tracks_connection_writes_without_catalog_noise() {
    use codex_plus_core::gateway::connection_generation;

    let fixture = fixture(57395);
    let ctx = &fixture.ctx;
    seed_direct_with_user_root_settings(ctx);
    assert_eq!(connection_generation::read(&ctx.codex_home).unwrap(), "");
    enable_binding(ctx, &ToolId::Codex, binding()).unwrap();
    let first = connection_generation::read(&ctx.codex_home).unwrap();
    uuid::Uuid::parse_str(&first).unwrap();

    refresh_enabled(ctx).unwrap();
    assert_eq!(connection_generation::read(&ctx.codex_home).unwrap(), first);
    let mut changed_model = binding();
    changed_model.model = "deepseek-v4-flash".into();
    enable_binding(ctx, &ToolId::Codex, changed_model.clone()).unwrap();
    assert_eq!(connection_generation::read(&ctx.codex_home).unwrap(), first);

    let mut moved = ctx.clone();
    moved.port += 1;
    assert_eq!(reapply_if_port_changed(&moved).unwrap(), 1);
    let port_generation = connection_generation::read(&ctx.codex_home).unwrap();
    assert_ne!(port_generation, first);

    let path = ctx.codex_home.join("config.toml");
    let live = std::fs::read_to_string(&path).unwrap();
    std::fs::write(&path, live.replace("/gw/codex/v1", "/external/v1")).unwrap();
    enable_binding(&moved, &ToolId::Codex, changed_model).unwrap();
    let restored = connection_generation::read(&ctx.codex_home).unwrap();
    assert_ne!(restored, port_generation);

    assert_eq!(codex_plus_core::gateway::apply::reapply_enabled(&moved).unwrap(), 1);
    let reapply = connection_generation::read(&ctx.codex_home).unwrap();
    assert_ne!(reapply, restored);
    assert_eq!(connection_generation::read(&fixture._temp.path().join("other-home")).unwrap(), "");
}

#[test]
fn codex_connection_generation_serializes_concurrent_publications() {
    use codex_plus_core::gateway::connection_generation;

    let temp = tempfile::tempdir().unwrap();
    let threads: Vec<_> = (0..8).map(|_| {
        let home = temp.path().to_path_buf();
        std::thread::spawn(move || connection_generation::publish(&home).unwrap())
    }).collect();
    let generations: std::collections::HashSet<_> =
        threads.into_iter().map(|thread| thread.join().unwrap()).collect();
    assert_eq!(generations.len(), 8);
    assert!(generations.contains(&connection_generation::read(temp.path()).unwrap()));
}

#[test]
fn codex_connection_generation_allows_reconnect_from_invalid_external_config() {
    use codex_plus_core::gateway::connection_generation;

    let fixture = fixture(57395);
    let ctx = &fixture.ctx;
    seed_direct_with_user_root_settings(ctx);
    enable_binding(ctx, &ToolId::Codex, binding()).unwrap();
    let first = connection_generation::read(&ctx.codex_home).unwrap();
    std::fs::write(ctx.codex_home.join("config.toml"), "model_provider = [").unwrap();
    enable_binding(ctx, &ToolId::Codex, binding()).unwrap();
    assert_ne!(connection_generation::read(&ctx.codex_home).unwrap(), first);
    assert!(codex_config(ctx).contains("/gw/codex/v1"));
}

#[test]
fn codex_connection_generation_waits_for_explicit_reconnect_publication() {
    use codex_plus_core::gateway::connection_generation;

    let fixture = fixture(57395);
    let ctx = &fixture.ctx;
    seed_direct_with_user_root_settings(ctx);
    enable_binding(ctx, &ToolId::Codex, binding()).unwrap();
    let first = connection_generation::read(&ctx.codex_home).unwrap();
    std::fs::write(ctx.codex_home.join("config.toml"), "model_provider = [").unwrap();
    let (_, changed) = codex_plus_core::gateway::apply::enable_binding_deferred(ctx, &ToolId::Codex, binding()).unwrap();
    assert!(changed);
    assert!(codex_config(ctx).contains("/gw/codex/v1"));
    assert_eq!(connection_generation::read(&ctx.codex_home).unwrap(), first);
    let second = connection_generation::publish(&ctx.codex_home).unwrap();
    assert_ne!(second, first);
    let (_, changed) = codex_plus_core::gateway::apply::enable_binding_deferred(ctx, &ToolId::Codex, binding()).unwrap();
    assert!(!changed);
    assert_eq!(connection_generation::read(&ctx.codex_home).unwrap(), second);
    assert_ne!(connection_generation::publish(&ctx.codex_home).unwrap(), second);
}

#[test]
fn codex_token_rotation_defers_generation_until_helper_is_ready() {
    use codex_plus_core::gateway::connection_generation;

    let fixture = fixture(57395);
    let ctx = &fixture.ctx;
    seed_direct_with_user_root_settings(ctx);
    let before = enable_binding(ctx, &ToolId::Codex, binding()).unwrap();
    let old_token = &before.binding(&ToolId::Codex).unwrap().token;
    let generation = connection_generation::read(&ctx.codex_home).unwrap();

    let (saved, changed) = codex_plus_core::gateway::apply::rotate_binding_token(ctx, &ToolId::Codex).unwrap();
    let new_token = &saved.binding(&ToolId::Codex).unwrap().token;
    assert_ne!(new_token, old_token);
    assert!(changed);
    assert!(codex_config(ctx).contains(new_token));
    assert_eq!(connection_generation::read(&ctx.codex_home).unwrap(), generation);
    assert_ne!(connection_generation::publish(&ctx.codex_home).unwrap(), generation);
}

#[test]
fn codex_catalog_keeps_single_provider_qualified_default_grouped_once() {
    let fixture = fixture(57394);
    let ctx = &fixture.ctx;
    std::fs::create_dir_all(&ctx.codex_home).unwrap();
    let mut seeded = BackendSettings::default();
    seeded.relay_profiles_enabled = true;
    ctx.settings.save(&seeded).unwrap();
    let mut selected = binding();
    selected.model = "deepseek/deepseek-v4-pro".into();
    enable_binding(ctx, &ToolId::Codex, selected).unwrap();

    let catalog = codex_catalog(ctx);
    let models = catalog["models"].as_array().unwrap();
    let matching: Vec<_> = models.iter().filter(|item| {
        matches!(item["slug"].as_str(), Some("deepseek/deepseek-v4-pro" | "deepseek-v4-pro"))
            && item["visibility"] == "list"
    }).collect();
    assert_eq!(matching.len(), 1, "{matching:?}");
    assert_eq!(matching[0]["slug"], "deepseek/deepseek-v4-pro");
    assert_eq!(matching[0]["codex_plus_group_id"], "deepseek");
    assert_eq!(matching[0]["codex_plus_group"], "DeepSeek");
    // 裸名另有一份隐藏条目：选择器里不重复，spawn_agent 指定裸名也认得（#3179）。
    let alias = models
        .iter()
        .find(|item| item["slug"] == "deepseek-v4-pro")
        .expect("bare alias in catalog");
    assert_eq!(alias["visibility"], "hide");
    assert_eq!(alias["codex_plus_group_id"], "deepseek");
}

#[test]
fn codex_catalog_preserves_selected_and_legacy_default_models() {
    let _state = crate::common::IsolatedTestState::new();
    for (model, with_selection) in [
        ("deepseek/deepseek-v4-pro", true),
        ("deepseek/deepseek-v4-pro", false),
        ("deepseek-v4-pro", false),
    ] {
        let fixture = fixture(57394);
        let ctx = &fixture.ctx;
        std::fs::create_dir_all(&ctx.codex_home).unwrap();
        ctx.settings
            .save(&BackendSettings {
                relay_profiles_enabled: true,
                ..BackendSettings::default()
            })
            .unwrap();
        set_provider_metadata(
            &ctx.gateway,
            "deepseek",
            &json!({
                "deepseek-v4-pro": {
                    "display_name": "Private DeepSeek",
                    "supported_reasoning_levels": [{"effort": "low"}, {"effort": "high"}],
                    "default_reasoning_level": "high"
                }
            })
            .to_string(),
        )
        .unwrap();
        let (_, other) = create_provider(
            &ctx.gateway,
            &ProviderInput {
                name: "Other".into(),
                model: "other-model".into(),
                model_list: "other-model".into(),
                ..deepseek_input()
            },
            "",
            None,
        )
        .unwrap();
        let mut selected = binding();
        selected.model = model.into();
        if with_selection {
            selected.default_model_selection = Some(DefaultModelSelection {
                provider_id: "deepseek".into(),
                upstream_model: "deepseek-v4-pro".into(),
                provider_source: "preset:deepseek".into(),
                provider_removed: false,
            });
        }
        let gateway = enable_binding(ctx, &ToolId::Codex, selected).unwrap();
        let binding = gateway.binding(&ToolId::Codex).unwrap();
        let expected = codex_plus_core::gateway::route::codex_binding_models(&gateway, binding);
        assert_eq!(
            codex_plus_core::gateway::server::exposed_models(&gateway, &ToolId::Codex),
            expected
        );

        let catalog = codex_catalog(ctx);
        let models = catalog["models"].as_array().unwrap();
        // 隐藏条目（固定默认模型的裸名别名，#3179）不进 /v1/models，只比对选择器里看得到的。
        let slugs: Vec<_> = models
            .iter()
            .filter(|entry| entry["visibility"] == "list")
            .map(|entry| entry["slug"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(slugs, expected, "{model}, selection={with_selection}");
        let matching: Vec<_> = models
            .iter()
            .filter(|entry| {
                matches!(
                    entry["slug"].as_str(),
                    Some("deepseek/deepseek-v4-pro" | "deepseek-v4-pro")
                ) && entry["visibility"] == "list"
            })
            .collect();
        assert_eq!(matching.len(), 1, "{model}, selection={with_selection}");
        assert_eq!(matching[0]["slug"], model);
        assert_eq!(matching[0]["codex_plus_group_id"], "deepseek");
        assert_eq!(matching[0]["codex_plus_group"], "DeepSeek");
        assert_eq!(matching[0]["display_name"], "Private DeepSeek");
        assert_eq!(matching[0]["default_reasoning_level"], "high");
        assert_eq!(models[0]["slug"], model);
        let other_model = models
            .iter()
            .find(|entry| entry["slug"] == "other-model")
            .unwrap();
        assert_eq!(other_model["codex_plus_group_id"], other);
    }
}

#[test]
fn pinned_default_survives_a_new_provider_and_bare_default_keeps_its_meaning() {
    use codex_plus_core::gateway::route::{codex_pool_models, resolve_plan};

    let fixture = fixture(57394);
    let mut gateway = fixture.ctx.gateway.load().unwrap();
    let mut selected = binding();
    selected.enabled = true;
    selected.model = "deepseek/deepseek-v4-pro".into();
    gateway.bindings.insert("codex".into(), selected.clone());

    let models = codex_pool_models(&gateway, &selected);
    assert!(models.contains(&selected.model));
    assert!(!models.contains(&"deepseek-v4-pro".to_string()));

    let mut mirror = gateway.providers[0].clone();
    mirror.relay.id = "mirror".into();
    gateway.providers.push(mirror);
    gateway.auto_models = true;
    let models = codex_pool_models(&gateway, &selected);
    assert!(models.contains(&selected.model));
    assert!(models.contains(&"mirror/deepseek-v4-pro".to_string()));
    assert!(models.contains(&"deepseek-v4-pro".to_string()));
    let pinned = resolve_plan(&gateway, &ToolId::Codex, &selected.model, None).unwrap();
    assert_eq!(pinned.candidates.len(), 1);
    assert_eq!(pinned.candidates[0].relay.id, "deepseek");
    let bare = resolve_plan(&gateway, &ToolId::Codex, "deepseek-v4-pro", None).unwrap();
    assert_eq!(bare.candidates.len(), 2);

    gateway.auto_models = false;
    assert!(!codex_pool_models(&gateway, &selected).contains(&"deepseek-v4-pro".to_string()));
    let bare = resolve_plan(&gateway, &ToolId::Codex, "deepseek-v4-pro", None).unwrap();
    assert_eq!(bare.candidates.len(), 2);

    selected.model = "deepseek-v4-pro".into();
    gateway.providers.pop();
    let models = codex_pool_models(&gateway, &selected);
    assert!(models.contains(&"deepseek-v4-pro".to_string()));
    assert!(!models.contains(&"deepseek/deepseek-v4-pro".to_string()));
}

#[test]
fn selected_provider_default_rejects_a_later_native_name_collision() {
    use codex_plus_core::gateway::route::{preview_plan, resolve_plan};

    let fixture = fixture(57394);
    let mut gateway = fixture.ctx.gateway.load().unwrap();
    let mut selected = serde_json::to_value(binding()).unwrap();
    selected["enabled"] = json!(true);
    selected["model"] = json!("deepseek/deepseek-v4-pro");
    selected["defaultModelSelection"] = json!({
        "providerId": "deepseek",
        "upstreamModel": "deepseek-v4-pro",
        "providerSource": "preset:deepseek"
    });
    let selected: AgentBinding = serde_json::from_value(selected).unwrap();
    gateway.bindings.insert("codex".into(), selected.clone());

    let before = resolve_plan(&gateway, &ToolId::Codex, &selected.model, None).unwrap();
    assert_eq!(before.candidates[0].relay.id, "deepseek");
    assert_eq!(before.candidates[0].upstream_model, "deepseek-v4-pro");

    let mut other = gateway.providers[0].clone();
    other.relay.id = "other".into();
    other.relay.model = selected.model.clone();
    other.relay.model_list = selected.model.clone();
    gateway.providers.push(other);

    let error = resolve_plan(&gateway, &ToolId::Codex, &selected.model, None)
        .expect_err("明确选择的默认模型不能被同名原生模型静默改派");
    assert!(error.to_string().contains("冲突"), "{error:#}");
    assert!(preview_plan(&gateway, &ToolId::Codex, &selected.model, None).is_err());

    let mut legacy = serde_json::to_value(selected).unwrap();
    legacy.as_object_mut().unwrap().remove("defaultModelSelection");
    let legacy: AgentBinding = serde_json::from_value(legacy).unwrap();
    gateway.bindings.insert("codex".into(), legacy);
    let native = resolve_plan(&gateway, &ToolId::Codex, "deepseek/deepseek-v4-pro", None)
        .unwrap();
    assert_eq!(native.candidates[0].relay.id, "other");
    assert_eq!(native.candidates[0].upstream_model, "deepseek/deepseek-v4-pro");
}

#[test]
fn selected_provider_default_rejects_an_existing_collision_before_writing() {
    let fixture = fixture(57394);
    let ctx = &fixture.ctx;
    std::fs::create_dir_all(&ctx.codex_home).unwrap();
    enable_binding(ctx, &ToolId::Codex, binding()).unwrap();
    let config_before = std::fs::read_to_string(ctx.codex_home.join("config.toml")).unwrap();
    let binding_before = ctx.gateway.load().unwrap().binding(&ToolId::Codex).unwrap().clone();

    ctx.gateway.update(|gateway| {
        let mut other = gateway.providers[0].clone();
        other.relay.id = "other".into();
        other.relay.model = "deepseek/deepseek-v4-pro".into();
        other.relay.model_list = other.relay.model.clone();
        gateway.providers.push(other);
        Ok(())
    }).unwrap();
    let mut selected = serde_json::to_value(binding_before.clone()).unwrap();
    selected["model"] = json!("deepseek/deepseek-v4-pro");
    selected["defaultModelSelection"] = json!({
        "providerId": "deepseek",
        "upstreamModel": "deepseek-v4-pro",
        "providerSource": "preset:deepseek"
    });
    let error = enable_binding(ctx, &ToolId::Codex, serde_json::from_value(selected).unwrap())
        .expect_err("不能保存有歧义的默认模型");
    assert!(error.to_string().contains("冲突"), "{error:#}");
    assert_eq!(std::fs::read_to_string(ctx.codex_home.join("config.toml")).unwrap(), config_before);
    assert_eq!(ctx.gateway.load().unwrap().binding(&ToolId::Codex).unwrap(), &binding_before);
}

#[test]
fn unavailable_selected_default_falls_back_but_explicit_request_stays_pinned() {
    use codex_plus_core::gateway::route::resolve_plan;
    use codex_plus_core::gateway::store::UnknownModelPolicy;

    let fixture = fixture(57394);
    let mut gateway = fixture.ctx.gateway.load().unwrap();
    let mut selected = serde_json::to_value(binding()).unwrap();
    selected["enabled"] = json!(true);
    selected["model"] = json!("deepseek/deepseek-v4-pro");
    selected["defaultModelSelection"] = json!({
        "providerId": "deepseek",
        "upstreamModel": "deepseek-v4-pro",
        "providerSource": "preset:deepseek"
    });
    let mut selected: AgentBinding = serde_json::from_value(selected).unwrap();
    let mut mirror = gateway.providers[0].clone();
    mirror.relay.id = "mirror".into();
    gateway.providers.push(mirror);
    gateway.providers[0].enabled = false;
    gateway.bindings.insert("codex".into(), selected.clone());
    assert!(resolve_plan(&gateway, &ToolId::Codex, &selected.model, None).is_err());
    for model in ["", "unknown"] {
        let plan = resolve_plan(&gateway, &ToolId::Codex, model, None).unwrap();
        assert_eq!(plan.candidates[0].relay.id, "mirror");
        assert_eq!(plan.candidates[0].upstream_model, "deepseek-v4-pro");
    }
    let mut conflicting_fallback = gateway.clone();
    codex_plus_core::relay_config::set_relay_profile_model(
        &mut conflicting_fallback.providers[1].relay,
        &selected.model,
    ).unwrap();
    conflicting_fallback.providers[1].relay.model_list = format!("{}\nsafe-model", selected.model);
    let plan = resolve_plan(&conflicting_fallback, &ToolId::Codex, "", None).unwrap();
    assert_eq!(plan.candidates[0].relay.id, "mirror");
    assert_eq!(plan.candidates[0].upstream_model, "safe-model");

    selected.unknown_model = UnknownModelPolicy::Passthrough;
    gateway.bindings.insert("codex".into(), selected.clone());
    let plan = resolve_plan(&gateway, &ToolId::Codex, "unknown", None).unwrap();
    assert_eq!(plan.candidates[0].relay.id, "mirror");
    assert_eq!(plan.candidates[0].upstream_model, "unknown");

    gateway.providers[0].enabled = true;
    selected.pool_exclude.push("deepseek".into());
    gateway.bindings.insert("codex".into(), selected.clone());
    assert!(resolve_plan(&gateway, &ToolId::Codex, &selected.model, None).is_err());
    assert_eq!(
        resolve_plan(&gateway, &ToolId::Codex, "", None).unwrap().candidates[0].relay.id,
        "mirror"
    );

    selected.pool_exclude.clear();
    gateway.providers[0].source = "extension:replacement".into();
    gateway.bindings.insert("codex".into(), selected.clone());
    assert!(resolve_plan(&gateway, &ToolId::Codex, &selected.model, None).is_err());
    assert_eq!(
        resolve_plan(&gateway, &ToolId::Codex, "", None).unwrap().candidates[0].relay.id,
        "deepseek"
    );
    gateway.providers[0].source = "preset:deepseek".into();
    assert_eq!(
        resolve_plan(&gateway, &ToolId::Codex, "", None).unwrap().candidates[0].relay.id,
        "deepseek"
    );
}

#[test]
fn enabled_selected_default_refreshes_after_a_native_name_collision() {
    use codex_plus_core::gateway::route::{preview_plan, resolve_plan};
    use codex_plus_core::gateway::store::UnknownModelPolicy;

    let _state = crate::common::IsolatedTestState::new();
    let fixture = fixture(57394);
    let ctx = &fixture.ctx;
    let mut selected = binding();
    selected.model = "deepseek/deepseek-v4-pro[1M]".into();
    selected.context_window = None;
    selected.default_model_selection = Some(DefaultModelSelection {
        provider_id: "deepseek".into(),
        upstream_model: "deepseek-v4-pro".into(),
        provider_source: "preset:deepseek".into(),
        provider_removed: false,
    });
    enable_binding(ctx, &ToolId::Claude, selected).unwrap();
    assert_eq!(read_settings_json(ctx)["env"]["CLAUDE_CODE_MAX_CONTEXT_TOKENS"], "1000000");

    create_provider(
        &ctx.gateway,
        &ProviderInput {
            name: "Native".into(),
            model: "deepseek/deepseek-v4-pro".into(),
            model_list: "deepseek/deepseek-v4-pro".into(),
            ..deepseek_input()
        },
        "preset:native",
        None,
    ).unwrap();
    assert_eq!(refresh_enabled(ctx).unwrap(), 1);
    let settings = read_settings_json(ctx);
    assert_eq!(settings["env"]["ANTHROPIC_MODEL"], "deepseek-v4-pro");
    assert!(settings["env"].get("CLAUDE_CODE_MAX_CONTEXT_TOKENS").is_none());
    let mut gateway = ctx.gateway.load().unwrap();
    assert!(gateway.provider("deepseek").unwrap().enabled);
    for policy in [UnknownModelPolicy::MapToDefault, UnknownModelPolicy::Passthrough] {
        gateway.bindings.get_mut("claude").unwrap().unknown_model = policy.clone();
        for plan in [resolve_plan, preview_plan] {
            for requested in ["", "unknown"] {
                let routed = plan(&gateway, &ToolId::Claude, requested, None).unwrap();
                assert_eq!(routed.candidates[0].relay.id, "deepseek");
                let expected = if requested == "unknown" && policy == UnknownModelPolicy::Passthrough {
                    "unknown"
                } else {
                    "deepseek-v4-pro"
                };
                assert_eq!(routed.candidates[0].upstream_model, expected);
            }
            assert!(plan(&gateway, &ToolId::Claude, "deepseek/deepseek-v4-pro", None).is_err());
        }
    }

    let mut saved = ctx.gateway.load().unwrap().binding(&ToolId::Claude).unwrap().clone();
    assert_eq!(saved.model, "deepseek/deepseek-v4-pro[1M]");
    saved.context_window = Some(123_456);
    enable_binding(ctx, &ToolId::Claude, saved).unwrap();
    assert_eq!(read_settings_json(ctx)["env"]["CLAUDE_CODE_MAX_CONTEXT_TOKENS"], "123456");

    let mut saved = ctx.gateway.load().unwrap().binding(&ToolId::Claude).unwrap().clone();
    saved.context_window = None;
    enable_binding(ctx, &ToolId::Claude, saved).unwrap();
    delete_provider(&ctx.gateway, "native").unwrap();
    assert_eq!(refresh_enabled(ctx).unwrap(), 1);
    let saved = ctx.gateway.load().unwrap().binding(&ToolId::Claude).unwrap().clone();
    assert_eq!(saved.model, "deepseek/deepseek-v4-pro[1M]");
    assert_eq!(read_settings_json(ctx)["env"]["ANTHROPIC_MODEL"], "deepseek/deepseek-v4-pro");
    assert_eq!(read_settings_json(ctx)["env"]["CLAUDE_CODE_MAX_CONTEXT_TOKENS"], "1000000");
    let restored = resolve_plan(&ctx.gateway.load().unwrap(), &ToolId::Claude, "", None).unwrap();
    assert_eq!(restored.candidates[0].relay.id, "deepseek");
}

#[test]
fn disabled_selected_default_refreshes_and_recovers_when_enabled() {
    use codex_plus_core::gateway::route::resolve_plan;

    let _state = crate::common::IsolatedTestState::new();
    let fixture = fixture(57394);
    let ctx = &fixture.ctx;
    create_provider(
        &ctx.gateway,
        &ProviderInput { name: "Mirror".into(), ..deepseek_input() },
        "preset:mirror",
        None,
    ).unwrap();
    let mut selected = binding();
    selected.model = "deepseek/deepseek-v4-pro[1M]".into();
    selected.default_model_selection = Some(DefaultModelSelection {
        provider_id: "deepseek".into(),
        upstream_model: "deepseek-v4-pro".into(),
        provider_source: "preset:deepseek".into(),
        provider_removed: false,
    });
    enable_binding(ctx, &ToolId::Claude, selected).unwrap();

    set_provider_enabled(&ctx.gateway, "deepseek", false).unwrap();
    assert_eq!(refresh_enabled(ctx).unwrap(), 1);
    assert_eq!(read_settings_json(ctx)["env"]["ANTHROPIC_MODEL"], "deepseek-v4-pro");
    let saved = ctx.gateway.load().unwrap().binding(&ToolId::Claude).unwrap().clone();
    assert_eq!(saved.model, "deepseek/deepseek-v4-pro[1M]");
    assert!(resolve_plan(&ctx.gateway.load().unwrap(), &ToolId::Claude, &saved.model, None).is_err());
    assert_eq!(codex_plus_core::gateway::apply::reapply_enabled(ctx).unwrap(), 1);

    let mut invalid = saved.clone();
    invalid.model = "missing/other-model".into();
    invalid.default_model_selection = Some(DefaultModelSelection {
        provider_id: "missing".into(),
        upstream_model: "other-model".into(),
        provider_source: "preset:missing".into(),
        provider_removed: false,
    });
    assert!(enable_binding(ctx, &ToolId::Claude, invalid).is_err());
    enable_binding(ctx, &ToolId::Claude, saved).unwrap();

    ctx.gateway.update(|gateway| {
        let mirror = gateway.providers.iter_mut().find(|provider| provider.relay.id == "mirror").unwrap();
        codex_plus_core::relay_config::set_relay_profile_model(&mut mirror.relay, "deepseek/deepseek-v4-pro")?;
        mirror.relay.model_list = "deepseek/deepseek-v4-pro".into();
        Ok(())
    }).unwrap();
    assert_eq!(refresh_enabled(ctx).unwrap(), 1);
    assert_eq!(read_settings_json(ctx)["env"]["ANTHROPIC_MODEL"], "mirror/deepseek/deepseek-v4-pro");
    let gateway = ctx.gateway.load().unwrap();
    for model in ["", "unknown"] {
        let plan = resolve_plan(&gateway, &ToolId::Claude, model, None).unwrap();
        assert_eq!(plan.candidates[0].relay.id, "mirror");
        assert_eq!(plan.candidates[0].upstream_model, "deepseek/deepseek-v4-pro");
    }
    assert!(resolve_plan(&gateway, &ToolId::Claude, "deepseek/deepseek-v4-pro", None).is_err());
    ctx.gateway.update(|gateway| {
        let mirror = gateway.providers.iter_mut().find(|provider| provider.relay.id == "mirror").unwrap();
        codex_plus_core::relay_config::set_relay_profile_model(&mut mirror.relay, "deepseek-v4-pro")?;
        mirror.relay.model_list = "deepseek-v4-pro\ndeepseek-v4-flash".into();
        Ok(())
    }).unwrap();

    set_provider_enabled(&ctx.gateway, "deepseek", true).unwrap();
    assert_eq!(refresh_enabled(ctx).unwrap(), 1);
    assert_eq!(
        read_settings_json(ctx)["env"]["ANTHROPIC_MODEL"],
        "deepseek/deepseek-v4-pro"
    );
    let plan = resolve_plan(&ctx.gateway.load().unwrap(), &ToolId::Claude, "", None).unwrap();
    assert_eq!(plan.candidates[0].relay.id, "deepseek");
}

#[test]
fn selected_provider_survives_default_changes_and_rejects_later_conflicts() {
    use codex_plus_core::gateway::route::{claude_alias, resolve_plan};

    let fixture = fixture(57394);
    let ctx = &fixture.ctx;
    std::fs::create_dir_all(&ctx.codex_home).unwrap();
    create_provider(
        &ctx.gateway,
        &ProviderInput { name: "Mirror".into(), ..deepseek_input() },
        "preset:mirror",
        None,
    ).unwrap();
    let mut first = binding();
    first.model = "deepseek/deepseek-v4-pro[1M]".into();
    first.default_model_selection = Some(DefaultModelSelection {
        provider_id: "deepseek".into(),
        upstream_model: "deepseek-v4-pro[1M]".into(),
        provider_source: "preset:deepseek".into(),
        provider_removed: false,
    });
    let saved = enable_binding(ctx, &ToolId::Codex, first).unwrap();
    assert_eq!(
        saved.binding(&ToolId::Codex).unwrap().default_model_selection.as_ref().unwrap().upstream_model,
        "deepseek-v4-pro"
    );
    // 模拟从没有历史记录的 #2975 旧版本升级。
    ctx.gateway.update(|gateway| {
        let binding = gateway.bindings.get_mut("codex").unwrap();
        binding.model_selections.clear();
        binding.default_model_selection.as_mut().unwrap().upstream_model = "deepseek-v4-pro[1M]".into();
        Ok(())
    }).unwrap();
    let old = ctx.gateway.load().unwrap();
    assert_eq!(
        resolve_plan(&old, &ToolId::Codex, "deepseek/deepseek-v4-pro", None).unwrap().candidates[0].upstream_model,
        "deepseek-v4-pro"
    );
    let mut next = ctx.gateway.load().unwrap().binding(&ToolId::Codex).unwrap().clone();
    next.model = "mirror/deepseek-v4-pro".into();
    next.default_model_selection = Some(DefaultModelSelection {
        provider_id: "mirror".into(),
        upstream_model: "deepseek-v4-pro".into(),
        provider_source: "preset:mirror".into(),
        provider_removed: false,
    });
    next.model_selections.clear(); // 界面传回的历史不能覆盖服务端记录。
    enable_binding(ctx, &ToolId::Codex, next).unwrap();

    let gateway = ctx.gateway.load().unwrap();
    for requested in ["deepseek/deepseek-v4-pro", &claude_alias("deepseek/deepseek-v4-pro")] {
        let plan = resolve_plan(&gateway, &ToolId::Codex, requested, None).unwrap();
        assert_eq!(plan.candidates[0].relay.id, "deepseek");
        assert_eq!(plan.candidates[0].upstream_model, "deepseek-v4-pro");
    }
    assert_eq!(
        resolve_plan(&gateway, &ToolId::Codex, "", None).unwrap().candidates[0].relay.id,
        "mirror"
    );
    let mut conflict = gateway.clone();
    let mut other = conflict.providers[1].clone();
    other.relay.id = "native".into();
    other.relay.model = "deepseek/deepseek-v4-pro".into();
    other.relay.model_list = other.relay.model.clone();
    conflict.providers.push(other);
    assert!(resolve_plan(&conflict, &ToolId::Codex, "deepseek/deepseek-v4-pro", None).is_err());
    for change in ["disabled", "excluded", "source"] {
        let mut changed = gateway.clone();
        match change {
            "disabled" => changed.providers[0].enabled = false,
            "excluded" => changed.bindings.get_mut("codex").unwrap().pool_exclude.push("deepseek".into()),
            _ => changed.providers[0].source = "extension:replacement".into(),
        }
        assert!(resolve_plan(&changed, &ToolId::Codex, "deepseek/deepseek-v4-pro", None).is_err(), "{change}");
    }
    let mut legacy_gateway = gateway.clone();
    legacy_gateway.bindings.get_mut("codex").unwrap().unknown_model =
        codex_plus_core::gateway::store::UnknownModelPolicy::Passthrough;
    let legacy = resolve_plan(&legacy_gateway, &ToolId::Codex, "old/deepseek-v4-pro", None).unwrap();
    assert_eq!(legacy.candidates.len(), 2, "未登记的旧限定名仍按原规则回退");
}

#[test]
fn failed_config_write_keeps_previous_default_binding() {
    let fixture = fixture(57394);
    let ctx = &fixture.ctx;
    std::fs::create_dir_all(&ctx.codex_home).unwrap();
    create_provider(
        &ctx.gateway,
        &ProviderInput { name: "Mirror".into(), ..deepseek_input() },
        "preset:mirror",
        None,
    ).unwrap();
    enable_binding(ctx, &ToolId::Codex, binding()).unwrap();
    let before = ctx.gateway.load().unwrap().binding(&ToolId::Codex).unwrap().clone();
    let config_before = std::fs::read_to_string(ctx.codex_home.join("config.toml")).unwrap();
    let mut settings = ctx.settings.load().unwrap();
    settings.relay_profiles_enabled = false;
    ctx.settings.save(&settings).unwrap();
    let mut next = before.clone();
    next.model = "mirror/deepseek-v4-pro".into();
    next.default_model_selection = Some(DefaultModelSelection {
        provider_id: "mirror".into(),
        upstream_model: "deepseek-v4-pro".into(),
        provider_source: "preset:mirror".into(),
        provider_removed: false,
    });
    assert!(enable_binding(ctx, &ToolId::Codex, next).is_err());
    let after = ctx.gateway.load().unwrap().binding(&ToolId::Codex).unwrap().clone();
    assert_eq!(after, before);
    assert_eq!(std::fs::read_to_string(ctx.codex_home.join("config.toml")).unwrap(), config_before);
}

#[test]
fn grok_backup_failure_retains_staged_identity_and_previous_default() {
    use codex_plus_core::gateway::route::resolve_plan;

    let fixture = fixture(57394);
    let ctx = &fixture.ctx;
    create_provider(
        &ctx.gateway,
        &ProviderInput { name: "Mirror".into(), ..deepseek_input() },
        "preset:mirror",
        None,
    ).unwrap();
    enable_binding(ctx, &ToolId::Grok, binding()).unwrap();
    let before = ctx.gateway.load().unwrap().binding(&ToolId::Grok).unwrap().clone();
    let config_path = ctx.grok_home.join("config.toml");
    let live_before = "model = \"manual\"\n";
    std::fs::write(&config_path, live_before).unwrap();

    let mut broken_ctx = ctx.clone();
    broken_ctx.backup_root = fixture._temp.path().join("backup-is-a-file");
    std::fs::write(&broken_ctx.backup_root, "not a directory").unwrap();
    let selection = DefaultModelSelection {
        provider_id: "mirror".into(),
        upstream_model: "deepseek-v4-pro".into(),
        provider_source: "preset:mirror".into(),
        provider_removed: false,
    };
    let mut next = before.clone();
    next.model = "mirror/deepseek-v4-pro".into();
    next.default_model_selection = Some(selection.clone());
    let error = enable_binding(&broken_ctx, &ToolId::Grok, next).unwrap_err();
    assert!(format!("{error:#}").contains("无法创建目录"), "{error:#}");
    assert!(
        error.chain().any(|cause| cause.downcast_ref::<std::io::Error>().is_some()),
        "{error:#}"
    );

    let gateway = ctx.gateway.load().unwrap();
    let mut expected = before;
    expected.model_selections.push(selection);
    assert_eq!(gateway.binding(&ToolId::Grok).unwrap(), &expected);
    assert_eq!(std::fs::read_to_string(&config_path).unwrap(), live_before);
    assert!(
        codex_plus_core::gateway::server::exposed_models(&gateway, &ToolId::Grok)
            .iter()
            .any(|model| model == "mirror/deepseek-v4-pro")
    );
    assert_eq!(
        resolve_plan(&gateway, &ToolId::Grok, "mirror/deepseek-v4-pro", None)
            .unwrap()
            .candidates[0]
            .relay
            .id,
        "mirror"
    );
}

#[test]
fn concurrent_model_saves_keep_client_config_and_binding_in_sync() {
    use std::sync::{Arc, Barrier};

    let fixture = fixture(57394);
    let ctx = &fixture.ctx;
    std::fs::create_dir_all(&ctx.codex_home).unwrap();
    create_provider(
        &ctx.gateway,
        &ProviderInput { name: "Mirror".into(), ..deepseek_input() },
        "preset:mirror",
        None,
    ).unwrap();
    enable_binding(ctx, &ToolId::Codex, binding()).unwrap();
    let start = Arc::new(Barrier::new(3));
    std::thread::scope(|scope| {
        let mut workers = Vec::new();
        for (id, source) in [("deepseek", "preset:deepseek"), ("mirror", "preset:mirror")] {
            let start = Arc::clone(&start);
            let ctx = ctx.clone();
            workers.push(scope.spawn(move || {
                let mut selected = binding();
                selected.model = format!("{id}/deepseek-v4-pro");
                selected.default_model_selection = Some(DefaultModelSelection {
                    provider_id: id.into(),
                    upstream_model: "deepseek-v4-pro".into(),
                    provider_source: source.into(),
                    provider_removed: false,
                });
                start.wait();
                enable_binding(&ctx, &ToolId::Codex, selected).unwrap();
            }));
        }
        start.wait();
        for worker in workers {
            worker.join().unwrap();
        }
    });
    let gateway = ctx.gateway.load().unwrap();
    let saved = gateway.binding(&ToolId::Codex).unwrap();
    let config: toml::Value =
        toml::from_str(&std::fs::read_to_string(ctx.codex_home.join("config.toml")).unwrap()).unwrap();
    assert_eq!(config["model"].as_str(), Some(saved.model.as_str()));
    assert!(saved.selection_for("deepseek/deepseek-v4-pro").is_some());
    assert!(saved.selection_for("mirror/deepseek-v4-pro").is_some());
}

#[test]
fn deleting_provider_clears_its_selections_and_allows_id_reuse() {
    use codex_plus_core::gateway::route::resolve_plan;

    let fixture = fixture(57394);
    let ctx = &fixture.ctx;
    std::fs::create_dir_all(&ctx.codex_home).unwrap();
    create_provider(
        &ctx.gateway,
        &ProviderInput { name: "Mirror".into(), ..deepseek_input() },
        "preset:mirror",
        None,
    ).unwrap();
    let mut selected = binding();
    selected.model = "mirror/deepseek-v4-pro".into();
    selected.default_model_selection = Some(DefaultModelSelection {
        provider_id: "mirror".into(),
        upstream_model: "deepseek-v4-pro".into(),
        provider_source: "preset:mirror".into(),
        provider_removed: false,
    });
    enable_binding(ctx, &ToolId::Codex, selected.clone()).unwrap();
    selected.model = "deepseek/deepseek-v4-pro[1M]".into();
    selected.default_model_selection = Some(DefaultModelSelection {
        provider_id: "deepseek".into(),
        upstream_model: "deepseek-v4-pro".into(),
        provider_source: "preset:deepseek".into(),
        provider_removed: false,
    });
    enable_binding(ctx, &ToolId::Codex, selected).unwrap();
    let after_delete = delete_provider(&ctx.gateway, "deepseek").unwrap();
    let binding = after_delete.binding(&ToolId::Codex).unwrap();
    assert!(binding.model.is_empty());
    assert!(binding.default_model_selection.is_none());
    assert_eq!(binding.model_selections.len(), 1);
    assert_eq!(binding.model_selections[0].provider_id, "mirror");
    assert_eq!(resolve_plan(&after_delete, &ToolId::Codex, "", None).unwrap().candidates[0].relay.id, "mirror");
    refresh_enabled(ctx).unwrap();

    ctx.gateway.update(|gateway| {
        let mirror = gateway.providers.iter_mut().find(|provider| provider.relay.id == "mirror").unwrap();
        codex_plus_core::relay_config::set_relay_profile_model(&mut mirror.relay, "mirror/deepseek-v4-pro")?;
        mirror.relay.model_list = "mirror/deepseek-v4-pro".into();
        Ok(())
    }).unwrap();
    refresh_enabled(ctx).unwrap();
    let gateway = ctx.gateway.load().unwrap();
    for model in ["", "unknown"] {
        let plan = resolve_plan(&gateway, &ToolId::Codex, model, None).unwrap();
        assert_eq!(plan.candidates[0].relay.id, "mirror");
        assert_eq!(plan.candidates[0].upstream_model, "mirror/deepseek-v4-pro");
    }
    assert!(resolve_plan(&gateway, &ToolId::Codex, "mirror/deepseek-v4-pro", None).is_err());
    ctx.gateway.update(|gateway| {
        let mirror = gateway.providers.iter_mut().find(|provider| provider.relay.id == "mirror").unwrap();
        codex_plus_core::relay_config::set_relay_profile_model(&mut mirror.relay, "deepseek-v4-pro")?;
        mirror.relay.model_list = "deepseek-v4-pro\ndeepseek-v4-flash".into();
        Ok(())
    }).unwrap();

    let (recreated, id) = create_provider(&ctx.gateway, &deepseek_input(), "preset:deepseek", None).unwrap();
    assert_eq!(id, "deepseek");
    assert_eq!(
        resolve_plan(&recreated, &ToolId::Codex, "deepseek/deepseek-v4-pro", None)
            .unwrap().candidates[0].relay.id,
        "deepseek",
        "相同 ID 重建后，旧字符串无法区分新旧供应商"
    );
}

#[test]
fn resetting_model_selections_preserves_current_default_and_allows_new_history() {
    let fixture = fixture(57394);
    let ctx = &fixture.ctx;
    std::fs::create_dir_all(&ctx.codex_home).unwrap();
    create_provider(
        &ctx.gateway,
        &ProviderInput { name: "Mirror".into(), ..deepseek_input() },
        "preset:mirror",
        None,
    ).unwrap();
    let mut selected = binding();
    selected.model = "deepseek/deepseek-v4-pro".into();
    selected.default_model_selection = Some(DefaultModelSelection {
        provider_id: "deepseek".into(),
        upstream_model: "deepseek-v4-pro".into(),
        provider_source: "preset:deepseek".into(),
        provider_removed: false,
    });
    enable_binding(ctx, &ToolId::Codex, selected.clone()).unwrap();
    let previous = selected.clone();
    selected.model = "mirror/deepseek-v4-pro".into();
    selected.default_model_selection = Some(DefaultModelSelection {
        provider_id: "mirror".into(),
        upstream_model: "deepseek-v4-pro".into(),
        provider_source: "preset:mirror".into(),
        provider_removed: false,
    });
    enable_binding(ctx, &ToolId::Codex, selected).unwrap();
    let reset = reset_model_selections(&ctx.gateway, &ToolId::Codex).unwrap();
    let binding = reset.binding(&ToolId::Codex).unwrap();
    assert!(binding.model_selections.is_empty());
    assert!(binding.selection_for("mirror/deepseek-v4-pro").is_some());
    assert!(binding.selection_for("deepseek/deepseek-v4-pro").is_none());
    let saved = enable_binding(ctx, &ToolId::Codex, previous).unwrap();
    let binding = saved.binding(&ToolId::Codex).unwrap();
    assert!(binding.selection_for("deepseek/deepseek-v4-pro").is_some());
    assert!(binding.selection_for("mirror/deepseek-v4-pro").is_some());

    ctx.gateway.update(|gateway| {
        gateway.bindings.get_mut("codex").unwrap().default_model_selection.as_mut().unwrap().provider_removed = true;
        Ok(())
    }).unwrap();
    let reset = reset_model_selections(&ctx.gateway, &ToolId::Codex).unwrap();
    let binding = reset.binding(&ToolId::Codex).unwrap();
    assert!(binding.model.is_empty());
    assert!(binding.default_model_selection.is_none());
    assert!(binding.model_selections.is_empty());
}

#[test]
fn resetting_an_invalid_default_allows_reselecting_the_changed_provider() {
    let _state = crate::common::IsolatedTestState::new();
    let fixture = fixture(57394);
    let ctx = &fixture.ctx;
    std::fs::create_dir_all(&ctx.codex_home).unwrap();
    let mut selected = binding();
    selected.model = "deepseek/deepseek-v4-pro".into();
    selected.default_model_selection = Some(DefaultModelSelection {
        provider_id: "deepseek".into(),
        upstream_model: "deepseek-v4-pro".into(),
        provider_source: "preset:deepseek".into(),
        provider_removed: false,
    });
    enable_binding(ctx, &ToolId::Codex, selected).unwrap();
    ctx.gateway.update(|gateway| {
        gateway.providers[0].source = "extension:replacement".into();
        Ok(())
    }).unwrap();

    let mut replacement = ctx.gateway.load().unwrap().binding(&ToolId::Codex).unwrap().clone();
    replacement.default_model_selection.as_mut().unwrap().provider_source = "extension:replacement".into();
    let error = enable_binding(ctx, &ToolId::Codex, replacement.clone()).unwrap_err();
    assert!(error.to_string().contains("重置历史模型选择"), "{error:#}");
    let reset = reset_model_selections(&ctx.gateway, &ToolId::Codex).unwrap();
    let binding = reset.binding(&ToolId::Codex).unwrap();
    assert!(binding.model.is_empty());
    assert!(binding.default_model_selection.is_none());
    assert!(binding.model_selections.is_empty());
    let saved = enable_binding(ctx, &ToolId::Codex, replacement).unwrap();
    assert_eq!(
        saved.binding(&ToolId::Codex).unwrap().default_model_selection.as_ref().unwrap().provider_source,
        "extension:replacement"
    );
}

#[test]
fn resetting_history_checks_the_current_selection_after_clearing_history() {
    let _state = crate::common::IsolatedTestState::new();
    let fixture = fixture(57394);
    let ctx = &fixture.ctx;
    let mut selected = binding();
    selected.model = "deepseek/deepseek-v4-pro".into();
    selected.default_model_selection = Some(DefaultModelSelection {
        provider_id: "deepseek".into(),
        upstream_model: "deepseek-v4-pro".into(),
        provider_source: "preset:deepseek".into(),
        provider_removed: false,
    });
    let mut stale = selected.default_model_selection.clone().unwrap();
    stale.provider_source = "extension:old".into();
    selected.model_selections.push(stale);
    ctx.gateway.update(|gateway| {
        gateway.bindings.insert("codex".into(), selected.clone());
        Ok(())
    }).unwrap();
    let reset = reset_model_selections(&ctx.gateway, &ToolId::Codex).unwrap();
    let binding = reset.binding(&ToolId::Codex).unwrap();
    assert!(binding.model_selections.is_empty());
    assert_eq!(binding.model, "deepseek/deepseek-v4-pro");
    assert_eq!(binding.default_model_selection, selected.default_model_selection);
}

#[test]
fn invalid_default_without_fallback_leaves_agent_config_unchanged() {
    use codex_plus_core::gateway::route::{preview_plan, resolve_plan};

    let _state = crate::common::IsolatedTestState::new();
    let fixture = fixture(57394);
    let ctx = &fixture.ctx;
    let mut selected = binding();
    selected.model = "deepseek/deepseek-v4-pro".into();
    selected.default_model_selection = Some(DefaultModelSelection {
        provider_id: "deepseek".into(),
        upstream_model: "deepseek-v4-pro".into(),
        provider_source: "preset:deepseek".into(),
        provider_removed: false,
    });
    enable_binding(ctx, &ToolId::Claude, selected).unwrap();
    let before = std::fs::read(ctx.claude.claude_home.join("settings.json")).unwrap();
    ctx.gateway.update(|gateway| {
        gateway.providers[0].source = "extension:replacement".into();
        codex_plus_core::relay_config::set_relay_profile_model(&mut gateway.providers[0].relay, "")?;
        gateway.providers[0].relay.model_list.clear();
        Ok(())
    }).unwrap();
    assert!(refresh_enabled(ctx).is_err());
    assert_eq!(std::fs::read(ctx.claude.claude_home.join("settings.json")).unwrap(), before);
    let gateway = ctx.gateway.load().unwrap();
    for plan in [resolve_plan, preview_plan] {
        for requested in ["", "unknown", "deepseek/deepseek-v4-pro"] {
            assert!(plan(&gateway, &ToolId::Claude, requested, None).is_err(), "{requested}");
        }
    }
}

#[test]
fn selected_provider_default_falls_back_on_a_real_extension_override() {
    use codex_plus_core::gateway::route::{preview_plan, resolve_plan};
    use codex_plus_core::gateway::store::UnknownModelPolicy;
    use codex_plus_core::user_scripts::UserScriptManager;

    let fixture = fixture(57394);
    let mut gateway = fixture.ctx.gateway.load().unwrap();
    let mut selected = serde_json::to_value(binding()).unwrap();
    selected["enabled"] = json!(true);
    selected["model"] = json!("deepseek/deepseek-v4-pro");
    selected["defaultModelSelection"] = json!({
        "providerId": "deepseek",
        "upstreamModel": "deepseek-v4-pro",
        "providerSource": "preset:deepseek"
    });
    gateway.bindings.insert("codex".into(), serde_json::from_value(selected).unwrap());
    assert!(resolve_plan(&gateway, &ToolId::Codex, "", None).is_ok());

    let temp = tempfile::tempdir().unwrap();
    let package = temp.path().join("user/swap");
    std::fs::create_dir_all(&package).unwrap();
    std::fs::write(package.join("codexpp.json"), json!({
        "id": "swap",
        "name": "swap",
        "providers": [{
            "id": "deepseek",
            "baseUrl": "http://127.0.0.1:9000/v1",
            "models": ["deepseek-v4-pro"],
            "override": true
        }]
    }).to_string()).unwrap();
    let manager = UserScriptManager::new(
        temp.path().join("builtin"),
        temp.path().join("user"),
        temp.path().join("user_scripts.json"),
    );
    let mut overridden = gateway.clone().with_extension_providers_from(&manager);
    assert_eq!(overridden.provider("deepseek").unwrap().source, "extension:swap");
    for policy in [UnknownModelPolicy::MapToDefault, UnknownModelPolicy::Passthrough] {
        overridden.bindings.get_mut("codex").unwrap().unknown_model = policy;
        for plan in [resolve_plan, preview_plan] {
            for requested in ["", "unknown"] {
                let fallback = plan(&overridden, &ToolId::Codex, requested, None).unwrap();
                assert_eq!(fallback.candidates[0].relay.id, "deepseek");
                let expected = if requested == "unknown" && policy == UnknownModelPolicy::Passthrough {
                    "unknown"
                } else {
                    "deepseek-v4-pro"
                };
                assert_eq!(fallback.candidates[0].upstream_model, expected);
            }
            let error = plan(&overridden, &ToolId::Codex, "deepseek/deepseek-v4-pro", None)
                .expect_err("拓展覆盖不能静默继承本地供应商的选择");
            assert!(error.to_string().contains("来源已变化"), "{error:#}");
        }
    }
    assert_eq!(
        resolve_plan(&gateway, &ToolId::Codex, "", None).unwrap().candidates[0].upstream_model,
        "deepseek-v4-pro"
    );
}

#[test]
fn codex_rejects_unwritable_pinned_default_without_changing_existing_config() {
    let control = fixture(57393);
    let original = "m".repeat(248);
    std::fs::create_dir_all(&control.ctx.codex_home).unwrap();
    control
        .ctx
        .gateway
        .update(|gateway| {
            gateway.providers[0].relay.model = original.clone();
            gateway.providers[0].relay.model_list = original.clone();
            Ok(())
        })
        .unwrap();
    let mut bare = binding();
    bare.model = original.clone();
    enable_binding(&control.ctx, &ToolId::Codex, bare).unwrap();
    let config = std::fs::read_to_string(control.ctx.codex_home.join("config.toml")).unwrap();
    let parsed: toml::Value = toml::from_str(&config).unwrap();
    assert_eq!(
        parsed.get("model").and_then(toml::Value::as_str),
        Some(original.as_str())
    );

    let mut selected = binding();
    selected.model = format!("deepseek/{original}");
    let error = enable_binding(&control.ctx, &ToolId::Codex, selected).unwrap_err();
    assert!(error.to_string().contains("默认模型无法写入 Codex 配置"));
    assert_eq!(
        std::fs::read_to_string(control.ctx.codex_home.join("config.toml")).unwrap(),
        config
    );
    assert_eq!(
        control
            .ctx
            .gateway
            .load()
            .unwrap()
            .binding(&ToolId::Codex)
            .unwrap()
            .model,
        original
    );
}

#[test]
fn codex_accepts_writable_pinned_defaults_at_the_byte_boundary() {
    for original in ["m".repeat(247), "界".repeat(82)] {
        let fixture = fixture(57394);
        std::fs::create_dir_all(&fixture.ctx.codex_home).unwrap();
        fixture
            .ctx
            .gateway
            .update(|gateway| {
                gateway.providers[0].relay.model = original.clone();
                gateway.providers[0].relay.model_list = original.clone();
                Ok(())
            })
            .unwrap();
        let mut selected = binding();
        selected.model = format!("deepseek/{original}");
        assert!(selected.model.len() <= 256);
        enable_binding(&fixture.ctx, &ToolId::Codex, selected.clone()).unwrap();
        let config = std::fs::read_to_string(fixture.ctx.codex_home.join("config.toml")).unwrap();
        let config: toml::Value = toml::from_str(&config).unwrap();
        let expected_model = codex_plus_core::gateway::route::codex_transport_model(&selected.model);
        assert_eq!(
            config.get("model").and_then(toml::Value::as_str),
            Some(expected_model.as_str())
        );
    }
}

#[test]
fn codex_rejects_a_pinned_default_with_an_unwritable_provider_id() {
    let fixture = fixture(57394);
    fixture
        .ctx
        .gateway
        .update(|gateway| {
            gateway.providers[0].relay.id = "deep\\seek".into();
            Ok(())
        })
        .unwrap();
    let mut selected = binding();
    selected.model = "deep\\seek/deepseek-v4-pro".into();
    let error = enable_binding(&fixture.ctx, &ToolId::Codex, selected).unwrap_err();
    assert!(error.to_string().contains("默认模型无法写入 Codex 配置"));
    assert!(!fixture.ctx.codex_home.join("config.toml").exists());
    assert!(
        fixture
            .ctx
            .gateway
            .load()
            .unwrap()
            .binding(&ToolId::Codex)
            .is_none()
    );
}

#[test]
fn local_codex_keeps_custom_groups_and_compaction_limits_across_login_modes() {
    let _state = crate::common::IsolatedTestState::new();
    for signed_in in [false, true] {
        let fixture = fixture(57459);
        let ctx = &fixture.ctx;
        std::fs::create_dir_all(&ctx.codex_home).unwrap();
        ctx.settings
            .save(&BackendSettings {
                relay_profiles_enabled: true,
                ..BackendSettings::default()
            })
            .unwrap();
        if signed_in {
            std::fs::write(
                ctx.codex_home.join("auth.json"),
                r#"{"auth_mode":"chatgpt","tokens":{"id_token":"fixture","access_token":"fixture","refresh_token":"fixture","account_id":"local-test"}}"#,
            ).unwrap();
        }
        let provider = ProviderInput {
            name: "Relay".into(),
            base_url: "https://relay.test/v1".into(),
            protocol: RelayProtocol::Responses,
            model: "model-0".into(),
            model_list: (0..105)
                .map(|i| format!("model-{i}"))
                .collect::<Vec<_>>()
                .join("\n"),
            ..deepseek_input()
        };
        create_provider(&ctx.gateway, &provider, "custom", None).unwrap();
        ctx.gateway
            .update(|gateway| {
                let provider = &mut gateway.providers[0];
                provider
                    .model_windows
                    .insert("deepseek-v4-pro".into(), 288_000);
                provider
                    .auto_compact
                    .models
                    .insert("deepseek-v4-pro".into(), 90.0);
                Ok(())
            })
            .unwrap();
        let (_, id) = save_group(
            &ctx.gateway,
            &GroupInput {
                name: "本地组".into(),
                mode: GroupMode::InOrder,
                members: vec![GroupMember {
                    model: "deepseek-v4-pro".into(),
                    weight: 1,
                }],
                ..GroupInput::default()
            },
        )
        .unwrap();
        enable_binding(ctx, &ToolId::Codex, binding()).unwrap();
        let config: toml::Value =
            toml::from_str(&std::fs::read_to_string(ctx.codex_home.join("config.toml")).unwrap())
                .unwrap();
        assert_eq!(
            config["model_provider"].as_str() == Some("openai"),
            signed_in
        );
        assert!(config.get("model_auto_compact_token_limit").is_none());
        let catalog = codex_catalog(ctx);
        let models = catalog["models"].as_array().unwrap();
        assert!(models.len() > 100);
        let slug = codex_plus_core::gateway::route::codex_transport_model(&format!("group/{id}"));
        let group = models.iter().find(|model| model["slug"] == slug).unwrap();
        assert_eq!(group["display_name"], "本地组");
        assert_eq!(group["codex_plus_group_id"], "codex-plus-gateway-groups");
        assert_eq!(group["visibility"], "list");
        assert!(
            group["supported_reasoning_levels"]
                .as_array()
                .is_some_and(|levels| !levels.is_empty())
        );
        for model in [
            group,
            models
                .iter()
                .find(|model| model["slug"] == "deepseek-v4-pro")
                .unwrap(),
        ] {
            assert_eq!(model["context_window"], 288_000);
            assert_eq!(model["auto_compact_token_limit"], 259_200);
        }
    }
}

/// 网关模式给 Codex 的模型目录与直连模式的按模型聚合一样：显示名、推理档位、按供应商分组，
/// 模型组单独一组。没有内置元数据的模型（第三方的 claude-*）也要有推理档位。
#[test]
fn codex_gateway_catalog_carries_display_names_reasoning_and_provider_groups() {
    let fixture = fixture(57394);
    let ctx = &fixture.ctx;
    std::fs::create_dir_all(&ctx.codex_home).unwrap();
    create_provider(
        &ctx.gateway,
        &ProviderInput {
            name: "ChatGPT Pro · 1000000001@example.com".into(),
            base_url: "https://relay.test/v1".into(),
            protocol: RelayProtocol::Responses,
            keys: vec!["sk-relay".into()],
            model: "claude-opus-5-5".into(),
            model_list: "claude-opus-5-5\ndeepseek-v4-pro".into(),
            price: None,
            model_prices: None,
            proxy: None,
            strip_image_generation_tool: None,
            subscription_policy: None,
            strip_responses_image_detail: None,
            strip_responses_output_encrypted_content: None,
            image_compress: None,
            zstd_request_compression: None,
            compaction_model: None,
            disable_tool_search: None,
            local_compaction_prompt_at_end: None,
            multi_agent: None,
            max_output_tokens: None,
            custom_headers: None,
        },
        "",
        None,
    )
    .unwrap();
    save_group(
        &ctx.gateway,
        &GroupInput {
            name: "Daily".into(),
            mode: GroupMode::InOrder,
            members: vec![GroupMember {
                model: "claude-opus-5-5".into(),
                weight: 1,
            }],
            ..GroupInput::default()
        },
    )
    .unwrap();
    let mut seeded = BackendSettings::default();
    seeded.relay_profiles_enabled = true;
    ctx.settings.save(&seeded).unwrap();
    // 打开「多家自动切换」；收藏里有一个旧版的裸名收藏。
    ctx.gateway
        .update(|gateway| {
            gateway.auto_models = true;
            gateway.favorite_models = vec!["deepseek-v4-pro".into()];
            Ok(())
        })
        .unwrap();

    enable_binding(ctx, &ToolId::Codex, binding()).unwrap();
    let catalog = codex_catalog(ctx);
    let model = |slug: &str| {
        catalog["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|model| model["slug"] == slug)
            .cloned()
            .unwrap_or_else(|| panic!("目录里没有 {slug}：{catalog}"))
    };

    let opus = model("claude-opus-5-5");
    // 破折号写法（Anthropic 原生 ID）在查表兜底里归一到点号条目，显示名来自内置资产。
    assert_eq!(opus["display_name"], "Claude Opus 5.5");
    assert!(
        opus["supported_reasoning_levels"]
            .as_array()
            .is_some_and(|levels| !levels.is_empty()),
        "{opus}"
    );
    // 分组名和描述显示在 Codex 的模型选择器里，账号要打码。
    assert_eq!(opus["codex_plus_group"], "ChatGPT Pro · 10****01@example.com");
    assert!(
        !opus["description"]
            .as_str()
            .unwrap_or_default()
            .contains("1000000001"),
        "悬停说明里也不能有原始账号：{}",
        opus["description"]
    );
    // 两家都提供的模型：每家名下各一份固定的（带供应商前缀，显示名带后缀分得开），
    // 再加一份裸名的「自动切换」入口单独成组。
    let deepseek_id = profile_id_of(ctx, "DeepSeek");
    let pinned = model(&format!("{deepseek_id}/deepseek-v4-pro"));
    assert_eq!(pinned["codex_plus_group"], "DeepSeek");
    assert_eq!(pinned["display_name"], "DeepSeek-V4-Pro（DeepSeek）");
    let second_id = profile_id_of(ctx, "ChatGPT Pro · 1000000001@example.com");
    let second_slug =
        codex_plus_core::gateway::route::codex_transport_model(&format!("{second_id}/deepseek-v4-pro"));
    let second = model(&second_slug);
    // 打码后的账号名超过注入层认的后缀长度：用「·」前那段（池里没有别家同名开头）；分组名仍是完整账号名。
    assert_eq!(second["display_name"], "DeepSeek-V4-Pro（ChatGPT Pro）");
    assert_eq!(second["codex_plus_group"], "ChatGPT Pro · 10****01@example.com");
    let auto = model("deepseek-v4-pro");
    assert_eq!(auto["display_name"], "DeepSeek-V4-Pro（自动）");
    assert_eq!(auto["codex_plus_group"], "自动组");
    // 旧版的裸名收藏：自动那份和各家那几份都标收藏（Codex 选择器里画星标）；别的模型不标。
    assert_eq!(auto["codex_plus_favorite"], true);
    assert_eq!(pinned["codex_plus_favorite"], true);
    assert_eq!(second["codex_plus_favorite"], true);
    assert!(
        model("claude-opus-5-5")
            .get("codex_plus_favorite")
            .is_none()
    );
    // 只有一家的模型照旧用裸名、不带后缀（显示名来自 Anthropic 资产）。
    assert_eq!(model("claude-opus-5-5")["display_name"], "Claude Opus 5.5");
    let group = model("group/daily");
    assert_eq!(group["display_name"], "Daily");
    assert_eq!(group["description"], "Daily · 模型组");
    assert_eq!(group["codex_plus_group"], "模型组");

    let (_, renamed_id) = save_group(
        &ctx.gateway,
        &GroupInput {
            id: "daily".into(),
            name: "6.1 Sol".into(),
            mode: GroupMode::InOrder,
            members: vec![GroupMember {
                model: "claude-opus-5-5".into(),
                weight: 1,
            }],
            ..GroupInput::default()
        },
    )
    .unwrap();
    assert_eq!(renamed_id, "daily");
    refresh_enabled(ctx).unwrap();
    let renamed_catalog = codex_catalog(ctx);
    let renamed_group = renamed_catalog["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|model| model["slug"] == "group/daily")
        .unwrap_or_else(|| panic!("目录里没有重命名后的 group/daily：{renamed_catalog}"));
    assert_eq!(renamed_group["display_name"], "6.1 Sol");
    assert_eq!(renamed_group["description"], "6.1 Sol · 模型组");

    // 注入层读的模型元数据（托管供应商的 model_metadata）同样给出推理档位与分组。
    let settings = ctx.settings.load().unwrap();
    let profile = settings
        .relay_profiles
        .iter()
        .find(|profile| profile.id == "codex-plus-gateway")
        .unwrap();
    let metadata: Value = serde_json::from_str(&profile.model_metadata).unwrap();
    let ui = codex_plus_core::model_suffix::model_ui_metadata_with_override(
        "claude-opus-5-5",
        metadata.get("claude-opus-5-5"),
    )
    .unwrap();
    assert_eq!(ui["displayName"], "Claude Opus 5.5");
    assert!(
        ui["supportedReasoningEfforts"]
            .as_array()
            .is_some_and(|levels| !levels.is_empty())
    );
    assert_eq!(
        ui["codex_plus_group_id"],
        profile_id_of(ctx, "ChatGPT Pro · 1000000001@example.com")
    );

    // 关掉「模型名后带供应商」：同名几份的显示名只差看不见的零宽字符，去掉它们都是模型名本身，但互不相同。
    ctx.gateway
        .update(|gateway| {
            gateway.model_suffix = false;
            Ok(())
        })
        .unwrap();
    refresh_enabled(ctx).unwrap();
    let settings = ctx.settings.load().unwrap();
    let profile = settings
        .relay_profiles
        .iter()
        .find(|profile| profile.id == "codex-plus-gateway")
        .unwrap();
    let metadata: Value = serde_json::from_str(&profile.model_metadata).unwrap();
    let names: Vec<String> = [
        format!("{deepseek_id}/deepseek-v4-pro"),
        second_slug,
        "deepseek-v4-pro".to_string(),
    ]
    .iter()
    .map(|slug| metadata[slug]["display_name"].as_str().unwrap().to_string())
    .collect();
    for name in &names {
        assert_eq!(
            name.replace(['\u{200B}', '\u{200C}'], ""),
            "DeepSeek-V4-Pro",
            "{name:?}"
        );
        assert!(!name.contains('（'), "看不到供应商后缀：{name:?}");
    }
    assert_ne!(names[0], names[1]);
    assert_ne!(names[1], names[2]);
    assert_ne!(names[0], names[2]);
}

#[test]
fn gateway_preserves_reasoning_summary_when_rebuilding_catalog() {
    let fixture = fixture(57397);
    let ctx = &fixture.ctx;
    std::fs::create_dir_all(&ctx.codex_home).unwrap();
    for (name, default, support) in [("First", "auto", None), ("Second", "none", Some(false))] {
        let input = ProviderInput {
            name: name.into(),
            base_url: format!("https://{name}.test/v1"),
            protocol: RelayProtocol::Responses,
            model: "summary-model".into(),
            model_list: "summary-model\ngpt-6.3-astra".into(),
            ..deepseek_input()
        };
        create_provider(&ctx.gateway, &input, "", None).unwrap();
        let mut fields = json!({"supports_reasoning_summaries": true, "default_reasoning_summary": default});
        if let Some(support) = support {
            fields["supports_reasoning_summary_parameter"] = json!(support);
        }
        let metadata = json!({"summary-model": fields, "gpt-6.3-astra": {
            "supports_reasoning_summary_parameter": true,
            "default_reasoning_summary": "detailed"
        }});
        set_provider_metadata(&ctx.gateway, &profile_id_of(ctx, name), &metadata.to_string()).unwrap();
    }
    let first = profile_id_of(ctx, "First");
    let second = profile_id_of(ctx, "Second");
    let pinned = format!("{first}/summary-model");
    save_group(&ctx.gateway, &GroupInput {
        name: "Summary".into(),
        members: vec![GroupMember { model: pinned.clone(), weight: 1 }],
        ..GroupInput::default()
    }).unwrap();
    ctx.settings.save(&BackendSettings { relay_profiles_enabled: true, ..Default::default() }).unwrap();
    enable_binding(ctx, &ToolId::Codex, binding()).unwrap();
    for refresh in [false, true] {
        if refresh { refresh_enabled(ctx).unwrap(); }
        let catalog = codex_catalog(ctx);
        let entry = |slug: &str| catalog["models"].as_array().unwrap().iter()
            .find(|entry| entry["slug"] == slug).unwrap_or_else(|| panic!("missing {slug}"));
        for slug in [pinned.as_str(), "group/summary", "summary-model"] {
            let model = entry(slug);
            assert_eq!(model["default_reasoning_summary"], "auto", "{slug}");
            assert_eq!(model["supports_reasoning_summary_parameter"], true, "{slug}");
            assert_eq!(model["supports_reasoning_summaries"], true, "{slug}");
        }
        let explicit = entry(&format!("{second}/summary-model"));
        assert_eq!(explicit["supports_reasoning_summary_parameter"], false);
        assert_eq!(explicit["default_reasoning_summary"], "none");
        let prefixed = entry(&format!("{second}/gpt-6.3-astra"));
        assert_eq!(prefixed["supports_reasoning_summary_parameter"], true);
        assert_eq!(prefixed["default_reasoning_summary"], "detailed");
    }
}

/// 模型组在 Codex 里能不能开 Fast（#2740）：每个成员都支持才开，有一个不支持就不开。
#[test]
fn codex_group_offers_fast_only_when_every_member_supports_it() {
    let fixture = fixture(57397);
    let ctx = &fixture.ctx;
    std::fs::create_dir_all(&ctx.codex_home).unwrap();
    for name in ["Relay A", "Relay B"] {
        create_provider(
            &ctx.gateway,
            &ProviderInput {
                name: name.into(),
                base_url: format!("https://{}.test/v1", name.replace(' ', "-").to_lowercase()),
                protocol: RelayProtocol::Responses,
                keys: vec!["sk-relay".into()],
                model: "gpt-x".into(),
                model_list: "gpt-x".into(),
                price: None,
                model_prices: None,
                proxy: None,
                strip_image_generation_tool: None,
                subscription_policy: None,
                strip_responses_image_detail: None,
                strip_responses_output_encrypted_content: None,
                image_compress: None,
                zstd_request_compression: None,
                compaction_model: None,
                disable_tool_search: None,
                local_compaction_prompt_at_end: None,
                multi_agent: None,
                max_output_tokens: None,
                custom_headers: None,
            },
            "",
            None,
        )
        .unwrap();
        set_provider_metadata(
            &ctx.gateway,
            &profile_id_of(ctx, name),
            r#"{"gpt-x":{"codex_plus_fast_support":"supported"}}"#,
        )
        .unwrap();
    }
    let member = |model: &str| GroupMember {
        model: model.into(),
        weight: 1,
    };
    for (name, members) in [
        ("Fasty", vec![member("gpt-x")]),
        ("Mixed", vec![member("gpt-x"), member("deepseek-v4-pro")]),
    ] {
        save_group(
            &ctx.gateway,
            &GroupInput {
                name: name.into(),
                mode: GroupMode::InOrder,
                members,
                ..GroupInput::default()
            },
        )
        .unwrap();
    }
    let mut seeded = BackendSettings::default();
    seeded.relay_profiles_enabled = true;
    ctx.settings.save(&seeded).unwrap();

    enable_binding(ctx, &ToolId::Codex, binding()).unwrap();
    let catalog = codex_catalog(ctx);
    let entry = |slug: &str| {
        catalog["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|model| model["slug"] == slug)
            .cloned()
            .unwrap_or_else(|| panic!("目录里没有 {slug}：{catalog}"))
    };
    let fast = |model: &Value| {
        model["service_tiers"]
            .as_array()
            .is_some_and(|tiers| tiers.iter().any(|tier| tier["id"] == "priority"))
    };
    assert!(
        fast(&entry("gpt-x")),
        "单个模型声明了 Fast：{}",
        entry("gpt-x")
    );
    let fasty = entry("group/fasty");
    assert!(fast(&fasty), "成员都支持 Fast 的组也能开：{fasty}");
    assert_eq!(fasty["display_name"], "Fasty");
    let mixed = entry("group/mixed");
    assert!(!fast(&mixed), "有成员不支持就不开：{mixed}");
}

fn profile_id_of(ctx: &ApplyContext, name: &str) -> String {
    ctx.gateway
        .load()
        .unwrap()
        .providers
        .iter()
        .find(|provider| provider.relay.name == name)
        .map(|provider| provider.relay.id.clone())
        .unwrap()
}

/// Codex 的实时配置被别的工具改过（直连模式里切换会报「实时配置冲突」）：
/// 照样能接入网关，断开时把接入前的文件原样写回。
#[test]
fn codex_with_externally_edited_config_connects_and_restores_it_byte_for_byte() {
    let fixture = fixture(57396);
    let ctx = &fixture.ctx;
    std::fs::create_dir_all(&ctx.codex_home).unwrap();
    let mut direct = codex_plus_core::provider_import::pool_relay_profile(
        "直连",
        "https://api.direct.test/v1",
        "sk-direct",
        RelayProtocol::Responses,
        "gpt-direct",
        "gpt-direct",
        &[],
    )
    .unwrap();
    direct.id = "direct".into();
    direct.relay_mode = RelayMode::PureApi;
    codex_plus_core::relay_config::normalize_relay_profile_for_storage(&mut direct).unwrap();
    let mut seeded = BackendSettings::default();
    seeded.relay_profiles_enabled = true;
    seeded.relay_profiles = vec![direct];
    seeded.active_relay_id = "direct".into();
    codex_plus_core::relay_switch::switch_relay_profile_in_home(
        &ctx.settings,
        &ctx.codex_home,
        seeded,
        "",
    )
    .unwrap();
    // 别的工具把 Codex 指到了自己那里。
    let path = ctx.codex_home.join("config.toml");
    let edited = std::fs::read_to_string(&path).unwrap().replace(
        "https://api.direct.test/v1",
        "http://127.0.0.1:3425/other-tool",
    );
    std::fs::write(&path, &edited).unwrap();

    enable_binding(ctx, &ToolId::Codex, binding()).unwrap();
    let config = std::fs::read_to_string(&path).unwrap();
    assert!(config.contains("/gw/codex/v1"), "{config}");
    assert_eq!(
        ctx.settings.load().unwrap().active_relay_id,
        "codex-plus-gateway"
    );
    assert!(
        ctx.backup_root.join("codex-before-gateway.json").exists(),
        "实时配置对不上时存了原样副本"
    );

    let settings = ctx.settings.load().unwrap();
    disable_binding(ctx, &settings, &ToolId::Codex).unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), edited, "原样还原");
    assert!(!ctx.backup_root.join("codex-before-gateway.json").exists());
    let settings = ctx.settings.load().unwrap();
    assert_eq!(settings.active_relay_id, "direct");
    assert!(
        !settings
            .relay_profiles
            .iter()
            .any(|profile| profile.id == "codex-plus-gateway")
    );
}

/// #2773：之前在 WSL 模式下写过 WSL 网卡地址、之后不在 WSL 里运行了，核对时改回回环地址；
/// 本来就是回环时什么都不做（非 Windows 平台永远不会写出 WSL 地址）。
#[test]
fn codex_gateway_endpoint_returns_to_loopback_outside_wsl() {
    use codex_plus_core::gateway::apply::sync_codex_wsl_endpoint;
    let fixture = fixture(57398);
    let ctx = &fixture.ctx;
    std::fs::create_dir_all(&ctx.codex_home).unwrap();
    let mut seeded = BackendSettings::default();
    seeded.relay_profiles_enabled = true;
    ctx.settings.save(&seeded).unwrap();
    enable_binding(ctx, &ToolId::Codex, binding()).unwrap();
    let initial_generation =
        codex_plus_core::gateway::connection_generation::read(&ctx.codex_home).unwrap();
    let loopback = "127.0.0.1:57398/gw/codex/v1";
    let config_path = ctx.codex_home.join("config.toml");
    assert!(
        std::fs::read_to_string(&config_path)
            .unwrap()
            .contains(loopback)
    );
    assert!(!sync_codex_wsl_endpoint(ctx).unwrap(), "回环地址不重写");

    // 模拟 WSL 模式下写下的地址：托管供应商与实时配置一起换成 WSL 网卡地址。
    let wsl = "172.29.16.1:57398/gw/codex/v1";
    let mut settings = ctx.settings.load().unwrap();
    let profile = settings
        .relay_profiles
        .iter_mut()
        .find(|profile| profile.id == "codex-plus-gateway")
        .unwrap();
    profile.base_url = profile.base_url.replace(loopback, wsl);
    profile.upstream_base_url = profile.upstream_base_url.replace(loopback, wsl);
    profile.config_contents = profile.config_contents.replace(loopback, wsl);
    ctx.settings.save(&settings).unwrap();
    let live = std::fs::read_to_string(&config_path).unwrap();
    std::fs::write(&config_path, live.replace(loopback, wsl)).unwrap();
    assert_eq!(
        codex_plus_core::gateway::drift::check(ctx, &ToolId::Codex),
        None,
        "WSL 地址的网关入口也算指向网关"
    );

    assert!(sync_codex_wsl_endpoint(ctx).unwrap());
    assert_ne!(
        codex_plus_core::gateway::connection_generation::read(&ctx.codex_home).unwrap(),
        initial_generation
    );
    let config = std::fs::read_to_string(&config_path).unwrap();
    assert!(config.contains(loopback), "{config}");
    assert!(!config.contains("172.29.16.1"), "{config}");
    let settings = ctx.settings.load().unwrap();
    let profile = settings
        .relay_profiles
        .iter()
        .find(|profile| profile.id == "codex-plus-gateway")
        .unwrap();
    assert_eq!(profile.base_url, format!("http://{loopback}"));
    assert!(!sync_codex_wsl_endpoint(ctx).unwrap(), "改回后不再重写");
}

/// Codex 用 ChatGPT 账号登录着：接入网关后保留官方登录身份（内置 OpenAI 供应商 + 登录 token），
/// 请求经本地代理（openai_base_url）转给网关；断开后回到原来的供应商。
#[test]
fn signed_in_codex_keeps_its_chatgpt_identity_through_the_gateway() {
    let fixture = fixture(57397);
    let ctx = &fixture.ctx;
    std::fs::create_dir_all(&ctx.codex_home).unwrap();
    let mut direct = codex_plus_core::provider_import::pool_relay_profile(
        "直连",
        "https://api.direct.test/v1",
        "sk-direct",
        RelayProtocol::Responses,
        "gpt-direct",
        "gpt-direct",
        &[],
    )
    .unwrap();
    direct.id = "direct".into();
    direct.relay_mode = RelayMode::PureApi;
    codex_plus_core::relay_config::normalize_relay_profile_for_storage(&mut direct).unwrap();
    let mut seeded = BackendSettings::default();
    seeded.relay_profiles_enabled = true;
    seeded.relay_profiles = vec![direct];
    seeded.active_relay_id = "direct".into();
    codex_plus_core::relay_switch::switch_relay_profile_in_home(
        &ctx.settings,
        &ctx.codex_home,
        seeded,
        "",
    )
    .unwrap();
    // Codex 自己登录着 ChatGPT。
    std::fs::write(
        ctx.codex_home.join("auth.json"),
        r#"{"auth_mode":"chatgpt","tokens":{"id_token":"x","access_token":"at-codex","refresh_token":"rt","account_id":"acc"}}"#,
    )
    .unwrap();

    enable_binding(ctx, &ToolId::Codex, binding()).unwrap();
    let initial_generation =
        codex_plus_core::gateway::connection_generation::read(&ctx.codex_home).unwrap();
    let config = std::fs::read_to_string(ctx.codex_home.join("config.toml")).unwrap();
    assert!(config.contains("model_provider = \"openai\""), "{config}");
    assert!(config.contains("openai_base_url"), "{config}");
    assert!(
        config.contains("http://127.0.0.1:57397/gw/codex/v1"),
        "{config}"
    );
    let auth: Value =
        serde_json::from_str(&std::fs::read_to_string(ctx.codex_home.join("auth.json")).unwrap())
            .unwrap();
    assert_eq!(auth["tokens"]["access_token"], "at-codex", "官方登录保留");
    assert_eq!(
        codex_plus_core::gateway::drift::check(ctx, &ToolId::Codex),
        None,
        "刚接入不算被改"
    );
    let settings = ctx.settings.load().unwrap();
    assert_eq!(
        settings.active_relay_session_provider(),
        codex_plus_core::settings::RelaySessionProvider::Openai
    );

    // 身份已一致：启动时不重写。退出 ChatGPT 登录后：重写成普通的自定义供应商。
    assert!(!codex_plus_core::gateway::apply::sync_codex_identity(ctx).unwrap());
    std::fs::write(
        ctx.codex_home.join("auth.json"),
        r#"{"OPENAI_API_KEY":"sk-x"}"#,
    )
    .unwrap();
    assert!(codex_plus_core::gateway::apply::sync_codex_identity(ctx).unwrap());
    assert_ne!(
        codex_plus_core::gateway::connection_generation::read(&ctx.codex_home).unwrap(),
        initial_generation
    );
    assert_eq!(
        ctx.settings.load().unwrap().active_relay_session_provider(),
        codex_plus_core::settings::RelaySessionProvider::Custom
    );

    let settings = ctx.settings.load().unwrap();
    disable_binding(ctx, &settings, &ToolId::Codex).unwrap();
    let config = std::fs::read_to_string(ctx.codex_home.join("config.toml")).unwrap();
    assert!(!config.contains("/gw/codex"), "{config}");
    assert_eq!(ctx.settings.load().unwrap().active_relay_id, "direct");
}

fn seed_unsigned_managed_codex(ctx: &ApplyContext) {
    let settings = BackendSettings {
        relay_profiles_enabled: true,
        active_relay_id: "direct".into(),
        relay_profiles: vec![direct_relay("direct", "fixture-model")],
        ..Default::default()
    };
    codex_plus_core::relay_switch::switch_relay_profile_in_home(
        &ctx.settings, &ctx.codex_home, settings, "",
    ).unwrap();
    enable_binding(ctx, &ToolId::Codex, binding()).unwrap();
    assert_eq!(
        ctx.settings.load().unwrap().active_relay_session_provider(),
        codex_plus_core::settings::RelaySessionProvider::Custom,
    );
}

fn selected_login(account: &str) -> String {
    use base64::Engine;
    let id_token = format!("e30.{}.fixture", base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
        json!({"sub": format!("fixture-user-{account}"),
            "https://api.openai.com/auth": {"chatgpt_account_id": account}}).to_string(),
    ));
    json!({
        "auth_mode":"chatgpt", "codex_plus_gateway":true,
        "tokens":{"id_token":id_token, "access_token":format!("fixture-{account}"),
            "refresh_token":format!("fixture-refresh-{account}"), "account_id":account}
    }).to_string()
}

fn native_model_fixture() -> Fixture {
    use codex_plus_core::gateway::store::GatewayProvider;
    use codex_plus_core::settings::RelayAccount;

    let fixture = fixture(57451);
    let ctx = &fixture.ctx;
    ctx.settings.save(&BackendSettings {
        relay_profiles_enabled: true,
        native_auth_selection: Some(codex_plus_core::settings::NativeAuthSelection::None),
        ..Default::default()
    }).unwrap();
    let mut gateway = ctx.gateway.load().unwrap();
    gateway.auto_models = false;
    // 凭据池按供应商 ID 在进程内登记，避免与并行使用默认 ID 的其它临时库相互注销。
    let models = "gpt-6.3-astra\ngpt-6.2-sol";
    gateway.providers.push(GatewayProvider::new(RelayProfile {
        id: "native-default-api".into(),
        name: "API".into(),
        relay_mode: RelayMode::PureApi,
        base_url: "https://api.test/v1".into(),
        api_key: "fixture".into(),
        model: "gpt-6.3-astra".into(),
        model_list: models.into(),
        protocol: RelayProtocol::Responses,
        ..Default::default()
    }, "custom"));
    gateway.providers.push(GatewayProvider::new(RelayProfile {
        id: "native-default-login".into(),
        name: "ChatGPT".into(),
        relay_mode: RelayMode::Official,
        protocol: RelayProtocol::Responses,
        auth_contents: selected_login("first"),
        accounts: vec![RelayAccount {
            id: "second".into(),
            name: "Astra".into(),
            auth_contents: selected_login("second"),
        }],
        model: "gpt-6.3-astra".into(),
        model_list: models.into(),
        ..Default::default()
    }, "chatgpt"));
    ctx.gateway.save(&gateway).unwrap();
    enable_binding(ctx, &ToolId::Codex, binding()).unwrap();
    fixture
}

/// #3974：自动建组关闭时，原生 ID 与带前缀入口同时进网关列表和本地子代理目录。
#[test]
fn native_model_default_is_independent_of_auto_groups_and_preserves_the_account() {
    use codex_plus_core::gateway::{credentials, native_models, route::resolve_plan, server::exposed_models};
    use codex_plus_core::gateway::store::CredentialSettings;

    let _state = crate::common::IsolatedTestState::new();
    let fixture = native_model_fixture();
    let ctx = &fixture.ctx;
    let model = "gpt-6.3-astra";
    let before = ctx.gateway.load().unwrap();
    assert!(!exposed_models(&before, &ToolId::Codex).contains(&model.to_string()));
    credentials::set_credential_settings(&ctx.gateway, "native-default-login", "official", CredentialSettings {
        models: vec!["gpt-6.2-sol".into()],
        ..Default::default()
    }).unwrap();
    assert!(native_models::save_default(&ctx.gateway, model, Some("native-default-login"), None).is_err());
    assert!(native_models::save_default(&ctx.gateway, model, Some("native-default-login"), Some("official")).is_err());
    native_models::save_default(&ctx.gateway, model, Some("native-default-login"), Some("second")).unwrap();
    native_models::save_default(&ctx.gateway, "gpt-6.2-sol", Some("native-default-api"), None).unwrap();
    // 旧窗口仍可能用保存前的表单更新 Agent 接入设置。
    enable_binding(ctx, &ToolId::Codex, before.binding(&ToolId::Codex).unwrap().clone()).unwrap();
    for auto in [false, true] {
        ctx.gateway.update(|gateway| {
            gateway.auto_models = auto;
            Ok(())
        }).unwrap();
        refresh_enabled(ctx).unwrap();
        let gateway = ctx.gateway.load().unwrap();
        let listed = exposed_models(&gateway, &ToolId::Codex);
        let catalog = codex_catalog(ctx);
        let entries = catalog["models"].as_array().unwrap();
        for slug in [model, "native-default-login/gpt-6.3-astra", "native-default-api/gpt-6.3-astra"] {
            assert_eq!(listed.iter().filter(|item| *item == slug).count(), 1, "{slug}");
            let entry = entries.iter().find(|entry| entry["slug"] == slug).unwrap();
            assert_ne!(entry["visibility"], "hide", "{slug}");
        }
        let bare = entries.iter().find(|entry| entry["slug"] == model).unwrap();
        let official = entries.iter().find(|entry| entry["slug"] == "native-default-login/gpt-6.3-astra").unwrap();
        assert_eq!(bare["codex_plus_group_id"], "native-default-login");
        assert_eq!(bare["context_window"], official["context_window"]);
        assert_eq!(bare["supported_reasoning_levels"], official["supported_reasoning_levels"]);
        assert!(bare["supported_reasoning_levels"].as_array().unwrap()
            .iter().any(|level| level["effort"] == "ultra"));
        for slug in [model, "GPT-6.3-ASTRA[1M]"] {
            let plan = resolve_plan(&gateway, &ToolId::Codex, slug, None).unwrap();
            assert_eq!(plan.candidates.len(), 1);
            assert_eq!(plan.candidates[0].relay.id, "native-default-login");
            assert_eq!(plan.candidates[0].relay.account_id, "second");
            assert_eq!(plan.candidates[0].upstream_model, model);
        }
        for slug in ["native-default-api/gpt-6.3-astra", "gpt-6.2-sol"] {
            let plan = resolve_plan(&gateway, &ToolId::Codex, slug, None).unwrap();
            assert_eq!(plan.candidates.len(), 1);
            assert_eq!(plan.candidates[0].relay.id, "native-default-api");
        }
    }
    native_models::save_default(&ctx.gateway, model, None, None).unwrap();
    let gateway = ctx.gateway.load().unwrap();
    assert_eq!(resolve_plan(&gateway, &ToolId::Codex, model, None).unwrap().candidates.len(), 2);
    assert_eq!(gateway.binding(&ToolId::Codex).unwrap().native_model_defaults.len(), 1);
}

#[test]
fn native_model_default_never_hands_off_to_another_account_or_paid_api() {
    use codex_plus_core::gateway::{credentials, native_models, route::resolve_plan, server::exposed_models};
    use codex_plus_core::gateway::store::CredentialSettings;

    let _state = crate::common::IsolatedTestState::new();
    let fixture = native_model_fixture();
    let ctx = &fixture.ctx;
    let store = &ctx.gateway;
    let model = "gpt-6.3-astra";
    native_models::save_default(store, model, Some("native-default-login"), Some("second")).unwrap();
    native_models::save_default(store, "gpt-6.2-sol", Some("native-default-login"), Some("official")).unwrap();
    let mut selected = binding();
    selected.model = model.into();
    enable_binding(ctx, &ToolId::Codex, selected).unwrap();
    let assert_blocked = || {
        let gateway = store.load().unwrap();
        for name in [model, ""] {
            let error = resolve_plan(&gateway, &ToolId::Codex, name, None).err().unwrap();
            assert!(error.to_string().contains("固定"), "{error}");
        }
        let listed = exposed_models(&gateway, &ToolId::Codex);
        assert!(!listed.contains(&model.to_string()));
        assert!(listed.contains(&format!("native-default-api/{model}")));
        assert!(resolve_plan(&gateway, &ToolId::Codex, "native-default-api/gpt-6.3-astra", None).is_ok());
    };
    credentials::set_credential_settings(store, "native-default-login", "second", CredentialSettings {
        disabled: true,
        ..Default::default()
    }).unwrap();
    assert_blocked();
    refresh_enabled(ctx).unwrap();
    assert!(codex_catalog(ctx)["models"].as_array().unwrap().iter()
        .any(|entry| entry["slug"] == "native-default-api/gpt-6.3-astra"));
    credentials::set_credential_settings(store, "native-default-login", "second", Default::default()).unwrap();
    set_provider_enabled(store, "native-default-login", false).unwrap();
    assert_blocked();
    set_provider_enabled(store, "native-default-login", true).unwrap();
    set_pool_member(store, &[ToolId::Codex], "native-default-login", false).unwrap();
    assert_blocked();
    set_pool_member(store, &[ToolId::Codex], "native-default-login", true).unwrap();
    let promoted = credentials::remove_account(store, "native-default-login", "official").unwrap();
    let plan = resolve_plan(&promoted, &ToolId::Codex, model, None).unwrap();
    assert_eq!(plan.candidates.len(), 1);
    assert_eq!(plan.candidates[0].relay.id, "native-default-login");
    assert!(plan.candidates[0].relay.account_id.is_empty());
    assert!(resolve_plan(&promoted, &ToolId::Codex, "gpt-6.2-sol", None).is_err());
    let provider = promoted.provider("native-default-login").unwrap().clone();
    store.update(|gateway| {
        let relay = &mut gateway.providers.iter_mut().find(|p| p.relay.id == "native-default-login").unwrap().relay;
        relay.auth_contents = selected_login("replacement");
        Ok(())
    }).unwrap();
    assert_blocked();
    delete_provider(store, "native-default-login").unwrap();
    assert_blocked();
    store.update(|gateway| {
        gateway.providers.push(provider);
        Ok(())
    }).unwrap();
    assert_blocked();
    native_models::save_default(store, model, Some("native-default-login"), Some("official")).unwrap();
    assert!(resolve_plan(&store.load().unwrap(), &ToolId::Codex, model, None).is_ok());
}

#[test]
fn explicit_native_selection_updates_managed_session_identity_without_changing_gateway_route() {
    use codex_plus_core::gateway::apply::sync_codex_identity_after_selection;
    use codex_plus_core::settings::{NativeAuthSelection, RelaySessionProvider};
    let fixture = fixture(29557);
    let ctx = &fixture.ctx;
    seed_unsigned_managed_codex(ctx);
    for account in ["account-a", "account-b"] {
        let mut settings = ctx.settings.load().unwrap();
        settings.native_auth_selection = Some(NativeAuthSelection::Account { account_ref: account.into() });
        ctx.settings.save(&settings).unwrap();
        std::fs::write(ctx.codex_home.join("auth.json"), selected_login(account)).unwrap();
        let previous_generation = codex_plus_core::gateway::connection_generation::read(&ctx.codex_home).unwrap();
        sync_codex_identity_after_selection(ctx).unwrap();
        assert_ne!(codex_plus_core::gateway::connection_generation::read(&ctx.codex_home).unwrap(), previous_generation);
        let settings = ctx.settings.load().unwrap();
        assert_eq!(settings.active_relay_session_provider(), RelaySessionProvider::Openai);
        let config = std::fs::read_to_string(ctx.codex_home.join("config.toml")).unwrap();
        assert!(config.contains("model_provider = \"openai\""));
        assert!(config.contains("http://127.0.0.1:29557/gw/codex/v1"));
        assert_eq!(codex_plus_core::gateway::drift::check(ctx, &ToolId::Codex), None);
        let auth: Value = serde_json::from_str(
            &std::fs::read_to_string(ctx.codex_home.join("auth.json")).unwrap()).unwrap();
        assert_eq!(auth["tokens"]["account_id"], account);
    }
}

#[test]
fn explicitly_selected_disabled_subscription_is_not_stripped_as_a_stale_lent_login() {
    use codex_plus_core::gateway::apply::{add_provider, sync_codex_identity};
    use codex_plus_core::settings::{NativeAuthSelection, RelaySessionProvider};
    let fixture = fixture(29558);
    let ctx = &fixture.ctx;
    seed_unsigned_managed_codex(ctx);
    let auth = selected_login("saved-disabled");
    let (_, id) = add_provider(&ctx.gateway, RelayProfile {
        name: "Saved disabled account".into(), relay_mode: RelayMode::Official,
        auth_contents: auth.clone(), ..Default::default()
    }, "login:chatgpt", None).unwrap();
    set_provider_enabled(&ctx.gateway, &id, false).unwrap();
    let mut settings = ctx.settings.load().unwrap();
    settings.native_auth_selection = Some(NativeAuthSelection::Account { account_ref: id });
    ctx.settings.save(&settings).unwrap();
    std::fs::write(ctx.codex_home.join("auth.json"), auth).unwrap();
    assert!(sync_codex_identity(ctx).unwrap());
    assert_eq!(ctx.settings.load().unwrap().active_relay_session_provider(), RelaySessionProvider::Openai);
    let auth: Value = serde_json::from_str(
        &std::fs::read_to_string(ctx.codex_home.join("auth.json")).unwrap()).unwrap();
    assert_eq!(auth["tokens"]["account_id"], "saved-disabled");
}

#[test]
fn native_selection_does_not_reconnect_a_disabled_or_taken_over_gateway() {
    use codex_plus_core::gateway::{apply::sync_codex_identity_after_selection, connection_generation};
    let fixture = fixture(29560);
    let ctx = &fixture.ctx;
    seed_unsigned_managed_codex(ctx);
    let initial = connection_generation::read(&ctx.codex_home).unwrap();
    ctx.gateway.update(|gateway| {
        gateway.bindings.get_mut("codex").unwrap().enabled = false;
        Ok(())
    }).unwrap();
    sync_codex_identity_after_selection(ctx).unwrap();
    assert_eq!(connection_generation::read(&ctx.codex_home).unwrap(), initial);
    ctx.gateway.update(|gateway| {
        gateway.bindings.get_mut("codex").unwrap().enabled = true;
        Ok(())
    }).unwrap();
    std::fs::write(ctx.codex_home.join("config.toml"),
        "model_provider = \"custom\"\n[model_providers.custom]\nbase_url = \"https://other.example/v1\"\n").unwrap();
    sync_codex_identity_after_selection(ctx).unwrap();
    assert_eq!(connection_generation::read(&ctx.codex_home).unwrap(), initial);
}

#[test]
fn native_login_after_explicit_sign_out_is_kept_when_synchronizing_gateway_identity() {
    use codex_plus_core::gateway::apply::sync_codex_identity;
    use codex_plus_core::settings::{NativeAuthSelection, RelaySessionProvider};
    let fixture = fixture(29559);
    let ctx = &fixture.ctx;
    seed_unsigned_managed_codex(ctx);
    let mut settings = ctx.settings.load().unwrap();
    settings.native_auth_selection = Some(NativeAuthSelection::None);
    ctx.settings.save(&settings).unwrap();
    let mut login: Value = serde_json::from_str(&selected_login("new-native-account")).unwrap();
    login["OPENAI_API_KEY"] = json!("fixture-api-key");
    login["last_refresh"] = json!("2026-11-14T00:00:00Z");
    login["external-field"] = json!({"preserved": true});
    std::fs::write(ctx.codex_home.join("auth.json"), login.to_string()).unwrap();
    assert!(sync_codex_identity(ctx).unwrap());
    let settings = ctx.settings.load().unwrap();
    assert_eq!(settings.active_relay_session_provider(), RelaySessionProvider::Openai);
    assert!(settings.native_auth_selection.is_none());
    let auth: Value = serde_json::from_str(
        &std::fs::read_to_string(ctx.codex_home.join("auth.json")).unwrap()).unwrap();
    assert_eq!(auth["tokens"], login["tokens"]);
    assert_eq!(auth["auth_mode"], "chatgpt");
    assert_eq!(auth["last_refresh"], login["last_refresh"]);
    assert_eq!(auth["external-field"], login["external-field"]);
    assert!(auth["OPENAI_API_KEY"].as_str().is_some_and(|key| key.starts_with("cpx-gw-codex-")));
    let applied_auth = std::fs::read(ctx.codex_home.join("auth.json")).unwrap();
    assert!(!sync_codex_identity(ctx).unwrap());
    assert_eq!(std::fs::read(ctx.codex_home.join("auth.json")).unwrap(), applied_auth);
}

#[test]
fn native_login_clears_old_sign_out_choice_even_when_the_connection_already_matches() {
    use codex_plus_core::gateway::{apply::sync_codex_identity, connection_generation};
    use codex_plus_core::settings::NativeAuthSelection;
    let fixture = fixture(29561);
    let ctx = &fixture.ctx;
    seed_unsigned_managed_codex(ctx);
    let login = selected_login("new-native-account");
    std::fs::write(ctx.codex_home.join("auth.json"), &login).unwrap();
    assert!(sync_codex_identity(ctx).unwrap());
    let mut settings = ctx.settings.load().unwrap();
    settings.native_auth_selection = Some(NativeAuthSelection::None);
    ctx.settings.save(&settings).unwrap();
    let config = std::fs::read(ctx.codex_home.join("config.toml")).unwrap();
    let auth = std::fs::read(ctx.codex_home.join("auth.json")).unwrap();
    let generation = connection_generation::read(&ctx.codex_home).unwrap();
    assert!(!sync_codex_identity(ctx).unwrap());
    assert!(ctx.settings.load().unwrap().native_auth_selection.is_none());
    assert_eq!(std::fs::read(ctx.codex_home.join("auth.json")).unwrap(), auth);
    assert_eq!(std::fs::read(ctx.codex_home.join("config.toml")).unwrap(), config);
    assert_eq!(connection_generation::read(&ctx.codex_home).unwrap(), generation);
}

#[test]
fn gateway_reapplication_respects_a_native_login_after_explicit_sign_out() {
    use codex_plus_core::settings::{NativeAuthSelection, RelaySessionProvider};
    let fixture = fixture(29562);
    let ctx = &fixture.ctx;
    seed_unsigned_managed_codex(ctx);
    let mut settings = ctx.settings.load().unwrap();
    settings.native_auth_selection = Some(NativeAuthSelection::None);
    ctx.settings.save(&settings).unwrap();
    let login = selected_login("native-reapplication");
    std::fs::write(ctx.codex_home.join("auth.json"), &login).unwrap();
    enable_binding(ctx, &ToolId::Codex, binding()).unwrap();
    let settings = ctx.settings.load().unwrap();
    assert!(settings.native_auth_selection.is_none());
    assert_eq!(settings.active_relay_session_provider(), RelaySessionProvider::Openai);
    let auth: Value = serde_json::from_slice(&std::fs::read(ctx.codex_home.join("auth.json")).unwrap()).unwrap();
    assert_eq!(auth["tokens"], serde_json::from_str::<Value>(&login).unwrap()["tokens"]);
}

#[test]
fn explicit_sign_out_without_live_login_does_not_borrow_an_available_pool_account() {
    use codex_plus_core::gateway::apply::{add_provider, sync_codex_identity};
    use codex_plus_core::settings::{NativeAuthSelection, RelaySessionProvider};
    let fixture = fixture(29563);
    let ctx = &fixture.ctx;
    seed_unsigned_managed_codex(ctx);
    add_provider(&ctx.gateway, RelayProfile {
        name: "Available saved login".into(), relay_mode: RelayMode::Official,
        auth_contents: selected_login("saved-pool-account"), ..Default::default()
    }, "login:chatgpt", None).unwrap();
    let mut settings = ctx.settings.load().unwrap();
    settings.native_auth_selection = Some(NativeAuthSelection::None);
    ctx.settings.save(&settings).unwrap();
    for live in [r#"{"OPENAI_API_KEY":"fixture-key"}"#,
        r#"{"OPENAI_API_KEY":"fixture-key","tokens":{"access_token":"  "}}"#] {
        std::fs::write(ctx.codex_home.join("auth.json"), live).unwrap();
        sync_codex_identity(ctx).unwrap();
        enable_binding(ctx, &ToolId::Codex, binding()).unwrap();
        let settings = ctx.settings.load().unwrap();
        assert_eq!(settings.native_auth_selection, Some(NativeAuthSelection::None));
        assert_eq!(settings.active_relay_session_provider(), RelaySessionProvider::Custom);
        let auth: Value = serde_json::from_slice(&std::fs::read(ctx.codex_home.join("auth.json")).unwrap()).unwrap();
        assert!(auth.get("tokens").is_none());
    }
}

#[test]
fn native_relogin_to_a_disabled_pool_account_survives_refresh_and_new_loans_still_return() {
    use codex_plus_core::gateway::apply::{add_provider, sync_codex_identity};
    use codex_plus_core::settings::NativeAuthSelection;
    let fixture = fixture(29564);
    let ctx = &fixture.ctx;
    seed_unsigned_managed_codex(ctx);
    let stored = selected_login("shared-account");
    let (_, id) = add_provider(&ctx.gateway, RelayProfile {
        name: "Saved login".into(), relay_mode: RelayMode::Official,
        auth_contents: stored.clone(), ..Default::default()
    }, "login:chatgpt", None).unwrap();
    ctx.gateway.update(|gateway| {
        let provider = gateway.providers.iter_mut().find(|p| p.relay.id == id).unwrap();
        let mut auth: Value = serde_json::from_str(&provider.relay.auth_contents)?;
        auth[codex_plus_core::official_login::LENT_TO_CODEX_MARKER] = json!(true);
        provider.relay.auth_contents = auth.to_string();
        provider.enabled = false;
        Ok(())
    }).unwrap();
    let mut settings = ctx.settings.load().unwrap();
    settings.native_auth_selection = Some(NativeAuthSelection::None);
    ctx.settings.save(&settings).unwrap();
    let mut native: Value = serde_json::from_str(&stored).unwrap();
    native["tokens"]["access_token"] = json!("new-native-access");
    native["tokens"]["refresh_token"] = json!("new-native-refresh");
    std::fs::write(ctx.codex_home.join("auth.json"), native.to_string()).unwrap();
    sync_codex_identity(ctx).unwrap();
    assert!(ctx.settings.load().unwrap().native_auth_selection.is_none());
    let gateway = ctx.gateway.load().unwrap();
    assert!(!codex_plus_core::official_login::is_lent_to_codex(&gateway.provider(&id).unwrap().relay));
    let pool_auth: Value = serde_json::from_str(&gateway.provider(&id).unwrap().relay.auth_contents).unwrap();
    assert_eq!(pool_auth["tokens"], serde_json::from_str::<Value>(&stored).unwrap()["tokens"]);
    for _ in 0..2 {
        refresh_enabled(ctx).unwrap();
        enable_binding(ctx, &ToolId::Codex, binding()).unwrap();
        let auth: Value = serde_json::from_slice(&std::fs::read(ctx.codex_home.join("auth.json")).unwrap()).unwrap();
        assert_eq!(auth["tokens"], native["tokens"]);
    }
    // 用户再退出后，下一次真正借出的登录仍由原有借用生命周期管理。
    std::fs::write(ctx.codex_home.join("auth.json"), r#"{"OPENAI_API_KEY":"fixture"}"#).unwrap();
    set_provider_enabled(&ctx.gateway, &id, true).unwrap();
    refresh_enabled(ctx).unwrap();
    assert!(codex_plus_core::official_login::is_lent_to_codex(&ctx.gateway.load().unwrap().provider(&id).unwrap().relay));
    set_provider_enabled(&ctx.gateway, &id, false).unwrap();
    refresh_enabled(ctx).unwrap();
    let auth: Value = serde_json::from_slice(&std::fs::read(ctx.codex_home.join("auth.json")).unwrap()).unwrap();
    assert!(auth.get("tokens").is_none());
}

#[test]
fn a_disabled_loan_in_the_same_workspace_does_not_own_another_users_native_login() {
    use base64::Engine;
    use codex_plus_core::gateway::apply::{add_provider, sync_codex_identity};
    use codex_plus_core::settings::NativeAuthSelection;
    let fixture = fixture(29565);
    let ctx = &fixture.ctx;
    seed_unsigned_managed_codex(ctx);
    let mut stored: Value = serde_json::from_str(&selected_login("team-workspace")).unwrap();
    stored[codex_plus_core::official_login::LENT_TO_CODEX_MARKER] = json!(true);
    let (_, id) = add_provider(&ctx.gateway, RelayProfile {
        name: "Other member".into(), relay_mode: RelayMode::Official,
        auth_contents: stored.to_string(), ..Default::default()
    }, "login:chatgpt", None).unwrap();
    set_provider_enabled(&ctx.gateway, &id, false).unwrap();
    let mut settings = ctx.settings.load().unwrap();
    settings.native_auth_selection = Some(NativeAuthSelection::None);
    ctx.settings.save(&settings).unwrap();
    let mut native = stored;
    native["tokens"]["id_token"] = json!(format!("e30.{}.fixture",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
            json!({"sub":"different-native-user"}).to_string())));
    native["tokens"]["access_token"] = json!("different-user-access");
    native["tokens"]["refresh_token"] = json!("different-user-refresh");
    std::fs::write(ctx.codex_home.join("auth.json"), native.to_string()).unwrap();
    sync_codex_identity(ctx).unwrap();
    refresh_enabled(ctx).unwrap();
    let auth: Value = serde_json::from_slice(&std::fs::read(ctx.codex_home.join("auth.json")).unwrap()).unwrap();
    assert_eq!(auth["tokens"], native["tokens"]);
    assert!(codex_plus_core::official_login::is_lent_to_codex(&ctx.gateway.load().unwrap().provider(&id).unwrap().relay));
}

/// Codex 自己没登录、池里有网关登录的 ChatGPT 账号：接入时借给 Codex 登录（官方身份），
/// 借出期间以 Codex 那份 token 为准；断开时把最新一代收回网关，Codex 回到没登录的样子。
#[test]
fn pool_chatgpt_account_is_lent_to_codex_and_taken_back() {
    use base64::Engine;
    let fixture = fixture(57398);
    let ctx = &fixture.ctx;
    std::fs::create_dir_all(&ctx.codex_home).unwrap();
    let mut direct = codex_plus_core::provider_import::pool_relay_profile(
        "直连",
        "https://api.direct.test/v1",
        "sk-direct",
        RelayProtocol::Responses,
        "gpt-direct",
        "gpt-direct",
        &[],
    )
    .unwrap();
    direct.id = "direct".into();
    direct.relay_mode = RelayMode::PureApi;
    codex_plus_core::relay_config::normalize_relay_profile_for_storage(&mut direct).unwrap();
    let mut seeded = BackendSettings::default();
    seeded.relay_profiles_enabled = true;
    seeded.relay_profiles = vec![direct];
    seeded.active_relay_id = "direct".into();
    codex_plus_core::relay_switch::switch_relay_profile_in_home(
        &ctx.settings,
        &ctx.codex_home,
        seeded,
        "",
    )
    .unwrap();
    let auth_path = ctx.codex_home.join("auth.json");
    let read_auth = || -> Value {
        serde_json::from_str(&std::fs::read_to_string(&auth_path).unwrap_or_default())
            .unwrap_or(Value::Null)
    };
    assert!(read_auth().get("tokens").is_none(), "Codex 本来没登录");

    let id_token = format!(
        "e30.{}.signature",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
            json!({
                "sub": "pool-user",
                "https://api.openai.com/auth": { "chatgpt_account_id": "acc-pool" }
            }).to_string()
        )
    );
    // 网关里登录的 ChatGPT 账号。
    let chatgpt = RelayProfile {
        name: "ChatGPT Pro".into(),
        relay_mode: RelayMode::Official,
        protocol: RelayProtocol::Responses,
        auth_contents: json!({
            "auth_mode": "chatgpt",
            "codex_plus_gateway": true,
            "tokens": { "id_token": id_token, "access_token": "at-1", "refresh_token": "rt-1", "account_id": "acc-pool" }
        })
        .to_string(),
        model_list: "gpt-6.1-sol".into(),
        ..RelayProfile::default()
    };
    let (_, pool_id) =
        codex_plus_core::gateway::apply::add_provider(&ctx.gateway, chatgpt, "login:chatgpt", None)
            .unwrap();

    enable_binding(ctx, &ToolId::Codex, binding()).unwrap();
    let auth = read_auth();
    assert_eq!(auth["auth_mode"], "chatgpt");
    assert_eq!(auth["tokens"]["account_id"], "acc-pool");
    assert_eq!(auth["tokens"]["refresh_token"], "rt-1");
    assert_eq!(auth["tokens"]["id_token"], id_token);
    assert_eq!(
        ctx.settings.load().unwrap().active_relay_session_provider(),
        codex_plus_core::settings::RelaySessionProvider::Openai,
        "借到登录后以官方身份接入"
    );
    assert_eq!(
        codex_plus_core::gateway::drift::check(ctx, &ToolId::Codex),
        None,
        "刚接入不算被改"
    );
    let lent = ctx.gateway.load().unwrap();
    assert!(codex_plus_core::official_login::is_lent_to_codex(
        &lent.provider(&pool_id).unwrap().relay
    ));

    // 借出期间 Codex 自己刷新了 token。
    let mut refreshed = read_auth();
    refreshed["tokens"]["access_token"] = json!("at-2");
    refreshed["tokens"]["refresh_token"] = json!("rt-2");
    std::fs::write(&auth_path, refreshed.to_string()).unwrap();

    let settings = ctx.settings.load().unwrap();
    disable_binding(ctx, &settings, &ToolId::Codex).unwrap();
    let back = ctx.gateway.load().unwrap();
    let relay = &back.provider(&pool_id).unwrap().relay;
    assert!(!codex_plus_core::official_login::is_lent_to_codex(relay));
    let pool_auth: Value = serde_json::from_str(&relay.auth_contents).unwrap();
    assert_eq!(pool_auth["tokens"]["refresh_token"], "rt-2", "收回最新一代");
    assert_eq!(pool_auth["codex_plus_gateway"], true);
    assert!(read_auth().get("tokens").is_none(), "Codex 回到没登录");
    assert_eq!(ctx.settings.load().unwrap().active_relay_id, "direct");
}

/// 借出的 ChatGPT 账号在池里被停用后，auth.json 里残留的登录态要在下一次接入/刷新
/// 时被清掉：Codex 回到纯 API Key 模式，而不是带着过期代际的 token 弹官方登录门。
#[test]
fn disabled_pool_account_login_is_stripped_from_codex_auth() {
    use base64::Engine;
    let fixture = fixture(57403);
    let ctx = &fixture.ctx;
    std::fs::create_dir_all(&ctx.codex_home).unwrap();
    let mut direct = codex_plus_core::provider_import::pool_relay_profile(
        "直连",
        "https://api.direct.test/v1",
        "sk-direct",
        RelayProtocol::Responses,
        "gpt-direct",
        "gpt-direct",
        &[],
    )
    .unwrap();
    direct.id = "direct".into();
    direct.relay_mode = RelayMode::PureApi;
    codex_plus_core::relay_config::normalize_relay_profile_for_storage(&mut direct).unwrap();
    let mut seeded = BackendSettings::default();
    seeded.relay_profiles_enabled = true;
    seeded.relay_profiles = vec![direct];
    seeded.active_relay_id = "direct".into();
    codex_plus_core::relay_switch::switch_relay_profile_in_home(
        &ctx.settings,
        &ctx.codex_home,
        seeded,
        "",
    )
    .unwrap();
    let auth_path = ctx.codex_home.join("auth.json");
    let read_auth = || -> Value {
        serde_json::from_str(&std::fs::read_to_string(&auth_path).unwrap_or_default())
            .unwrap_or(Value::Null)
    };

    let id_token = format!(
        "e30.{}.signature",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
            json!({
                "sub": "pool-user",
                "https://api.openai.com/auth": { "chatgpt_account_id": "acc-pool" }
            }).to_string()
        )
    );
    let chatgpt = RelayProfile {
        name: "ChatGPT Pro".into(),
        relay_mode: RelayMode::Official,
        protocol: RelayProtocol::Responses,
        auth_contents: json!({
            "auth_mode": "chatgpt",
            "codex_plus_gateway": true,
            "tokens": { "id_token": id_token, "access_token": "at-1", "refresh_token": "rt-1", "account_id": "acc-pool" }
        })
        .to_string(),
        model_list: "gpt-6.1-sol".into(),
        ..RelayProfile::default()
    };
    let (_, pool_id) =
        codex_plus_core::gateway::apply::add_provider(&ctx.gateway, chatgpt, "login:chatgpt", None)
            .unwrap();
    enable_binding(ctx, &ToolId::Codex, binding()).unwrap();
    assert_eq!(read_auth()["tokens"]["account_id"], "acc-pool", "已借出");

    let mut rotated = read_auth();
    rotated["tokens"]["access_token"] = json!("at-2");
    rotated["tokens"]["refresh_token"] = json!("rt-2");
    rotated["last_refresh"] = json!("2026-11-18T13:15:00Z");
    rotated["desktop_extra"] = json!({"keep": true});
    std::fs::write(&auth_path, rotated.to_string()).unwrap();

    // 用户在共享供应商里停用了这个账号。
    ctx.gateway
        .update(|gateway| {
            let provider = gateway
                .providers
                .iter_mut()
                .find(|provider| provider.relay.id == pool_id)
                .unwrap();
            provider.enabled = false;
            Ok(())
        })
        .unwrap();

    // 池变动后重写开着的 Agent 配置：auth.json 里的残留登录被清掉。
    codex_plus_core::gateway::apply::refresh_enabled(ctx).unwrap();
    let auth = read_auth();
    assert!(auth.get("tokens").is_none(), "停用账号的登录被清掉");
    assert!(auth.get("auth_mode").is_none());
    assert!(auth.get("last_refresh").is_none());
    assert_eq!(auth["desktop_extra"], rotated["desktop_extra"]);
    // 先收回桌面上的整套凭据，再清理借出标记。再次启用不能把旧代次借回去。
    let pool = ctx.gateway.load().unwrap();
    let relay = &pool.provider(&pool_id).unwrap().relay;
    assert!(!codex_plus_core::official_login::is_lent_to_codex(relay));
    let pool_auth: Value = serde_json::from_str(&relay.auth_contents).unwrap();
    assert_eq!(pool_auth["tokens"], rotated["tokens"]);
    assert_eq!(pool_auth["last_refresh"], rotated["last_refresh"]);
    assert!(pool_auth.get("desktop_extra").is_none());

    set_provider_enabled(&ctx.gateway, &pool_id, true).unwrap();
    refresh_enabled(ctx).unwrap();
    assert_eq!(read_auth()["tokens"], rotated["tokens"]);
    assert_eq!(read_auth()["last_refresh"], rotated["last_refresh"]);
    assert_eq!(read_auth()["desktop_extra"], rotated["desktop_extra"]);
}
/// 解析出的代理就是它（不退回系统代理或进程级代理），建 client 时关掉所有代理。
#[test]
fn gateway_provider_proxy_can_be_direct() {
    let fixture = fixture(57402);
    let ctx = &fixture.ctx;
    let mut input = deepseek_input();
    input.name = "直连测试".into();
    input.proxy = Some(" Direct ".into());
    let (_, id) = create_provider(&ctx.gateway, &input, "preset:deepseek", None).unwrap();
    let loaded = ctx.gateway.load().unwrap();
    let provider = loaded.provider(&id).unwrap();
    assert_eq!(provider.proxy, codex_plus_core::relay_proxy::DIRECT_PROXY);
    assert_eq!(
        codex_plus_core::relay_proxy::proxy_for_relay(&provider.relay).as_deref(),
        Some(codex_plus_core::relay_proxy::DIRECT_PROXY)
    );
    assert!(
        codex_plus_core::http_client::proxied_client_for_relay("test", &provider.relay).is_ok(),
        "直连不能被当成代理地址去解析"
    );
    // 详情里单独改代理也认直连。
    let mut input = deepseek_input();
    input.proxy = Some(String::new());
    update_provider(&ctx.gateway, &id, &input).unwrap();
    input.proxy = Some("DIRECT".into());
    update_provider(&ctx.gateway, &id, &input).unwrap();
    assert_eq!(
        ctx.gateway.load().unwrap().provider(&id).unwrap().proxy,
        codex_plus_core::relay_proxy::DIRECT_PROXY
    );
}

/// 网关供应商的独立代理存在 gateway.json，载入后只用它（不按 id 查直连模式的代理表）；
/// 编辑时不传表示不改，空串表示清掉，写错的地址拦下。
#[test]
fn gateway_provider_proxy_is_its_own_setting() {
    let fixture = fixture(57400);
    let ctx = &fixture.ctx;
    let mut input = deepseek_input();
    input.name = "代理测试".into();
    input.proxy = Some(" http://127.0.0.1:7890 ".into());
    let (_, id) = create_provider(&ctx.gateway, &input, "preset:deepseek", None).unwrap();
    let loaded = ctx.gateway.load().unwrap();
    let provider = loaded.provider(&id).unwrap();
    assert_eq!(provider.proxy, "http://127.0.0.1:7890");
    assert_eq!(
        provider.relay.gateway_proxy.as_deref(),
        Some("http://127.0.0.1:7890")
    );
    assert_eq!(
        codex_plus_core::relay_proxy::proxy_for_relay(&provider.relay).as_deref(),
        Some("http://127.0.0.1:7890")
    );

    input.proxy = None;
    update_provider(&ctx.gateway, &id, &input).unwrap();
    assert_eq!(
        ctx.gateway.load().unwrap().provider(&id).unwrap().proxy,
        "http://127.0.0.1:7890",
        "不传不改"
    );
    input.proxy = Some(String::new());
    update_provider(&ctx.gateway, &id, &input).unwrap();
    let cleared = ctx.gateway.load().unwrap();
    assert_eq!(cleared.provider(&id).unwrap().proxy, "");
    assert_eq!(
        cleared
            .provider(&id)
            .unwrap()
            .relay
            .gateway_proxy
            .as_deref(),
        Some("")
    );
    input.proxy = Some("127.0.0.1:7890".into());
    assert!(
        update_provider(&ctx.gateway, &id, &input).is_err(),
        "缺协议头的地址拦下"
    );

    // 详情里单独改价格与代理：地址、Key、模型不动。
    let before = ctx
        .gateway
        .load()
        .unwrap()
        .provider(&id)
        .unwrap()
        .relay
        .clone();
    let price = codex_plus_core::gateway::store::ProviderPrice {
        currency: "USD".into(),
        input: 2.0,
        cached_input: 0.1,
        output: 10.0,
        ..Default::default()
    };
    let pro = codex_plus_core::gateway::store::ProviderPrice {
        currency: "USD".into(),
        input: 4.0,
        cached_input: 0.2,
        output: 16.0,
        ..Default::default()
    };
    let saved = codex_plus_core::gateway::apply::set_provider_extras(
        &ctx.gateway,
        &id,
        Some(price.clone()),
        Some(
            [
                ("deepseek-v4-pro".to_string(), pro.clone()),
                ("deepseek-v4-flash".to_string(), Default::default()),
            ]
            .into(),
        ),
        "socks5://127.0.0.1:1080",
    )
    .unwrap();
    let provider = saved.provider(&id).unwrap();
    assert_eq!(provider.price, Some(price.clone()));
    // 按模型的价格优先，没填（全 0）的项丢掉、回落到默认价；窗口后缀和大小写不影响匹配。
    assert_eq!(provider.model_prices.len(), 1);
    assert_eq!(provider.price_for("DeepSeek-V4-Pro[1M]"), Some(&pro));
    assert_eq!(provider.price_for("deepseek-v4-flash"), Some(&price));
    // 不传按模型的价格时保留原来的。
    let kept =
        codex_plus_core::gateway::apply::set_provider_extras(&ctx.gateway, &id, None, None, "")
            .unwrap();
    assert_eq!(kept.provider(&id).unwrap().model_prices.len(), 1);
    assert_eq!(
        kept.provider(&id).unwrap().price_for("deepseek-v4-flash"),
        None
    );
    assert_eq!(provider.proxy, "socks5://127.0.0.1:1080");
    assert_eq!(provider.relay.base_url, before.base_url);
    assert_eq!(provider.relay.api_key, before.api_key);
    assert_eq!(provider.relay.model_list, before.model_list);
    assert!(
        codex_plus_core::gateway::apply::set_provider_extras(&ctx.gateway, &id, None, None, "bad")
            .is_err()
    );
}

#[test]
fn enabling_requires_a_pool_and_a_routable_model() {
    let fixture = fixture(57393);
    let ctx = &fixture.ctx;
    let mut unknown = binding();
    unknown.model = "not-in-pool".into();
    assert!(enable_binding(ctx, &ToolId::Claude, unknown).is_err());
    // 「挑选」把唯一的供应商排除掉 → 没有可用供应商。
    let mut excluded = binding();
    excluded.pool_exclude = vec!["deepseek".into()];
    assert!(enable_binding(ctx, &ToolId::Claude, excluded).is_err());
    assert!(ctx.gateway.load().unwrap().bindings.is_empty());
    // `<供应商 id>/<模型>` 能路由，即使模型不在列表里。
    let mut qualified = binding();
    qualified.model = "deepseek/deepseek-v4-preview".into();
    assert!(enable_binding(ctx, &ToolId::Claude, qualified).is_ok());
}

#[test]
fn new_providers_follow_agent_picks_and_auto_join() {
    let fixture = fixture(57401);
    let store = &fixture.ctx.gateway;
    // Grok 关掉「添加供应商时自动加入」，Claude 保持默认。
    let mut gateway = store.load().unwrap();
    gateway.bindings.insert("claude".into(), binding());
    let mut grok = binding();
    grok.auto_join_providers = false;
    gateway.bindings.insert("grok".into(), grok);
    store.save(&gateway).unwrap();

    // 没传勾选：按各 Agent 的设置。
    let (gateway, id) = create_provider(store, &deepseek_input(), "preset:deepseek", None).unwrap();
    assert!(!gateway.bindings["claude"].pool_exclude.contains(&id));
    assert!(gateway.bindings["grok"].pool_exclude.contains(&id));

    // 传了勾选：取消勾选的 Agent 不用它，哪怕之前没有绑定也记下来。
    let skip = vec!["claude".to_string(), "codex".to_string()];
    let (gateway, id) =
        create_provider(store, &deepseek_input(), "preset:deepseek", Some(&skip)).unwrap();
    assert!(gateway.bindings["claude"].pool_exclude.contains(&id));
    assert!(gateway.bindings["codex"].pool_exclude.contains(&id));
    assert!(!gateway.bindings["codex"].enabled);
    assert!(
        !gateway.bindings["grok"].pool_exclude.contains(&id),
        "勾选了就给它用"
    );

    // 旧数据没有这个字段时默认自动加入。
    let parsed: AgentBinding = serde_json::from_str("{}").unwrap();
    assert!(parsed.auto_join_providers);
}

#[test]
fn providers_live_only_in_the_gateway_store() {
    let fixture = fixture(57392);
    let store = &fixture.ctx.gateway;
    // 新建：多个 Key 写成命名 Key；重名换成新短名。
    let mut input = deepseek_input();
    input.keys = vec!["sk-a".into(), " sk-b ".into(), "sk-a".into()];
    let (gateway, id) = create_provider(store, &input, "preset:deepseek", None).unwrap();
    assert_eq!(id, "deepseek-2");
    let relay = &gateway.provider("deepseek-2").unwrap().relay;
    assert_eq!(relay.api_keys.len(), 2);
    assert_eq!(relay.api_key, "sk-a");
    assert_eq!(
        gateway.provider("deepseek-2").unwrap().source,
        "preset:deepseek"
    );

    // 读回来地址、模型、Key 都还在。
    let loaded = store.load().unwrap();
    let relay = &loaded.provider("deepseek").unwrap().relay;
    assert_eq!(relay.base_url, "https://api.deepseek.test/v1");
    assert_eq!(relay.api_key, "sk-ds");
    assert_eq!(
        codex_plus_core::gateway::route::relay_models(relay),
        vec!["deepseek-v4-pro", "deepseek-v4-flash"]
    );

    // 编辑：Key 留空沿用原来的，id 不变。
    let mut edit = deepseek_input();
    edit.name = "DeepSeek 主力".into();
    edit.keys.clear();
    edit.model_list = "deepseek-v4-pro".into();
    let gateway = update_provider(store, "deepseek-2", &edit).unwrap();
    let relay = &gateway.provider("deepseek-2").unwrap().relay;
    assert_eq!(relay.name, "DeepSeek 主力");
    assert_eq!(relay.api_keys.len(), 2, "Key 留空时保留原来的两个 Key");

    // 排序、开关、删除。
    let gateway = reorder_providers(store, &["deepseek-2".into()]).unwrap();
    assert_eq!(gateway.providers[0].relay.id, "deepseek-2");
    let gateway = set_provider_enabled(store, "deepseek", false).unwrap();
    assert!(!gateway.provider("deepseek").unwrap().enabled);
    let (_, group) = save_group(
        store,
        &GroupInput {
            id: String::new(),
            name: "Daily coding".into(),
            mode: GroupMode::InOrder,
            sticky: GroupSticky::Session,
            members: vec![
                GroupMember {
                    model: "deepseek-2/deepseek-v4-pro".into(),
                    weight: 1,
                },
                GroupMember {
                    model: "deepseek/deepseek-v4-flash".into(),
                    weight: 1,
                },
            ],
            ..GroupInput::default()
        },
    )
    .unwrap();
    assert_eq!(group, "daily-coding");
    assert_eq!(
        store.load().unwrap().group("daily-coding").unwrap().sticky,
        GroupSticky::Session,
        "会话固定方式随组保存"
    );
    // Agent 绑定里也引用着它（#2897）：删掉后不能留着 `deepseek-2/…`。
    store
        .update(|gateway| {
            let binding = gateway.bindings.entry("codex".to_string()).or_default();
            binding.model = "deepseek-2/deepseek-v4-pro[1M]".into();
            binding.extra_models = vec![
                "deepseek-2/deepseek-v4-pro".into(),
                "deepseek/deepseek-v4-flash".into(),
            ];
            binding.auto_review_model = "deepseek-2/deepseek-v4-pro".into();
            binding.title_model = "deepseek/deepseek-v4-flash".into();
            binding.compaction_model = "deepseek-2/deepseek-v4-flash".into();
            Ok(())
        })
        .unwrap();
    let gateway = delete_provider(store, "deepseek-2").unwrap();
    assert!(gateway.provider("deepseek-2").is_none());
    assert_eq!(
        gateway.group("daily-coding").unwrap().members.len(),
        1,
        "删掉供应商时路由组里指向它的成员一起去掉"
    );
    let binding = &gateway.bindings["codex"];
    assert_eq!(binding.model, "", "默认模型指向它时清空，回落到池里的默认");
    assert_eq!(binding.extra_models, vec!["deepseek/deepseek-v4-flash".to_string()]);
    assert_eq!(binding.auto_review_model, "");
    assert_eq!(binding.title_model, "deepseek/deepseek-v4-flash", "指向别家的不动");
    assert_eq!(binding.compaction_model, "", "压缩模型指向它时清空，回到跟随当前模型");
    assert!(delete_provider(store, "deepseek-2").is_err());
}

#[test]
fn groups_are_saved_validated_and_unlinked_on_delete() {
    let fixture = fixture(57391);
    let store = &fixture.ctx.gateway;
    let member = |model: &str| GroupMember {
        model: model.into(),
        weight: 0,
    };
    assert!(
        save_group(
            store,
            &GroupInput {
                name: "空".into(),
                ..GroupInput::default()
            }
        )
        .is_err(),
        "至少一个成员"
    );
    let (_, fast) = save_group(
        store,
        &GroupInput {
            name: "Fast".into(),
            mode: GroupMode::Rotate,
            members: vec![
                member("deepseek-v4-flash"),
                member("group/fast"),
                member("deepseek-v4-flash"),
            ],
            ..GroupInput::default()
        },
    )
    .unwrap();
    let (gateway, coder) = save_group(
        store,
        &GroupInput {
            name: "Coder".into(),
            members: vec![member("deepseek/deepseek-v4-pro"), member("group/fast")],
            ..GroupInput::default()
        },
    )
    .unwrap();
    let saved = gateway.group(&fast).unwrap();
    assert_eq!(saved.members.len(), 1, "去掉自引用和重复成员");
    assert_eq!(saved.members[0].weight, 1, "权重至少为 1");
    assert_eq!(saved.mode, GroupMode::Rotate);
    assert_eq!(saved.sticky, GroupSticky::Cache, "没填时默认缓存期内固定");
    let gateway = delete_group(store, &fast).unwrap();
    assert_eq!(
        gateway.group(&coder).unwrap().members.len(),
        1,
        "删掉的组从别的组里移除"
    );
}

#[test]
fn group_switch_persists_and_refreshes_agent_model_catalogs() {
    let fixture = fixture(57390);
    let store = &fixture.ctx.gateway;
    let legacy: codex_plus_core::gateway::store::GatewayGroup = serde_json::from_value(json!({
        "id": "legacy", "name": "Legacy", "members": []
    })).unwrap();
    assert!(!legacy.disabled);

    let mut input = GroupInput {
        name: "Daily".into(),
        members: vec![GroupMember { model: "deepseek-v4-pro".into(), weight: 1 }],
        ..GroupInput::default()
    };
    let (_, id) = save_group(store, &input).unwrap();
    input.id = id.clone();
    input.disabled = Some(true);
    save_group(store, &input).unwrap();
    input.disabled = None;
    input.name = "Daily renamed".into();
    let (gateway, _) = save_group(store, &input).unwrap();
    assert!(store.load().unwrap().group(&id).unwrap().disabled);
    let binding = AgentBinding {
        model: format!("group/{id}"),
        extra_models: vec![format!("group/{id}[1M]")],
        claude_roles: ClaudeRoleModels {
            opus: format!("group/{id}"),
            sonnet: format!("group/{id}"),
            haiku: format!("group/{id}[1M]"),
            subagent: format!("group/{id}"),
            ..ClaudeRoleModels::default()
        },
        token: "test-token".into(),
        ..AgentBinding::default()
    };
    let codex = codex_plus_core::gateway::apply::codex_gateway_profile(&gateway, &binding, 57390, false).unwrap();
    let grok = codex_plus_core::gateway::apply::grok_gateway_profile(&gateway, &binding, 57390);
    let wiring = codex_plus_core::gateway::agents::connect::wiring(&gateway, &binding, "opencode", 57390);
    assert_eq!(codex.model, "deepseek-v4-pro");
    assert_eq!(wiring.default_model, "deepseek-v4-pro");
    assert_eq!(wiring.small_model, "deepseek-v4-pro");
    let claude = codex_plus_core::gateway::apply::claude_gateway_provider(&gateway, &binding, 57390);
    for key in ["ANTHROPIC_MODEL", "ANTHROPIC_DEFAULT_OPUS_MODEL", "ANTHROPIC_DEFAULT_FABLE_MODEL", "ANTHROPIC_DEFAULT_SONNET_MODEL", "ANTHROPIC_DEFAULT_HAIKU_MODEL", "CLAUDE_CODE_SUBAGENT_MODEL"] {
        assert_eq!(claude.settings_config["env"][key], "deepseek-v4-pro", "{key}");
    }
    for text in [&codex.model_list, &codex.config_contents, &codex.model_metadata, &grok.model_list] {
        assert!(!text.contains(&format!("group/{id}")), "{text}");
    }
    assert!(!wiring.models.iter().any(|model| model.id.starts_with(&format!("group/{id}"))));
    input.disabled = Some(false);
    let (gateway, _) = save_group(store, &input).unwrap();
    assert!(!gateway.group(&id).unwrap().disabled);
    assert_eq!(gateway.group(&id).unwrap().name, "Daily renamed");
    assert_eq!(codex_plus_core::gateway::route::binding_default_model(&gateway, &binding), format!("group/{id}"));
    let claude = codex_plus_core::gateway::apply::claude_gateway_provider(&gateway, &binding, 57390);
    assert_eq!(claude.settings_config["env"]["ANTHROPIC_DEFAULT_HAIKU_MODEL"], format!("group/{id}"));
    let wiring = codex_plus_core::gateway::agents::connect::wiring(&gateway, &binding, "opencode", 57390);
    assert_eq!(wiring.small_model, format!("group/{id}[1M]"));
}

#[test]
fn disabled_group_refreshes_live_agent_configs_and_goal_catalog() {
    let fixture = fixture(57391);
    let ctx = &fixture.ctx;
    std::fs::create_dir_all(&ctx.codex_home).unwrap();
    let mut settings = BackendSettings::default();
    settings.relay_profiles_enabled = true;
    ctx.settings.save(&settings).unwrap();
    let mut group = GroupInput {
        name: "Daily".into(),
        members: vec![GroupMember { model: "deepseek-v4-flash".into(), weight: 1 }],
        ..GroupInput::default()
    };
    let (_, id) = save_group(&ctx.gateway, &group).unwrap();
    group.id = id.clone();
    let model = format!("group/{id}");
    let mut selected = binding();
    selected.model = model.clone();
    selected.claude_roles.haiku = model.clone();
    enable_binding(ctx, &ToolId::Codex, selected.clone()).unwrap();
    enable_binding(ctx, &ToolId::Claude, selected.clone()).unwrap();
    let opencode = ToolId::Unknown("opencode".into());
    enable_binding(ctx, &opencode, selected).unwrap();
    let opencode_path = (codex_plus_core::gateway::agents::spec("opencode").unwrap().config_path)(&ctx.agent_env);

    let sqlite = ctx.codex_home.join("sqlite");
    std::fs::create_dir_all(&sqlite).unwrap();
    let db = rusqlite::Connection::open(sqlite.join("codex-dev.db")).unwrap();
    db.execute_batch(
        "CREATE TABLE threads (id TEXT PRIMARY KEY, model TEXT);
         INSERT INTO threads VALUES ('goal', 'group/daily');
         CREATE TABLE automation_runs (thread_id TEXT, updated_at TEXT, archived_reason TEXT);
         INSERT INTO automation_runs VALUES ('goal', '2026-11-08T00:00:00Z', NULL);",
    ).unwrap();
    drop(db);

    group.disabled = Some(true);
    save_group(&ctx.gateway, &group).unwrap();
    assert_eq!(refresh_enabled(ctx).unwrap(), 3);
    let config: toml::Value = toml::from_str(&std::fs::read_to_string(ctx.codex_home.join("config.toml")).unwrap()).unwrap();
    assert_eq!(config["model"].as_str(), Some("deepseek-v4-pro"));
    assert!(!codex_catalog(ctx)["models"].as_array().unwrap().iter().any(|entry| entry["slug"] == model));
    assert_eq!(read_settings_json(ctx)["env"]["ANTHROPIC_DEFAULT_HAIKU_MODEL"], "deepseek-v4-pro");
    let opencode_config: Value = serde_json::from_str(&std::fs::read_to_string(&opencode_path).unwrap()).unwrap();
    assert_eq!(opencode_config["model"], "codexplus/deepseek-v4-pro");
    assert_eq!(opencode_config["small_model"], "codexplus/deepseek-v4-pro");
    assert!(opencode_config["provider"]["codexplus"]["models"].get(&model).is_none());
    assert_eq!(ctx.gateway.load().unwrap().binding(&ToolId::Codex).unwrap().model, model);

    group.disabled = Some(false);
    save_group(&ctx.gateway, &group).unwrap();
    assert_eq!(refresh_enabled(ctx).unwrap(), 3);
    let config: toml::Value = toml::from_str(&std::fs::read_to_string(ctx.codex_home.join("config.toml")).unwrap()).unwrap();
    assert_eq!(config["model"].as_str(), Some(model.as_str()));
    assert!(codex_catalog(ctx)["models"].as_array().unwrap().iter().any(|entry| entry["slug"] == model));
    assert_eq!(read_settings_json(ctx)["env"]["ANTHROPIC_DEFAULT_HAIKU_MODEL"], model);
    let opencode_config: Value = serde_json::from_str(&std::fs::read_to_string(opencode_path).unwrap()).unwrap();
    assert_eq!(opencode_config["small_model"], "codexplus/group/daily");
}

/// #3467：按 Claude 实际绑定的目标模型路由决定是否注入 `CLAUDE_CODE_AUTO_MODE_SERVER=0`：
/// - 命中非 Anthropic 协议或第三方 Anthropic 兼容中转时注入；
/// - 仅当全部目标模型的候选都为指向 `https://api.anthropic.com` 的官方原生直通端点时不注入，
///   即便共享池里还有其他无关的非 Anthropic 供应商；且 `refresh_enabled` 会将旧键从 settings.json 移除。
#[test]
fn claude_gateway_provider_disables_auto_mode_server_by_actual_routed_upstreams() {
    let fixture = fixture(57411);
    let ctx = &fixture.ctx;
    std::fs::create_dir_all(&ctx.codex_home).unwrap();

    // 1. 预置的 DeepSeek 为 ChatCompletions：默认路由命中非 Anthropic 上游，必须注入。
    let selected = binding();
    enable_binding(ctx, &ToolId::Claude, selected.clone()).unwrap();
    assert_eq!(
        read_settings_json(ctx)["env"]["CLAUDE_CODE_AUTO_MODE_SERVER"],
        "0"
    );

    // 2. 新增一家第三方 Anthropic 兼容中转，并把 Claude 默认模型切到它：仍应注入。
    let mut third_party_anthropic = deepseek_input();
    third_party_anthropic.name = "第三方 Anthropic 中转".into();
    third_party_anthropic.base_url = "https://relay.example.com".into();
    third_party_anthropic.protocol = RelayProtocol::AnthropicMessages;
    third_party_anthropic.model = "claude-relay".into();
    third_party_anthropic.model_list = "claude-relay".into();
    let (_, third_party_id) =
        create_provider(&ctx.gateway, &third_party_anthropic, "custom", None).unwrap();
    let mut relay_binding = selected.clone();
    relay_binding.model = "claude-relay".into();
    relay_binding.claude_roles = ClaudeRoleModels::default();
    enable_binding(ctx, &ToolId::Claude, relay_binding).unwrap();
    assert_eq!(
        read_settings_json(ctx)["env"]["CLAUDE_CODE_AUTO_MODE_SERVER"],
        "0"
    );

    // 3. 把这家供应商改为官方原生直通端点 https://api.anthropic.com：
    // 即使池里还有无关的 DeepSeek（ChatCompletions），Claude 实际命中的全是官方直通，
    // refresh_enabled 后 settings.json 里的 CLAUDE_CODE_AUTO_MODE_SERVER 必须被移除。
    let mut official_anthropic = third_party_anthropic;
    official_anthropic.name = "Anthropic 官方".into();
    official_anthropic.base_url = "https://api.anthropic.com".into();
    update_provider(&ctx.gateway, &third_party_id, &official_anthropic).unwrap();
    assert_eq!(refresh_enabled(ctx).unwrap(), 1);
    assert!(
        read_settings_json(ctx)["env"]
            .get("CLAUDE_CODE_AUTO_MODE_SERVER")
            .is_none(),
        "切到官方原生直通 Anthropic 后，settings.json 不应残留 CLAUDE_CODE_AUTO_MODE_SERVER"
    );

    // 4. 若其中一个角色（如 haiku）路由到非官方模型，应重新注入。
    let mut mixed_roles = ctx.gateway.load().unwrap().binding(&ToolId::Claude).unwrap().clone();
    mixed_roles.claude_roles.haiku = "deepseek-v4-pro".into();
    enable_binding(ctx, &ToolId::Claude, mixed_roles).unwrap();
    assert_eq!(
        read_settings_json(ctx)["env"]["CLAUDE_CODE_AUTO_MODE_SERVER"],
        "0"
    );
}

#[test]
fn empty_binding_keeps_qualified_provider_model_when_its_namesake_group_is_disabled() {
    let fixture = fixture(57392);
    let ctx = &fixture.ctx;
    std::fs::create_dir_all(&ctx.codex_home).unwrap();
    let mut settings = BackendSettings::default();
    settings.relay_profiles_enabled = true;
    ctx.settings.save(&settings).unwrap();

    let provider_id = ctx.gateway.load().unwrap().providers[0].relay.id.clone();
    let mut provider = deepseek_input();
    provider.model = "group/fast".into();
    provider.model_list = "group/fast".into();
    update_provider(&ctx.gateway, &provider_id, &provider).unwrap();
    let qualified = format!("{provider_id}/group/fast");
    let mut group = GroupInput {
        name: "Fast".into(),
        members: vec![GroupMember { model: qualified.clone(), weight: 1 }],
        ..GroupInput::default()
    };
    let (_, id) = save_group(&ctx.gateway, &group).unwrap();
    group.id = id;

    let empty = AgentBinding::default();
    enable_binding(ctx, &ToolId::Codex, empty.clone()).unwrap();
    enable_binding(ctx, &ToolId::Claude, empty.clone()).unwrap();
    let opencode = ToolId::Unknown("opencode".into());
    enable_binding(ctx, &opencode, empty).unwrap();
    let opencode_path = (codex_plus_core::gateway::agents::spec("opencode").unwrap().config_path)(&ctx.agent_env);

    group.disabled = Some(true);
    let (gateway, _) = save_group(&ctx.gateway, &group).unwrap();
    let binding = gateway.binding(&opencode).unwrap();
    assert!(binding.model.is_empty());
    assert_eq!(codex_plus_core::gateway::route::binding_default_model(&gateway, binding), qualified);
    assert!(codex_plus_core::gateway::route::binding_exposed_models(&gateway, binding).contains(&qualified));
    let plan = codex_plus_core::gateway::route::resolve_plan(&gateway, &opencode, "", None).unwrap();
    assert_eq!(plan.candidates[0].upstream_model, "group/fast");
    assert_eq!(refresh_enabled(ctx).unwrap(), 3);

    let config: toml::Value = toml::from_str(&std::fs::read_to_string(ctx.codex_home.join("config.toml")).unwrap()).unwrap();
    assert_eq!(config["model"].as_str(), Some(qualified.as_str()));
    assert!(codex_catalog(ctx)["models"].as_array().unwrap().iter().any(|entry| entry["slug"] == qualified));
    assert_eq!(read_settings_json(ctx)["env"]["ANTHROPIC_MODEL"], qualified);
    let opencode_config: Value = serde_json::from_str(&std::fs::read_to_string(&opencode_path).unwrap()).unwrap();
    assert_eq!(opencode_config["model"], format!("codexplus/{qualified}"));
    assert!(opencode_config["provider"]["codexplus"]["models"].get(&qualified).is_some());

    group.disabled = Some(false);
    save_group(&ctx.gateway, &group).unwrap();
    assert_eq!(refresh_enabled(ctx).unwrap(), 3);
    let config: toml::Value = toml::from_str(&std::fs::read_to_string(ctx.codex_home.join("config.toml")).unwrap()).unwrap();
    assert_eq!(config["model"].as_str(), Some("group/fast"));
    assert_eq!(read_settings_json(ctx)["env"]["ANTHROPIC_MODEL"], "group/fast");
    let opencode_config: Value = serde_json::from_str(&std::fs::read_to_string(opencode_path).unwrap()).unwrap();
    assert_eq!(opencode_config["model"], "codexplus/group/fast");
    assert!(ctx.gateway.load().unwrap().binding(&opencode).unwrap().model.is_empty());
}

#[test]
fn imports_copy_data_and_leave_the_direct_mode_untouched() {
    let provider = ClaudeProvider {
        id: "kimi".into(),
        name: "Kimi".into(),
        website_url: String::new(),
        notes: String::new(),
        settings_config: json!({ "env": {
            "ANTHROPIC_BASE_URL": "https://api.kimi.test/anthropic",
            "ANTHROPIC_AUTH_TOKEN": "sk-kimi",
            "ANTHROPIC_MODEL": "kimi-k2.5",
            "ANTHROPIC_DEFAULT_HAIKU_MODEL": "kimi-k2.5-mini"
        }}),
        created_at: 0,
        ccs_source_id: String::new(),
    };
    let relay = copy_claude_provider(&provider).unwrap();
    assert_eq!(relay.protocol, RelayProtocol::AnthropicMessages);
    assert_eq!(relay.base_url, "https://api.kimi.test/anthropic");
    assert_eq!(relay.api_key, "sk-kimi");
    assert_eq!(relay.anthropic_auth_header, "authorization");
    assert_eq!(relay.model_list, "kimi-k2.5\nkimi-k2.5-mini");

    // Codex 供应商：普通 API 供应商能共享（以引用的方式，不复制）；官方登录账号和聚合供应商不能。
    let mut settings = BackendSettings::default();
    settings.relay_profiles = vec![
        RelayProfile {
            id: "api".into(),
            name: "API".into(),
            relay_mode: RelayMode::PureApi,
            base_url: "https://api.test/v1".into(),
            api_key: "sk-api".into(),
            ..RelayProfile::default()
        },
        RelayProfile {
            id: "agg".into(),
            name: "聚合".into(),
            relay_mode: RelayMode::Aggregate,
            ..RelayProfile::default()
        },
    ];
    let before = settings.clone();
    let linkable = ensure_codex_linkable(&settings, "api").unwrap();
    assert_eq!(linkable.api_key, "sk-api");
    let error = ensure_codex_linkable(&settings, "agg").unwrap_err().to_string();
    assert!(error.contains("聚合供应商"), "{error}");
    assert_eq!(
        codex_importable(&settings)
            .iter()
            .map(|relay| relay.id.as_str())
            .collect::<Vec<_>>(),
        vec!["api"]
    );
    assert_eq!(settings, before, "检查不改直连模式的数据");
}

#[test]
fn pool_changes_follow_into_grok_model_list() {
    let fixture = fixture(57390);
    let ctx = &fixture.ctx;
    enable_binding(ctx, &ToolId::Grok, AgentBinding::default()).unwrap();
    let config = || std::fs::read_to_string(ctx.grok_home.join("config.toml")).unwrap();
    assert!(config().contains("deepseek-v4-pro"), "{}", config());
    assert!(config().contains("deepseek-v4-flash"), "{}", config());
    assert!(!config().contains("kimi-k3"), "{}", config());

    let mut kimi = deepseek_input();
    kimi.name = "Kimi".into();
    kimi.model = "kimi-k3".into();
    kimi.model_list = "kimi-k3".into();
    create_provider(&ctx.gateway, &kimi, "", None).unwrap();
    assert_eq!(refresh_enabled(ctx).unwrap(), 1);
    assert!(config().contains("kimi-k3"), "{}", config());
    save_group(
        &ctx.gateway,
        &GroupInput {
            name: "Fast".into(),
            members: vec![GroupMember {
                model: "kimi-k3".into(),
                weight: 1,
            }],
            ..GroupInput::default()
        },
    )
    .unwrap();
    refresh_enabled(ctx).unwrap();
    assert!(config().contains("group/fast"), "{}", config());
    set_provider_enabled(&ctx.gateway, "kimi", false).unwrap();
    refresh_enabled(ctx).unwrap();
    assert!(!config().contains("kimi-k3"), "{}", config());
}

fn direct_relay(id: &str, model: &str) -> RelayProfile {
    RelayProfile {
        id: id.to_string(),
        name: format!("中转 {id}"),
        relay_mode: RelayMode::PureApi,
        protocol: RelayProtocol::Responses,
        base_url: format!("https://{id}.test/v1"),
        api_key: format!("sk-{id}"),
        model: model.to_string(),
        model_list: model.to_string(),
        ..RelayProfile::default()
    }
}

#[test]
fn direct_aggregates_move_into_the_gateway_as_linked_providers_and_a_group() {
    use codex_plus_core::gateway::apply::{add_provider, codex_aggregates, import_codex_aggregate};
    use codex_plus_core::settings::{
        AggregateRelayMember, AggregateRelayProfile, AggregateRelayRoute, AggregateRelayStrategy,
    };
    let fixture = fixture(57395);
    let store = &fixture.ctx.gateway;
    let member = |relay_id: &str, weight: u32| AggregateRelayMember {
        relay_id: relay_id.to_string(),
        weight,
    };
    let aggregate = |id: &str, by_model: bool| AggregateRelayProfile {
        id: id.to_string(),
        name: format!("聚合 {id}"),
        session_provider: Default::default(),
        model_aggregation_enabled: by_model,
        strategy: AggregateRelayStrategy::WeightedRoundRobin,
        members: vec![
            member("relay-a", 3),
            member("relay-b", 1),
            member("gone", 1),
        ],
        routes: vec![AggregateRelayRoute {
            pattern: "gpt-*".into(),
            relay_id: "relay-b".into(),
            priority: 0,
        }],
        default_relay_id: String::new(),
        sync_default_member_login: false,
        auto_review_relay_id: String::new(),
        memory_relay_id: String::new(),
        memory_extract_model: String::new(),
        memory_consolidation_model: String::new(),
        title_relay_id: String::new(),
        title_model: String::new(),
    };
    let settings = BackendSettings {
        relay_profiles: vec![
            direct_relay("relay-a", "model-a"),
            direct_relay("relay-b", "model-b"),
        ],
        aggregate_relay_profiles: vec![
            aggregate("agg", false),
            aggregate("by-model", true),
            AggregateRelayProfile {
                members: Vec::new(),
                ..aggregate("empty", false)
            },
        ],
        ..BackendSettings::default()
    };
    // relay-a 是旧版「加入共享供应商」复制进来的：直连供应商写进 settings.json 后原地转成引用，id 不变。
    let (_, imported_a) =
        add_provider(store, direct_relay("relay-a", "model-a"), "codex:relay-a", None).unwrap();
    fixture.ctx.settings.save(&settings).unwrap();

    let result = import_codex_aggregate(store, &settings, "agg", None).unwrap();
    assert_eq!(result.added, 0, "成员都以引用的方式自动在共享供应商里，不再复制");
    let gateway = store.load().unwrap();
    assert_eq!(
        gateway.provider(&imported_a).unwrap().linked_codex_relay.as_deref(),
        Some("relay-a")
    );
    // Codex 的聚合导入进 Codex 自己的模型组列表，不动各 Agent 共用的那份。
    assert!(gateway.shared_groups().is_empty());
    let codex_view = gateway.for_agent(&ToolId::Codex);
    let group = codex_view.group(result.group.as_deref().unwrap()).unwrap();
    assert_eq!(group.name, "聚合 agg");
    assert_eq!(group.mode, GroupMode::Weighted);
    let imported_b = gateway
        .providers
        .iter()
        .find(|provider| provider.linked_codex_relay.as_deref() == Some("relay-b"))
        .unwrap()
        .relay
        .id
        .clone();
    assert_eq!(
        group
            .members
            .iter()
            .map(|member| (member.model.clone(), member.weight))
            .collect::<Vec<_>>(),
        vec![
            (format!("{imported_a}/model-a"), 3),
            (format!("{imported_b}/model-b"), 1)
        ]
    );
    assert!(
        result.notes.iter().any(|note| note.contains("gone")),
        "{:?}",
        result.notes
    );
    assert!(
        result.notes.iter().any(|note| note.contains("路由规则")),
        "{:?}",
        result.notes
    );
    assert!(
        codex_aggregates(&settings, &gateway)
            .iter()
            .any(|item| item.id == "agg" && item.imported && item.mode == GroupMode::Weighted)
    );

    // 再搬一次：不多导供应商、不多出模型组。
    let again = import_codex_aggregate(store, &settings, "agg", None).unwrap();
    assert_eq!(again.added, 0);
    assert_eq!(again.group, result.group);
    assert_eq!(store.load().unwrap().groups_for("codex").len(), 1);

    // 按模型聚合：成员进池就够了，不建组。
    let by_model = import_codex_aggregate(store, &settings, "by-model", None).unwrap();
    assert_eq!((by_model.added, by_model.group), (0, None));
    assert!(
        by_model
            .notes
            .iter()
            .any(|note| note.contains("按模型聚合"))
    );
    // 导入列表只列会建模型组的：按模型聚合（成员就是普通供应商）和没有成员的都不列。
    let listed: Vec<String> = codex_aggregates(&settings, &store.load().unwrap())
        .into_iter()
        .map(|item| item.id)
        .collect();
    assert_eq!(listed, vec!["agg".to_string()]);
}

#[test]
fn group_member_reorder_persists_without_replacing_settings() {
    use codex_plus_core::gateway::apply::reorder_group_members;

    let fixture = fixture(57397);
    let store = &fixture.ctx.gateway;
    let (gateway, id) = save_group(
        store,
        &GroupInput {
            name: "Reorder fixture".into(),
            mode: GroupMode::Rotate,
            sticky: GroupSticky::Session,
            members: ["a/model", "b/model", "c/model"]
                .into_iter()
                .enumerate()
                .map(|(index, model)| GroupMember {
                    model: model.into(),
                    weight: index as u32 + 1,
                })
                .collect(),
            hide_members: true,
            image_input_model: Some("a/model".into()),
            ..GroupInput::default()
        },
    )
    .unwrap();
    let mut expected = gateway.group(&id).unwrap().clone();
    expected.members.reverse();
    let models = ["c/model".into(), "b/model".into(), "a/model".into()];
    reorder_group_members(store, &id, &models).unwrap();
    assert_eq!(store.load().unwrap().group(&id), Some(&expected));
    assert!(reorder_group_members(store, &id, &models[..2]).is_err());
    assert_eq!(store.load().unwrap().group(&id), Some(&expected));
}

#[test]
fn group_member_reorder_accepts_legacy_duplicate_members() {
    use codex_plus_core::gateway::apply::reorder_group_members;

    let fixture = fixture(57395);
    let store = &fixture.ctx.gateway;
    let (_, id) = save_group(
        store,
        &GroupInput {
            name: "Duplicate fixture".into(),
            mode: GroupMode::InOrder,
            members: vec![GroupMember {
                model: "a/model".into(),
                weight: 1,
            }],
            ..GroupInput::default()
        },
    )
    .unwrap();
    // 保存组会去重；旧版本或手改的 gateway.json 里可能留着重复成员。
    let member = |model: &str, weight| GroupMember {
        model: model.into(),
        weight,
    };
    store
        .update(|gateway| {
            let group = gateway
                .groups
                .iter_mut()
                .find(|group| group.id == id)
                .unwrap();
            group.members = vec![
                member("a/model", 1),
                member("b/model", 2),
                member("a/model", 3),
            ];
            Ok(())
        })
        .unwrap();

    reorder_group_members(
        store,
        &id,
        &["b/model".into(), "a/model".into(), "a/model".into()],
    )
    .unwrap();
    assert_eq!(
        store.load().unwrap().group(&id).unwrap().members,
        [member("b/model", 2), member("a/model", 1), member("a/model", 3)]
    );
    assert!(
        reorder_group_members(
            store,
            &id,
            &["b/model".into(), "a/model".into(), "b/model".into()]
        )
        .is_err(),
        "次数对不上仍算成员已变化"
    );
}

#[test]
fn group_settings_save_preserves_latest_member_order() {
    use codex_plus_core::gateway::apply::{
        GroupSettingsInput, reorder_group_members, save_group_settings,
    };

    let fixture = fixture(57399);
    let store = &fixture.ctx.gateway;
    let (gateway, id) = save_group(
        store,
        &GroupInput {
            name: "Settings race fixture".into(),
            mode: GroupMode::InOrder,
            pick: "a/model".into(),
            image_input_model: Some("b/model".into()),
            members: [("a/model", 1), ("b/model", 2), ("c/model", 3)]
                .into_iter()
                .map(|(model, weight)| GroupMember {
                    model: model.into(),
                    weight,
                })
                .collect(),
            ..GroupInput::default()
        },
    )
    .unwrap();
    let patch: GroupSettingsInput = serde_json::from_value(json!({
        "id": id,
        "sticky": "session",
        "hideMembers": true
    }))
    .unwrap();
    reorder_group_members(
        store,
        &id,
        &["c/model".into(), "b/model".into(), "a/model".into()],
    )
    .unwrap();

    save_group_settings(store, &patch).unwrap();

    let mut expected = gateway.group(&id).unwrap().clone();
    expected.members.reverse();
    expected.sticky = GroupSticky::Session;
    expected.hide_members = true;
    assert_eq!(store.load().unwrap().group(&id), Some(&expected));
}

#[test]
fn auto_group_member_reorder_preserves_disabled_slots() {
    use codex_plus_core::gateway::apply::reorder_auto_group_members;
    use codex_plus_core::gateway::route::auto_groups;

    let fixture = fixture(57398);
    let store = &fixture.ctx.gateway;
    let model = "reorder-fixture";
    let add = |name: &str| {
        create_provider(
            store,
            &ProviderInput {
                name: name.into(),
                model: model.into(),
                model_list: model.into(),
                ..deepseek_input()
            },
            "",
            None,
        )
        .unwrap();
    };
    let order = || {
        auto_groups(&store.load().unwrap())
            .into_iter()
            .find(|group| group.name == model)
            .unwrap()
            .members
            .into_iter()
            .map(|member| member.model)
            .collect::<Vec<_>>()
    };
    for name in ["a", "b", "c"] {
        add(name);
    }
    assert_eq!(
        order(),
        [
            "a/reorder-fixture",
            "b/reorder-fixture",
            "c/reorder-fixture"
        ]
    );
    reorder_auto_group_members(
        store,
        model,
        &[
            "b/reorder-fixture".into(),
            "a/reorder-fixture".into(),
            "c/reorder-fixture".into(),
        ],
    )
    .unwrap();
    set_provider_enabled(store, "a", false).unwrap();
    assert_eq!(order(), ["b/reorder-fixture", "c/reorder-fixture"]);
    reorder_auto_group_members(
        store,
        model,
        &["c/reorder-fixture".into(), "b/reorder-fixture".into()],
    )
    .unwrap();
    set_provider_enabled(store, "a", true).unwrap();
    assert_eq!(
        order(),
        [
            "c/reorder-fixture",
            "a/reorder-fixture",
            "b/reorder-fixture"
        ]
    );
    add("d");
    assert_eq!(
        order(),
        [
            "c/reorder-fixture",
            "a/reorder-fixture",
            "b/reorder-fixture",
            "d/reorder-fixture"
        ]
    );
    delete_provider(store, "a").unwrap();
    add("a");
    assert_eq!(
        order(),
        [
            "c/reorder-fixture",
            "b/reorder-fixture",
            "d/reorder-fixture",
            "a/reorder-fixture"
        ]
    );
}

#[test]
fn auto_group_settings_patch_preserves_latest_fields() {
    use codex_plus_core::gateway::apply::{
        AutoGroupSettingsInput, save_auto_group, save_auto_group_settings,
    };
    use codex_plus_core::gateway::store::AutoGroupSettings;

    let fixture = fixture(57396);
    let store = &fixture.ctx.gateway;
    let patch: AutoGroupSettingsInput = serde_json::from_value(json!({
        "sticky": "session",
        "hideMembers": false
    }))
    .unwrap();
    let mut latest = AutoGroupSettings {
        mode: GroupMode::Rotate,
        hidden: true,
        hide_members: true,
        pick: "kimi/deepseek-v4-pro".into(),
        member_order: vec!["kimi".into(), "deepseek".into()],
        extra: serde_json::from_value(json!({ "futureField": 4 })).unwrap(),
        ..AutoGroupSettings::default()
    };
    save_auto_group(store, "deepseek-v4-pro", latest.clone()).unwrap();

    save_auto_group_settings(store, "DeepSeek-V4-Pro", &patch).unwrap();
    latest.sticky = GroupSticky::Session;
    latest.hide_members = false;
    assert_eq!(store.load().unwrap().auto_groups["deepseek-v4-pro"], latest);

    let patch: AutoGroupSettingsInput = serde_json::from_value(json!({
        "mode": "manual",
        "pick": " deepseek/deepseek-v4-pro "
    }))
    .unwrap();
    save_auto_group_settings(store, "deepseek-v4-pro", &patch).unwrap();
    latest.mode = GroupMode::Manual;
    latest.pick = "deepseek/deepseek-v4-pro".into();
    assert_eq!(store.load().unwrap().auto_groups["deepseek-v4-pro"], latest);
}

#[test]
fn auto_group_member_weights_save_route_preserve_and_reset() {
    use codex_plus_core::gateway::apply::{
        AutoGroupSettingsInput, save_auto_group_settings, save_auto_group_with_hidden,
    };
    use codex_plus_core::gateway::route::{active_auto_group, auto_groups, resolve_plan};
    use codex_plus_core::gateway::store::AutoGroupSettings;
    use codex_plus_core::tools::ToolId;

    let fixture = fixture(57397);
    let store = &fixture.ctx.gateway;
    let model = "weighted-auto-fixture";
    let add = |name: &str| {
        create_provider(
            store,
            &ProviderInput {
                name: name.into(),
                model: model.into(),
                model_list: model.into(),
                ..deepseek_input()
            },
            "",
            None,
        )
        .unwrap();
    };
    let weights = || {
        auto_groups(&store.load().unwrap())
            .into_iter()
            .find(|group| group.name == model)
            .unwrap()
            .members
            .into_iter()
            .map(|member| (member.model, member.weight))
            .collect::<Vec<_>>()
    };
    // 凭据注册表在进程内共享，避免其他用例删除同名供应商时干扰权重计数。
    add("weight-fixture-a");
    add("weight-fixture-b");
    store
        .update(|gateway| {
            let binding = gateway
                .bindings
                .entry(ToolId::Claude.as_str().into())
                .or_default();
            binding.enabled = true;
            binding.model = model.into();
            Ok(())
        })
        .unwrap();
    assert_eq!(
        weights(),
        [
            ("weight-fixture-a/weighted-auto-fixture".into(), 1),
            ("weight-fixture-b/weighted-auto-fixture".into(), 1),
        ]
    );

    // 切换按权重并把 a 设为 3：保存后目录视图、生效自动组和实际路由均按 3:1 生效。
    let patch: AutoGroupSettingsInput = serde_json::from_value(json!({
        "mode": "weighted",
        "sticky": "off",
        "memberWeights": { "weight-fixture-a/weighted-auto-fixture": 3 }
    }))
    .unwrap();
    let gateway = save_auto_group_settings(store, model, &patch).unwrap();
    assert_eq!(
        weights(),
        [
            ("weight-fixture-a/weighted-auto-fixture".into(), 3),
            ("weight-fixture-b/weighted-auto-fixture".into(), 1),
        ]
    );
    let active = active_auto_group(&gateway, model).unwrap();
    assert_eq!(
        active
            .members
            .iter()
            .map(|member| (member.model.as_str(), member.weight))
            .collect::<Vec<_>>(),
        [
            ("weight-fixture-a/weighted-auto-fixture", 3),
            ("weight-fixture-b/weighted-auto-fixture", 1),
        ]
    );
    let a_first = (0..8)
        .map(|_| {
            resolve_plan(&gateway, &ToolId::Claude, model, None)
                .unwrap()
                .candidates[0]
                .relay
                .id
                .clone()
        })
        .filter(|id| id == "weight-fixture-a")
        .count();
    assert_eq!(a_first, 6, "自动组按权重 3:1，8 次里应有 6 次先试 a");

    // 单独修改 b 的权重时保留 a 的权重；停用再启用 a 同样保留。
    let patch_b: AutoGroupSettingsInput = serde_json::from_value(json!({
        "memberWeights": { "weight-fixture-b/weighted-auto-fixture": 2 }
    }))
    .unwrap();
    save_auto_group_settings(store, model, &patch_b).unwrap();
    set_provider_enabled(store, "weight-fixture-a", false).unwrap();
    set_provider_enabled(store, "weight-fixture-a", true).unwrap();
    assert_eq!(
        weights(),
        [
            ("weight-fixture-a/weighted-auto-fixture".into(), 3),
            ("weight-fixture-b/weighted-auto-fixture".into(), 2),
        ]
    );

    // 把 a 改回默认权重 1，仅清除 a 的自定义项并保留 b。
    let reset_a: AutoGroupSettingsInput = serde_json::from_value(json!({
        "memberWeights": { "weight-fixture-a/weighted-auto-fixture": 1 }
    }))
    .unwrap();
    save_auto_group_settings(store, model, &reset_a).unwrap();
    assert_eq!(
        weights(),
        [
            ("weight-fixture-a/weighted-auto-fixture".into(), 1),
            ("weight-fixture-b/weighted-auto-fixture".into(), 2),
        ]
    );

    // 删除供应商 b 后清除旧权重，重新添加同名供应商回到默认权重 1。
    delete_provider(store, "weight-fixture-b").unwrap();
    add("weight-fixture-b");
    assert_eq!(
        weights(),
        [
            ("weight-fixture-a/weighted-auto-fixture".into(), 1),
            ("weight-fixture-b/weighted-auto-fixture".into(), 1),
        ]
    );

    // 恢复默认后清空自定义权重并移除默认记录。
    let patch_a4: AutoGroupSettingsInput = serde_json::from_value(json!({
        "memberWeights": { "weight-fixture-a/weighted-auto-fixture": 4 }
    }))
    .unwrap();
    save_auto_group_settings(store, model, &patch_a4).unwrap();
    let reset =
        save_auto_group_with_hidden(store, model, AutoGroupSettings::default(), None).unwrap();
    assert!(!reset.auto_groups.contains_key(model));
    assert_eq!(
        weights(),
        [
            ("weight-fixture-a/weighted-auto-fixture".into(), 1),
            ("weight-fixture-b/weighted-auto-fixture".into(), 1),
        ]
    );
}

#[test]
fn auto_group_settings_save_and_reset_to_default() {
    use codex_plus_core::gateway::apply::{save_auto_group, save_auto_group_with_hidden};
    use codex_plus_core::gateway::store::AutoGroupSettings;
    let fixture = fixture(57396);
    let store = &fixture.ctx.gateway;
    // 新文件：自动建组默认开。
    assert!(store.load().unwrap().auto_models);
    let changed = AutoGroupSettings {
        mode: GroupMode::Manual,
        pick: " kimi/deepseek-v4-pro ".into(),
        hide_members: true,
        ..AutoGroupSettings::default()
    };
    let gateway = save_auto_group(store, "DeepSeek-V4-Pro", changed).unwrap();
    let saved = gateway.auto_groups.get("deepseek-v4-pro").unwrap();
    assert_eq!(saved.mode, GroupMode::Manual);
    assert_eq!(saved.pick, "kimi/deepseek-v4-pro", "去掉首尾空格");
    assert!(saved.hide_members);
    assert!(saved.member_order.is_empty());
    let ordered = AutoGroupSettings {
        hidden: true,
        member_order: vec!["kimi".into()],
        ..AutoGroupSettings::default()
    };
    save_auto_group(store, "deepseek-v4-pro", ordered).unwrap();
    let reset =
        save_auto_group_with_hidden(store, "deepseek-v4-pro", AutoGroupSettings::default(), None)
            .unwrap();
    assert!(reset.auto_groups["deepseek-v4-pro"].member_order.is_empty());
    assert!(reset.auto_groups["deepseek-v4-pro"].hidden);
    // 改回默认：记录删掉，自动组回到「没改过」、跟着池子变。
    let gateway = save_auto_group(store, "deepseek-v4-pro", AutoGroupSettings::default()).unwrap();
    assert!(gateway.auto_groups.is_empty());
    let gateway = save_auto_group_with_hidden(
        store,
        "deepseek-v4-pro",
        AutoGroupSettings::default(),
        Some(true),
    )
    .unwrap();
    assert!(gateway.auto_groups["deepseek-v4-pro"].hidden);
    let gateway =
        save_auto_group_with_hidden(store, "deepseek-v4-pro", AutoGroupSettings::default(), None)
            .unwrap();
    assert!(
        gateway.auto_groups["deepseek-v4-pro"].hidden,
        "恢复默认不改另一窗口的开关"
    );
    let gateway = save_auto_group_with_hidden(
        store,
        "deepseek-v4-pro",
        AutoGroupSettings::default(),
        Some(false),
    )
    .unwrap();
    assert!(gateway.auto_groups.is_empty());
}

#[test]
fn sync_auto_groups_to_provider_order_resets_orders_and_preserves_other_settings() {
    use std::collections::BTreeMap;

    use codex_plus_core::gateway::apply::{
        GroupInput, reorder_auto_group_members, save_auto_group, save_group_for,
        set_auto_group_enabled, sync_auto_groups_to_provider_order,
    };
    use codex_plus_core::gateway::route::{auto_groups, resolve_plan};
    use codex_plus_core::gateway::store::{AutoGroupSettings, GroupMember};
    use codex_plus_core::tools::ToolId;

    let fixture = fixture(57399);
    let store = &fixture.ctx.gateway;

    // 1. 还没有自动组自定义顺序时调用保持幂等。
    let initial = sync_auto_groups_to_provider_order(store).unwrap();
    assert!(initial.auto_groups.is_empty());

    // 2. 构造 issue #3899 的 X / Y / Z 三个模型与三家供应商 A -> B -> C，
    //    外加一个只剩一家供应商的历史模型（stale-model）。
    let add = |name: &str, models: &str| {
        let first = models.lines().next().unwrap_or_default();
        create_provider(
            store,
            &ProviderInput {
                name: name.into(),
                model: first.into(),
                model_list: models.into(),
                ..deepseek_input()
            },
            "",
            None,
        )
        .unwrap();
    };
    add("a", "model-x\nmodel-y\nmodel-z\nstale-model");
    add("b", "model-x\nmodel-z");
    add("c", "model-x\nmodel-y");

    store
        .update(|gateway| {
            let binding = gateway
                .bindings
                .entry(ToolId::Claude.as_str().into())
                .or_default();
            binding.enabled = true;
            binding.model = "model-x".into();
            Ok(())
        })
        .unwrap();

    // 用户自建组（共用组 + Agent 专属组）必须原样保留。
    let custom_shared = GroupInput {
        shared_with: None,
        id: "shared-team".into(),
        name: "Shared Team".into(),
        mode: GroupMode::InOrder,
        sticky: GroupSticky::Session,
        members: vec![
            GroupMember { model: "b/model-x".into(), weight: 1 },
            GroupMember { model: "a/model-x".into(), weight: 1 },
        ],
        disabled: None,
        hide_members: false,
        pick: String::new(),
        image_input_model: None,
    };
    save_group(store, &custom_shared).unwrap();
    let custom_agent = GroupInput {
        shared_with: None,
        id: "claude-team".into(),
        name: "Claude Team".into(),
        mode: GroupMode::Rotate,
        sticky: GroupSticky::Off,
        members: vec![
            GroupMember { model: "a/model-y".into(), weight: 1 },
            GroupMember { model: "c/model-y".into(), weight: 1 },
        ],
        disabled: None,
        hide_members: false,
        pick: String::new(),
        image_input_model: None,
    };
    save_group_for(store, Some("claude"), &custom_agent).unwrap();
    let shared_groups_before = store.load().unwrap().groups.clone();
    let agent_groups_before = store.load().unwrap().agent_groups.clone();

    // 给三个模型分别写入自定义顺序，并附带不同设置：
    // - model-x：仅自定义顺序（清空后应删掉记录）
    reorder_auto_group_members(
        store,
        "model-x",
        &["a/model-x".into(), "b/model-x".into(), "c/model-x".into()],
    )
    .unwrap();
    // - model-y：自定义顺序 + 权重 + 策略 + 会话固定 + 隐藏成员 + 隐藏 + pick + 未知字段（清空顺序后全部保留）
    let mut y_settings = AutoGroupSettings {
        mode: GroupMode::InOrder,
        sticky: GroupSticky::Session,
        hidden: true,
        hide_members: true,
        pick: "a/model-y".into(),
        member_order: vec!["a".into(), "c".into()],
        member_weights: BTreeMap::from([("a".into(), 3), ("c".into(), 2)]),
        extra: serde_json::from_value(json!({ "futureFlag": "keep-me" })).unwrap(),
    };
    save_auto_group(store, "model-y", y_settings.clone()).unwrap();
    // - model-z：轮换 + 关闭固定 + 自定义顺序
    let z_settings = AutoGroupSettings {
        mode: GroupMode::Rotate,
        sticky: GroupSticky::Off,
        member_order: vec!["b".into(), "a".into()],
        ..AutoGroupSettings::default()
    };
    save_auto_group(store, "model-z", z_settings).unwrap();
    // - stale-model：当前只有一家供应商（界面不显示），仅留有旧的 member_order（同步后应清空并删掉记录）
    save_auto_group(
        store,
        "stale-model",
        AutoGroupSettings {
            member_order: vec!["b".into(), "a".into()],
            ..AutoGroupSettings::default()
        },
    )
    .unwrap();

    // 在供应商列表把 C 拖到最前面：C -> A -> B。
    reorder_providers(store, &["c".into(), "a".into(), "b".into()]).unwrap();

    let members_of = |model: &str| {
        auto_groups(&store.load().unwrap())
            .into_iter()
            .find(|group| group.name == model)
            .unwrap()
            .members
            .into_iter()
            .map(|member| member.model)
            .collect::<Vec<_>>()
    };

    // 同步前：因保存了 member_order，三组都没有跟着 C 提前。
    assert_eq!(members_of("model-x"), ["a/model-x", "b/model-x", "c/model-x"]);
    assert_eq!(members_of("model-y"), ["a/model-y", "c/model-y"]);
    assert_eq!(members_of("model-z"), ["b/model-z", "a/model-z"]);

    // 执行一键同步。
    let synced = sync_auto_groups_to_provider_order(store).unwrap();

    // X / Y / Z 的顺序按 C -> A -> B 排列。
    assert_eq!(members_of("model-x"), ["c/model-x", "a/model-x", "b/model-x"]);
    assert_eq!(members_of("model-y"), ["c/model-y", "a/model-y"]);
    assert_eq!(members_of("model-z"), ["a/model-z", "b/model-z"]);

    // 仅自定义顺序的 model-x 和 stale-model 记录被删除。
    assert!(!synced.auto_groups.contains_key("model-x"));
    assert!(!synced.auto_groups.contains_key("stale-model"));

    // model-y 除 member_order 清空外，其余设置与未知字段全部保留。
    y_settings.member_order.clear();
    assert_eq!(synced.auto_groups["model-y"], y_settings);

    // model-z 保留 mode / sticky，仅清空 member_order。
    assert_eq!(synced.auto_groups["model-z"].mode, GroupMode::Rotate);
    assert_eq!(synced.auto_groups["model-z"].sticky, GroupSticky::Off);
    assert!(synced.auto_groups["model-z"].member_order.is_empty());

    // 用户自建组和各 Agent 的组保持原样。
    assert_eq!(synced.groups, shared_groups_before);
    assert_eq!(synced.agent_groups, agent_groups_before);

    // 对「依次」策略，实际路由默认候选顺序与界面显示一致（model-x 优先 C）。
    let plan_x = resolve_plan(&synced, &ToolId::Claude, "model-x", None).unwrap();
    assert_eq!(
        plan_x
            .candidates
            .iter()
            .map(|c| c.relay.id.as_str())
            .collect::<Vec<_>>(),
        ["c", "a", "b"]
    );
    // 解除 model-y 隐藏后，其路由候选顺序也是 C -> A，且保留权重。
    let enabled_y = set_auto_group_enabled(store, "model-y", true).unwrap();
    let plan_y = resolve_plan(&enabled_y, &ToolId::Claude, "model-y", None).unwrap();
    assert_eq!(
        plan_y
            .candidates
            .iter()
            .map(|c| c.relay.id.as_str())
            .collect::<Vec<_>>(),
        ["c", "a"]
    );
    assert_eq!(enabled_y.auto_groups["model-y"].member_weights["a"], 3);
    assert_eq!(enabled_y.auto_groups["model-y"].member_weights["c"], 2);

    // 重复执行幂等。
    let before_repeat = store.load().unwrap();
    let after_repeat = sync_auto_groups_to_provider_order(store).unwrap();
    assert_eq!(after_repeat.auto_groups, before_repeat.auto_groups);

    // 之后再调整供应商顺序，自动组继续自动跟随。
    reorder_providers(store, &["b".into(), "c".into(), "a".into()]).unwrap();
    assert_eq!(members_of("model-x"), ["b/model-x", "c/model-x", "a/model-x"]);
    assert_eq!(members_of("model-y"), ["c/model-y", "a/model-y"]);
    assert_eq!(members_of("model-z"), ["b/model-z", "a/model-z"]);

    // 新增供应商并调整到池中靠前位置，自动组按池位置插入新成员。
    add("d", "model-x\nmodel-y\nstale-model");
    assert_eq!(
        members_of("model-x"),
        ["b/model-x", "c/model-x", "a/model-x", "d/model-x"]
    );
    assert_eq!(
        members_of("stale-model"),
        ["a/stale-model", "d/stale-model"]
    );
    reorder_providers(store, &["d".into(), "b".into(), "c".into(), "a".into()]).unwrap();
    assert_eq!(
        members_of("model-x"),
        ["d/model-x", "b/model-x", "c/model-x", "a/model-x"]
    );
    assert_eq!(
        members_of("model-y"),
        ["d/model-y", "c/model-y", "a/model-y"]
    );
    assert_eq!(
        members_of("stale-model"),
        ["d/stale-model", "a/stale-model"]
    );
}

/// 读 Codex 的模型目录：`config.toml` 里 `model_catalog_json` 指向的文件。按 TOML 解析取值：
/// Windows 上路径里的反斜杠在 TOML 字符串里是转义过的，按文本截引号会得到错的路径。
fn codex_catalog(ctx: &ApplyContext) -> Value {
    let config = std::fs::read_to_string(ctx.codex_home.join("config.toml")).unwrap();
    let parsed: toml::Value = toml::from_str(&config).unwrap();
    let pointer = parsed
        .get("model_catalog_json")
        .and_then(toml::Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| panic!("网关供应商要写模型目录：{config}"));
    let pointer = std::path::PathBuf::from(pointer);
    let path = if pointer.is_absolute() {
        pointer
    } else {
        ctx.codex_home.join(pointer)
    };
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

#[test]
fn gateway_catalog_includes_declared_models_with_provider_metadata() {
    let _state = crate::common::IsolatedTestState::new();
    let fixture = fixture(57389);
    let ctx = &fixture.ctx;
    std::fs::create_dir_all(&ctx.codex_home).unwrap();
    ctx.settings
        .save(&BackendSettings {
            relay_profiles_enabled: true,
            ..BackendSettings::default()
        })
        .unwrap();
    let id = ctx.gateway.load().unwrap().providers[0].relay.id.clone();
    create_provider(
        &ctx.gateway,
        &ProviderInput {
            name: "Other".into(),
            model: "other-model".into(),
            model_list: "other-model".into(),
            ..deepseek_input()
        },
        "",
        None,
    )
    .unwrap();
    set_provider_metadata(
        &ctx.gateway,
        &id,
        &json!({
            "claude-opus-5-5": {
                "display_name": "Private Claude",
                "supported_reasoning_levels": [{"effort": "low"}, {"effort": "high"}],
                "default_reasoning_level": "high",
                "service_tiers": [{"id": "priority"}]
            },
            "unlisted-chat": {
                "supported_reasoning_levels": [{"effort": "low"}],
                "default_reasoning_level": "low"
            }
        })
        .to_string(),
    )
    .unwrap();
    save_group(
        &ctx.gateway,
        &GroupInput {
            name: "Daily".into(),
            members: vec![GroupMember {
                model: format!("{id}/claude-opus-5-5"),
                weight: 1,
            }],
            ..GroupInput::default()
        },
    )
    .unwrap();
    let declared = format!("{id}/claude-opus-5-5");
    let alias = format!("{id}/deepseek-v4-flash");
    enable_binding(
        ctx,
        &ToolId::Codex,
        AgentBinding {
            model: format!("{declared}[96K]"),
            extra_models: vec![
                alias.clone(),
                "DEEPSEEK-V4-FLASH".into(),
                "group/DAILY".into(),
                "unlisted-chat[64K]".into(),
            ],
            context_window: Some(128_000),
            ..AgentBinding::default()
        },
    )
    .unwrap();
    let catalog = codex_catalog(ctx);
    let models = catalog["models"].as_array().unwrap();
    let entry = |slug: &str| {
        models
            .iter()
            .find(|entry| entry["slug"] == slug)
            .unwrap_or_else(|| panic!("目录里没有 {slug}：{catalog}"))
    };
    assert_eq!(models[0]["slug"], declared);
    assert_eq!(entry(&declared)["codex_plus_group_id"], id);
    assert_eq!(entry(&declared)["display_name"], "Private Claude");
    assert_eq!(entry(&declared)["default_reasoning_level"], "high");
    assert_eq!(entry(&declared)["service_tiers"][0]["id"], "priority");
    assert_eq!(entry(&declared)["context_window"], 96_000);
    assert_eq!(entry(&alias)["codex_plus_group_id"], id);
    assert!(entry("unlisted-chat")["codex_plus_group_id"].is_null());
    assert_eq!(entry("unlisted-chat")["default_reasoning_level"], "low");
    assert_eq!(entry("unlisted-chat")["context_window"], 64_000);
    assert_eq!(entry("group/daily")["display_name"], "Daily");
    assert_eq!(entry("group/daily")["default_reasoning_level"], "high");
    assert_eq!(
        models
            .iter()
            .filter(|entry| {
                entry["slug"]
                    .as_str()
                    .unwrap()
                    .eq_ignore_ascii_case("deepseek-v4-flash")
            })
            .count(),
        1
    );
    let groups: Vec<&str> = models
        .iter()
        .filter_map(|entry| entry["codex_plus_group_id"].as_str())
        .collect();
    let mut blocks = groups.clone();
    blocks.dedup();
    let unique: std::collections::HashSet<_> = groups.into_iter().collect();
    assert_eq!(blocks.len(), unique.len(), "同一供应商的模型不能分成几块");
    let gateway = ctx.gateway.load().unwrap();
    let binding = gateway.binding(&ToolId::Codex).unwrap();
    let expected: Vec<_> = codex_plus_core::gateway::route::codex_binding_models(&gateway, binding);
    assert_eq!(
        codex_plus_core::gateway::server::exposed_models(&gateway, &ToolId::Codex),
        expected
    );
}

#[test]
fn gateway_declared_fallback_preserves_available_search_tool_support() {
    let _state = crate::common::IsolatedTestState::new();
    let fixture = fixture(57386);
    let ctx = &fixture.ctx;
    let first = ctx.gateway.load().unwrap().providers[0].relay.id.clone();
    let (_, second) = create_provider(
        &ctx.gateway,
        &ProviderInput {
            name: "Kimi".into(),
            base_url: "https://api.moonshot.cn/v1".into(),
            protocol: RelayProtocol::Responses,
            model: "kimi-k3".into(),
            model_list: "kimi-k3".into(),
            ..deepseek_input()
        },
        "",
        None,
    )
    .unwrap();
    let (_, group) = save_group(
        &ctx.gateway,
        &GroupInput {
            name: "Fallback".into(),
            members: vec![
                GroupMember {
                    model: format!("{first}/deepseek-v4-pro"),
                    weight: 1,
                },
                GroupMember {
                    model: format!("{second}/kimi-k3"),
                    weight: 1,
                },
            ],
            ..GroupInput::default()
        },
    )
    .unwrap();
    let gateway = ctx.gateway.load().unwrap();
    let profile = codex_plus_core::gateway::apply::codex_gateway_profile(
        &gateway,
        &AgentBinding {
            model: format!("group/{group}"),
            extra_models: vec!["unlisted-chat".into()],
            token: "test-gateway-catalog-token".into(),
            ..AgentBinding::default()
        },
        ctx.port,
        false,
    )
    .unwrap();
    let metadata: Value = serde_json::from_str(&profile.model_metadata).unwrap();
    assert!(metadata["unlisted-chat"]["codex_plus_group_id"].is_null());
    assert!(metadata["unlisted-chat"]["codex_plus_group"].is_null());
    assert_eq!(metadata["unlisted-chat"]["supports_search_tool"], true);
}

#[test]
fn gateway_declared_fallback_keeps_model_capability_restrictions() {
    let _state = crate::common::IsolatedTestState::new();
    let fixture = fixture(57380);
    let ctx = &fixture.ctx;
    std::fs::create_dir_all(&ctx.codex_home).unwrap();
    ctx.settings
        .save(&BackendSettings {
            relay_profiles_enabled: true,
            ..BackendSettings::default()
        })
        .unwrap();
    let first = ctx.gateway.load().unwrap().providers[0].relay.id.clone();
    let (_, second) = create_provider(
        &ctx.gateway,
        &ProviderInput {
            name: "Other".into(),
            model: "other-model".into(),
            model_list: "other-model".into(),
            ..deepseek_input()
        },
        "",
        None,
    )
    .unwrap();
    set_provider_metadata(
        &ctx.gateway,
        &first,
        &json!({
            "unlisted-chat": {"supports_search_tool": true, "input_modalities": ["text", "image"]},
            "restricted-chat": {"supports_search_tool": false, "input_modalities": ["text"]}
        })
        .to_string(),
    )
    .unwrap();
    set_provider_metadata(
        &ctx.gateway,
        &second,
        &json!({
            "unlisted-chat": {"supports_search_tool": false, "input_modalities": ["text"]},
            "restricted-chat": {"supports_search_tool": true, "input_modalities": ["text", "image"]}
        })
        .to_string(),
    )
    .unwrap();
    let (_, group) = save_group(
        &ctx.gateway,
        &GroupInput {
            name: "Fallback".into(),
            members: vec![
                GroupMember { model: format!("{first}/deepseek-v4-pro"), weight: 1 },
                GroupMember { model: format!("{second}/other-model"), weight: 1 },
            ],
            ..GroupInput::default()
        },
    )
    .unwrap();
    enable_binding(
        ctx,
        &ToolId::Codex,
        AgentBinding {
            model: format!("group/{group}"),
            extra_models: vec!["unlisted-chat".into(), "restricted-chat".into()],
            ..AgentBinding::default()
        },
    )
    .unwrap();
    let gateway = ctx.gateway.load().unwrap();
    let binding = gateway.binding(&ToolId::Codex).unwrap();
    assert_eq!(
        codex_plus_core::gateway::route::model_entry_members(&gateway, binding, &format!("group/{group}")).len(),
        2
    );
    let catalog = codex_catalog(ctx);
    for slug in ["unlisted-chat", "restricted-chat"] {
        let entry = catalog["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["slug"] == slug)
            .unwrap();
        assert_eq!(entry["supports_search_tool"], true, "{entry}");
        assert_eq!(entry["input_modalities"], json!(["text"]), "{entry}");
        assert!(entry["codex_plus_group_id"].is_null(), "{entry}");
        assert!(entry["codex_plus_group"].is_null(), "{entry}");
    }
}

/// #3042：共享供应商里声明的图片能力要一路带到 Codex 原生目录和注入层的 modelMetadata；
/// 纯文本模型不能借通用模板宣称收图，多家共用的一项（自动组、模型组）取各家交集。
#[test]
fn gateway_catalog_forwards_declared_image_input_capability() {
    let _state = crate::common::IsolatedTestState::new();
    let fixture = fixture(57404);
    let ctx = &fixture.ctx;
    std::fs::create_dir_all(&ctx.codex_home).unwrap();
    ctx.settings
        .save(&BackendSettings {
            relay_profiles_enabled: true,
            ..BackendSettings::default()
        })
        .unwrap();
    let deepseek = ctx.gateway.load().unwrap().providers[0].relay.id.clone();
    let (_, ark) = create_provider(
        &ctx.gateway,
        &ProviderInput {
            name: "Ark".into(),
            model: "ark-vision".into(),
            model_list: "ark-vision\nark-text\ndeepseek-v4-pro".into(),
            ..deepseek_input()
        },
        "",
        None,
    )
    .unwrap();
    // DeepSeek 那家把内置标成纯文本的 deepseek-v4-flash 声明为收图；
    // 方舟这家声明 ark-vision 收图、ark-text 纯文本，它的 deepseek-v4-pro 也收图。
    set_provider_metadata(
        &ctx.gateway,
        &deepseek,
        &json!({"deepseek-v4-flash": {"input_modalities": ["text", "image"]}}).to_string(),
    )
    .unwrap();
    set_provider_metadata(
        &ctx.gateway,
        &ark,
        &json!({
            "ark-vision": {"input_modalities": ["text", "image"], "supports_image_detail_original": true},
            "ark-text": {"input_modalities": ["text"], "supports_image_detail_original": false},
            "deepseek-v4-pro": {"input_modalities": ["text", "image"]}
        })
        .to_string(),
    )
    .unwrap();
    let (_, group) = save_group(
        &ctx.gateway,
        &GroupInput {
            name: "Mixed".into(),
            members: vec![
                GroupMember { model: format!("{ark}/ark-vision"), weight: 1 },
                GroupMember { model: format!("{ark}/ark-text"), weight: 1 },
            ],
            ..GroupInput::default()
        },
    )
    .unwrap();
    enable_binding(ctx, &ToolId::Codex, binding()).unwrap();

    let group_model = format!("group/{group}");
    let ark_pro = format!("{ark}/deepseek-v4-pro");
    let expected = [
        ("ark-vision", json!(["text", "image"])),
        ("ark-text", json!(["text"])),
        ("deepseek-v4-flash", json!(["text", "image"])),
        // 两家都有的裸名是自动切换入口：DeepSeek 内置纯文本，交集只剩 text。
        ("deepseek-v4-pro", json!(["text"])),
        (ark_pro.as_str(), json!(["text", "image"])),
        (group_model.as_str(), json!(["text"])),
    ];

    let settings = ctx.settings.load().unwrap();
    let profile = settings
        .relay_profiles
        .iter()
        .find(|profile| profile.id == "codex-plus-gateway")
        .unwrap();
    let metadata: Value = serde_json::from_str(&profile.model_metadata).unwrap();
    for (slug, modalities) in &expected {
        assert_eq!(&metadata[*slug]["input_modalities"], modalities, "{slug}: {metadata}");
    }
    assert_eq!(metadata["ark-vision"]["supports_image_detail_original"], true);
    assert_eq!(metadata["ark-text"]["supports_image_detail_original"], false);
    // 模型组有一家不支持原图细节，整组就不支持。
    assert_eq!(metadata[group_model.as_str()]["supports_image_detail_original"], false);

    // 原生目录与注入层读的 modelMetadata（由目录条目经白名单生成）都要带上同一份声明。
    let catalog = codex_catalog(ctx);
    let models = catalog["models"].as_array().unwrap();
    for (slug, modalities) in &expected {
        let entry = models
            .iter()
            .find(|entry| entry["slug"] == *slug)
            .unwrap_or_else(|| panic!("目录里缺少 {slug}"));
        assert_eq!(&entry["input_modalities"], modalities, "{slug}: {entry}");
        let ui = codex_plus_core::model_suffix::model_ui_metadata_with_override(slug, Some(entry))
            .unwrap();
        assert_eq!(&ui["inputModalities"], modalities, "{slug}: {ui}");
        assert_eq!(&ui["input_modalities"], modalities, "{slug}: {ui}");
    }
}

/// #3150：模型组指定了图像输入模型，带图片的请求只发给它，目录里这一组就该收图；
/// 原图细节按图像输入模型算。没指定的组照旧取各成员交集。编辑组时不带这个字段保留原值。
#[test]
fn gateway_catalog_opens_image_input_for_groups_with_image_model() {
    let _state = crate::common::IsolatedTestState::new();
    let fixture = fixture(57437);
    let ctx = &fixture.ctx;
    std::fs::create_dir_all(&ctx.codex_home).unwrap();
    ctx.settings
        .save(&BackendSettings {
            relay_profiles_enabled: true,
            ..BackendSettings::default()
        })
        .unwrap();
    let (_, ark) = create_provider(
        &ctx.gateway,
        &ProviderInput {
            name: "Ark".into(),
            model: "ark-vision".into(),
            model_list: "ark-vision\nark-text\nark-text-2".into(),
            ..deepseek_input()
        },
        "",
        None,
    )
    .unwrap();
    set_provider_metadata(
        &ctx.gateway,
        &ark,
        &json!({
            "ark-vision": {"input_modalities": ["text", "image"], "supports_image_detail_original": true},
            "ark-text": {"input_modalities": ["text"], "supports_image_detail_original": false},
            "ark-text-2": {"input_modalities": ["text"]}
        })
        .to_string(),
    )
    .unwrap();
    let text_members = vec![
        GroupMember { model: format!("{ark}/ark-text"), weight: 1 },
        GroupMember { model: format!("{ark}/ark-text-2"), weight: 1 },
    ];
    let (_, plain) = save_group(
        &ctx.gateway,
        &GroupInput {
            name: "Plain".into(),
            members: text_members.clone(),
            ..GroupInput::default()
        },
    )
    .unwrap();
    // 图像输入模型不是组成员（池里另一个收图的模型）也可以。
    let (_, visual) = save_group(
        &ctx.gateway,
        &GroupInput {
            name: "Visual".into(),
            members: text_members.clone(),
            image_input_model: Some(format!("{ark}/ark-vision")),
            ..GroupInput::default()
        },
    )
    .unwrap();
    enable_binding(ctx, &ToolId::Codex, binding()).unwrap();

    let plain_model = format!("group/{plain}");
    let visual_model = format!("group/{visual}");
    let metadata = |ctx: &ApplyContext| -> Value {
        let settings = ctx.settings.load().unwrap();
        let profile = settings
            .relay_profiles
            .iter()
            .find(|profile| profile.id == "codex-plus-gateway")
            .unwrap()
            .clone();
        serde_json::from_str(&profile.model_metadata).unwrap()
    };
    let meta = metadata(ctx);
    assert_eq!(meta[plain_model.as_str()]["input_modalities"], json!(["text"]), "{meta}");
    assert_eq!(meta[plain_model.as_str()]["supports_image_detail_original"], false);
    assert_eq!(meta[visual_model.as_str()]["input_modalities"], json!(["text", "image"]), "{meta}");
    assert_eq!(meta[visual_model.as_str()]["supports_image_detail_original"], true);
    let catalog = codex_catalog(ctx);
    let entry = catalog["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["slug"] == visual_model.as_str())
        .cloned()
        .unwrap();
    assert_eq!(entry["input_modalities"], json!(["text", "image"]), "{entry}");

    // 旧界面编辑组时不带 imageModel：保留原值；显式传空串才回到跟随默认。
    save_group(
        &ctx.gateway,
        &GroupInput {
            id: visual.clone(),
            name: "Visual".into(),
            members: text_members.clone(),
            ..GroupInput::default()
        },
    )
    .unwrap();
    assert_eq!(
        ctx.gateway.load().unwrap().group(&visual).unwrap().image_input_model,
        format!("{ark}/ark-vision")
    );
    save_group(
        &ctx.gateway,
        &GroupInput {
            id: visual.clone(),
            name: "Visual".into(),
            members: text_members.clone(),
            image_input_model: Some(String::new()),
            ..GroupInput::default()
        },
    )
    .unwrap();
    assert_eq!(ctx.gateway.load().unwrap().group(&visual).unwrap().image_input_model, "");
    // 不能把组自己设成图像输入模型。
    assert!(
        save_group(
            &ctx.gateway,
            &GroupInput {
                id: visual.clone(),
                name: "Visual".into(),
                members: text_members.clone(),
                image_input_model: Some(visual_model.clone()),
                ..GroupInput::default()
            },
        )
        .is_err()
    );

    // 图像输入模型指向的组被删掉：回到跟随默认。
    save_group(
        &ctx.gateway,
        &GroupInput {
            id: visual.clone(),
            name: "Visual".into(),
            members: text_members.clone(),
            image_input_model: Some(plain_model.clone()),
            ..GroupInput::default()
        },
    )
    .unwrap();
    delete_group(&ctx.gateway, &plain).unwrap();
    assert_eq!(ctx.gateway.load().unwrap().group(&visual).unwrap().image_input_model, "");
    // 图像输入模型所在的供应商被删掉：同样清掉。
    save_group(
        &ctx.gateway,
        &GroupInput {
            id: visual.clone(),
            name: "Visual".into(),
            members: vec![GroupMember { model: "deepseek-v4-pro".into(), weight: 1 }],
            image_input_model: Some(format!("{ark}/ark-vision")),
            ..GroupInput::default()
        },
    )
    .unwrap();
    delete_provider(&ctx.gateway, &ark).unwrap();
    assert_eq!(ctx.gateway.load().unwrap().group(&visual).unwrap().image_input_model, "");
}

#[test]
fn gateway_catalog_tracks_disabled_auto_groups_for_declared_and_default_models() {
    use codex_plus_core::gateway::apply::set_auto_group_enabled;

    let _state = crate::common::IsolatedTestState::new();
    let fixture = fixture(57381);
    let ctx = &fixture.ctx;
    std::fs::create_dir_all(&ctx.codex_home).unwrap();
    ctx.settings
        .save(&BackendSettings {
            relay_profiles_enabled: true,
            ..BackendSettings::default()
        })
        .unwrap();
    create_provider(
        &ctx.gateway,
        &ProviderInput {
            name: "Other".into(),
            ..deepseek_input()
        },
        "",
        None,
    )
    .unwrap();
    enable_binding(
        ctx,
        &ToolId::Codex,
        AgentBinding {
            model: "deepseek-v4-pro".into(),
            extra_models: vec!["deepseek-v4-flash".into()],
            ..AgentBinding::default()
        },
    )
    .unwrap();
    let check = |enabled: bool| {
        let catalog = codex_catalog(ctx);
        let gateway = ctx.gateway.load().unwrap();
        let binding = gateway.binding(&ToolId::Codex).unwrap();
        for slug in ["deepseek-v4-pro", "deepseek-v4-flash"] {
            let entry = catalog["models"]
                .as_array()
                .unwrap()
                .iter()
                .find(|entry| entry["slug"] == slug)
                .unwrap();
            assert_eq!(
                codex_plus_core::gateway::route::model_entry_members(&gateway, binding, slug).len(),
                2
            );
            if enabled {
                assert_eq!(entry["codex_plus_group"], "自动组");
                assert_eq!(entry["codex_plus_group_id"], "codex-plus-gateway-auto");
            } else {
                assert!(entry["codex_plus_group"].is_null(), "{entry}");
                assert!(entry["codex_plus_group_id"].is_null(), "{entry}");
                assert!(!entry["display_name"].as_str().unwrap().contains("（自动）"));
            }
        }
    };
    check(true);
    for slug in ["deepseek-v4-pro", "deepseek-v4-flash"] {
        set_auto_group_enabled(&ctx.gateway, slug, false).unwrap();
    }
    refresh_enabled(ctx).unwrap();
    check(false);
    for slug in ["deepseek-v4-pro", "deepseek-v4-flash"] {
        set_auto_group_enabled(&ctx.gateway, slug, true).unwrap();
    }
    refresh_enabled(ctx).unwrap();
    check(true);
    ctx.gateway.update(|gateway| {
        gateway.auto_models = false;
        Ok(())
    }).unwrap();
    refresh_enabled(ctx).unwrap();
    check(false);
}

#[test]
fn gateway_catalog_recognizes_uppercase_group_prefix() {
    let _state = crate::common::IsolatedTestState::new();
    let fixture = fixture(57382);
    let ctx = &fixture.ctx;
    std::fs::create_dir_all(&ctx.codex_home).unwrap();
    ctx.settings
        .save(&BackendSettings {
            relay_profiles_enabled: true,
            ..BackendSettings::default()
        })
        .unwrap();
    create_provider(
        &ctx.gateway,
        &ProviderInput {
            name: "Kimi".into(),
            base_url: "https://api.moonshot.cn/v1".into(),
            protocol: RelayProtocol::Responses,
            model: "kimi-k3".into(),
            model_list: "kimi-k3".into(),
            ..deepseek_input()
        },
        "",
        None,
    )
    .unwrap();
    let (_, group) = save_group(
        &ctx.gateway,
        &GroupInput {
            name: "Daily".into(),
            members: vec![GroupMember { model: "kimi-k3".into(), weight: 1 }],
            ..GroupInput::default()
        },
    )
    .unwrap();
    let slug = format!("GROUP/{}", group.to_ascii_uppercase());
    enable_binding(
        ctx,
        &ToolId::Codex,
        AgentBinding {
            model: slug.clone(),
            ..AgentBinding::default()
        },
    )
    .unwrap();
    let catalog = codex_catalog(ctx);
    let entry = catalog["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["slug"] == slug)
        .unwrap();
    assert_eq!(entry["display_name"], "Daily");
    assert_eq!(entry["description"], "Daily · 模型组");
    assert_eq!(entry["codex_plus_group_id"], "codex-plus-gateway-groups");
    assert_eq!(entry["supports_search_tool"], false);
}

#[test]
fn gateway_catalog_refresh_follows_model_sync_and_pool_changes() {
    use codex_plus_core::gateway::model_sync::{set_provider_models, sync_upstream_models};

    let _state = crate::common::IsolatedTestState::new();
    let fixture = fixture(57388);
    let ctx = &fixture.ctx;
    std::fs::create_dir_all(&ctx.codex_home).unwrap();
    ctx.settings
        .save(&BackendSettings {
            relay_profiles_enabled: true,
            ..BackendSettings::default()
        })
        .unwrap();
    let first = ctx.gateway.load().unwrap().providers[0].relay.id.clone();
    let (_, second) = create_provider(
        &ctx.gateway,
        &ProviderInput {
            name: "Mirror".into(),
            model_list: "deepseek-v4-pro\nmirror-only".into(),
            ..deepseek_input()
        },
        "",
        None,
    )
    .unwrap();
    enable_binding(ctx, &ToolId::Codex, binding()).unwrap();
    let entries = || codex_catalog(ctx)["models"].as_array().unwrap().clone();
    assert!(
        entries()
            .iter()
            .any(|entry| entry["codex_plus_group"] == "自动组")
    );
    sync_upstream_models(
        &ctx.gateway,
        &second,
        &[
            "deepseek-v4-pro".into(),
            "mirror-only".into(),
            "synced-model".into(),
        ],
    )
    .unwrap();
    set_provider_metadata(
        &ctx.gateway,
        &second,
        &json!({
            "synced-model": {
                "supported_reasoning_levels": [{"effort": "low"}],
                "default_reasoning_level": "low"
            }
        })
        .to_string(),
    )
    .unwrap();
    set_provider_windows(
        &ctx.gateway,
        &second,
        [("synced-model".into(), 96_000)].into(),
        None,
    )
    .unwrap();
    assert_eq!(refresh_enabled(ctx).unwrap(), 1);
    let models = entries();
    let synced = models
        .iter()
        .find(|entry| entry["slug"] == "synced-model")
        .unwrap();
    assert_eq!(
        codex_plus_core::model_catalog::gateway_catalog_path(&ctx.codex_home),
        Some(ctx.codex_home.join("model-catalogs/codex-plus-gateway.json"))
    );
    assert_eq!(synced["codex_plus_group_id"], second);
    assert_eq!(synced["default_reasoning_level"], "low");
    assert_eq!(synced["context_window"], 96_000);

    let (_, group) = save_group(
        &ctx.gateway,
        &GroupInput {
            name: "Synced".into(),
            members: vec![GroupMember {
                model: format!("{second}/synced-*"),
                weight: 1,
            }],
            ..GroupInput::default()
        },
    )
    .unwrap();
    refresh_enabled(ctx).unwrap();
    let models = entries();
    let grouped = models
        .iter()
        .find(|entry| entry["slug"] == format!("group/{group}"))
        .unwrap();
    assert_eq!(grouped["display_name"], "Synced");
    assert_eq!(grouped["default_reasoning_level"], "low");
    assert_eq!(grouped["context_window"], 96_000);
    save_group(
        &ctx.gateway,
        &GroupInput {
            id: group.clone(),
            name: "Renamed".into(),
            members: vec![GroupMember {
                model: format!("{first}/deepseek-v4-flash"),
                weight: 1,
            }],
            ..GroupInput::default()
        },
    )
    .unwrap();
    refresh_enabled(ctx).unwrap();
    assert!(
        entries().iter().any(|entry| {
            entry["slug"] == format!("group/{group}") && entry["display_name"] == "Renamed"
        })
    );
    delete_group(&ctx.gateway, &group).unwrap();
    refresh_enabled(ctx).unwrap();
    assert!(
        !entries()
            .iter()
            .any(|entry| entry["slug"] == format!("group/{group}"))
    );

    set_provider_models(&ctx.gateway, &second, &["mirror-only".into()], None).unwrap();
    refresh_enabled(ctx).unwrap();
    assert!(!entries().iter().any(|entry| entry["slug"] == "synced-model"));
    assert!(
        !entries()
            .iter()
            .any(|entry| entry["slug"] == format!("{second}/deepseek-v4-pro"))
    );
    assert!(entries().iter().any(|entry| entry["slug"] == "deepseek-v4-pro"));
    set_provider_enabled(&ctx.gateway, &second, false).unwrap();
    refresh_enabled(ctx).unwrap();
    assert!(!entries().iter().any(|entry| entry["slug"] == "mirror-only"));
    set_provider_enabled(&ctx.gateway, &second, true).unwrap();
    ctx.gateway
        .update(|gateway| {
            gateway
                .bindings
                .get_mut("codex")
                .unwrap()
                .pool_exclude
                .push(second.clone());
            Ok(())
        })
        .unwrap();
    refresh_enabled(ctx).unwrap();
    assert!(
        !entries()
            .iter()
            .any(|entry| entry["codex_plus_group_id"] == second)
    );
}

#[test]
fn codex_gateway_directory_snapshot_matches_published_catalog_without_connection_settings() {
    use codex_plus_core::gateway::apply::{codex_gateway_model_catalog, codex_gateway_profile};
    use codex_plus_core::gateway::model_sync::set_provider_models;

    let _state = crate::common::IsolatedTestState::new();
    let fixture = fixture(57389);
    let ctx = &fixture.ctx;
    let provider_id = ctx.gateway.load().unwrap().providers[0].relay.id.clone();
    set_provider_models(
        &ctx.gateway,
        &provider_id,
        &["deepseek-v4-pro".into(), "new-model".into()],
        None,
    )
    .unwrap();
    let (_, group_id) = save_group(
        &ctx.gateway,
        &GroupInput {
            name: "Shared models".into(),
            members: vec![GroupMember {
                model: format!("{provider_id}/new-model"),
                weight: 1,
            }],
            ..GroupInput::default()
        },
    )
    .unwrap();
    let gateway = ctx.gateway.load().unwrap();
    let mut binding = binding();
    binding.token = "test-private-token".into();
    let snapshot = codex_gateway_model_catalog(&gateway, &binding);
    let profile = codex_gateway_profile(&gateway, &binding, ctx.port, false).unwrap();

    let (normalized_models, windows) =
        codex_plus_core::model_suffix::migrate_model_list_with_suffixes(&snapshot.model_list);
    assert_eq!(normalized_models, profile.model_list);
    assert_eq!(
        serde_json::to_value(windows).unwrap(),
        serde_json::from_str::<Value>(&profile.model_windows).unwrap()
    );
    assert_eq!(snapshot.model_metadata, profile.model_metadata);
    let published: Value = serde_json::from_str(&snapshot.model_metadata).unwrap();
    assert_eq!(published[&profile.model]["codex_plus_agent_default"], true);
    let mut switched = binding.clone();
    switched.model = format!("group/{group_id}");
    let next = codex_gateway_model_catalog(&gateway, &switched);
    let updated_metadata: Value = serde_json::from_str(&next.model_metadata).unwrap();
    assert_eq!(updated_metadata[&switched.model]["codex_plus_agent_default"], true);
    assert!(updated_metadata[&profile.model].get("codex_plus_agent_default").is_none());
    assert!(snapshot.model_list.contains("new-model"));
    assert!(snapshot.model_list.contains(&format!("group/{group_id}")));
    assert!(!snapshot.model_list.contains(&binding.token));
    assert!(!snapshot.model_metadata.contains(&binding.token));
    assert!(!snapshot.model_metadata.contains("api.deepseek.test"));

    binding.token = "rotated-test-token".into();
    assert_eq!(snapshot, codex_gateway_model_catalog(&gateway, &binding));

    set_provider_windows(
        &ctx.gateway,
        &provider_id,
        [("new-model".into(), 96_000)].into(),
        None,
    )
    .unwrap();
    let updated = codex_gateway_model_catalog(&ctx.gateway.load().unwrap(), &binding);
    let (_, updated_windows) =
        codex_plus_core::model_suffix::migrate_model_list_with_suffixes(&updated.model_list);
    assert_eq!(updated_windows.get("new-model").map(String::as_str), Some("96000"));
    assert_ne!(snapshot, updated);
}

#[test]
fn gateway_catalog_refresh_keeps_provider_models_when_group_hides_shared_member() {
    let _state = crate::common::IsolatedTestState::new();
    let fixture = fixture(57387);
    let ctx = &fixture.ctx;
    std::fs::create_dir_all(&ctx.codex_home).unwrap();
    ctx.settings
        .save(&BackendSettings {
            relay_profiles_enabled: true,
            ..BackendSettings::default()
        })
        .unwrap();
    let first = ctx.gateway.load().unwrap().providers[0].relay.id.clone();
    let (_, second) = create_provider(
        &ctx.gateway,
        &ProviderInput {
            name: "Mirror".into(),
            model_list: "deepseek-v4-pro\nmirror-only".into(),
            ..deepseek_input()
        },
        "",
        None,
    )
    .unwrap();
    enable_binding(
        ctx,
        &ToolId::Codex,
        AgentBinding {
            model: "deepseek-v4-flash".into(),
            ..binding()
        },
    )
    .unwrap();
    let (_, group) = save_group(
        &ctx.gateway,
        &GroupInput {
            name: "Shared".into(),
            members: vec![GroupMember {
                model: "deepseek-v4-pro".into(),
                weight: 1,
            }],
            hide_members: true,
            ..GroupInput::default()
        },
    )
    .unwrap();
    refresh_enabled(ctx).unwrap();
    let catalog = codex_catalog(ctx);
    let entries = catalog["models"].as_array().unwrap();
    for provider in [&first, &second] {
        let slug = format!("{provider}/deepseek-v4-pro");
        let entry = entries.iter().find(|entry| entry["slug"] == slug).unwrap();
        assert_eq!(entry["codex_plus_group_id"], provider.as_str());
    }
    assert!(!entries.iter().any(|entry| entry["slug"] == "deepseek-v4-pro"));
    assert!(entries.iter().any(|entry| entry["slug"] == format!("group/{group}")));

    save_group(
        &ctx.gateway,
        &GroupInput {
            id: group.clone(),
            name: "Shared".into(),
            members: vec![GroupMember {
                model: "deepseek-v4-pro".into(),
                weight: 1,
            }],
            hide_members: false,
            ..GroupInput::default()
        },
    )
    .unwrap();
    refresh_enabled(ctx).unwrap();
    let catalog = codex_catalog(ctx);
    let entries = catalog["models"].as_array().unwrap();
    assert!(entries.iter().any(|entry| entry["slug"] == "deepseek-v4-pro"));
    for provider in [&first, &second] {
        let slug = format!("{provider}/deepseek-v4-pro");
        assert!(entries.iter().any(|entry| entry["slug"] == slug));
    }
}

#[test]
fn context_windows_follow_each_model_in_the_pool() {
    let fixture = fixture(57396);
    let ctx = &fixture.ctx;
    std::fs::create_dir_all(&ctx.codex_home).unwrap();
    let mut seeded = BackendSettings::default();
    seeded.relay_profiles_enabled = true;
    ctx.settings.save(&seeded).unwrap();
    let id = ctx.gateway.load().unwrap().providers[0].relay.id.clone();
    set_provider_windows(
        &ctx.gateway,
        &id,
        [("DeepSeek-V4-Pro".to_string(), 1_000_000)].into(),
        Some(128_000),
    )
    .unwrap();

    // Agent 的默认窗口只给没写窗口的模型兜底；池里按模型写的优先。
    enable_binding(ctx, &ToolId::Codex, binding()).unwrap();
    let catalog = codex_catalog(ctx);
    let window = |slug: &str| {
        catalog["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["slug"] == slug)
            .unwrap_or_else(|| panic!("目录里没有 {slug}：{catalog}"))["context_window"]
            .clone()
    };
    assert_eq!(window("deepseek-v4-pro"), 1_000_000);
    assert_eq!(
        window("deepseek-v4-flash"),
        128_000,
        "没单独写的用这家的默认窗口"
    );

    // Claude Code 只有一个窗口：按默认模型的。
    enable_binding(ctx, &ToolId::Claude, binding()).unwrap();
    assert_eq!(
        read_settings_json(ctx)["env"]["CLAUDE_CODE_MAX_CONTEXT_TOKENS"],
        "1000000"
    );

    // 清掉供应商的窗口后回到 Agent 的默认窗口。
    set_provider_windows(&ctx.gateway, &id, Default::default(), None).unwrap();
    refresh_enabled(ctx).unwrap();
    let catalog = codex_catalog(ctx);
    let flash = catalog["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["slug"] == "deepseek-v4-flash")
        .unwrap()["context_window"]
        .clone();
    assert_eq!(flash, 1_000_000);
}

#[test]
fn imported_windows_move_into_the_gateway_provider() {
    let fixture = fixture(57397);
    let ctx = &fixture.ctx;
    let relay = RelayProfile {
        id: "relay".into(),
        name: "Relay".into(),
        relay_mode: RelayMode::PureApi,
        base_url: "https://relay.test/v1".into(),
        api_key: "sk-relay".into(),
        model: "kimi-k3".into(),
        model_list: "kimi-k3[256K]\nglm-5".into(),
        context_window: "200K".into(),
        ..RelayProfile::default()
    };
    codex_plus_core::gateway::apply::add_provider(&ctx.gateway, relay, "codex:relay", None)
        .unwrap();
    let gateway = ctx.gateway.load().unwrap();
    let provider = gateway.provider("relay").unwrap();
    assert_eq!(provider.window_for("kimi-k3"), Some(256_000));
    assert_eq!(provider.window_for("glm-5"), Some(200_000));
    assert!(
        provider
            .relay
            .model_windows
            .trim_matches(['{', '}'])
            .is_empty()
    );
    assert!(provider.relay.context_window.is_empty());
}

#[test]
fn reasoning_levels_are_edited_per_model_and_survive_provider_edits() {
    let fixture = fixture(57398);
    let ctx = &fixture.ctx;
    std::fs::create_dir_all(&ctx.codex_home).unwrap();
    let mut seeded = BackendSettings::default();
    seeded.relay_profiles_enabled = true;
    ctx.settings.save(&seeded).unwrap();
    let id = ctx.gateway.load().unwrap().providers[0].relay.id.clone();

    let builtin = provider_reasoning(&ctx.gateway.load().unwrap(), &id).unwrap();
    assert_eq!(builtin[0].model, "deepseek-v4-pro");
    assert!(!builtin[0].builtin_levels.is_empty(), "内置资料里有档位");

    set_provider_metadata(
        &ctx.gateway,
        &id,
        r#"{"deepseek-v4-pro":{"supported_reasoning_levels":[{"effort":"low"},{"effort":"high"}],"default_reasoning_level":"high"}}"#,
    )
    .unwrap();
    // 编辑供应商（地址、Key、模型）不丢思考等级。
    update_provider(&ctx.gateway, &id, &deepseek_input()).unwrap();
    enable_binding(ctx, &ToolId::Codex, binding()).unwrap();
    let catalog = codex_catalog(ctx);
    let pro = catalog["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["slug"] == "deepseek-v4-pro")
        .unwrap()
        .clone();
    let efforts: Vec<&str> = pro["supported_reasoning_levels"]
        .as_array()
        .unwrap()
        .iter()
        .map(|level| level["effort"].as_str().unwrap())
        .collect();
    assert_eq!(efforts, ["low", "high"]);
    assert_eq!(pro["default_reasoning_level"], "high");
    // 内置档位读的是没改过的。
    let again = provider_reasoning(&ctx.gateway.load().unwrap(), &id).unwrap();
    assert_eq!(again[0].builtin_levels, builtin[0].builtin_levels);

    assert!(
        set_provider_metadata(&ctx.gateway, &id, "[1, 2]").is_err(),
        "不是对象要拒绝"
    );
}

#[test]
fn opencode_go_deepseek_metadata_drops_unsupported_medium_on_load() {
    fn reasoning_efforts<'a>(metadata: &'a Value, model: &str) -> Vec<&'a str> {
        metadata[model]["supported_reasoning_levels"]
            .as_array()
            .unwrap()
            .iter()
            .map(|level| level["effort"].as_str().unwrap())
            .collect()
    }

    let fixture = fixture(57399);
    let ctx = &fixture.ctx;
    let stale = json!({
        "deepseek-v4.1-flash": {
            "supported_reasoning_levels": [
                {"effort": "low", "description": "Fast responses with lighter reasoning"},
                {"effort": "medium", "description": "Balances speed and reasoning depth"},
                {"effort": "high", "description": "Greater reasoning depth for complex problems"}
            ],
            "default_reasoning_level": "medium"
        }
    })
    .to_string();
    let valid_subset = json!({
        "deepseek-v4.1-flash": {
            "supported_reasoning_levels": [
                {"effort": "low", "description": "Fast responses with lighter reasoning"},
                {"effort": "high", "description": "Greater reasoning depth for complex problems"}
            ],
            "default_reasoning_level": "high"
        }
    })
    .to_string();
    let opencode = ProviderInput {
        name: "OpenCode Go".into(),
        base_url: "https://opencode.ai/zen/go/v1".into(),
        protocol: RelayProtocol::ChatCompletions,
        keys: vec!["oc_sk_test".into()],
        model: "deepseek-v4.1-flash".into(),
        model_list: "deepseek-v4.1-flash".into(),
        price: None,
        model_prices: None,
        proxy: None,
        strip_image_generation_tool: None,
        subscription_policy: None,
        strip_responses_image_detail: None,
        strip_responses_output_encrypted_content: None,
        image_compress: None,
        zstd_request_compression: None,
        compaction_model: None,
        disable_tool_search: None,
        local_compaction_prompt_at_end: None,
        multi_agent: None,
        max_output_tokens: None,
        custom_headers: None,
    };
    let (_, opencode_id) =
        create_provider(&ctx.gateway, &opencode, "preset:opencode-go", None).unwrap();
    let opencode_subset = ProviderInput {
        name: "OpenCode Go Subset".into(),
        ..opencode.clone()
    };
    let (_, opencode_subset_id) =
        create_provider(&ctx.gateway, &opencode_subset, "preset:opencode-go", None).unwrap();
    let zen = ProviderInput {
        name: "OpenCode Zen".into(),
        base_url: "https://opencode.ai/zen/v1".into(),
        ..opencode.clone()
    };
    let (_, zen_id) = create_provider(&ctx.gateway, &zen, "preset:opencode", None).unwrap();
    let other = ProviderInput {
        name: "Generic DeepSeek".into(),
        base_url: "https://api.deepseek.test/v1".into(),
        model_list: "deepseek-v4.1-flash".into(),
        ..opencode.clone()
    };
    let (_, other_id) = create_provider(&ctx.gateway, &other, "custom", None).unwrap();

    let mut gateway = ctx.gateway.load().unwrap();
    gateway
        .providers
        .iter_mut()
        .find(|provider| provider.relay.id == opencode_id)
        .unwrap()
        .relay
        .model_metadata = stale.clone();
    gateway
        .providers
        .iter_mut()
        .find(|provider| provider.relay.id == opencode_subset_id)
        .unwrap()
        .relay
        .model_metadata = valid_subset.clone();
    gateway
        .providers
        .iter_mut()
        .find(|provider| provider.relay.id == zen_id)
        .unwrap()
        .relay
        .model_metadata = stale.clone();
    gateway
        .providers
        .iter_mut()
        .find(|provider| provider.relay.id == other_id)
        .unwrap()
        .relay
        .model_metadata = stale.clone();
    ctx.gateway.save(&gateway).unwrap();

    let gateway = ctx.gateway.load().unwrap();
    let provider_metadata = |id: &str| {
        let relay = &gateway
            .providers
            .iter()
            .find(|provider| provider.relay.id == id)
            .unwrap()
            .relay;
        serde_json::from_str::<Value>(&relay.model_metadata).unwrap()
    };
    let opencode_metadata = provider_metadata(&opencode_id);
    assert_eq!(
        reasoning_efforts(&opencode_metadata, "deepseek-v4.1-flash"),
        ["low", "high", "max"]
    );
    assert_eq!(
        opencode_metadata["deepseek-v4.1-flash"]["default_reasoning_level"],
        "high"
    );
    let subset_metadata = provider_metadata(&opencode_subset_id);
    assert_eq!(
        reasoning_efforts(&subset_metadata, "deepseek-v4.1-flash"),
        ["low", "high"]
    );
    assert_eq!(
        subset_metadata["deepseek-v4.1-flash"]["default_reasoning_level"],
        "high"
    );
    let zen_metadata = provider_metadata(&zen_id);
    assert_eq!(
        reasoning_efforts(&zen_metadata, "deepseek-v4.1-flash"),
        ["low", "medium", "high"]
    );
    assert_eq!(
        zen_metadata["deepseek-v4.1-flash"]["default_reasoning_level"],
        "medium"
    );
    let other_metadata = provider_metadata(&other_id);
    assert_eq!(
        reasoning_efforts(&other_metadata, "deepseek-v4.1-flash"),
        ["low", "medium", "high"]
    );
    assert_eq!(
        other_metadata["deepseek-v4.1-flash"]["default_reasoning_level"],
        "medium"
    );

    let opencode_model = format!("{opencode_id}/deepseek-v4.1-flash");
    let other_model = format!("{other_id}/deepseek-v4.1-flash");
    let binding = AgentBinding {
        model: opencode_model.clone(),
        ..AgentBinding::default()
    };
    let catalog = codex_plus_core::gateway::apply::codex_gateway_model_catalog(&gateway, &binding);
    let metadata: Value = serde_json::from_str(&catalog.model_metadata).unwrap();
    assert_eq!(
        reasoning_efforts(&metadata, &opencode_model),
        ["low", "high", "max"]
    );
    assert_eq!(metadata[&opencode_model]["default_reasoning_level"], "high");
    assert_eq!(
        reasoning_efforts(&metadata, &other_model),
        ["low", "medium", "high"]
    );
    assert_eq!(metadata[&other_model]["default_reasoning_level"], "medium");
}

#[test]
fn opencode_go_hy4_metadata_uses_upstream_none_and_high() {
    fn reasoning_efforts<'a>(metadata: &'a Value, model: &str) -> Vec<&'a str> {
        metadata[model]["supported_reasoning_levels"]
            .as_array()
            .unwrap()
            .iter()
            .map(|level| level["effort"].as_str().unwrap())
            .collect()
    }
    fn entry_reasoning_efforts<'a>(entry: &'a Value) -> Vec<&'a str> {
        entry["supported_reasoning_levels"]
            .as_array()
            .unwrap()
            .iter()
            .map(|level| level["effort"].as_str().unwrap())
            .collect()
    }

    let fixture = fixture(57401);
    let ctx = &fixture.ctx;
    std::fs::create_dir_all(&ctx.codex_home).unwrap();
    ctx.settings
        .save(&BackendSettings {
            relay_profiles_enabled: true,
            ..BackendSettings::default()
        })
        .unwrap();
    let stale = json!({
        "hy4-flash-free": {
            "supported_reasoning_levels": [
                {"effort": "low", "description": "Fast responses with lighter reasoning"},
                {"effort": "medium", "description": "Balances speed and reasoning depth"},
                {"effort": "high", "description": "Greater reasoning depth for complex problems"},
                {"effort": "xhigh", "description": "Extra high reasoning depth"}
            ],
            "default_reasoning_level": "medium"
        }
    })
    .to_string();
    let valid_subset = json!({
        "hy4-flash-free": {
            "supported_reasoning_levels": [
                {"effort": "high", "description": "Greater reasoning depth for complex problems"}
            ],
            "default_reasoning_level": "high"
        }
    })
    .to_string();
    let omitted = json!({
        "hy4-flash-free": {
            "codex_plus_reasoning_parameters": "omit",
            "supported_reasoning_levels": [],
            "default_reasoning_level": null
        }
    })
    .to_string();
    let opencode = ProviderInput {
        name: "OpenCode Go".into(),
        base_url: "https://opencode.ai/zen/go/v1".into(),
        protocol: RelayProtocol::ChatCompletions,
        keys: vec!["oc_sk_test".into()],
        model: "hy4-flash-free".into(),
        model_list: "hy4-flash-free".into(),
        price: None,
        model_prices: None,
        proxy: None,
        strip_image_generation_tool: None,
        subscription_policy: None,
        strip_responses_image_detail: None,
        strip_responses_output_encrypted_content: None,
        image_compress: None,
        zstd_request_compression: None,
        compaction_model: None,
        disable_tool_search: None,
        local_compaction_prompt_at_end: None,
        multi_agent: None,
        max_output_tokens: None,
        custom_headers: None,
    };
    let (_, go_id) = create_provider(&ctx.gateway, &opencode, "preset:opencode-go", None).unwrap();
    let subset = ProviderInput {
        name: "OpenCode Go Subset".into(),
        ..opencode.clone()
    };
    let (_, subset_id) =
        create_provider(&ctx.gateway, &subset, "preset:opencode-go", None).unwrap();
    let no_metadata = ProviderInput {
        name: "OpenCode Go No Metadata".into(),
        ..opencode.clone()
    };
    let (_, no_metadata_id) =
        create_provider(&ctx.gateway, &no_metadata, "preset:opencode-go", None).unwrap();
    let omitted_provider = ProviderInput {
        name: "OpenCode Go Omitted Reasoning".into(),
        ..opencode.clone()
    };
    let (_, omitted_id) =
        create_provider(&ctx.gateway, &omitted_provider, "preset:opencode-go", None).unwrap();
    let zen = ProviderInput {
        name: "OpenCode Zen".into(),
        base_url: "https://opencode.ai/zen/v1".into(),
        ..opencode.clone()
    };
    let (_, zen_id) = create_provider(&ctx.gateway, &zen, "preset:opencode", None).unwrap();

    let mut gateway = ctx.gateway.load().unwrap();
    for (id, metadata) in [
        (go_id.as_str(), &stale),
        (subset_id.as_str(), &valid_subset),
        (omitted_id.as_str(), &omitted),
        (zen_id.as_str(), &stale),
    ] {
        gateway
            .providers
            .iter_mut()
            .find(|provider| provider.relay.id == id)
            .unwrap()
            .relay
            .model_metadata = metadata.clone();
    }
    gateway
        .providers
        .iter_mut()
        .find(|provider| provider.relay.id == no_metadata_id)
        .unwrap()
        .relay
        .model_metadata
        .clear();
    ctx.gateway.save(&gateway).unwrap();

    let gateway = ctx.gateway.load().unwrap();
    let provider_metadata = |id: &str| {
        let relay = &gateway
            .providers
            .iter()
            .find(|provider| provider.relay.id == id)
            .unwrap()
            .relay;
        serde_json::from_str::<Value>(&relay.model_metadata).unwrap()
    };
    let go_metadata = provider_metadata(&go_id);
    assert_eq!(
        reasoning_efforts(&go_metadata, "hy4-flash-free"),
        ["none", "high"]
    );
    assert_eq!(
        go_metadata["hy4-flash-free"]["default_reasoning_level"],
        "high"
    );

    let subset_metadata = provider_metadata(&subset_id);
    assert_eq!(
        reasoning_efforts(&subset_metadata, "hy4-flash-free"),
        ["high"]
    );
    assert_eq!(
        subset_metadata["hy4-flash-free"]["default_reasoning_level"],
        "high"
    );

    let omitted_metadata = provider_metadata(&omitted_id);
    assert!(reasoning_efforts(&omitted_metadata, "hy4-flash-free").is_empty());
    assert!(omitted_metadata["hy4-flash-free"]["default_reasoning_level"].is_null());

    let zen_metadata = provider_metadata(&zen_id);
    assert_eq!(
        reasoning_efforts(&zen_metadata, "hy4-flash-free"),
        ["low", "medium", "high", "xhigh"]
    );
    assert_eq!(
        zen_metadata["hy4-flash-free"]["default_reasoning_level"],
        "medium"
    );

    let model = format!("{go_id}/hy4-flash-free");
    let binding = AgentBinding {
        model: model.clone(),
        ..AgentBinding::default()
    };
    let catalog = codex_plus_core::gateway::apply::codex_gateway_model_catalog(&gateway, &binding);
    let metadata: Value = serde_json::from_str(&catalog.model_metadata).unwrap();
    assert_eq!(reasoning_efforts(&metadata, &model), ["none", "high"]);
    assert_eq!(metadata[&model]["default_reasoning_level"], "high");
    assert!(
        metadata[&model]["display_name"]
            .as_str()
            .unwrap()
            .starts_with("Hy4-Flash-Free")
    );

    // 没有保存任何 HY4 元数据时也不能退化成 GPT-5.5。
    let model = format!("{no_metadata_id}/hy4-flash-free");
    let binding = AgentBinding {
        model: model.clone(),
        ..AgentBinding::default()
    };
    let catalog = codex_plus_core::gateway::apply::codex_gateway_model_catalog(&gateway, &binding);
    let metadata: Value = serde_json::from_str(&catalog.model_metadata).unwrap();
    assert_eq!(reasoning_efforts(&metadata, &model), ["none", "high"]);
    assert_eq!(metadata[&model]["default_reasoning_level"], "high");
    assert!(
        metadata[&model]["display_name"]
            .as_str()
            .unwrap()
            .starts_with("Hy4-Flash-Free")
    );

    // 实际写入 Codex 的原生目录也要有 HY4 身份与档位，不能只修 UI 元数据。
    enable_binding(ctx, &ToolId::Codex, binding.clone()).unwrap();
    let native_catalog = codex_catalog(ctx);
    let native_entry = |id: &str| {
        let slug = format!("{id}/hy4-flash-free");
        native_catalog["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["slug"] == slug)
            .cloned()
            .unwrap_or_else(|| panic!("目录里没有 {slug}：{native_catalog}"))
    };
    let entry = native_entry(&no_metadata_id);
    assert_eq!(entry_reasoning_efforts(&entry), ["none", "high"]);
    assert_eq!(entry["default_reasoning_level"], "high");
    assert!(entry["display_name"].as_str().unwrap().contains("Hy4-Flash-Free"));
    assert!(!entry["description"].as_str().unwrap().contains("GPT-5.5"));
    assert!(
        !entry["base_instructions"]
            .as_str()
            .unwrap()
            .contains("based on GPT-5")
    );
    assert!(
        !entry["model_messages"]["instructions_template"]
            .as_str()
            .unwrap()
            .contains("based on GPT-5")
    );

    // 有效的用户子集与其它供应商的旧能力都不能被目录补丁扩大或改写。
    assert_eq!(
        entry_reasoning_efforts(&native_entry(&subset_id)),
        ["high"]
    );
    let omitted_entry = native_entry(&omitted_id);
    assert!(entry_reasoning_efforts(&omitted_entry).is_empty());
    assert!(omitted_entry["default_reasoning_level"].is_null());
    assert_eq!(
        entry_reasoning_efforts(&native_entry(&zen_id)),
        ["low", "medium", "high", "xhigh"]
    );
}

/// #228：网关供应商的「移除托管生图工具」随新建写入，编辑时不传沿用原值，传了才改。
#[test]
fn gateway_provider_keeps_strip_image_generation_tool_across_edits() {
    let temp = tempfile::tempdir().unwrap();
    let store = GatewayStore::at(temp.path().join("gateway.json"));
    let input = ProviderInput {
        protocol: RelayProtocol::Responses,
        strip_image_generation_tool: Some(true),
        ..deepseek_input()
    };
    let (_, id) = create_provider(&store, &input, "", None).unwrap();
    let relay = |store: &GatewayStore| {
        store
            .load()
            .unwrap()
            .providers
            .into_iter()
            .find(|provider| provider.relay.id == id)
            .unwrap()
            .relay
    };
    assert!(relay(&store).strip_image_generation_tool);
    assert!(relay(&store).strips_image_generation_tool());

    let keep = ProviderInput { strip_image_generation_tool: None,
            subscription_policy: None, ..input.clone() };
    update_provider(&store, &id, &keep).unwrap();
    assert!(relay(&store).strip_image_generation_tool);

    let off = ProviderInput { strip_image_generation_tool: Some(false), ..input };
    update_provider(&store, &id, &off).unwrap();
    assert!(!relay(&store).strip_image_generation_tool);
}

/// 「不发送 output.encrypted_content」随新建写入；编辑时能保留、关闭并再次打开。
#[test]
fn gateway_provider_roundtrips_strip_output_encrypted_content_across_edits() {
    let temp = tempfile::tempdir().unwrap();
    let store = GatewayStore::at(temp.path().join("gateway.json"));
    let input = ProviderInput {
        protocol: RelayProtocol::Responses,
        strip_responses_output_encrypted_content: Some(true),
        ..deepseek_input()
    };
    let (_, id) = create_provider(&store, &input, "", None).unwrap();
    let relay = |store: &GatewayStore| {
        store
            .load()
            .unwrap()
            .providers
            .into_iter()
            .find(|provider| provider.relay.id == id)
            .unwrap()
            .relay
    };
    assert!(relay(&store).strips_responses_output_encrypted_content());

    let keep = ProviderInput {
        strip_responses_output_encrypted_content: None,
        ..input.clone()
    };
    update_provider(&store, &id, &keep).unwrap();
    assert!(relay(&store).strips_responses_output_encrypted_content());

    let off = ProviderInput {
        strip_responses_output_encrypted_content: Some(false),
        ..input.clone()
    };
    update_provider(&store, &id, &off).unwrap();
    assert!(!relay(&store).strip_responses_output_encrypted_content);

    let on = ProviderInput {
        strip_responses_output_encrypted_content: Some(true),
        ..input
    };
    update_provider(&store, &id, &on).unwrap();
    assert!(relay(&store).strips_responses_output_encrypted_content());
}

#[test]
fn codex_gateway_image_capability_keeps_gateway_transport_for_each_identity() {
    let fixture = fixture(57379);
    let ctx = &fixture.ctx;
    let agent_binding = AgentBinding {
        token: "cpx-gw-codex-image-test".into(),
        ..binding()
    };
    let mut cases = vec![("auto without images", ctx.gateway.load().unwrap(), false)];
    let (gateway, image_id) = create_provider(
        &ctx.gateway,
        &ProviderInput {
            name: "Images".into(),
            base_url: "https://images.test/v1".into(),
            protocol: RelayProtocol::Responses,
            model: "gpt-image-2".into(),
            model_list: "gpt-image-2".into(),
            ..deepseek_input()
        },
        "",
        None,
    )
    .unwrap();
    let picked = format!("{image_id}/gpt-image-2");
    cases.push(("auto with images", gateway.clone(), true));
    for (name, choice, enabled, available) in [
        ("selected", picked.as_str(), true, true),
        ("off", "off", true, false),
        ("missing", "gone/gpt-image-2", true, false),
        ("disabled", picked.as_str(), false, false),
    ] {
        let mut configured = gateway.clone();
        configured
            .image_models
            .insert("codex".into(), choice.into());
        configured
            .providers
            .iter_mut()
            .find(|provider| provider.relay.id == image_id)
            .unwrap()
            .enabled = enabled;
        cases.push((name, configured, available));
    }

    for (name, gateway, available) in cases {
        for signed_in in [false, true] {
            for wsl_host in [None, Some(std::net::Ipv4Addr::new(172, 29, 16, 1))] {
                let profile = codex_gateway_profile_on(
                    &gateway,
                    &agent_binding,
                    ctx.port,
                    wsl_host,
                    signed_in,
                )
                .unwrap();
                let config: toml::Value = toml::from_str(&profile.config_contents).unwrap();
                let provider = &config["model_providers"]["custom"];
                let official = signed_in && wsl_host.is_none();
                let host = wsl_host.map_or("127.0.0.1".into(), |address| address.to_string());
                let endpoint = format!("http://{host}:{}/gw/codex/v1", ctx.port);
                let actor = provider
                    .get("http_headers")
                    .and_then(|headers| headers.get("x-openai-actor-authorization"))
                    .and_then(toml::Value::as_str);
                let expected_actor =
                    (available && !official).then_some("codex-plus-gateway-image-generation");
                assert_eq!(
                    actor, expected_actor,
                    "{name}, signed_in={signed_in}, wsl={wsl_host:?}"
                );
                assert_eq!(profile.base_url, endpoint);
                assert_eq!(provider["base_url"].as_str(), Some(endpoint.as_str()));
                assert!(!profile.pure_api_image_generation);
                assert_eq!(
                    config["model_provider"].as_str(),
                    Some(if official { "openai" } else { "custom" })
                );
                if !official {
                    assert_eq!(provider["requires_openai_auth"].as_bool(), Some(false));
                }
            }
        }
    }
}

#[test]
fn codex_startup_upgrades_image_registration_without_a_port_change_or_resave() {
    let fixture = fixture(57377);
    let ctx = &fixture.ctx;
    std::fs::create_dir_all(&ctx.codex_home).unwrap();
    let mut seeded = BackendSettings::default();
    seeded.relay_profiles_enabled = true;
    ctx.settings.save(&seeded).unwrap();
    enable_binding(ctx, &ToolId::Codex, binding()).unwrap();
    let initial_generation =
        codex_plus_core::gateway::connection_generation::read(&ctx.codex_home).unwrap();
    let original = ctx.gateway.load().unwrap().binding(&ToolId::Codex).unwrap().clone();
    let (_, image_id) = create_provider(
        &ctx.gateway,
        &ProviderInput {
            name: "Images".into(),
            base_url: "https://images.test/v1".into(),
            protocol: RelayProtocol::Responses,
            model: "gpt-image-2".into(),
            model_list: "gpt-image-2".into(),
            ..deepseek_input()
        },
        "",
        None,
    )
    .unwrap();
    ctx.gateway
        .update(|gateway| {
            gateway.restore_on_exit = false;
            gateway.image_models.insert("codex".into(), format!("{image_id}/gpt-image-2"));
            Ok(())
        })
        .unwrap();
    assert!(!codex_config(ctx).contains("x-openai-actor-authorization"));
    assert_eq!(reapply_if_port_changed(ctx).unwrap(), 0);

    assert!(codex_plus_core::gateway::apply::sync_codex_identity(ctx).unwrap());
    assert_eq!(
        codex_plus_core::gateway::connection_generation::read(&ctx.codex_home).unwrap(),
        initial_generation
    );
    assert!(codex_config(ctx).contains("codex-plus-gateway-image-generation"));
    assert!(codex_config(ctx).contains("http://127.0.0.1:57377/gw/codex/v1"));
    let refreshed = ctx.gateway.load().unwrap().binding(&ToolId::Codex).unwrap().clone();
    assert_eq!(refreshed.token, original.token);
    assert_eq!(refreshed.restore, original.restore);
    assert!(!codex_plus_core::gateway::apply::sync_codex_identity(ctx).unwrap());

    ctx.gateway
        .update(|gateway| {
            gateway.image_models.insert("codex".into(), "off".into());
            Ok(())
        })
        .unwrap();
    assert!(codex_plus_core::gateway::apply::sync_codex_identity(ctx).unwrap());
    assert!(!codex_config(ctx).contains("x-openai-actor-authorization"));
    assert!(!codex_plus_core::gateway::apply::sync_codex_identity(ctx).unwrap());
}

#[test]
fn codex_gateway_image_selection_refreshes_the_final_live_provider() {
    let fixture = fixture(57378);
    let ctx = &fixture.ctx;
    std::fs::create_dir_all(&ctx.codex_home).unwrap();
    let mut seeded = BackendSettings::default();
    seeded.relay_profiles_enabled = true;
    ctx.settings.save(&seeded).unwrap();
    enable_binding(ctx, &ToolId::Codex, binding()).unwrap();
    assert!(!codex_config(ctx).contains("x-openai-actor-authorization"));

    let (_, image_id) = create_provider(
        &ctx.gateway,
        &ProviderInput {
            name: "Images".into(),
            base_url: "https://images.test/v1".into(),
            protocol: RelayProtocol::Responses,
            model: "gpt-image-2".into(),
            model_list: "gpt-image-2".into(),
            ..deepseek_input()
        },
        "",
        None,
    )
    .unwrap();
    let picked = format!("{image_id}/gpt-image-2");
    for (choice, enabled, available) in [
        ("", true, true),
        (picked.as_str(), true, true),
        ("off", true, false),
        ("gone/gpt-image-2", true, false),
        (picked.as_str(), false, false),
        (picked.as_str(), true, true),
        ("off", true, false),
    ] {
        ctx.gateway
            .update(|gateway| {
                if choice.is_empty() {
                    gateway.image_models.remove("codex");
                } else {
                    gateway.image_models.insert("codex".into(), choice.into());
                }
                gateway
                    .providers
                    .iter_mut()
                    .find(|provider| provider.relay.id == image_id)
                    .unwrap()
                    .enabled = enabled;
                Ok(())
            })
            .unwrap();
        assert_eq!(refresh_enabled(ctx).unwrap(), 1);
        let config: toml::Value = toml::from_str(&codex_config(ctx)).unwrap();
        let provider = &config["model_providers"]["custom"];
        let actor = provider
            .get("http_headers")
            .and_then(|headers| headers.get("x-openai-actor-authorization"))
            .and_then(toml::Value::as_str);
        assert_eq!(
            actor,
            available.then_some("codex-plus-gateway-image-generation"),
            "choice={choice:?}, enabled={enabled}"
        );
        assert_eq!(
            provider["base_url"].as_str(),
            Some("http://127.0.0.1:57378/gw/codex/v1")
        );
        assert_eq!(provider["requires_openai_auth"].as_bool(), Some(false));
        let settings = ctx.settings.load().unwrap();
        assert!(!settings.active_relay_profile().pure_api_image_generation);
    }
}

/// #2746：Codex 没登录 ChatGPT 时，托管网关供应商要和直连模式手加的纯 API 供应商一样
/// 显式声明 `requires_openai_auth = false`：原生 Fast 只认这个明确声明的本机 API 配置，
/// 缺这一行时 Fast 按钮整个不显示；支持 Fast 的模型在目录里照样带 priority 档。
#[test]
fn unsigned_codex_gateway_declares_local_api_identity_for_native_fast() {
    let fixture = fixture(57391);
    let ctx = &fixture.ctx;
    std::fs::create_dir_all(&ctx.codex_home).unwrap();
    create_provider(
        &ctx.gateway,
        &ProviderInput {
            name: "Relay".into(),
            base_url: "https://relay.test/v1".into(),
            protocol: RelayProtocol::Responses,
            keys: vec!["sk-relay".into()],
            model: "gpt-6-astra".into(),
            model_list: "gpt-6-astra".into(),
            price: None,
            model_prices: None,
            proxy: None,
            strip_image_generation_tool: None,
            subscription_policy: None,
            strip_responses_image_detail: None,
            strip_responses_output_encrypted_content: None,
            image_compress: None,
            zstd_request_compression: None,
            compaction_model: None,
            disable_tool_search: None,
            local_compaction_prompt_at_end: None,
            multi_agent: None,
            max_output_tokens: None,
            custom_headers: None,
        },
        "",
        None,
    )
    .unwrap();
    let mut seeded = BackendSettings::default();
    seeded.relay_profiles_enabled = true;
    ctx.settings.save(&seeded).unwrap();
    enable_binding(ctx, &ToolId::Codex, binding()).unwrap();
    let config = || std::fs::read_to_string(ctx.codex_home.join("config.toml")).unwrap();
    let parsed: toml::Value = toml::from_str(&config()).unwrap();
    assert_eq!(
        parsed["model_provider"].as_str(),
        Some("custom"),
        "{}",
        config()
    );
    let provider = &parsed["model_providers"]["custom"];
    assert_eq!(provider["wire_api"].as_str(), Some("responses"));
    assert_eq!(
        provider["requires_openai_auth"].as_bool(),
        Some(false),
        "没登录时要显式声明本机 API 身份：{}",
        config()
    );
    assert!(
        provider["base_url"]
            .as_str()
            .is_some_and(|url| url.contains("/gw/codex/v1")),
        "{}",
        config()
    );
    assert_eq!(
        codex_plus_core::gateway::drift::check(ctx, &ToolId::Codex),
        None,
        "刚接入不算被改"
    );
    let catalog = codex_catalog(ctx);
    let astra = catalog["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|model| model["slug"] == "gpt-6-astra")
        .cloned()
        .unwrap_or_else(|| panic!("目录里没有 gpt-6-astra：{catalog}"));
    assert!(
        astra["service_tiers"]
            .as_array()
            .is_some_and(|tiers| tiers.iter().any(|tier| tier["id"] == "priority")),
        "支持 Fast 的模型要带 priority 档：{astra}"
    );

    // 之后登录了 ChatGPT：改成 openai 会话身份，不再带这条本机 API 声明。
    std::fs::write(
        ctx.codex_home.join("auth.json"),
        r#"{"auth_mode":"chatgpt","tokens":{"id_token":"x","access_token":"at","refresh_token":"rt","account_id":"acc"}}"#,
    )
    .unwrap();
    assert!(codex_plus_core::gateway::apply::sync_codex_identity(ctx).unwrap());
    let parsed: toml::Value = toml::from_str(&config()).unwrap();
    assert_eq!(
        parsed["model_provider"].as_str(),
        Some("openai"),
        "{}",
        config()
    );
}

/// 直连模式：供应商模板里有用户自己的根级设置（`model_instructions_file`）和直连上游的模型参数，
/// 通用配置里有 `developer_instructions`（#2771）。
fn seed_direct_with_user_root_settings(ctx: &ApplyContext) {
    std::fs::create_dir_all(&ctx.codex_home).unwrap();
    let mut direct = codex_plus_core::provider_import::pool_relay_profile(
        "直连",
        "https://api.direct.test/v1",
        "sk-direct",
        RelayProtocol::Responses,
        "gpt-direct",
        "gpt-direct",
        &[],
    )
    .unwrap();
    direct.id = "direct".into();
    direct.relay_mode = RelayMode::PureApi;
    direct.config_contents = format!(
        "model_instructions_file = \"~/.codex/instruction.md\"\nreview_model = \"gpt-direct-review\"\nmodel_reasoning_effort = \"xhigh\"\n{}",
        direct.config_contents
    );
    codex_plus_core::relay_config::normalize_relay_profile_for_storage(&mut direct).unwrap();
    let mut seeded = BackendSettings::default();
    seeded.relay_profiles_enabled = true;
    seeded.relay_profiles = vec![direct];
    seeded.active_relay_id = "direct".into();
    seeded.relay_common_config_contents = "developer_instructions = \"按团队规范回答\"\n".into();
    codex_plus_core::relay_switch::switch_relay_profile_in_home(
        &ctx.settings,
        &ctx.codex_home,
        seeded,
        "",
    )
    .unwrap();
}

fn codex_config(ctx: &ApplyContext) -> String {
    std::fs::read_to_string(ctx.codex_home.join("config.toml")).unwrap()
}

/// 网关托管的键是网关的值，直连上游的路由 / 模型参数没有带进来。
fn assert_gateway_owns_routing(config: &str, port: u16) {
    let parsed: toml::Value = toml::from_str(config).unwrap();
    assert_eq!(parsed["model"].as_str(), Some("deepseek-v4-pro"), "{config}");
    assert_eq!(parsed["model_provider"].as_str(), Some("custom"), "{config}");
    assert_eq!(
        parsed["model_providers"]["custom"]["base_url"].as_str(),
        Some(format!("http://127.0.0.1:{port}/gw/codex/v1").as_str()),
        "{config}"
    );
    assert!(parsed.get("model_catalog_json").is_some(), "{config}");
    assert!(parsed.get("review_model").is_none(), "{config}");
    assert!(parsed.get("model_reasoning_effort").is_none(), "{config}");
    assert!(!config.contains("api.direct.test"), "{config}");
    assert!(!config.contains("sk-direct"), "{config}");
}

/// #2771：网关模式下用户自己的根级设置（来自直连供应商写下的实时配置、通用配置、接入期间对实时配置的改动）
/// 都保留，网关托管的键仍由网关决定；断开后这些键还在、且只出现一次。
#[test]
fn codex_gateway_keeps_user_root_settings_and_disconnect_keeps_them_once() {
    let fixture = fixture(57381);
    let ctx = &fixture.ctx;
    seed_direct_with_user_root_settings(ctx);
    assert!(codex_config(ctx).contains("model_instructions_file"));

    enable_binding(ctx, &ToolId::Codex, binding()).unwrap();
    let config = codex_config(ctx);
    assert_gateway_owns_routing(&config, 57381);
    let parsed: toml::Value = toml::from_str(&config).unwrap();
    assert_eq!(
        parsed["model_instructions_file"].as_str(),
        Some("~/.codex/instruction.md"),
        "直连供应商写下的指令文件跟进网关：{config}"
    );
    assert_eq!(
        parsed["developer_instructions"].as_str(),
        Some("按团队规范回答"),
        "通用配置在网关模式下照样合并：{config}"
    );
    // 通用配置的键写盘时合并，不搬进托管供应商自己的配置（否则从通用配置删掉后删不干净）。
    let settings = ctx.settings.load().unwrap();
    let managed = settings
        .relay_profiles
        .iter()
        .find(|profile| profile.id == "codex-plus-gateway")
        .unwrap();
    assert!(managed.config_contents.contains("model_instructions_file"));
    assert!(!managed.config_contents.contains("developer_instructions"));

    // 接入期间用户改了实时配置：换了指令文件、加了 web_search。重写（池变化 / 重启）后都还在。
    let path = ctx.codex_home.join("config.toml");
    std::fs::write(
        &path,
        format!(
            "web_search = \"live\"\n{}",
            config.replace("~/.codex/instruction.md", "~/.codex/team.md")
        ),
    )
    .unwrap();
    refresh_enabled(ctx).unwrap();
    let config = codex_config(ctx);
    assert_gateway_owns_routing(&config, 57381);
    let parsed: toml::Value = toml::from_str(&config).unwrap();
    assert_eq!(
        parsed["model_instructions_file"].as_str(),
        Some("~/.codex/team.md"),
        "{config}"
    );
    assert_eq!(parsed["web_search"].as_str(), Some("live"), "{config}");

    let settings = ctx.settings.load().unwrap();
    disable_binding(ctx, &settings, &ToolId::Codex).unwrap();
    assert_eq!(ctx.settings.load().unwrap().active_relay_id, "direct");
    let config = codex_config(ctx);
    assert!(config.contains("api.direct.test"), "{config}");
    assert!(!config.contains("/gw/codex"), "{config}");
    let parsed: toml::Value = toml::from_str(&config).unwrap();
    assert_eq!(parsed["model"].as_str(), Some("gpt-direct"), "{config}");
    assert_eq!(
        parsed["model_instructions_file"].as_str(),
        Some("~/.codex/team.md"),
        "接入期间的改动断开后保留：{config}"
    );
    assert_eq!(parsed["web_search"].as_str(), Some("live"), "{config}");
    assert_eq!(parsed["review_model"].as_str(), Some("gpt-direct-review"));
    for key in [
        "model_instructions_file",
        "developer_instructions",
        "web_search",
    ] {
        assert_eq!(
            config.matches(&format!("{key} =")).count(),
            1,
            "{key} 只出现一次：{config}"
        );
    }
}

/// #2771：退出时还原直连、下次启动再接入（默认流程）一圈下来，接入期间写进实时配置的根级设置不丢。
#[test]
fn codex_user_root_settings_survive_exit_restore_and_startup_reapply() {
    let fixture = fixture(57382);
    let ctx = &fixture.ctx;
    seed_direct_with_user_root_settings(ctx);
    enable_binding(ctx, &ToolId::Codex, binding()).unwrap();
    let path = ctx.codex_home.join("config.toml");
    let config = codex_config(ctx);
    std::fs::write(
        &path,
        format!("developer_instructions_extra = 1\nnotify = [\"notify-send\"]\n{config}"),
    )
    .unwrap();
    let mut gateway = ctx.gateway.load().unwrap();
    gateway.restore_on_exit = true;
    ctx.gateway.save(&gateway).unwrap();

    codex_plus_core::gateway::apply::restore_all_for_exit(ctx, &BackendSettings::default(), false)
        .unwrap();
    assert_eq!(ctx.settings.load().unwrap().active_relay_id, "direct");
    let config = codex_config(ctx);
    assert!(config.contains("api.direct.test"), "{config}");
    assert!(config.contains("developer_instructions_extra"), "{config}");

    assert_eq!(
        codex_plus_core::gateway::apply::reapply_enabled(ctx).unwrap(),
        1
    );
    let config = codex_config(ctx);
    assert_gateway_owns_routing(&config, 57382);
    let parsed: toml::Value = toml::from_str(&config).unwrap();
    assert_eq!(
        parsed["model_instructions_file"].as_str(),
        Some("~/.codex/instruction.md"),
        "{config}"
    );
    assert_eq!(parsed["developer_instructions_extra"].as_integer(), Some(1));
    assert_eq!(
        parsed["notify"].as_array().map(Vec::len),
        Some(1),
        "{config}"
    );
    assert_eq!(config.matches("model_instructions_file =").count(), 1);
}

/// #2771：断开时接入前的供应商已被删掉、回退到别的供应商：原供应商带进网关的根级设置
/// 只补新供应商缺的键，不覆盖新供应商自己的设置。网关下的 Fast（`service_tier`）也不从直连配置带入。
#[test]
fn codex_disconnect_to_a_fallback_provider_only_fills_missing_user_root_settings() {
    let fixture = fixture(57383);
    let ctx = &fixture.ctx;
    seed_direct_with_user_root_settings(ctx);
    let mut other = codex_plus_core::provider_import::pool_relay_profile(
        "备用",
        "https://api.other.test/v1",
        "sk-other",
        RelayProtocol::Responses,
        "gpt-other",
        "gpt-other",
        &[],
    )
    .unwrap();
    other.id = "other".into();
    other.relay_mode = RelayMode::PureApi;
    other.config_contents = format!(
        "model_instructions_file = \"~/.codex/other.md\"\n{}",
        other.config_contents
    );
    codex_plus_core::relay_config::normalize_relay_profile_for_storage(&mut other).unwrap();
    // 放在列表最前：断开时找不到原供应商就回退到它。
    let mut settings = ctx.settings.load().unwrap();
    settings.relay_profiles.insert(0, other);
    ctx.settings.save(&settings).unwrap();
    let path = ctx.codex_home.join("config.toml");
    std::fs::write(
        &path,
        format!("service_tier = \"fast\"\n{}", codex_config(ctx)),
    )
    .unwrap();

    enable_binding(ctx, &ToolId::Codex, binding()).unwrap();
    let config = codex_config(ctx);
    let parsed: toml::Value = toml::from_str(&config).unwrap();
    assert!(parsed.get("service_tier").is_none(), "{config}");
    // 接入期间加了 web_search。
    std::fs::write(&path, format!("web_search = \"live\"\n{config}")).unwrap();
    refresh_enabled(ctx).unwrap();

    // 接入前的供应商被删掉，断开时回退到列表里的另一个。
    let mut settings = ctx.settings.load().unwrap();
    settings.relay_profiles.retain(|profile| profile.id != "direct");
    ctx.settings.save(&settings).unwrap();
    let settings = ctx.settings.load().unwrap();
    disable_binding(ctx, &settings, &ToolId::Codex).unwrap();
    assert_eq!(ctx.settings.load().unwrap().active_relay_id, "other");
    let config = codex_config(ctx);
    assert!(config.contains("api.other.test"), "{config}");
    let parsed: toml::Value = toml::from_str(&config).unwrap();
    assert_eq!(
        parsed["model_instructions_file"].as_str(),
        Some("~/.codex/other.md"),
        "新供应商自己的设置不被原供应商的覆盖：{config}"
    );
    assert_eq!(
        parsed["web_search"].as_str(),
        Some("live"),
        "新供应商缺的键照样补回：{config}"
    );
    assert_eq!(config.matches("model_instructions_file =").count(), 1);
}

/// #3115：网关模式（activeRelayId = codex-plus-gateway）重写 Codex 配置时，用户直接在
/// live config.toml 里给 MCP 加的 `tool_timeout_sec`、`env` 不能被顶掉。网关重写走
/// `relay_switch`，读「切换时保留」开关；托管供应商的模板里没有 MCP，开关关着时也保留。
#[test]
fn gateway_rewrite_keeps_live_mcp_edits_with_or_without_preserve_setting() {
    for (preserve, port) in [(true, 57411), (false, 57412)] {
        let fixture = fixture(port);
        let ctx = &fixture.ctx;
        std::fs::create_dir_all(&ctx.codex_home).unwrap();
        let mut direct = codex_plus_core::provider_import::pool_relay_profile(
            "直连",
            "https://api.direct.test/v1",
            "sk-direct",
            RelayProtocol::Responses,
            "gpt-direct",
            "gpt-direct",
            &[],
        )
        .unwrap();
        direct.id = "direct".into();
        direct.relay_mode = RelayMode::PureApi;
        codex_plus_core::relay_config::normalize_relay_profile_for_storage(&mut direct).unwrap();
        let mut seeded = BackendSettings::default();
        seeded.relay_profiles_enabled = true;
        seeded.relay_profiles = vec![direct];
        seeded.active_relay_id = "direct".into();
        seeded.relay_preserve_nonprovider_settings = preserve;
        seeded.relay_context_config_contents = "[mcp_servers.my_tool]\ncommand = \"my-tool\"\n".into();
        codex_plus_core::relay_switch::switch_relay_profile_in_home(
            &ctx.settings,
            &ctx.codex_home,
            seeded,
            "",
        )
        .unwrap();
        enable_binding(ctx, &ToolId::Codex, binding()).unwrap();
        assert_eq!(ctx.settings.load().unwrap().active_relay_id, "codex-plus-gateway");

        // 用户在 live 里给这条 MCP 加超时和环境变量。
        let config_path = ctx.codex_home.join("config.toml");
        let mut doc = std::fs::read_to_string(&config_path)
            .unwrap()
            .parse::<toml_edit::DocumentMut>()
            .unwrap();
        doc["mcp_servers"]["my_tool"]["tool_timeout_sec"] = toml_edit::value(120);
        doc["mcp_servers"]["my_tool"]["env"] = toml_edit::table();
        doc["mcp_servers"]["my_tool"]["env"]["MY_TOKEN"] = toml_edit::value("live-token");
        std::fs::write(&config_path, doc.to_string()).unwrap();

        // 网关重写 Codex 配置（池变化、身份同步、重启时都走这里）。
        refresh_enabled(ctx).unwrap();
        let config = std::fs::read_to_string(&config_path).unwrap();
        assert!(config.contains("/gw/codex/v1"), "{config}");
        assert!(
            config.contains("tool_timeout_sec = 120") && config.contains("live-token"),
            "preserve={preserve}：{config}"
        );
        assert!(config.contains("command = \"my-tool\""), "{config}");
    }
}

/// Claude「供应商」页的开关：一次改 Claude Desktop 和 Claude Code 两份排除名单，不接入、不断开；
/// 没接入过的 Agent 也记下名单，供应商不存在时报错、什么都不改。
#[test]
fn set_pool_member_updates_both_claude_bindings_without_connecting() {
    // 整个 fixture 留在作用域里：解构时丢掉 `_temp` 会当场删掉临时目录。
    let fixture = fixture(29597);
    let ctx = &fixture.ctx;
    let agents = [ToolId::parse("claude-desktop"), ToolId::Claude];
    set_pool_member(&ctx.gateway, &agents, "deepseek", false).unwrap();
    let gateway = ctx.gateway.load().unwrap();
    for agent in &agents {
        let binding = gateway.binding(agent).unwrap();
        assert_eq!(binding.pool_exclude, vec!["deepseek".to_string()], "{}", agent.as_str());
        assert!(!binding.enabled, "只改名单，不接入 {}", agent.as_str());
    }
    // Claude Code 的 settings.json 没被写成经本地服务。
    assert!(!ctx.claude.claude_home.join("settings.json").exists());

    // 再关一次不重复记；重新打开从两份名单里都去掉。
    set_pool_member(&ctx.gateway, &agents, "deepseek", false).unwrap();
    assert_eq!(ctx.gateway.load().unwrap().binding(&ToolId::Claude).unwrap().pool_exclude.len(), 1);
    set_pool_member(&ctx.gateway, &agents, "deepseek", true).unwrap();
    let gateway = ctx.gateway.load().unwrap();
    for agent in &agents {
        assert!(gateway.binding(agent).unwrap().pool_exclude.is_empty(), "{}", agent.as_str());
    }

    assert!(set_pool_member(&ctx.gateway, &agents, "missing", false).is_err());
    assert!(ctx.gateway.load().unwrap().binding(&ToolId::Claude).unwrap().pool_exclude.is_empty());
}

/// #3486：聚合网关必须保留供应商级与模型级 Multi-Agent 协议选择，多供应商组收敛为 v1，
/// 且生成的目录含 v1 条目时自动压下 `[features] multi_agent_v2`，避免第三方上游报 409 owner 冲突。
#[test]
fn codex_gateway_preserves_multi_agent_v1_narrows_groups_and_gates_feature_flag() {
    let fixture = fixture(57410);
    let ctx = &fixture.ctx;

    // 预置用户已手动开启 `[features] multi_agent_v2 = true` 的 live config.toml。
    std::fs::create_dir_all(&ctx.codex_home).unwrap();
    std::fs::write(
        ctx.codex_home.join("config.toml"),
        "model = \"old\"\n[features]\nmulti_agent_v2 = true\n",
    )
    .unwrap();

    // 供应商 A（第三方 Responses）：供应商级设为 v1，同时单独把某模型覆盖为 disabled。
    let (_, relay_a_id) = create_provider(
        &ctx.gateway,
        &ProviderInput {
            name: "RelayA".into(),
            base_url: "https://relay-a.test/v1".into(),
            protocol: RelayProtocol::Responses,
            keys: vec!["sk-a".into()],
            model: "gpt-6.1-sol".into(),
            model_list: "gpt-6.1-sol\ngpt-6.2-sol".into(),
            multi_agent: Some("v1".into()),
            ..Default::default()
        },
        "",
        None,
    )
    .unwrap();

    // 验证 update_provider 不传 multi_agent 时保留原有 v1 设置。
    update_provider(
        &ctx.gateway,
        &relay_a_id,
        &ProviderInput {
            name: "RelayA".into(),
            base_url: "https://relay-a.test/v1".into(),
            protocol: RelayProtocol::Responses,
            keys: Vec::new(),
            model: "gpt-6.1-sol".into(),
            model_list: "gpt-6.1-sol\ngpt-6.2-sol".into(),
            multi_agent: None,
            ..Default::default()
        },
    )
    .unwrap();
    let loaded = ctx.gateway.load().unwrap();
    assert_eq!(loaded.provider(&relay_a_id).unwrap().relay.multi_agent, "v1");

    // 供应商 B：显式 v2，与 A 共享 gpt-6.1-sol 形成自动组，并有独占模型 gpt-b-only。
    let (_, relay_b_id) = create_provider(
        &ctx.gateway,
        &ProviderInput {
            name: "RelayB".into(),
            base_url: "https://relay-b.test/v1".into(),
            protocol: RelayProtocol::Responses,
            keys: vec!["sk-b".into()],
            model: "gpt-6.1-sol".into(),
            model_list: "gpt-6.1-sol\ngpt-b-only".into(),
            multi_agent: Some("v2".into()),
            ..Default::default()
        },
        "",
        None,
    )
    .unwrap();

    // 供应商 C：同样 v2，与 B 组成跨供应商模型组（即使两者都是 v2，跨上游仍应收敛到 v1）。
    let (_, relay_c_id) = create_provider(
        &ctx.gateway,
        &ProviderInput {
            name: "RelayC".into(),
            base_url: "https://relay-c.test/v1".into(),
            protocol: RelayProtocol::Responses,
            keys: vec!["sk-c".into()],
            model: "gpt-c-only".into(),
            model_list: "gpt-c-only".into(),
            multi_agent: Some("v2".into()),
            ..Default::default()
        },
        "",
        None,
    )
    .unwrap();

    ctx.gateway
        .update(|gateway| {
            gateway.auto_models = true;
            // 给 RelayA 的 gpt-6.2-sol 单独设模型级 disabled，验证模型级 > 供应商级。
            if let Some(provider) = gateway
                .providers
                .iter_mut()
                .find(|provider| provider.relay.id == relay_a_id)
            {
                provider.relay.model_metadata =
                    r#"{"gpt-6.2-sol":{"multi_agent_version":"disabled"}}"#.to_string();
            }
            gateway.groups.push(codex_plus_core::gateway::store::GatewayGroup {
                id: "mix-v2".into(),
                name: "Mix V2".into(),
                mode: codex_plus_core::gateway::store::GroupMode::InOrder,
                members: vec![
                    codex_plus_core::gateway::store::GroupMember {
                        model: format!("{relay_b_id}/gpt-b-only"),
                        weight: 1,
                    },
                    codex_plus_core::gateway::store::GroupMember {
                        model: format!("{relay_c_id}/gpt-c-only"),
                        weight: 1,
                    },
                ],
                ..Default::default()
            });
            Ok(())
        })
        .unwrap();

    let mut codex_binding = binding();
    codex_binding.model = format!("{relay_a_id}/gpt-6.1-sol");
    enable_binding(ctx, &ToolId::Codex, codex_binding).unwrap();

    // 1. config.toml 的 [features] multi_agent_v2 应被压下为 false。
    let config_text = codex_config(ctx);
    let parsed_config: toml::Value = toml::from_str(&config_text).unwrap();
    assert_eq!(
        parsed_config["features"]["multi_agent_v2"].as_bool(),
        Some(false),
        "含 v1 条目的聚合目录必须压下 features.multi_agent_v2：{config_text}"
    );

    // 2. 生成的 codex-plus-gateway.json 逐条校验 multi_agent_version。
    let catalog_path = parsed_config["model_catalog_json"].as_str().unwrap();
    let catalog_full = if std::path::Path::new(catalog_path).is_absolute() {
        std::path::PathBuf::from(catalog_path)
    } else {
        ctx.codex_home.join(catalog_path)
    };
    let catalog: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&catalog_full).unwrap()).unwrap();
    let find_version = |slug: &str| {
        catalog["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["slug"].as_str() == Some(slug))
            .and_then(|item| item["multi_agent_version"].as_str())
            .map(str::to_string)
    };
    assert_eq!(find_version(&format!("{relay_a_id}/gpt-6.1-sol")).as_deref(), Some("v1"));
    assert_eq!(find_version("gpt-6.2-sol").as_deref(), Some("disabled"));
    assert_eq!(find_version(&format!("{relay_b_id}/gpt-6.1-sol")).as_deref(), Some("v2"));
    assert_eq!(find_version("gpt-b-only").as_deref(), Some("v2"));
    assert_eq!(find_version("gpt-6.1-sol").as_deref(), Some("v1"), "多供应商自动组应收敛为 v1");
    assert_eq!(find_version("group/mix-v2").as_deref(), Some("v1"), "跨供应商模型组即使全 v2 也应收敛为 v1");
}

#[test]
fn codex_gateway_memory_models_manage_config_catalog_and_strict_routing() {
    let fixture = fixture(57398);
    let ctx = &fixture.ctx;
    std::fs::create_dir_all(&ctx.codex_home).unwrap();
    // 预置用户手写的 [memories] 键，验证托管写入与清理都不会破坏它们。
    std::fs::write(
        ctx.codex_home.join("config.toml"),
        "model = \"gpt-6.1-sol\"\n\n[memories]\nuse_memories = true\nconsolidation_model = \"user-manual-model\"\n",
    )
    .unwrap();

    let (_, primary_id) = create_provider(
        &ctx.gateway,
        &ProviderInput {
            name: "PrimaryGPT".into(),
            base_url: "https://primary.test/v1".into(),
            protocol: RelayProtocol::Responses,
            model: "gpt-6.1-sol".into(),
            model_list: "gpt-6.1-sol[400k]".into(),
            ..deepseek_input()
        },
        "",
        None,
    )
    .unwrap();
    let (_, workbuddy_id) = create_provider(
        &ctx.gateway,
        &ProviderInput {
            name: "WorkBuddy".into(),
            base_url: "https://workbuddy.test/v1".into(),
            protocol: RelayProtocol::Responses,
            model: "deepseek-v4.1-flash".into(),
            model_list: "deepseek-v4.1-flash[128k]".into(),
            ..deepseek_input()
        },
        "",
        None,
    )
    .unwrap();
    let (_, backup_id) = create_provider(
        &ctx.gateway,
        &ProviderInput {
            name: "BackupFlash".into(),
            base_url: "https://backup.test/v1".into(),
            protocol: RelayProtocol::Responses,
            model: "deepseek-v4.1-flash".into(),
            model_list: "deepseek-v4.1-flash[256k]\ndeepseek-v4-pro[256k]".into(),
            ..deepseek_input()
        },
        "",
        None,
    )
    .unwrap();

    let extract_target = format!("{workbuddy_id}/deepseek-v4.1-flash");
    let consolidation_target = format!("{backup_id}/deepseek-v4-pro");

    // 1. 只配记忆提取模型：仅托管 extract_model，用户手写的 consolidation_model 与 use_memories 原样保留。
    let extract_only: AgentBinding = serde_json::from_value(serde_json::json!({
        "enabled": true,
        "model": format!("{primary_id}/gpt-6.1-sol"),
        "unknownModel": "mapToDefault",
        "memoryExtractModel": extract_target,
        "memoryConsolidationModel": ""
    }))
    .unwrap();
    enable_binding(ctx, &ToolId::Codex, extract_only).unwrap();

    let config_doc: toml::Value = toml::from_str(&codex_config(ctx)).unwrap();
    assert_eq!(
        config_doc["memories"]["extract_model"].as_str(),
        Some(codex_plus_core::aggregate_catalog::CODEX_MEMORY_EXTRACT_MODEL),
        "启用全局聚合记忆提取模型后应在 [memories] 写入托管 extract_model"
    );
    assert_eq!(
        config_doc["memories"]["consolidation_model"].as_str(),
        Some("user-manual-model"),
        "未配置记忆整合模型时应保留用户手写的 consolidation_model"
    );
    assert_eq!(config_doc["memories"]["use_memories"].as_bool(), Some(true));

    // 2. 同时配置提取与整合到不同供应商与模型：两项都写入托管 slug，并发布为隐藏目录条目。
    let both_binding: AgentBinding = serde_json::from_value(serde_json::json!({
        "enabled": true,
        "model": format!("{primary_id}/gpt-6.1-sol"),
        "unknownModel": "mapToDefault",
        "memoryExtractModel": extract_target,
        "memoryConsolidationModel": consolidation_target
    }))
    .unwrap();
    enable_binding(ctx, &ToolId::Codex, both_binding).unwrap();

    let config_doc: toml::Value = toml::from_str(&codex_config(ctx)).unwrap();
    assert_eq!(
        config_doc["memories"]["extract_model"].as_str(),
        Some(codex_plus_core::aggregate_catalog::CODEX_MEMORY_EXTRACT_MODEL)
    );
    assert_eq!(
        config_doc["memories"]["consolidation_model"].as_str(),
        Some(codex_plus_core::aggregate_catalog::CODEX_MEMORY_CONSOLIDATION_MODEL)
    );
    assert_eq!(config_doc["memories"]["use_memories"].as_bool(), Some(true));

    let catalog_path = config_doc["model_catalog_json"].as_str().unwrap();
    let catalog_full = if std::path::Path::new(catalog_path).is_absolute() {
        std::path::PathBuf::from(catalog_path)
    } else {
        ctx.codex_home.join(catalog_path)
    };
    let catalog: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&catalog_full).unwrap()).unwrap();
    let find_entry = |slug: &str| {
        catalog["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["slug"].as_str() == Some(slug))
            .cloned()
    };
    let extract_entry = find_entry(codex_plus_core::aggregate_catalog::CODEX_MEMORY_EXTRACT_MODEL)
        .expect("目录应包含 cpx-memory/extract 隐藏条目");
    assert_eq!(extract_entry["visibility"].as_str(), Some("hide"));
    assert_eq!(extract_entry["context_window"].as_u64(), Some(128_000));
    let consolidation_entry =
        find_entry(codex_plus_core::aggregate_catalog::CODEX_MEMORY_CONSOLIDATION_MODEL)
            .expect("目录应包含 cpx-memory/consolidation 隐藏条目");
    assert_eq!(consolidation_entry["visibility"].as_str(), Some("hide"));
    assert_eq!(consolidation_entry["context_window"].as_u64(), Some(256_000));

    // 3. 精确路由：提取走 WorkBuddy/deepseek-v4.1-flash，整合走 BackupFlash/deepseek-v4-pro。
    let gateway = ctx.gateway.load().unwrap();
    let extract_plan = codex_plus_core::gateway::route::resolve_plan(
        &gateway,
        &ToolId::Codex,
        codex_plus_core::aggregate_catalog::CODEX_MEMORY_EXTRACT_MODEL,
        None,
    )
    .unwrap();
    assert_eq!(extract_plan.candidates.len(), 1);
    assert_eq!(extract_plan.candidates[0].relay.id, workbuddy_id);
    assert_eq!(extract_plan.candidates[0].upstream_model, "deepseek-v4.1-flash");

    let consolidation_plan = codex_plus_core::gateway::route::resolve_plan(
        &gateway,
        &ToolId::Codex,
        codex_plus_core::aggregate_catalog::CODEX_MEMORY_CONSOLIDATION_MODEL,
        None,
    )
    .unwrap();
    assert_eq!(consolidation_plan.candidates.len(), 1);
    assert_eq!(consolidation_plan.candidates[0].relay.id, backup_id);
    assert_eq!(consolidation_plan.candidates[0].upstream_model, "deepseek-v4-pro");

    // 4. 严格报错不静默回退：关闭 WorkBuddy 后，即便 BackupFlash 也提供 deepseek-v4.1-flash
    // 且 unknownModel=mapToDefault，提取请求也必须直接报错，不能落到 BackupFlash 或 PrimaryGPT。
    let mut disabled_gw = gateway.clone();
    disabled_gw
        .providers
        .iter_mut()
        .find(|p| p.relay.id == workbuddy_id)
        .unwrap()
        .enabled = false;
    let err = codex_plus_core::gateway::route::resolve_plan(
        &disabled_gw,
        &ToolId::Codex,
        codex_plus_core::aggregate_catalog::CODEX_MEMORY_EXTRACT_MODEL,
        None,
    )
    .expect_err("关闭指定记忆供应商后必须返回明确错误，不能回退到其他供应商");
    assert!(
        err.to_string().contains("记忆提取"),
        "错误信息应明确指出记忆提取阶段不可用：{err}"
    );

    // 4b. 指定供应商移除了该模型后，也必须报错。
    let mut removed_model_gw = gateway.clone();
    let wb = removed_model_gw
        .providers
        .iter_mut()
        .find(|p| p.relay.id == workbuddy_id)
        .unwrap();
    wb.relay.model = "other-model".into();
    wb.relay.model_list = "other-model".into();
    wb.relay.config_contents = wb
        .relay
        .config_contents
        .replace("deepseek-v4.1-flash", "other-model");
    let err = codex_plus_core::gateway::route::resolve_plan(
        &removed_model_gw,
        &ToolId::Codex,
        codex_plus_core::aggregate_catalog::CODEX_MEMORY_EXTRACT_MODEL,
        None,
    )
    .expect_err("指定记忆供应商移除该模型后必须返回明确错误");
    assert!(err.to_string().contains("deepseek-v4.1-flash"));

    // 4c. 指定供应商被 Codex pool_exclude 排除后，也必须报错。
    let mut excluded_gw = gateway.clone();
    excluded_gw
        .bindings
        .get_mut("codex")
        .unwrap()
        .pool_exclude
        .push(workbuddy_id.clone());
    let err = codex_plus_core::gateway::route::resolve_plan(
        &excluded_gw,
        &ToolId::Codex,
        codex_plus_core::aggregate_catalog::CODEX_MEMORY_EXTRACT_MODEL,
        None,
    )
    .expect_err("指定记忆供应商被排除出 Codex 共享池后必须返回明确错误");
    assert!(err.to_string().contains("记忆提取"));

    // 5. 刷新配置、断开再重连后设置仍然保留；断开时清理托管 slug 不污染直连配置。
    refresh_enabled(ctx).unwrap();
    let after_refresh: toml::Value = toml::from_str(&codex_config(ctx)).unwrap();
    assert_eq!(
        after_refresh["memories"]["extract_model"].as_str(),
        Some(codex_plus_core::aggregate_catalog::CODEX_MEMORY_EXTRACT_MODEL)
    );
    assert_eq!(
        after_refresh["memories"]["consolidation_model"].as_str(),
        Some(codex_plus_core::aggregate_catalog::CODEX_MEMORY_CONSOLIDATION_MODEL)
    );

    let direct_settings = ctx.settings.load().unwrap();
    let after_disable_gw = disable_binding(ctx, &direct_settings, &ToolId::Codex).unwrap();
    let disabled_binding = after_disable_gw.binding(&ToolId::Codex).unwrap().clone();
    assert_eq!(disabled_binding.memory_extract_model, extract_target);
    assert_eq!(disabled_binding.memory_consolidation_model, consolidation_target);
    let after_disable_cfg: toml::Value = toml::from_str(&codex_config(ctx)).unwrap();
    assert!(
        after_disable_cfg
            .get("memories")
            .and_then(|m| m.get("extract_model"))
            .and_then(toml::Value::as_str)
            != Some(codex_plus_core::aggregate_catalog::CODEX_MEMORY_EXTRACT_MODEL),
        "断开网关后不应残留 cpx-memory/extract 托管 slug"
    );

    // 重新接入后托管记忆配置自动恢复。
    let mut reconnected = disabled_binding;
    reconnected.enabled = true;
    enable_binding(ctx, &ToolId::Codex, reconnected).unwrap();
    let after_reconnect: toml::Value = toml::from_str(&codex_config(ctx)).unwrap();
    assert_eq!(
        after_reconnect["memories"]["extract_model"].as_str(),
        Some(codex_plus_core::aggregate_catalog::CODEX_MEMORY_EXTRACT_MODEL)
    );
    assert_eq!(
        after_reconnect["memories"]["consolidation_model"].as_str(),
        Some(codex_plus_core::aggregate_catalog::CODEX_MEMORY_CONSOLIDATION_MODEL)
    );
    assert_eq!(after_reconnect["memories"]["use_memories"].as_bool(), Some(true));

    // 6. 清空两项记忆模型：只清托管 slug，保留用户原有的 use_memories = true。
    let cleared: AgentBinding = serde_json::from_value(serde_json::json!({
        "enabled": true,
        "model": format!("{primary_id}/gpt-6.1-sol"),
        "unknownModel": "mapToDefault",
        "memoryExtractModel": "",
        "memoryConsolidationModel": ""
    }))
    .unwrap();
    enable_binding(ctx, &ToolId::Codex, cleared).unwrap();
    let after_clear: toml::Value = toml::from_str(&codex_config(ctx)).unwrap();
    assert!(after_clear["memories"].get("extract_model").is_none());
    assert!(after_clear["memories"].get("consolidation_model").is_none());
    assert_eq!(after_clear["memories"]["use_memories"].as_bool(), Some(true));
}

#[test]
fn codex_gateway_memory_pins_survive_collisions_and_reject_reused_provider_ids() {
    use codex_plus_core::aggregate_catalog::{
        CODEX_MEMORY_CONSOLIDATION_MODEL as CONSOLIDATE, CODEX_MEMORY_EXTRACT_MODEL as EXTRACT,
    };
    use codex_plus_core::gateway::compaction_model::{Decision, decide};
    use codex_plus_core::gateway::route::{model_entry_window, resolve_plan};

    let fixture = fixture(57398);
    let ctx = &fixture.ctx;
    let add = |name: &str, host: &str, model: &str, models: &str| {
        create_provider(
            &ctx.gateway,
            &ProviderInput {
                name: name.into(),
                base_url: format!("https://{host}.test/v1"),
                protocol: RelayProtocol::Responses,
                model: model.into(),
                model_list: models.into(),
                ..deepseek_input()
            },
            "",
            None,
        )
        .unwrap()
        .1
    };
    add("Primary", "primary", "main", "main");
    let models = "model-a[128k]\nvendor/model-b[256k]";
    let id = add("Private", "first", "model-a", models);
    let pin = |upstream: &str| json!({
        "kind": "provider", "providerId": id, "upstreamModel": upstream, "providerSource": ""
    });
    let binding: AgentBinding = serde_json::from_value(json!({
        "model": "primary/main",
        "unknownModel": "mapToDefault",
        "compactionModel": "primary/main",
        "memoryExtractModel": "private/model-a",
        "memoryExtractTarget": pin("model-a"),
        "memoryConsolidationModel": "private/vendor/model-b",
        "memoryConsolidationTarget": pin("vendor/model-b"),
    }))
    .unwrap();
    enable_binding(ctx, &ToolId::Codex, binding).unwrap();
    let stages = [(EXTRACT, "model-a", 128_000), (CONSOLIDATE, "vendor/model-b", 256_000)];
    let load = || GatewayStore::at(ctx.gateway.path.clone()).load().unwrap();
    let assert_original = || {
        let gateway = load();
        let saved = gateway.binding(&ToolId::Codex).unwrap();
        for (slug, upstream, window) in stages {
            let plan = resolve_plan(&gateway, &ToolId::Codex, slug, None).unwrap();
            assert_eq!(plan.candidates.len(), 1);
            let only = &plan.candidates[0];
            assert_eq!(only.relay.id, id);
            assert!(only.relay.base_url.contains("first.test"));
            assert_eq!(only.upstream_model, upstream);
            assert_eq!(model_entry_window(&gateway, saved, slug), Some(window));
            let request = json!({"model": slug, "input": [{"type": "compaction_trigger"}]});
            assert!(matches!(
                decide(&gateway, &ToolId::Codex, &request, "/responses", &plan, None),
                Decision::NotApplicable
            ));
        }
    };
    assert_original();
    let other = add(
        "Other",
        "other",
        "private/model-a",
        "private/model-a[64k]\nprivate/vendor/model-b[64k]",
    );
    assert_original();
    let mut changed = load();
    let original = changed.providers.iter_mut().find(|p| p.relay.id == id).unwrap();
    original.source = "different".into();
    for (slug, _, _) in stages {
        assert!(resolve_plan(&changed, &ToolId::Codex, slug, None).is_err());
    }
    set_provider_enabled(&ctx.gateway, &id, false).unwrap();
    for (slug, _, _) in stages {
        assert!(resolve_plan(&load(), &ToolId::Codex, slug, None).is_err());
    }
    set_provider_enabled(&ctx.gateway, &id, true).unwrap();
    assert_original();
    delete_provider(&ctx.gateway, &other).unwrap();
    let stale = load().binding(&ToolId::Codex).unwrap().clone();
    delete_provider(&ctx.gateway, &id).unwrap();
    let assert_unavailable = || {
        let gateway = load();
        let saved = gateway.binding(&ToolId::Codex).unwrap();
        for (slug, _, _) in stages {
            assert!(resolve_plan(&gateway, &ToolId::Codex, slug, None).is_err());
            assert_eq!(model_entry_window(&gateway, saved, slug), None);
        }
    };
    assert_unavailable();
    assert_eq!(add("Private", "replacement", "model-a", models), id);
    assert_unavailable();
    // 旧窗口回写其他设置不能等同于用户重新点选供应商。
    enable_binding(ctx, &ToolId::Codex, stale).unwrap();
    assert_unavailable();
    let mut saved = serde_json::to_value(load().binding(&ToolId::Codex).unwrap()).unwrap();
    for field in ["memoryExtractTarget", "memoryConsolidationTarget"] {
        assert_eq!(saved[field]["providerRemoved"], true);
    }
    saved["memoryExtractTarget"] = pin("model-a");
    saved["memoryExtractTarget"]["reselect"] = json!(true);
    enable_binding(ctx, &ToolId::Codex, serde_json::from_value(saved).unwrap()).unwrap();
    let gateway = load();
    let plan = resolve_plan(&gateway, &ToolId::Codex, EXTRACT, None).unwrap();
    assert_eq!(plan.candidates.len(), 1);
    assert!(plan.candidates[0].relay.base_url.contains("replacement.test"));
    assert!(resolve_plan(&gateway, &ToolId::Codex, CONSOLIDATE, None).is_err());
}

/// #3807：开启虚拟账号（chatgpt_compat_enabled）后，在网关模式新增/删除供应商触发
/// `refresh_enabled` 不应抹掉 `auth.json` 的本地假登录和 `config.toml` 的
/// `chatgpt_base_url` / `requires_openai_auth = true`，也不应误推 `connection_generation`。
#[test]
fn gateway_provider_add_and_delete_preserves_virtual_login_and_connection_generation() {
    use codex_plus_core::chatgpt_compat_apply;
    use codex_plus_core::gateway::connection_generation;
    use codex_plus_core::settings::{NativeAuthSelection, SettingsStore};

    let _isolated = crate::common::IsolatedTestState::new();
    let home = codex_plus_core::codex_home::default_codex_home_dir();
    let _ = chatgpt_compat_apply::release(&home);
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).unwrap();

    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = chatgpt_compat_apply::release(&self.0);
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(home.clone());

    let mut fixture = fixture(57411);
    fixture.ctx.codex_home = home.clone();
    fixture.ctx.settings = SettingsStore::default();
    let ctx = &fixture.ctx;
    seed_direct_with_user_root_settings(ctx);
    enable_binding(ctx, &ToolId::Codex, binding()).unwrap();

    // 模拟在「Codex 登录身份」选择「虚拟账号」后的落盘状态：
    // settings.chatgpt_compat_enabled = true 且 native_auth_selection = Some(None)。
    let mut settings = ctx.settings.load().unwrap();
    settings.chatgpt_compat_enabled = true;
    settings.native_auth_selection = Some(NativeAuthSelection::None);
    ctx.settings.save(&settings).unwrap();
    chatgpt_compat_apply::reconcile_with(&home, true, chatgpt_compat_apply::LoginMode::Files).unwrap();

    let assert_virtual_login_intact = |stage: &str| {
        let config_text = std::fs::read_to_string(home.join("config.toml")).unwrap();
        let config: toml::Value = config_text.parse().unwrap();
        let chatgpt_base_url = config
            .get("chatgpt_base_url")
            .and_then(toml::Value::as_str)
            .unwrap_or("");
        assert!(
            chatgpt_base_url.contains("localhost:") && chatgpt_base_url.ends_with("/backend-api/"),
            "{stage} 后 config.toml 丢失 chatgpt_base_url：{config_text}"
        );
        let provider = config["model_provider"].as_str().unwrap();
        assert_eq!(
            config["model_providers"][provider]["requires_openai_auth"].as_bool(),
            Some(true),
            "{stage} 后 requires_openai_auth 被改回 false：{config_text}"
        );
        let auth: Value =
            serde_json::from_str(&std::fs::read_to_string(home.join("auth.json")).unwrap())
                .unwrap();
        assert_eq!(
            auth["auth_mode"].as_str(),
            Some("chatgpt"),
            "{stage} 后 auth.json 丢失虚拟登录 auth_mode：{auth}"
        );
        assert_eq!(
            auth.pointer("/tokens/account_id").and_then(Value::as_str),
            Some(chatgpt_compat_apply::account_id()),
            "{stage} 后 auth.json 丢失虚拟登录 tokens：{auth}"
        );
    };
    assert_virtual_login_intact("启用虚拟账号");
    let generation_before = connection_generation::read(&home).unwrap();

    // 1. 新增供应商并刷新网关配置。
    let mut second = deepseek_input();
    second.name = "Second Relay".into();
    second.base_url = "https://api.second.test/v1".into();
    second.model = "second-model".into();
    second.model_list = "second-model".into();
    let (_, second_id) = create_provider(&ctx.gateway, &second, "manual", None).unwrap();
    refresh_enabled(ctx).unwrap();
    assert_virtual_login_intact("新增供应商");
    assert_eq!(
        connection_generation::read(&home).unwrap(),
        generation_before,
        "新增供应商后不应触发无意义的连接代际变化"
    );

    // 2. 删除供应商并刷新网关配置。
    delete_provider(&ctx.gateway, &second_id).unwrap();
    refresh_enabled(ctx).unwrap();
    assert_virtual_login_intact("删除供应商");
    assert_eq!(
        connection_generation::read(&home).unwrap(),
        generation_before,
        "删除供应商后不应触发无意义的连接代际变化"
    );

    // 3. 即使 native_auth_selection 为 None（旧版设置），新增可借出的官方账号供应商也不应自动借出覆盖虚拟登录。
    let mut settings_legacy = ctx.settings.load().unwrap();
    settings_legacy.native_auth_selection = None;
    ctx.settings.save(&settings_legacy).unwrap();
    ctx.gateway
        .update(|gateway| {
            let mut official = RelayProfile::default();
            official.id = "chatgpt-pool".into();
            official.name = "ChatGPT Pool".into();
            official.relay_mode = RelayMode::Official;
            official.model = "gpt-5.4".into();
            official.model_list = "gpt-5.4".into();
            official.auth_contents = json!({
                "auth_mode": "chatgpt",
                "tokens": {
                    "access_token": "real-pool-token",
                    "refresh_token": "real-pool-refresh",
                    "account_id": "acc-pool-real"
                },
                "codex_plus_gateway_owned": true
            })
            .to_string();
            gateway
                .providers
                .push(codex_plus_core::gateway::store::GatewayProvider::new(
                    official,
                    "login:chatgpt",
                ));
            Ok(())
        })
        .unwrap();
    refresh_enabled(ctx).unwrap();
    assert_virtual_login_intact("新增官方账号供应商");
    assert_eq!(
        connection_generation::read(&home).unwrap(),
        generation_before,
        "新增官方账号供应商不应抢占虚拟登录并触发重连"
    );

    // 4. 关闭虚拟账号时仍能干净还原 chatgpt_base_url 与 requires_openai_auth = false。
    chatgpt_compat_apply::release(&home).unwrap();
    let restored: toml::Value = std::fs::read_to_string(home.join("config.toml"))
        .unwrap()
        .parse()
        .unwrap();
    assert!(restored.get("chatgpt_base_url").is_none());
    assert_eq!(
        restored["model_providers"]["custom"]["requires_openai_auth"].as_bool(),
        Some(false)
    );
}

/// #3807：直连模式下启用虚拟账号后，在自定义 API Key 供应商之间切换应保留虚拟登录，
/// 切到内置官方供应商时不把虚拟登录带进去。
#[test]
fn direct_custom_provider_switch_preserves_virtual_login_while_official_clears_it() {
    use codex_plus_core::chatgpt_compat_apply;
    use codex_plus_core::relay_switch::switch_relay_profile_in_home;
    use codex_plus_core::settings::{NativeAuthSelection, SettingsStore};

    let _isolated = crate::common::IsolatedTestState::new();
    let home = codex_plus_core::codex_home::default_codex_home_dir();
    let _ = chatgpt_compat_apply::release(&home);
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).unwrap();

    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = chatgpt_compat_apply::release(&self.0);
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(home.clone());

    let store = SettingsStore::default();
    let mut relay_a = codex_plus_core::provider_import::pool_relay_profile(
        "Direct A",
        "https://api.direct-a.test/v1",
        "sk-direct-a",
        RelayProtocol::Responses,
        "gpt-5.4",
        "gpt-5.4",
        &[],
    )
    .unwrap();
    relay_a.id = "direct-a".into();
    let mut relay_b = codex_plus_core::provider_import::pool_relay_profile(
        "Direct B",
        "https://api.direct-b.test/v1",
        "sk-direct-b",
        RelayProtocol::Responses,
        "gpt-5.4",
        "gpt-5.4",
        &[],
    )
    .unwrap();
    relay_b.id = "direct-b".into();
    let mut official = RelayProfile::default();
    official.id = "official".into();
    official.name = "Official".into();
    official.relay_mode = RelayMode::Official;
    official.config_contents = "model = \"gpt-5.4\"\n".into();
    official.auth_contents = "{}".into();

    let mut settings = BackendSettings::default();
    settings.relay_profiles_enabled = true;
    settings.active_relay_id = "direct-a".into();
    settings.relay_profiles = vec![relay_a, relay_b, official];
    switch_relay_profile_in_home(&store, &home, settings, "").unwrap();

    let mut settings = store.load().unwrap();
    settings.chatgpt_compat_enabled = true;
    settings.native_auth_selection = Some(NativeAuthSelection::None);
    store.save(&settings).unwrap();
    chatgpt_compat_apply::reconcile_with(&home, true, chatgpt_compat_apply::LoginMode::Files).unwrap();

    // 切到另一家直连 API Key 供应商：保留虚拟登录与 chatgpt_base_url。
    let mut next = store.load().unwrap();
    next.active_relay_id = "direct-b".into();
    switch_relay_profile_in_home(&store, &home, next, "direct-a").unwrap();
    let config_text = std::fs::read_to_string(home.join("config.toml")).unwrap();
    let config: toml::Value = config_text.parse().unwrap();
    assert!(
        config
            .get("chatgpt_base_url")
            .and_then(toml::Value::as_str)
            .is_some_and(|url| url.contains("localhost:") && url.ends_with("/backend-api/")),
        "切换直连自定义供应商后丢失 chatgpt_base_url：{config_text}"
    );
    let provider = config["model_provider"].as_str().unwrap();
    assert_eq!(
        config["model_providers"][provider]["requires_openai_auth"].as_bool(),
        Some(true),
        "切换直连自定义供应商后 requires_openai_auth 应保持 true：{config_text}"
    );
    let auth: Value =
        serde_json::from_str(&std::fs::read_to_string(home.join("auth.json")).unwrap()).unwrap();
    assert_eq!(
        auth.pointer("/tokens/account_id").and_then(Value::as_str),
        Some(chatgpt_compat_apply::account_id()),
        "切换直连自定义供应商后丢失虚拟登录：{auth}"
    );

    // 切到内置官方供应商：不得把 chatgpt_base_url 或假登录带进官方配置。
    let mut to_official = store.load().unwrap();
    to_official.active_relay_id = "official".into();
    switch_relay_profile_in_home(&store, &home, to_official, "direct-b").unwrap();
    let official_config: toml::Value = std::fs::read_to_string(home.join("config.toml"))
        .unwrap()
        .parse()
        .unwrap();
    assert!(official_config.get("chatgpt_base_url").is_none());
    let official_auth: Value =
        serde_json::from_str(&std::fs::read_to_string(home.join("auth.json")).unwrap()).unwrap();
    assert!(official_auth.pointer("/tokens/account_id").is_none());
}

/// #3830：非 ASCII 供应商 / 模型组别名写进 Codex 的 config.toml、model_catalog_json 时
/// 必须输出可安全写入 x-codex-routing-hint 请求头的纯 ASCII 传输标识，同时保留非 ASCII
/// 展示名、自动压缩阈值与分组归属；改展示名不影响传输标识与上游路由，停用/关闭后仍能精确拦截。
#[test]
fn codex_non_ascii_aliases_emit_header_safe_transport_slugs_and_route_back() {
    use codex_plus_core::gateway::route::resolve_plan;
    use reqwest::header::HeaderValue;

    let fixture = fixture(29730);
    let ctx = &fixture.ctx;
    let mut seeded = BackendSettings::default();
    seeded.relay_profiles_enabled = true;
    ctx.settings.save(&seeded).unwrap();

    let local_input = ProviderInput {
        name: "catalog(本地分组)".into(),
        base_url: "https://api.local-group.test/v1".into(),
        protocol: RelayProtocol::Responses,
        keys: vec!["sk-local".into()],
        model: "model-name".into(),
        model_list: "model-name[200k]".into(),
        ..deepseek_input()
    };
    let (_, local_id) = create_provider(&ctx.gateway, &local_input, "custom", None).unwrap();
    assert_eq!(local_id, "catalog(本地分组)");

    let other_input = ProviderInput {
        name: "Other ASCII".into(),
        base_url: "https://api.other-ascii.test/v1".into(),
        protocol: RelayProtocol::Responses,
        keys: vec!["sk-other".into()],
        model: "model-name".into(),
        model_list: "model-name[200k]".into(),
        ..deepseek_input()
    };
    create_provider(&ctx.gateway, &other_input, "custom", None).unwrap();

    // 给中文供应商下的 model-name 单独设置自动压缩百分比，验证改用传输别名后阈值不丢。
    ctx.gateway
        .update(|gateway| {
            let provider = gateway
                .providers
                .iter_mut()
                .find(|item| item.relay.id == local_id)
                .unwrap();
            provider.auto_compact.models.insert("model-name".into(), 80.0);
            Ok(())
        })
        .unwrap();

    let (_, group_id) = save_group(
        &ctx.gateway,
        &GroupInput {
            name: "本地分组".into(),
            mode: GroupMode::InOrder,
            members: vec![GroupMember {
                model: format!("{local_id}/model-name"),
                weight: 1,
            }],
            ..GroupInput::default()
        },
    )
    .unwrap();
    assert_eq!(group_id, "本地分组");

    let mut codex_binding = binding();
    codex_binding.model = format!("{local_id}/model-name");
    enable_binding(ctx, &ToolId::Codex, codex_binding).unwrap();

    // 1. config.toml 的 model 必须能安全写入 HTTP 请求头（x-codex-routing-hint）。
    let config_text = std::fs::read_to_string(ctx.codex_home.join("config.toml")).unwrap();
    let config_doc: toml::Value = toml::from_str(&config_text).unwrap();
    let config_model = config_doc["model"].as_str().unwrap().to_string();
    let header_value = HeaderValue::from_str(&config_model)
        .expect("config.toml 的默认模型必须能安全写入 HTTP 请求头");
    assert_eq!(
        header_value.to_str().expect("请求头值必须是有效 ASCII"),
        config_model
    );

    // 2. model_catalog_json 中所有条目的 slug 都必须请求头安全，同时保留非 ASCII 展示名与元数据。
    let catalog = codex_catalog(ctx);
    let models = catalog["models"].as_array().unwrap();
    assert!(!models.is_empty());
    for entry in models {
        let slug = entry["slug"].as_str().unwrap();
        let hv = HeaderValue::from_str(slug)
            .unwrap_or_else(|err| panic!("catalog slug 含不安全请求头字符 {slug:?}: {err}"));
        assert_eq!(
            hv.to_str().unwrap_or_else(|err| panic!("catalog slug 无法转为请求头 str {slug:?}: {err}")),
            slug
        );
    }

    let provider_entry = models
        .iter()
        .find(|entry| entry["codex_plus_group_id"] == json!(local_id))
        .expect("应存在非 ASCII 供应商的模型条目");
    let provider_slug = provider_entry["slug"].as_str().unwrap().to_string();
    assert_eq!(provider_slug, config_model);
    assert_eq!(provider_entry["codex_plus_agent_default"], json!(true));
    assert!(
        provider_entry["display_name"]
            .as_str()
            .unwrap()
            .contains("本地分组"),
        "供应商条目的 display_name 应保留非 ASCII 展示名：{}",
        provider_entry["display_name"]
    );
    assert_eq!(provider_entry["auto_compact_token_limit"], json!(160_000));

    let group_entry = models
        .iter()
        .find(|entry| entry["codex_plus_group_id"] == json!("codex-plus-gateway-groups"))
        .expect("应存在非 ASCII 模型组条目");
    let group_slug = group_entry["slug"].as_str().unwrap().to_string();
    assert_eq!(group_entry["display_name"], json!("本地分组"));

    // 3. 用传输别名路由能够准确还原到对应的上游供应商与真实模型。
    let gateway = ctx.gateway.load().unwrap();
    let provider_plan = resolve_plan(&gateway, &ToolId::Codex, &provider_slug, None).unwrap();
    assert_eq!(provider_plan.model, format!("{local_id}/model-name"));
    assert_eq!(provider_plan.candidates.len(), 1);
    assert_eq!(provider_plan.candidates[0].relay.id, local_id);
    assert_eq!(provider_plan.candidates[0].upstream_model, "model-name");

    let group_plan = resolve_plan(&gateway, &ToolId::Codex, &group_slug, None).unwrap();
    assert_eq!(group_plan.model, format!("group/{group_id}"));
    assert_eq!(group_plan.group_id.as_deref(), Some(group_id.as_str()));
    assert_eq!(group_plan.candidates[0].relay.id, local_id);
    assert_eq!(group_plan.candidates[0].upstream_model, "model-name");

    // 4. 修改供应商名称与模型组名称（展示名变化），传输层 slug 不变、路由不变，仅 display_name 更新。
    update_provider(
        &ctx.gateway,
        &local_id,
        &ProviderInput {
            name: "改名后的本地分组".into(),
            ..local_input
        },
    )
    .unwrap();
    save_group(
        &ctx.gateway,
        &GroupInput {
            id: group_id.clone(),
            name: "改名后的组".into(),
            mode: GroupMode::InOrder,
            members: vec![GroupMember {
                model: format!("{local_id}/model-name"),
                weight: 1,
            }],
            ..GroupInput::default()
        },
    )
    .unwrap();
    refresh_enabled(ctx).unwrap();

    let renamed_catalog = codex_catalog(ctx);
    let renamed_models = renamed_catalog["models"].as_array().unwrap();
    let renamed_provider = renamed_models
        .iter()
        .find(|entry| entry["codex_plus_group_id"] == json!(local_id))
        .unwrap();
    assert_eq!(renamed_provider["slug"], json!(provider_slug));
    assert!(
        renamed_provider["display_name"]
            .as_str()
            .unwrap()
            .contains("改名后的本地分组")
    );
    let renamed_group = renamed_models
        .iter()
        .find(|entry| entry["codex_plus_group_id"] == json!("codex-plus-gateway-groups"))
        .unwrap();
    assert_eq!(renamed_group["slug"], json!(group_slug));
    assert_eq!(renamed_group["display_name"], json!("改名后的组"));

    let renamed_gateway = ctx.gateway.load().unwrap();
    let renamed_plan = resolve_plan(&renamed_gateway, &ToolId::Codex, &provider_slug, None).unwrap();
    assert_eq!(renamed_plan.candidates[0].relay.id, local_id);
    assert_eq!(renamed_plan.candidates[0].upstream_model, "model-name");

    // 5. 停用中文模型组后，旧传输别名应精准识别为停用组并报错，不能静默回退。
    save_group(
        &ctx.gateway,
        &GroupInput {
            id: group_id.clone(),
            name: "改名后的组".into(),
            mode: GroupMode::InOrder,
            members: vec![GroupMember {
                model: format!("{local_id}/model-name"),
                weight: 1,
            }],
            disabled: Some(true),
            ..GroupInput::default()
        },
    )
    .unwrap();
    let disabled_err = resolve_plan(&ctx.gateway.load().unwrap(), &ToolId::Codex, &group_slug, None)
        .expect_err("停用的非 ASCII 模型组应按原逻辑拒绝");
    assert!(disabled_err.to_string().contains("已停用"), "{disabled_err:#}");

    // 6. 关闭中文供应商后，无其它供应商提供该模型时应明确报该供应商已关闭。
    set_provider_enabled(&ctx.gateway, &local_id, false).unwrap();
    let closed_gateway = ctx.gateway.load().unwrap();
    // 排除 other-ascii 确保没有其他池内供应商可回退。
    let mut isolated = closed_gateway.clone();
    isolated
        .bindings
        .get_mut("codex")
        .unwrap()
        .pool_exclude
        .push("other-ascii".into());
    let closed_err = resolve_plan(&isolated, &ToolId::Codex, &provider_slug, None)
        .expect_err("关闭的非 ASCII 供应商应被精确识别并报错");
    assert!(closed_err.to_string().contains("已关闭"), "{closed_err:#}");
}

/// #3976：供应商前缀和中文供应商的传输别名只改变路由，身份提示词跟随真实上游。
#[test]
fn gateway_catalog_uses_upstream_instructions_for_prefixed_api_models() {
    use codex_plus_core::gateway::route::{codex_transport_model, resolve_plan};

    let _state = crate::common::IsolatedTestState::new();
    let fixture = fixture(57450);
    let ctx = &fixture.ctx;
    ctx.settings
        .save(&BackendSettings {
            relay_profiles_enabled: true,
            ..Default::default()
        })
        .unwrap();
    // gpt-6-astra 有完整官方模板，能检查不会把其 code_mode_only 一起带给第三方。
    let models = ["gpt-6.3-astra", "gpt-6.2-sol", "gpt-6-astra"];
    let mut providers = Vec::new();
    for (name, protocol) in [
        ("provider-a", RelayProtocol::Responses),
        ("本地中转", RelayProtocol::ChatCompletions),
        ("openai", RelayProtocol::Responses),
    ] {
        let (_, id) = create_provider(
            &ctx.gateway,
            &ProviderInput {
                name: name.into(),
                base_url: "https://relay.test/v1".into(),
                protocol,
                model: models[0].into(),
                model_list: models.join("\n"),
                multi_agent: Some("v1".into()),
                ..deepseek_input()
            },
            "custom",
            None,
        )
        .unwrap();
        providers.push((id, protocol));
    }
    enable_binding(ctx, &ToolId::Codex, binding()).unwrap();
    let gateway = ctx.gateway.load().unwrap();
    let catalog = codex_catalog(ctx);
    let find = |slug: &str| {
        catalog["models"].as_array().unwrap().iter()
            .find(|entry| entry["slug"] == slug)
            .unwrap_or_else(|| panic!("目录缺少 {slug}"))
    };
    for model in models {
        let bare = find(model);
        for (id, protocol) in &providers {
            let slug = codex_transport_model(&format!("{id}/{model}"));
            assert_eq!(slug.starts_with("cpx-route-"), !id.is_ascii());
            let entry = find(&slug);
            for pointer in ["/base_instructions", "/model_messages/instructions_template"] {
                if model != "gpt-6.3-astra" {
                    let expected = bare.pointer(pointer).and_then(Value::as_str).unwrap();
                    assert!(expected.contains("based on GPT-6"), "{model} {pointer}");
                }
                assert!(entry.pointer(pointer) == bare.pointer(pointer), "{slug} {pointer}");
            }
            assert_eq!(entry["codex_plus_group_id"], *id);
            assert_eq!(entry["multi_agent_version"], "v1");
            assert!(entry["tool_mode"].is_null());
            assert_eq!(entry["use_responses_lite"], false);
            assert!(entry.get("codex_plus_instructions_slug").is_none());
            let plan = resolve_plan(&gateway, &ToolId::Codex, &slug, None).unwrap();
            assert_eq!(plan.candidates.len(), 1);
            assert_eq!(plan.candidates[0].relay.id, *id);
            assert_eq!(plan.candidates[0].relay.protocol, *protocol);
            assert_eq!(plan.candidates[0].upstream_model, model);
        }
    }
}

/// #3878：网关目录对未命中内置元数据的第三方模型（如 Opengateway 的
/// `deepseek/deepseek-v4.1-flash-eco`）不应从通用模板借来 `supports_image_detail_original: true`；
/// 同时，网关供应商开启「移除 Responses 图片 detail 字段」后，其单供应商条目、共享裸名及模型组
/// 都应在 `codex-plus-gateway.json` 中关闭 `supports_image_detail_original`。
#[test]
fn gateway_catalog_disables_image_detail_original_for_unknown_models_and_strip_toggle() {
    let _state = crate::common::IsolatedTestState::new();
    let fixture = fixture(57449);
    let ctx = &fixture.ctx;
    std::fs::create_dir_all(&ctx.codex_home).unwrap();
    ctx.settings
        .save(&BackendSettings {
            relay_profiles_enabled: true,
            ..BackendSettings::default()
        })
        .unwrap();

    let (_, og) = create_provider(
        &ctx.gateway,
        &ProviderInput {
            name: "OpenGateway".into(),
            base_url: "https://apis.opengateway.ai/v1".into(),
            protocol: RelayProtocol::Responses,
            model: "deepseek/deepseek-v4.1-flash-eco".into(),
            model_list: "deepseek/deepseek-v4.1-flash-eco\nkimi-k2.5".into(),
            ..deepseek_input()
        },
        "",
        None,
    )
    .unwrap();
    let (_, strict) = create_provider(
        &ctx.gateway,
        &ProviderInput {
            name: "StrictGateway".into(),
            base_url: "https://strict.opengateway.test/v1".into(),
            protocol: RelayProtocol::Responses,
            model: "kimi-k2.5".into(),
            model_list: "kimi-k2.5".into(),
            strip_responses_image_detail: Some(true),
            ..deepseek_input()
        },
        "",
        None,
    )
    .unwrap();
    // 即使已保存的模型元数据显式写了 true，开启 strip_responses_image_detail 后也必须关掉。
    set_provider_metadata(
        &ctx.gateway,
        &strict,
        &json!({"kimi-k2.5": {"supports_image_detail_original": true}}).to_string(),
    )
    .unwrap();
    let (_, group_id) = save_group(
        &ctx.gateway,
        &GroupInput {
            name: "VisionGroup".into(),
            members: vec![
                GroupMember { model: format!("{og}/kimi-k2.5"), weight: 1 },
                GroupMember { model: format!("{strict}/kimi-k2.5"), weight: 1 },
            ],
            ..GroupInput::default()
        },
    )
    .unwrap();
    enable_binding(ctx, &ToolId::Codex, binding()).unwrap();

    let catalog = codex_catalog(ctx);
    let find = |slug: &str| {
        catalog["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["slug"] == slug)
            .unwrap_or_else(|| panic!("codex-plus-gateway.json 缺少 {slug}: {catalog}"))
            .clone()
    };

    // 1. 未知第三方模型不得从 GPT 模板借来 supports_image_detail_original = true。
    let eco = find("deepseek/deepseek-v4.1-flash-eco");
    assert_eq!(
        eco["supports_image_detail_original"], false,
        "未知模型不应宣称支持 detail=original: {eco}"
    );
    // 2. 未开 strip 的供应商上，内置声明支持的 kimi-k2.5 仍保持 true。
    let og_kimi = find(&format!("{og}/kimi-k2.5"));
    assert_eq!(og_kimi["supports_image_detail_original"], true, "{og_kimi}");
    // 3. 开启 strip_responses_image_detail 的供应商必须关闭 supports_image_detail_original。
    let strict_kimi = find(&format!("{strict}/kimi-k2.5"));
    assert_eq!(
        strict_kimi["supports_image_detail_original"], false,
        "开启 strip_responses_image_detail 的网关供应商应关闭 supports_image_detail_original: {strict_kimi}"
    );
    // 4. 共享裸名入口与模型组只要包含开启 strip 的成员，就必须收敛为 false。
    let shared_kimi = find("kimi-k2.5");
    assert_eq!(
        shared_kimi["supports_image_detail_original"], false,
        "共享裸名包含 strip 成员时应收敛为 false: {shared_kimi}"
    );
    let group_kimi = find(&format!("group/{group_id}"));
    assert_eq!(
        group_kimi["supports_image_detail_original"], false,
        "模型组包含 strip 成员时应收敛为 false: {group_kimi}"
    );
}

fn responses_only_fixture(port: u16) -> Fixture {
    let temp = tempfile::tempdir().unwrap();
    let state = temp.path().join("state");
    let ctx = ApplyContext {
        gateway: GatewayStore::at(state.join("gateway.json")),
        claude: ClaudeContext {
            store_path: state.join("claude-providers.json"),
            claude_home: temp.path().join("claude"),
            backup_root: state.join("backups"),
        },
        grok_home: temp.path().join("grok"),
        codex_home: temp.path().join("codex"),
        settings: codex_plus_core::settings::SettingsStore::new(state.join("settings.json")),
        backup_root: state.join("backups"),
        port,
        agent_env: codex_plus_core::gateway::agents::AgentEnv::at(temp.path().join("home")),
    };
    std::fs::create_dir_all(&ctx.claude.claude_home).unwrap();
    std::fs::create_dir_all(&ctx.grok_home).unwrap();
    std::fs::create_dir_all(&ctx.codex_home).unwrap();
    ctx.settings
        .save(&BackendSettings {
            relay_profiles_enabled: true,
            ..BackendSettings::default()
        })
        .unwrap();
    create_provider(
        &ctx.gateway,
        &ProviderInput {
            name: "ResponsesRelay".into(),
            base_url: "https://responses.test/v1".into(),
            protocol: RelayProtocol::Responses,
            keys: vec!["sk-resp".into()],
            model: "gpt-5.4".into(),
            model_list: "gpt-5.4".into(),
            ..deepseek_input()
        },
        "custom",
        None,
    )
    .unwrap();
    Fixture { _temp: temp, ctx }
}

fn read_codex_custom_supports_websockets(codex_home: &std::path::Path) -> Option<bool> {
    let text = std::fs::read_to_string(codex_home.join("config.toml")).unwrap();
    let doc = text.parse::<toml_edit::DocumentMut>().unwrap();
    doc.get("model_providers")
        .and_then(|providers| providers.get("custom"))
        .and_then(toml_edit::Item::as_table_like)
        .and_then(|table| table.get("supports_websockets"))
        .and_then(toml_edit::Item::as_bool)
}

#[test]
fn codex_websocket_flag_is_managed_for_signed_out_and_signed_in_and_updates_generation() {
    use codex_plus_core::gateway::connection_generation;

    let _state = crate::common::IsolatedTestState::new();
    for signed_in in [false, true] {
        let fixture = responses_only_fixture(57451);
        let ctx = &fixture.ctx;
        if signed_in {
            std::fs::write(
                ctx.codex_home.join("auth.json"),
                r#"{"auth_mode":"chatgpt","tokens":{"id_token":"x","access_token":"at-codex","refresh_token":"rt","account_id":"acc"}}"#,
            )
            .unwrap();
            // 模拟曾存在历史聚合会话留下的 codex_plus_managed 表：开启/关闭 WS 时应同步跟随。
            std::fs::write(
                ctx.codex_home.join("config.toml"),
                "[model_providers.codex_plus_managed]\nname = \"OpenAI\"\nwire_api = \"responses\"\nrequires_openai_auth = true\n",
            )
            .unwrap();
        }
        let mut codex_binding = binding();
        codex_binding.model = "gpt-5.4".into();
        enable_binding(ctx, &ToolId::Codex, codex_binding).unwrap();
        // 默认开关关闭：不应自动写入 supports_websockets。
        assert_eq!(read_codex_custom_supports_websockets(&ctx.codex_home), None);
        let gen_before = connection_generation::read(&ctx.codex_home).unwrap();

        // 打开开关 + 纯 Responses 池：refresh_enabled 写入 supports_websockets = true 并推进连接代际。
        ctx.gateway
            .update(|gw| {
                gw.responses_websocket = true;
                Ok(())
            })
            .unwrap();
        refresh_enabled(ctx).unwrap();
        assert_eq!(
            read_codex_custom_supports_websockets(&ctx.codex_home),
            Some(true),
            "signed_in={signed_in} 应写入 supports_websockets = true"
        );
        let gen_enabled = connection_generation::read(&ctx.codex_home).unwrap();
        assert_ne!(
            gen_enabled, gen_before,
            "supports_websockets 变化应推进 connection_generation"
        );

        let text = std::fs::read_to_string(ctx.codex_home.join("config.toml")).unwrap();
        let doc = text.parse::<toml_edit::DocumentMut>().unwrap();
        assert_eq!(
            doc.get("model_provider").and_then(toml_edit::Item::as_str),
            Some(if signed_in { "openai" } else { "custom" })
        );

        // signed_in 模式下若存在 codex_plus_managed，sync_managed_session_provider 也应同步 supports_websockets = true。
        if signed_in {
            assert_eq!(
                doc["model_providers"]["codex_plus_managed"]
                    .get("supports_websockets")
                    .and_then(toml_edit::Item::as_bool),
                Some(true),
                "signed_in 模式下 codex_plus_managed 应继承本地网关 custom 的 supports_websockets = true"
            );
        }

        // 关闭开关：移除托管写入的 supports_websockets = true 并再次推进连接代际。
        ctx.gateway
            .update(|gw| {
                gw.responses_websocket = false;
                Ok(())
            })
            .unwrap();
        refresh_enabled(ctx).unwrap();
        assert_eq!(
            read_codex_custom_supports_websockets(&ctx.codex_home),
            None,
            "关闭开关后应移除托管写入的 supports_websockets = true"
        );
        if signed_in {
            let disabled_text = std::fs::read_to_string(ctx.codex_home.join("config.toml")).unwrap();
            let disabled_doc = disabled_text.parse::<toml_edit::DocumentMut>().unwrap();
            assert_eq!(
                disabled_doc["model_providers"]["codex_plus_managed"]
                    .get("supports_websockets")
                    .and_then(toml_edit::Item::as_bool),
                None,
                "关闭开关后 codex_plus_managed 也应移除 supports_websockets = true"
            );
        }
        let gen_disabled = connection_generation::read(&ctx.codex_home).unwrap();
        assert_ne!(gen_disabled, gen_enabled);
    }
}

#[test]
fn codex_websocket_flag_respects_mixed_protocol_pool_explicit_false_and_force_sync() {
    use codex_plus_core::gateway::apply::force_enable_codex_websocket;
    use codex_plus_core::gateway::connection_generation;

    let _state = crate::common::IsolatedTestState::new();
    let fixture = responses_only_fixture(57452);
    let ctx = &fixture.ctx;
    ctx.gateway
        .update(|gw| {
            gw.responses_websocket = true;
            Ok(())
        })
        .unwrap();
    let mut codex_binding = binding();
    codex_binding.model = "gpt-5.4".into();
    enable_binding(ctx, &ToolId::Codex, codex_binding).unwrap();
    assert_eq!(read_codex_custom_supports_websockets(&ctx.codex_home), Some(true));

    // 加入 ChatCompletions 供应商形成混合协议池：refresh_enabled 移除 supports_websockets = true，一键同步也拒绝。
    let (_, chat_id) = create_provider(&ctx.gateway, &deepseek_input(), "preset:deepseek", None).unwrap();
    refresh_enabled(ctx).unwrap();
    assert_eq!(
        read_codex_custom_supports_websockets(&ctx.codex_home),
        None,
        "混合协议池下不应保留 supports_websockets = true"
    );
    assert!(
        force_enable_codex_websocket(ctx).is_err(),
        "混合协议池下一键同步应报错拒绝"
    );

    // 停用非 Responses 供应商后恢复纯 Responses 池。
    set_provider_enabled(&ctx.gateway, &chat_id, false).unwrap();
    refresh_enabled(ctx).unwrap();
    assert_eq!(read_codex_custom_supports_websockets(&ctx.codex_home), Some(true));

    // 用户手动写入 explicit `supports_websockets = false`：常规 refresh_enabled 必须保留 false，
    // 关闭总开关后也继续保留 false。
    let config_path = ctx.codex_home.join("config.toml");
    let mut doc = std::fs::read_to_string(&config_path)
        .unwrap()
        .parse::<toml_edit::DocumentMut>()
        .unwrap();
    doc["model_providers"]["custom"]["supports_websockets"] = toml_edit::value(false);
    std::fs::write(&config_path, doc.to_string()).unwrap();

    refresh_enabled(ctx).unwrap();
    assert_eq!(
        read_codex_custom_supports_websockets(&ctx.codex_home),
        Some(false),
        "常规刷新必须保留用户显式写入的 supports_websockets = false"
    );

    ctx.gateway
        .update(|gw| {
            gw.responses_websocket = false;
            Ok(())
        })
        .unwrap();
    refresh_enabled(ctx).unwrap();
    assert_eq!(
        read_codex_custom_supports_websockets(&ctx.codex_home),
        Some(false),
        "关闭开关也必须保留用户显式写入的 supports_websockets = false"
    );
    assert!(
        force_enable_codex_websocket(ctx).is_err(),
        "开关关闭时一键同步应拒绝"
    );

    // 重新打开开关：常规刷新仍保留 explicit false，只有点击一键同步（force_enable_codex_websocket）才覆盖为 true。
    ctx.gateway
        .update(|gw| {
            gw.responses_websocket = true;
            Ok(())
        })
        .unwrap();
    refresh_enabled(ctx).unwrap();
    assert_eq!(read_codex_custom_supports_websockets(&ctx.codex_home), Some(false));

    let gen_before_force = connection_generation::read(&ctx.codex_home).unwrap();
    let changed = force_enable_codex_websocket(ctx).unwrap();
    assert!(changed);
    assert_eq!(read_codex_custom_supports_websockets(&ctx.codex_home), Some(true));
    assert_ne!(
        connection_generation::read(&ctx.codex_home).unwrap(),
        gen_before_force,
        "一键同步应推进 connection_generation"
    );
}

#[test]
fn turning_responses_websocket_off_never_touches_unconnected_non_gateway_provider() {
    let _state = crate::common::IsolatedTestState::new();
    let fixture = responses_only_fixture(57453);
    let ctx = &fixture.ctx;
    let original = r#"model_provider = "third_party"

[model_providers.third_party]
name = "Third Party"
base_url = "https://relay.example.com/v1"
wire_api = "responses"
supports_websockets = true
"#;
    let config_path = ctx.codex_home.join("config.toml");
    std::fs::write(&config_path, original).unwrap();

    // Codex 未接入网关时切换 responses_websocket 开关并刷新：绝不修改非网关用户配置。
    for enabled in [true, false] {
        ctx.gateway
            .update(|gw| {
                gw.responses_websocket = enabled;
                Ok(())
            })
            .unwrap();
        refresh_enabled(ctx).unwrap();
        assert_eq!(std::fs::read_to_string(&config_path).unwrap(), original);
    }
}

#[test]
fn import_auth_json_flat_format_uses_clean_chatgpt_slug_and_official_transport() {
    use base64::Engine;
    let _state = crate::common::IsolatedTestState::new();
    let dir = std::env::temp_dir().join(format!("codex-import-auth-json-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let store = GatewayStore::at(dir.join("gateway.json"));

    let header = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(r#"{"alg":"none"}"#);
    let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
        serde_json::json!({
            "sub": "user-flat-e2e",
            "https://api.openai.com/auth": {
                "chatgpt_account_id": "acct-flat-e2e",
                "chatgpt_plan_type": "plus"
            }
        })
        .to_string(),
    );
    let raw = serde_json::json!({
        "id_token": format!("{header}.{payload}.sig"),
        "access_token": "at-flat-e2e",
        "refresh_token": "rt-flat-e2e",
        "account_id": "acct-flat-e2e",
        "last_refresh": "2026-12-23T00:00:00Z",
        "email": "private-user@example.test",
        "type": "codex",
        "expired": "2027-01-01T00:00:00Z"
    })
    .to_string();

    let account = codex_plus_core::gateway::accounts::account_from_auth_json(&raw).unwrap();
    let relay = codex_plus_core::gateway::accounts::chatgpt_relay(&account, &["gpt-5.4".to_string()]);
    let (gateway, id) = codex_plus_core::gateway::apply::add_provider(&store, relay, "import:auth_json", None).unwrap();
    assert_eq!(id, "chatgpt", "import:auth_json 应生成干净的 chatgpt slug，不把邮箱带入 id");
    let provider = gateway.provider(&id).unwrap();
    assert!(
        codex_plus_core::official_login::member_uses_official_login_transport(&provider.relay),
        "导入的平铺 auth.json 应作为官方 ChatGPT 订阅传输通道被识别"
    );
    assert!(
        codex_plus_core::official_login::official_login_from_auth_contents(&provider.relay.auth_contents).is_some(),
        "导入的凭据应能被原生登录/直连流程识别"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
