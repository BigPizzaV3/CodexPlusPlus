use codex_plus_core::relay_config::apply_relay_profile_to_home_with_switch_rules;
use codex_plus_core::settings::{BackendSettings, RelayMode, RelayProfile, RelayProtocol, SettingsStore};
use codex_plus_core::session_tuning::{forget_changed_template_copies, read, write};
use serde_json::{Value, json};

// 「上下文与子代理」后端：把压缩 / 精简系统提示等键同步进通用配置。只碰临时目录。

fn profile(id: &str, model: &str, extra: &str) -> RelayProfile {
    RelayProfile {
        id: id.to_string(),
        name: id.to_string(),
        relay_mode: RelayMode::PureApi,
        protocol: RelayProtocol::Responses,
        config_contents: format!(
            "model = \"{model}\"\nmodel_provider = \"custom\"\n{extra}\n[model_providers.custom]\nname = \"custom\"\nwire_api = \"responses\"\nrequires_openai_auth = true\nbase_url = \"https://responses.example.test/v1\"\n"
        ),
        auth_contents: r#"{"OPENAI_API_KEY":"sk-test-redacted"}"#.to_string(),
        ..RelayProfile::default()
    }
}

fn store_with(common: &str, profiles: Vec<RelayProfile>) -> (tempfile::TempDir, SettingsStore) {
    let temp = tempfile::tempdir().unwrap();
    let store = SettingsStore::new(temp.path().join("settings.json"));
    let mut settings = BackendSettings::default();
    settings.relay_profiles_enabled = true;
    settings.active_relay_id = profiles[0].id.clone();
    settings.relay_profiles = profiles;
    settings.relay_common_config_contents = common.to_string();
    store.save(&settings).unwrap();
    (temp, store)
}

fn edits(items: Value) -> Value {
    json!({ "edits": items })
}

#[test]
fn writes_and_removes_whitelisted_keys_in_common_config() {
    let (_temp, store) = store_with("model_reasoning_effort = \"high\"\n", vec![profile("a", "glm-5.2", "")]);
    let state = write(
        &store,
        &edits(json!([
            { "key": "compact_prompt", "value": "保留决定与待办" },
            { "key": "model_post_turn_compact_threshold_percent", "value": 80 },
            { "key": "include_environment_context", "value": false },
        ])),
    )
    .unwrap();
    assert_eq!(state["values"]["compact_prompt"], "保留决定与待办");
    assert_eq!(state["values"]["model_post_turn_compact_threshold_percent"], 80);
    assert_eq!(state["values"]["include_environment_context"], false);
    assert_eq!(state["values"]["tool_output_token_limit"], Value::Null);
    assert_eq!(state["commonConfigApplies"], true);
    let common = store.load().unwrap().relay_common_config_contents;
    assert!(common.contains("model_reasoning_effort = \"high\""), "原有通用配置不动：{common}");
    assert!(common.contains("model_post_turn_compact_threshold_percent = 80"), "{common}");

    // null 与空文本都是删除。
    let state = write(
        &store,
        &edits(json!([
            { "key": "compact_prompt", "value": "  " },
            { "key": "include_environment_context", "value": null },
        ])),
    )
    .unwrap();
    assert_eq!(state["values"]["compact_prompt"], Value::Null);
    assert_eq!(state["values"]["include_environment_context"], Value::Null);
    let common = store.load().unwrap().relay_common_config_contents;
    assert!(!common.contains("compact_prompt") && !common.contains("include_environment_context"), "{common}");
    assert_eq!(read(&store).unwrap()["values"]["model_post_turn_compact_threshold_percent"], 80);
}

#[test]
fn rejects_unknown_keys_and_out_of_range_values_without_partial_writes() {
    let (_temp, store) = store_with("", vec![profile("a", "glm-5.2", "")]);
    for bad in [
        json!([{ "key": "compact_prompt", "value": "ok" }, { "key": "model_provider", "value": "x" }]),
        json!([{ "key": "model_post_turn_compact_threshold_percent", "value": 150 }]),
        json!([{ "key": "model_post_turn_compact_threshold_percent", "value": 0 }]),
        json!([{ "key": "tool_output_token_limit", "value": "200" }]),
        json!([{ "key": "include_apps_instructions", "value": "no" }]),
    ] {
        assert!(write(&store, &edits(bad.clone())).is_err(), "{bad}");
    }
    assert!(store.load().unwrap().relay_common_config_contents.trim().is_empty(), "拒绝时一个键都不写");
}

#[test]
fn reports_when_active_profile_skips_common_config() {
    let mut own = profile("own", "glm-5.2", "");
    own.use_common_config = false;
    let (_temp, store) = store_with("", vec![own]);
    let state = read(&store).unwrap();
    assert_eq!(state["commonConfigApplies"], false);
    assert_eq!(state["activeProfileName"], "own");
}

#[test]
fn full_template_edits_clear_only_matching_copies_of_changed_tuning_values() {
    let mut own = profile("own", "qwen-4", "tool_output_token_limit = 4000\n");
    own.use_common_config = false;
    let (_temp, store) = store_with(
        "tool_output_token_limit = 4000\ninclude_apps_instructions = true\ninclude_permissions_instructions = false\nmodel_reasoning_effort = 'high'\n",
        vec![
            profile("copy", "glm-5.2", "tool_output_token_limit = 4_000\ninclude_apps_instructions = true\ninclude_permissions_instructions = false\nmodel_reasoning_effort = 'high'\n"),
            profile("override", "kimi-k3", "tool_output_token_limit = 9000\n"),
            own,
        ],
    );
    let mut settings = store.load().unwrap();
    let draft = "include_apps_instructions = false\ninclude_permissions_instructions = false\n";
    forget_changed_template_copies(&mut settings, &draft.parse().unwrap());
    let snapshot = |id| &settings.relay_profiles.iter().find(|p| p.id == id).unwrap().config_contents;
    assert!(!snapshot("copy").contains("tool_output_token_limit"));
    assert!(!snapshot("copy").contains("include_apps_instructions"));
    assert!(snapshot("copy").contains("include_permissions_instructions = false"));
    assert!(snapshot("copy").contains("model_reasoning_effort"));
    assert!(snapshot("override").contains("tool_output_token_limit = 9000"));
    assert!(snapshot("own").contains("tool_output_token_limit = 4000"));
    assert!(settings.relay_common_config_contents.contains("tool_output_token_limit = 4000"));
}

/// 写进通用配置的键在切换供应商后仍在；改掉 / 删掉时，各快照里和旧值相同的副本一并清掉，
/// 不同的（给单个供应商专门设的）保留。
#[test]
fn edits_survive_switching_and_clear_stale_snapshot_copies() {
    let (_temp, store) = store_with(
        "",
        vec![
            profile("a", "glm-5.2", ""),
            profile("b", "kimi-k3", "tool_output_token_limit = 4000\n"),
            profile("c", "qwen-4", "tool_output_token_limit = 9000\n"),
        ],
    );
    write(&store, &edits(json!([{ "key": "tool_output_token_limit", "value": 4000 }]))).unwrap();
    let settings = store.load().unwrap();
    let home = tempfile::tempdir().unwrap();
    for id in ["a", "b", "c"] {
        let target = settings.relay_profiles.iter().find(|p| p.id == id).unwrap();
        apply_relay_profile_to_home_with_switch_rules(home.path(), target, &settings.relay_common_config_contents)
            .unwrap();
        let config = std::fs::read_to_string(home.path().join("config.toml")).unwrap();
        assert!(config.contains("tool_output_token_limit = 4000"), "{id}: {config}");
    }

    write(&store, &edits(json!([{ "key": "tool_output_token_limit", "value": null }]))).unwrap();
    let settings = store.load().unwrap();
    let snapshot = |id: &str| settings.relay_profiles.iter().find(|p| p.id == id).unwrap().config_contents.clone();
    assert!(!snapshot("b").contains("tool_output_token_limit"), "和旧通用值相同的副本清掉：{}", snapshot("b"));
    assert!(snapshot("c").contains("tool_output_token_limit = 9000"), "单独设的保留：{}", snapshot("c"));
    let b = settings.relay_profiles.iter().find(|p| p.id == "b").unwrap();
    apply_relay_profile_to_home_with_switch_rules(home.path(), b, &settings.relay_common_config_contents).unwrap();
    let config = std::fs::read_to_string(home.path().join("config.toml")).unwrap();
    assert!(!config.contains("tool_output_token_limit"), "{config}");
}

const LIMIT: &str = "agents.max_concurrent_threads_per_session";

/// #3918：子代理并发数写进 `[agents]`，换供应商后仍在；从不新建 v2 表，旧名字一起清掉。
#[test]
fn subagent_limit_follows_every_provider_without_enabling_v2() {
    let home = tempfile::tempdir().unwrap();
    let (_temp, store) = store_with(
        "",
        vec![profile("a", "glm-5.2", ""), profile("b", "qwen-4", "[agents]\nmax_threads = 9\nmax_depth = 2\n")],
    );
    let state = write(&store, &edits(json!([{ "key": LIMIT, "value": 5 }]))).unwrap();
    assert_eq!(state["values"][LIMIT], 5);
    let settings = store.load().unwrap();
    assert!(!settings.relay_common_config_contents.contains("multi_agent_v2"));
    for id in ["a", "b"] {
        let relay = settings.relay_profiles.iter().find(|item| item.id == id).unwrap();
        apply_relay_profile_to_home_with_switch_rules(home.path(), relay, &settings.relay_common_config_contents).unwrap();
        let live = std::fs::read_to_string(home.path().join("config.toml")).unwrap();
        let doc = live.parse::<toml_edit::DocumentMut>().unwrap();
        assert_eq!(doc["agents"]["max_concurrent_threads_per_session"].as_integer(), Some(5), "{live}");
        assert!(!live.contains("max_threads"), "{live}");
        assert!(!live.contains("[features.multi_agent_v2]"), "{live}");
    }

    let state = write(&store, &edits(json!([{ "key": LIMIT, "value": null }]))).unwrap();
    assert_eq!(state["values"][LIMIT], Value::Null);
    let settings = store.load().unwrap();
    assert!(!settings.relay_common_config_contents.contains("agents"));
    assert!(settings.relay_profiles[1].config_contents.contains("max_depth = 2"), "用户自己的键不动");
}

#[test]
fn subagent_limit_keeps_a_handwritten_v2_total_in_step() {
    let common = "[features.multi_agent_v2]\nenabled = true\nmax_concurrent_threads_per_session = 3\n";
    let (_temp, store) = store_with(common, vec![profile("a", "glm-5.2", "")]);
    write(&store, &edits(json!([{ "key": LIMIT, "value": 5 }]))).unwrap();
    let common = store.load().unwrap().relay_common_config_contents;
    assert!(common.contains("max_concurrent_threads_per_session = 6"), "v2 的数值含主代理：{common}");
    write(&store, &edits(json!([{ "key": LIMIT, "value": null }]))).unwrap();
    let common = store.load().unwrap().relay_common_config_contents;
    assert!(!common.contains("max_concurrent"), "{common}");
    assert!(common.contains("enabled = true"), "{common}");

    for bad in [json!(0), json!(1001), json!("5")] {
        assert!(write(&store, &edits(json!([{ "key": LIMIT, "value": bad }]))).is_err());
    }
}

#[test]
fn subagent_limit_clear_forgets_matching_v2_and_legacy_snapshot_copies() {
    let common = concat!(
        "[agents]\n",
        "max_concurrent_threads_per_session = 5\n",
        "max_threads = 5\n\n",
        "[features.multi_agent_v2]\n",
        "enabled = true\n",
        "max_concurrent_threads_per_session = 6\n",
    );
    let matching_extra = concat!(
        "[agents]\n",
        "max_concurrent_threads_per_session = 5\n",
        "max_threads = 5\n",
        "max_depth = 2\n\n",
        "[features.multi_agent_v2]\n",
        "enabled = true\n",
        "max_concurrent_threads_per_session = 6\n",
    );
    let override_extra = concat!(
        "[agents]\n",
        "max_threads = 9\n\n",
        "[features.multi_agent_v2]\n",
        "enabled = true\n",
        "max_concurrent_threads_per_session = 10\n",
    );
    let mut own = profile("own", "glm-5.2", matching_extra);
    own.use_common_config = false;
    let (_temp, store) = store_with(
        common,
        vec![
            profile("a", "glm-5.2", ""),
            profile("b", "kimi-k3", matching_extra),
            profile("c", "qwen-4", override_extra),
            own,
        ],
    );

    let state = write(&store, &edits(json!([{ "key": LIMIT, "value": null }]))).unwrap();
    assert_eq!(state["values"][LIMIT], Value::Null);

    let settings = store.load().unwrap();
    let snapshot = |id: &str| {
        settings
            .relay_profiles
            .iter()
            .find(|item| item.id == id)
            .unwrap()
            .config_contents
            .clone()
    };

    let snap_b = snapshot("b");
    assert!(!snap_b.contains("max_concurrent_threads_per_session"), "应清掉同值新键与 v2 副本：{snap_b}");
    assert!(!snap_b.contains("max_threads"), "应清掉同值旧版 max_threads 副本：{snap_b}");
    assert!(snap_b.contains("max_depth = 2"), "应保留用户自定义 agents 键：{snap_b}");
    assert!(snap_b.contains("enabled = true"), "应保留 v2 的其他键：{snap_b}");

    let snap_c = snapshot("c");
    assert!(snap_c.contains("max_threads = 9"), "应保留 c 的独立 max_threads 覆写：{snap_c}");
    assert!(
        snap_c.contains("max_concurrent_threads_per_session = 10"),
        "应保留 c 的独立 v2 覆写：{snap_c}"
    );

    let snap_own = snapshot("own");
    assert!(snap_own.contains("max_threads = 5"), "未套用通用配置的供应商不动：{snap_own}");
    assert!(
        snap_own.contains("max_concurrent_threads_per_session = 6"),
        "未套用通用配置的供应商 v2 不动：{snap_own}"
    );

    let home = tempfile::tempdir().unwrap();
    let b = settings.relay_profiles.iter().find(|item| item.id == "b").unwrap();
    apply_relay_profile_to_home_with_switch_rules(home.path(), b, &settings.relay_common_config_contents)
        .unwrap();
    let live = std::fs::read_to_string(home.path().join("config.toml")).unwrap();
    assert!(!live.contains("max_concurrent_threads_per_session"), "切回 b 后不应复活子代理并发数：{live}");
    assert!(!live.contains("max_threads"), "切回 b 后不应复活旧版 max_threads：{live}");
    assert!(live.contains("max_depth = 2"), "{live}");
    assert!(live.contains("enabled = true"), "{live}");
}

#[test]
fn full_template_edits_clear_matching_v2_and_legacy_subagent_copies() {
    let common = concat!(
        "[agents]\n",
        "max_concurrent_threads_per_session = 5\n",
        "max_threads = 5\n\n",
        "[features.multi_agent_v2]\n",
        "enabled = true\n",
        "max_concurrent_threads_per_session = 6\n",
    );
    let copy_extra = concat!(
        "[agents]\n",
        "max_concurrent_threads_per_session = 5\n",
        "max_threads = 5\n\n",
        "[features.multi_agent_v2]\n",
        "enabled = true\n",
        "max_concurrent_threads_per_session = 6\n",
    );
    let override_extra = concat!(
        "[agents]\n",
        "max_threads = 9\n\n",
        "[features.multi_agent_v2]\n",
        "enabled = true\n",
        "max_concurrent_threads_per_session = 10\n",
    );
    let mut own = profile("own", "glm-5.2", copy_extra);
    own.use_common_config = false;
    let (_temp, store) = store_with(
        common,
        vec![
            profile("copy", "kimi-k3", copy_extra),
            profile("override", "qwen-4", override_extra),
            own,
        ],
    );

    let mut settings = store.load().unwrap();
    let draft = "[features.multi_agent_v2]\nenabled = true\n";
    forget_changed_template_copies(&mut settings, &draft.parse().unwrap());

    let snapshot = |id: &str| {
        &settings
            .relay_profiles
            .iter()
            .find(|item| item.id == id)
            .unwrap()
            .config_contents
    };
    assert!(!snapshot("copy").contains("max_concurrent_threads_per_session"), "{}", snapshot("copy"));
    assert!(!snapshot("copy").contains("max_threads"), "{}", snapshot("copy"));
    assert!(!snapshot("copy").contains("[agents]"), "{}", snapshot("copy"));
    assert!(snapshot("copy").contains("enabled = true"), "{}", snapshot("copy"));
    assert!(snapshot("override").contains("max_threads = 9"), "{}", snapshot("override"));
    assert!(
        snapshot("override").contains("max_concurrent_threads_per_session = 10"),
        "{}",
        snapshot("override")
    );
    assert!(snapshot("own").contains("max_threads = 5"), "{}", snapshot("own"));
    assert!(
        snapshot("own").contains("max_concurrent_threads_per_session = 6"),
        "{}",
        snapshot("own")
    );
}
