//! 通用 Agent（`gateway::agents` 规格表）的接入与还原：每条规格都过一遍「接入 → 配置指向网关 → 断开 → 一字不差还原」。

use codex_plus_core::gateway::agents::{self, AgentEnv};
use codex_plus_core::gateway::apply::{
    ApplyContext, ProviderInput, create_provider, disable_binding, enable_binding,
};
use codex_plus_core::gateway::store::{AgentBinding, GatewayStore};
use codex_plus_core::settings::{BackendSettings, RelayProtocol};
use codex_plus_core::tools::ToolId;

struct Fixture {
    _temp: tempfile::TempDir,
    ctx: ApplyContext,
    home: std::path::PathBuf,
}

fn fixture() -> Fixture {
    let temp = tempfile::tempdir().unwrap();
    let state = temp.path().join("state");
    let home = temp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let ctx = ApplyContext {
        gateway: GatewayStore::at(state.join("gateway.json")),
        claude: codex_plus_core::tools::claude::ClaudeContext {
            store_path: state.join("claude-providers.json"),
            claude_home: temp.path().join("claude"),
            backup_root: state.join("backups"),
        },
        grok_home: temp.path().join("grok"),
        codex_home: temp.path().join("codex"),
        settings: codex_plus_core::settings::SettingsStore::new(state.join("settings.json")),
        backup_root: state.join("backups"),
        port: 57321,
        agent_env: AgentEnv::at(&home),
    };
    create_provider(
        &ctx.gateway,
        &ProviderInput {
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
        },
        "preset:deepseek",
        None,
    )
    .unwrap();
    Fixture {
        _temp: temp,
        ctx,
        home,
    }
}

fn binding() -> AgentBinding {
    AgentBinding {
        model: "deepseek-v4-pro".into(),
        context_window: Some(128_000),
        ..AgentBinding::default()
    }
}

/// 目录下全部文件的 (相对路径, 内容)。
fn snapshot(root: &std::path::Path) -> Vec<(String, Vec<u8>)> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else {
                let relative = path.strip_prefix(root).unwrap().to_string_lossy().to_string();
                out.push((relative, std::fs::read(&path).unwrap()));
            }
        }
    }
    out.sort();
    out
}

#[test]
fn editor_preserves_user_fields_through_gateway_refresh_and_disconnect() {
    use agents::editor::config;
    for (id, first, changed, forbidden) in [
        (
            "pi", r#"{"theme":"light"}"#, r#"{"theme":"dark"}"#,
            r#"{"defaultProvider":"override"}"#,
        ),
        (
            "opencode", r#"{"autoupdate":false}"#, r#"{"autoupdate":true}"#,
            r#"{"provider":"override"}"#,
        ),
        (
            "jcode", "theme = 'light'", "theme = 'dark'",
            "model = 'override'",
        ),
    ] {
        let fixture = fixture();
        let ctx = &fixture.ctx;
        let agent = ToolId::Unknown(id.to_owned());
        let spec = agents::spec(id).unwrap();
        let path = (spec.config_path)(&ctx.agent_env);
        let initial = config(ctx, id, None).unwrap();
        let saved = config(ctx, id, Some((&initial.snapshot, first))).unwrap();
        enable_binding(ctx, &agent, binding()).unwrap();
        let before = std::fs::read(&path).unwrap();
        assert!(config(ctx, id, Some((&saved.snapshot, forbidden))).is_err(), "{id}");
        assert_eq!(std::fs::read(&path).unwrap(), before);
        let bindings = ctx.gateway.load().unwrap().bindings;
        let edited = config(ctx, id, Some((&saved.snapshot, changed))).unwrap();
        assert!(config(ctx, id, Some((&saved.snapshot, first))).is_err(), "{id}: stale snapshot");
        assert_eq!(ctx.gateway.load().unwrap().bindings, bindings);
        codex_plus_core::gateway::apply::refresh_enabled(ctx).unwrap();
        assert!(agents::connect::points_at_gateway(ctx, spec), "{id}");
        assert_eq!(config(ctx, id, None).unwrap().snapshot.contents, edited.snapshot.contents, "{id}");
        disable_binding(ctx, &BackendSettings::default(), &agent).unwrap();
        assert_eq!(config(ctx, id, None).unwrap().snapshot.contents, edited.snapshot.contents, "{id}");
    }
}

#[test]
fn editor_shows_resolved_read_only_sources_without_granting_writes() {
    use agents::editor::config;
    for (id, initial) in [
        ("hermes", "display:\n  skin: dark\n"),
        ("omp", "theme: dark\n"),
        ("openclaw", "{theme:'dark',}"),
        ("openchamber", r#"{"version":1,"fields":{"theme":{"value":"dark","updatedAt":1}}}"#),
        ("stepcode", "theme = 'dark'\n"),
        ("jetbrains-air", r#"{"agent_servers":{}}"#),
    ] {
        let fixture = fixture();
        let ctx = &fixture.ctx;
        let resolved = (agents::spec(id).unwrap().config_path)(&ctx.agent_env);
        let dir = resolved.parent().unwrap();
        std::fs::create_dir_all(dir).unwrap();
        let path = match id {
            "hermes" => {
                std::fs::write(dir.join("active_profile"), "work\n").unwrap();
                dir.join("profiles/work/config.yaml")
            }
            "omp" => dir.join("config.yaml"),
            _ => resolved,
        };
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, initial).unwrap();
        let view = config(ctx, id, None).unwrap();
        assert_eq!(std::path::Path::new(&view.snapshot.source), path, "{id}");
        assert!(!view.editable && view.snapshot.contents.is_empty(), "{id}");
        assert!(
            config(ctx, id, Some((&view.snapshot, "{}"))).is_err(),
            "{id}"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), initial);
        if id == "jetbrains-air" {
            assert!(!path.with_file_name("codexplus-opencode.json").exists());
        }
    }
}

#[test]
fn editor_vscode_writes_only_default_user_settings() {
    use agents::editor::config;
    let fixture = fixture();
    let ctx = &fixture.ctx;
    for id in ["vscode", "vscode-insiders", "vscodium"] {
        let models = (agents::spec(id).unwrap().config_path)(&ctx.agent_env);
        let user_dir = models.parent().unwrap();
        let default_settings = user_dir.join("settings.json");
        let profile_settings = user_dir.join("profiles/work/settings.json");
        let initial = r#"{"editor.fontSize":12}"#;
        std::fs::create_dir_all(profile_settings.parent().unwrap()).unwrap();
        std::fs::write(&profile_settings, initial).unwrap();
        std::fs::write(&default_settings, initial).unwrap();
        let before = config(ctx, id, None).unwrap();
        assert!(before.snapshot.source.contains("默认 User/settings.json"));
        assert!(
            before
                .snapshot
                .source
                .contains(default_settings.to_str().unwrap())
        );
        config(
            ctx,
            id,
            Some((&before.snapshot, r#"{"editor.fontSize":16}"#)),
        )
        .unwrap();
        let saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(default_settings).unwrap()).unwrap();
        assert_eq!(saved["editor.fontSize"], 16);
        assert_eq!(std::fs::read_to_string(profile_settings).unwrap(), initial);
        assert!(!models.exists());
    }
}

#[test]
fn editor_opens_supported_adapters_without_connecting_or_creating_files() {
    let fixture = fixture();
    let before = snapshot(&fixture.home);
    let ctx = &fixture.ctx;
    let bindings = ctx.gateway.load().unwrap().bindings;
    assert!(agents::editor::config(ctx, "codex", None).is_err());
    let revision = ctx.settings.revision().unwrap();
    let codex = agents::editor::ConfigSnapshot { source: String::new(), contents: String::new() };
    assert!(agents::editor::config(ctx, "codex", Some((&codex, "personality = 'friendly'"))).is_err());
    assert_eq!(ctx.settings.revision().unwrap(), revision);
    for id in agents::all().iter().map(|spec| spec.id).chain([
        "claude",
        "grok",
        "claude-desktop-local",
    ]) {
        let view =
            agents::editor::config(ctx, id, None).unwrap_or_else(|error| panic!("{id}: {error:#}"));
        assert!(!view.snapshot.source.is_empty(), "{id}");
    }
    assert_eq!(bindings, ctx.gateway.load().unwrap().bindings);
    assert_eq!(before, snapshot(&fixture.home));
}

#[test]
fn editor_preserves_siblings_and_rejects_ambiguous_drafts() {
    use agents::editor::config;
    let fixture = fixture();
    let ctx = &fixture.ctx;
    for (id, original, updated, draft, invalid) in [
        (
            "jcode",
            "[display]\ntheme  =  'dark' # mine\n[provider]\nname = 'mine'\n",
            "[display]\ntheme  =  \"light\" # mine\n[provider]\nname = 'mine'\n",
            "theme = 'light' # draft only",
            "theme = 'a'\ntheme = 'b'",
        ),
        (
            "gemini-cli",
            "{\r\n  // mine\r\n  \"ui\": {\"theme\": \"dark\", \"other\": [1, 2,],},\r\n}\r\n",
            "{\r\n  // mine\r\n  \"ui\": {\"theme\": \"light\", \"other\": [1, 2,],},\r\n}\r\n",
            "{/* draft */ \"theme\": \"light\",}",
            "{\"theme\":\"a\",\"theme\":\"b\"}",
        ),
    ] {
        let path = (agents::spec(id).unwrap().config_path)(&ctx.agent_env);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, original).unwrap();
        let view = config(ctx, id, None).unwrap();
        assert!(
            !view.snapshot.contents.contains("mine") && view.snapshot.contents.contains("dark")
        );
        assert!(config(ctx, id, Some((&view.snapshot, invalid))).is_err());
        if id == "gemini-cli" {
            assert!(config(ctx, id, Some((&view.snapshot, "// no object"))).is_err());
            assert!(config(ctx, id, Some((&view.snapshot, "{} /* unclosed"))).is_err());
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        let saved = config(ctx, id, Some((&view.snapshot, draft))).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), updated);
        assert_eq!(
            config(ctx, id, None).unwrap().snapshot.contents,
            saved.snapshot.contents
        );
    }
}

#[test]
fn every_generic_agent_connects_and_restores_exactly() {
    for spec in agents::all() {
        let fixture = fixture();
        let ctx = &fixture.ctx;
        let agent = ToolId::Unknown(spec.id.to_string());
        let before = snapshot(&fixture.home);

        enable_binding(ctx, &agent, binding())
            .unwrap_or_else(|error| panic!("{} 接入失败：{error:#}", spec.id));
        assert!(
            agents::connect::points_at_gateway(ctx, spec),
            "{} 接入后配置里找不到 /gw/{}",
            spec.id,
            spec.id
        );
        assert!(
            codex_plus_core::gateway::drift::check(ctx, &agent).is_none(),
            "{} 刚接入就报配置被改",
            spec.id
        );
        // 再写一次（模型列表变化时会重写）也不能出错。
        enable_binding(ctx, &agent, binding())
            .unwrap_or_else(|error| panic!("{} 重写失败：{error:#}", spec.id));

        disable_binding(ctx, &BackendSettings::default(), &agent)
            .unwrap_or_else(|error| panic!("{} 断开失败：{error:#}", spec.id));
        assert_eq!(
            snapshot(&fixture.home),
            before,
            "{} 断开后没有还原成接入前的样子",
            spec.id
        );
        assert!(!agents::connect::recorded(ctx, spec));
    }
}

#[test]
fn opencode_keeps_user_edits_made_while_connected() {
    let fixture = fixture();
    let ctx = &fixture.ctx;
    let spec = agents::spec("opencode").unwrap();
    let path = (spec.config_path)(&ctx.agent_env);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let original = "{\n  // 我的配置\n  \"theme\": \"dark\",\n  \"model\": \"anthropic/x\"\n}\n";
    std::fs::write(&path, original).unwrap();
    let agent = ToolId::Unknown("opencode".into());

    enable_binding(ctx, &agent, binding()).unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("\"codexplus/deepseek-v4-pro\""));
    assert!(text.contains("http://127.0.0.1:57321/gw/opencode/v1"));
    assert!(text.contains("\"theme\": \"dark\""));
    assert!(text.contains("// 我的配置"));

    // 接入期间用户自己加了一项。
    let mut value = agents::files::parse_jsonc(&text).unwrap();
    value["autoupdate"] = serde_json::json!(false);
    std::fs::write(&path, serde_json::to_string_pretty(&value).unwrap()).unwrap();

    disable_binding(ctx, &BackendSettings::default(), &agent).unwrap();
    let restored =
        agents::files::parse_jsonc(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(restored["model"], "anthropic/x");
    assert_eq!(restored["autoupdate"], false);
    assert!(restored.get("provider").is_none());
    assert!(restored.get("small_model").is_none());
}

#[test]
fn drift_reported_when_config_rewritten_elsewhere() {
    let fixture = fixture();
    let ctx = &fixture.ctx;
    let spec = agents::spec("opencode").unwrap();
    let agent = ToolId::Unknown("opencode".into());
    enable_binding(ctx, &agent, binding()).unwrap();
    std::fs::write((spec.config_path)(&ctx.agent_env), "{\"model\":\"other/x\"}").unwrap();
    assert!(codex_plus_core::gateway::drift::check(ctx, &agent).is_some());
    // 被接管时断开：不写 Agent 的文件，只丢掉存档。
    disable_binding(ctx, &BackendSettings::default(), &agent).unwrap();
    assert_eq!(
        std::fs::read_to_string((spec.config_path)(&ctx.agent_env)).unwrap(),
        "{\"model\":\"other/x\"}"
    );
    assert!(!agents::connect::recorded(ctx, spec));
}

#[test]
fn vscode_disconnect_keeps_user_model_groups_changed_while_connected() {
    use codex_plus_core::gateway::agents::files::{AgentStash, FileFormat, parse_jsonc};
    use serde_json::json;

    for id in ["vscode", "vscode-insiders", "vscodium"] {
        for existed in [true, false] {
            let fixture = fixture();
            let ctx = &fixture.ctx;
            let spec = agents::spec(id).unwrap();
            let path = (spec.config_path)(&ctx.agent_env);
            let agent = ToolId::Unknown(id.into());
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let previous_ours =
                json!({"name": "codexplus", "vendor": "customoai", "models": ["old"]});
            if existed {
                std::fs::write(
                    &path,
                    json!([
                        {"name": "edit-me", "vendor": "customendpoint", "models": ["old"]},
                        previous_ours,
                        {"name": "delete-me", "vendor": "customendpoint", "models": []}
                    ])
                    .to_string(),
                )
                .unwrap();
            }
            enable_binding(ctx, &agent, binding()).unwrap();
            let mut groups = parse_jsonc(&std::fs::read_to_string(&path).unwrap())
                .unwrap()
                .as_array()
                .unwrap()
                .clone();
            groups.retain(|group| group["name"] != "delete-me");
            for group in &mut groups {
                if group["name"] == "edit-me" {
                    group["models"] = json!(["new"]);
                }
            }
            let added = json!({"name": "new-group", "vendor": "customendpoint", "models": ["new"]});
            let same_name = json!({"name": "codexplus", "vendor": "another-vendor", "models": []});
            groups.push(added.clone());
            groups.push(same_name.clone());
            std::fs::write(&path, serde_json::to_string(&groups).unwrap()).unwrap();

            // 重写模型列表不能把用户新增内容变成接入前快照，旧版 Raw 存档也要能安全断开。
            enable_binding(ctx, &agent, binding()).unwrap();
            let saved: AgentStash = codex_plus_core::gateway::restore::load_stash(
                &agents::connect::stash_path(ctx, id),
            )
            .unwrap();
            assert_eq!(saved.files[&path].format, FileFormat::Raw);
            disable_binding(ctx, &BackendSettings::default(), &agent).unwrap();
            let restored = parse_jsonc(&std::fs::read_to_string(&path).unwrap()).unwrap();
            let expected = if existed {
                json!([
                    {"name": "edit-me", "vendor": "customendpoint", "models": ["new"]},
                    previous_ours,
                    added,
                    same_name
                ])
            } else {
                json!([added, same_name])
            };
            assert_eq!(restored, expected, "{id}, existed={existed}");
        }
    }
}

#[test]
fn vscode_disconnect_restores_unchanged_models_file_verbatim() {
    let fixture = fixture();
    let ctx = &fixture.ctx;
    let spec = agents::spec("vscode").unwrap();
    let path = (spec.config_path)(&ctx.agent_env);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let original = "[\n  // 用户的模型\n  {\"name\":\"mine\",\"vendor\":\"customendpoint\",\"models\":[]},\n  {\"name\":\"codexplus\",\"vendor\":\"customoai\",\"models\":[\"old\"]},\n]\n";
    std::fs::write(&path, original).unwrap();
    let agent = ToolId::Unknown("vscode".into());
    enable_binding(ctx, &agent, binding()).unwrap();
    enable_binding(ctx, &agent, binding()).unwrap();
    disable_binding(ctx, &BackendSettings::default(), &agent).unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
}

#[test]
fn buddy_disconnect_keeps_user_models_changed_while_connected() {
    use codex_plus_core::gateway::agents::files::{AgentStash, FileFormat, parse_jsonc};
    use serde_json::json;

    for id in ["workbuddy", "workbuddy-ai", "codebuddy"] {
        for bare_array in [true, false] {
            let fixture = fixture();
            let ctx = &fixture.ctx;
            let spec = agents::spec(id).unwrap();
            let path = (spec.config_path)(&ctx.agent_env);
            let agent = ToolId::Unknown(id.into());
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let previous_ours = json!({"id": "old-gateway", "vendor": "codexplus"});
            let original_models = json!([
                {"id": "mine", "vendor": "other", "name": "old"},
                previous_ours,
                {"id": "delete-me", "vendor": "other"}
            ]);
            let original = if bare_array {
                original_models
            } else {
                json!({
                    "models": original_models,
                    "availableModels": ["mine", "delete-me"],
                    "theme": "old"
                })
            };
            std::fs::write(&path, original.to_string()).unwrap();
            enable_binding(ctx, &agent, binding()).unwrap();
            let mut value = parse_jsonc(&std::fs::read_to_string(&path).unwrap()).unwrap();
            let models = if bare_array { &mut value } else { &mut value["models"] }
                .as_array_mut()
                .unwrap();
            models.retain(|model| model["id"] != "delete-me");
            models.iter_mut().find(|model| model["id"] == "mine").unwrap()["name"] =
                json!("edited");
            let added = json!({"id": "new-model", "vendor": "other"});
            // 其它供应商同名的模型与其白名单都不归网关所有。
            let same_id = json!({"id": "deepseek-v4-flash", "vendor": "other"});
            models.push(added.clone());
            models.push(same_id.clone());
            if !bare_array {
                value["availableModels"]
                    .as_array_mut()
                    .unwrap()
                    .retain(|id| id != "delete-me");
                value["availableModels"].as_array_mut().unwrap().push(json!("new-model"));
                value["theme"] = json!("edited");
            }
            std::fs::write(&path, value.to_string()).unwrap();

            enable_binding(ctx, &agent, binding()).unwrap();
            let saved: AgentStash = codex_plus_core::gateway::restore::load_stash(
                &agents::connect::stash_path(ctx, id),
            )
            .unwrap();
            assert_eq!(
                saved.files[&path].format,
                if bare_array { FileFormat::Raw } else { FileFormat::Json }
            );
            disable_binding(ctx, &BackendSettings::default(), &agent).unwrap();
            let restored = parse_jsonc(&std::fs::read_to_string(&path).unwrap()).unwrap();
            let expected_models = json!([
                {"id": "mine", "vendor": "other", "name": "edited"},
                previous_ours,
                added,
                same_id
            ]);
            let expected = if bare_array {
                expected_models
            } else {
                json!({
                    "models": expected_models,
                    "availableModels": ["mine", "deepseek-v4-flash", "new-model"],
                    "theme": "edited"
                })
            };
            assert_eq!(restored, expected, "{id}, bare_array={bare_array}");
        }
    }
}

#[test]
fn buddy_disconnect_keeps_user_settings_in_new_models_file() {
    use codex_plus_core::gateway::agents::files::parse_jsonc;
    use serde_json::json;

    let fixture = fixture();
    let ctx = &fixture.ctx;
    let spec = agents::spec("workbuddy").unwrap();
    let path = (spec.config_path)(&ctx.agent_env);
    let agent = ToolId::Unknown("workbuddy".into());
    enable_binding(ctx, &agent, binding()).unwrap();
    let mut value = parse_jsonc(&std::fs::read_to_string(&path).unwrap()).unwrap();
    let added = json!({"id": "mine", "vendor": "other"});
    value["models"].as_array_mut().unwrap().push(added.clone());
    value["selectedModel"] = json!("mine");
    // 接入时没有改过的白名单，断开不能猜测其中哪些是用户写入的。
    value["availableModels"] = json!(["mine", "deepseek-v4-flash"]);
    std::fs::write(&path, value.to_string()).unwrap();
    disable_binding(ctx, &BackendSettings::default(), &agent).unwrap();
    let restored = parse_jsonc(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(
        restored,
        json!({
            "models": [added],
            "selectedModel": "mine",
            "availableModels": ["mine", "deepseek-v4-flash"]
        })
    );
}

#[test]
fn buddy_disconnect_restores_unchanged_models_file_verbatim() {
    for original in [
        "[\n  // 用户的模型\n  {\"id\":\"mine\",\"vendor\":\"other\"},\n  {\"id\":\"old-gateway\",\"vendor\":\"codexplus\"},\n]",
        "{\n  // 用户的模型\n  \"models\":[{\"id\":\"mine\",\"vendor\":\"other\"}],\n  \"availableModels\":[\"mine\"],\n}",
        "{}",
    ] {
        let fixture = fixture();
        let ctx = &fixture.ctx;
        let spec = agents::spec("workbuddy").unwrap();
        let path = (spec.config_path)(&ctx.agent_env);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, original).unwrap();
        let agent = ToolId::Unknown("workbuddy".into());
        enable_binding(ctx, &agent, binding()).unwrap();
        enable_binding(ctx, &agent, binding()).unwrap();
        disable_binding(ctx, &BackendSettings::default(), &agent).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    }
}

#[test]
fn buddy_disconnect_keeps_all_other_models_deleted() {
    use codex_plus_core::gateway::agents::files::parse_jsonc;
    use serde_json::json;

    let fixture = fixture();
    let ctx = &fixture.ctx;
    let spec = agents::spec("workbuddy").unwrap();
    let path = (spec.config_path)(&ctx.agent_env);
    let agent = ToolId::Unknown("workbuddy".into());
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, r#"{"models":[{"id":"mine","vendor":"other"}]}"#).unwrap();
    enable_binding(ctx, &agent, binding()).unwrap();
    let mut value = parse_jsonc(&std::fs::read_to_string(&path).unwrap()).unwrap();
    value["models"]
        .as_array_mut()
        .unwrap()
        .retain(|model| model["vendor"] == "codexplus");
    std::fs::write(&path, value.to_string()).unwrap();
    disable_binding(ctx, &BackendSettings::default(), &agent).unwrap();
    let restored = parse_jsonc(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(restored, json!({"models": []}));
}

#[test]
fn dsh_disconnect_keeps_user_patch_changes() {
    let fixture = fixture();
    let ctx = &fixture.ctx;
    let spec = agents::spec("dsh").unwrap();
    let path = (spec.config_path)(&ctx.agent_env);
    let agent = ToolId::Unknown("dsh".into());
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, "- id: mine\n  config:\n    value: old\n").unwrap();
    enable_binding(ctx, &agent, binding()).unwrap();
    let current = std::fs::read_to_string(&path).unwrap().replace("value: old", "value: edited");
    let added = "- id: new-patch\n  config:\n    enabled: true\n";
    std::fs::write(&path, format!("{current}{added}")).unwrap();
    enable_binding(ctx, &agent, binding()).unwrap();
    disable_binding(ctx, &BackendSettings::default(), &agent).unwrap();
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        format!("- id: mine\n  config:\n    value: edited\n{added}")
    );
}

#[test]
fn dsh_disconnect_repairs_only_a_provably_missing_final_marker() {
    let fixture = fixture();
    let ctx = &fixture.ctx;
    let spec = agents::spec("dsh").unwrap();
    let path = (spec.config_path)(&ctx.agent_env);
    let agent = ToolId::Unknown("dsh".into());
    let original = "# custom\r\n- id: mine\r\n  config:\r\n    value: saved\r\n";
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, original).unwrap();
    enable_binding(ctx, &agent, binding()).unwrap();
    let stored = std::fs::read_to_string(&path).unwrap();
    let truncated = stored.strip_suffix("# <<< codex-plus-gateway\n").unwrap();
    let env_path = path.with_file_name(".env");
    let connected_env = std::fs::read(&env_path).unwrap();

    // 用户改动过内容时，不猜测缺失标记的边界，更不能还原一整份旧文件。
    let edited = format!("{truncated}- id: new-patch\n  config:\n    enabled: true\n");
    std::fs::write(&path, &edited).unwrap();
    assert!(disable_binding(ctx, &BackendSettings::default(), &agent).is_err());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), edited);
    assert!(std::fs::read(&env_path).is_ok_and(|contents| contents == connected_env));

    // 只有补齐唯一末行即可逐字节匹配上次写入指纹时才可还原。
    std::fs::write(&path, truncated).unwrap();
    disable_binding(ctx, &BackendSettings::default(), &agent).unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
}

#[test]
fn dsh_disconnect_after_reconnecting_with_a_preexisting_broken_block() {
    let fixture = fixture();
    let ctx = &fixture.ctx;
    let spec = agents::spec("dsh").unwrap();
    let path = (spec.config_path)(&ctx.agent_env);
    let agent = ToolId::Unknown("dsh".into());
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let user = "# >>> codex-plus-gateway-notes\n- id: user-entry\n";
    let partial = "# >>> codex-plus-gateway\n- id: llm-pi-ai\n  config:\n    model: old\n";
    let tail = "- id: unchanged\n  config:\n    usage: compact\n";
    std::fs::write(&path, format!("{user}{partial}{tail}")).unwrap();
    enable_binding(ctx, &agent, binding()).unwrap();
    let refreshed = std::fs::read_to_string(&path).unwrap();
    assert!(refreshed.starts_with(&format!("{user}{tail}")));
    let added = "- id: new-user-entry\n";
    std::fs::write(&path, format!("{refreshed}{added}")).unwrap();
    disable_binding(ctx, &BackendSettings::default(), &agent).unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), format!("{user}{tail}{added}"));
}

#[test]
fn dsh_refresh_retains_user_patches_between_a_broken_and_a_complete_block() {
    let fixture = fixture();
    let ctx = &fixture.ctx;
    let spec = agents::spec("dsh").unwrap();
    let path = (spec.config_path)(&ctx.agent_env);
    let agent = ToolId::Unknown("dsh".into());
    let original = "- id: first\n  config:\n    a: 1\n";
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, original).unwrap();
    enable_binding(ctx, &agent, binding()).unwrap();
    let stored = std::fs::read_to_string(&path).unwrap();
    let block = stored.strip_prefix(original).unwrap();
    let partial = block.strip_suffix("# <<< codex-plus-gateway\n").unwrap();
    let middle = "- id: keep\n  config:\n    color: blue\n";
    let last = "- id: final\n";
    let mixed = format!("{original}{partial}{middle}{block}{last}");
    std::fs::write(&path, &mixed).unwrap();
    enable_binding(ctx, &agent, binding()).unwrap();
    let refreshed = std::fs::read_to_string(&path).unwrap();
    assert!(refreshed.starts_with(&format!("{original}{middle}{last}")));
    assert_eq!(refreshed.matches("# >>> codex-plus-gateway").count(), 1);
    assert_eq!(refreshed.matches("# <<< codex-plus-gateway").count(), 1);
    disable_binding(ctx, &BackendSettings::default(), &agent).unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), format!("{original}{middle}{last}"));
}

#[test]
fn dsh_cordis_patch_disambiguates_same_named_group_and_bare_model_on_disk() {
    use codex_plus_core::gateway::apply::{GroupInput, save_group};
    use codex_plus_core::gateway::store::{GroupMember, GroupMode, GroupSticky};

    let fixture = fixture();
    let ctx = &fixture.ctx;
    create_provider(
        &ctx.gateway,
        &ProviderInput {
            name: "Zhipu".into(),
            base_url: "https://api.zhipu.test/v1".into(),
            protocol: RelayProtocol::ChatCompletions,
            keys: vec!["sk-zp".into()],
            model: "glm-5.3-flash".into(),
            model_list: "glm-5.3-flash".into(),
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
        "preset:zhipu",
        None,
    )
    .unwrap();
    let pool = ctx.gateway.load().unwrap().providers;
    let zhipu_id = pool.iter().find(|p| p.relay.name == "Zhipu").unwrap().relay.id.clone();
    save_group(
        &ctx.gateway,
        &GroupInput {
            id: "glm-5.3-flash".into(),
            name: "GLM-5.3-Flash".into(),
            mode: GroupMode::InOrder,
            sticky: GroupSticky::Cache,
            members: vec![GroupMember {
                model: format!("{zhipu_id}/glm-5.3-flash"),
                weight: 1,
            }],
            disabled: None,
            hide_members: false,
            pick: String::new(),
            image_input_model: None,
            shared_with: None,
        },
    )
    .unwrap();

    let spec = agents::spec("dsh").unwrap();
    let path = (spec.config_path)(&ctx.agent_env);
    let agent = ToolId::Unknown("dsh".into());
    enable_binding(
        ctx,
        &agent,
        AgentBinding {
            model: "group/glm-5.3-flash".into(),
            context_window: Some(128_000),
            ..AgentBinding::default()
        },
    )
    .unwrap();

    let content = std::fs::read_to_string(&path).unwrap();
    assert!(
        content.contains("id: \"group/glm-5.3-flash\""),
        "应写入路由组条目：{content}"
    );
    assert!(
        content.contains("id: \"glm-5.3-flash\""),
        "应写入裸模型条目：{content}"
    );
    assert!(
        content.contains("name: \"GLM-5.3-Flash（模型组）\""),
        "路由组应带模型组后缀：{content}"
    );
    // 解析磁盘上所有 models 条目的 name: 行，确保不存在同名路由导致 dsh 启动报错。
    let names: Vec<String> = content
        .lines()
        .filter_map(|line| line.trim().strip_prefix("name:").map(|s| s.trim().trim_matches('"').to_string()))
        .filter(|name| !name.starts_with("@deepseek-ai/"))
        .collect();
    assert!(names.len() >= 2, "应写出至少两条模型路由：{content}");
    let unique: std::collections::HashSet<&String> = names.iter().collect();
    assert_eq!(
        unique.len(),
        names.len(),
        "cordis.patch.yml 里不应有重复的路由 name：{names:?}\n{content}"
    );

    disable_binding(ctx, &BackendSettings::default(), &agent).unwrap();
    assert!(!path.exists(), "原本不存在时断开后应清理干净");
}

/// 旧版把 JetBrains Air 写进了没有程序会读的 `JetBrains/Air`：启动时还原那边，改写到 `~/.jetbrains`（#4004）。
#[test]
fn jetbrains_air_moves_from_the_legacy_directory_once() {
    use codex_plus_core::gateway::apply::reapply_if_port_changed;
    let fixture = fixture();
    let ctx = &fixture.ctx;
    let agent = ToolId::Unknown("jetbrains-air".to_owned());
    let spec = agents::spec("jetbrains-air").unwrap();
    let current = (spec.config_path)(&ctx.agent_env);
    let current_dir = current.parent().unwrap().to_path_buf();
    let legacy_dir = ctx.agent_env.app_config().join("JetBrains").join("Air");
    let mine = r#"{"agent_servers":{"Mine":{"command":"x"}}}"#;
    std::fs::create_dir_all(&current_dir).unwrap();
    std::fs::write(&current, mine).unwrap();
    enable_binding(ctx, &agent, binding()).unwrap();

    // 造出旧版接入后的现场：文件和存档都在旧目录，新目录只有用户自己的配置。
    std::fs::create_dir_all(&legacy_dir).unwrap();
    for name in ["acp.json", "codexplus-opencode.json"] {
        std::fs::rename(current_dir.join(name), legacy_dir.join(name)).unwrap();
    }
    std::fs::write(&current, mine).unwrap();
    let stash = agents::connect::stash_path(ctx, spec.id);
    let mut saved: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&stash).unwrap()).unwrap();
    let files = saved["files"].as_object_mut().unwrap();
    for (path, record) in std::mem::take(files) {
        let name = std::path::Path::new(&path).file_name().unwrap().to_owned();
        files.insert(legacy_dir.join(name).to_string_lossy().into_owned(), record);
    }
    std::fs::write(&stash, serde_json::to_vec(&saved).unwrap()).unwrap();

    assert_eq!(reapply_if_port_changed(ctx).unwrap(), 1);
    assert_eq!(std::fs::read_to_string(legacy_dir.join("acp.json")).unwrap(), mine);
    assert!(!legacy_dir.join("codexplus-opencode.json").exists());
    let moved: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&current).unwrap()).unwrap();
    assert_eq!(moved["agent_servers"]["Mine"]["command"], "x");
    assert_eq!(moved["agent_servers"]["Codex++"]["args"][0], "acp");
    assert!(agents::connect::points_at_gateway(ctx, spec));
    assert_eq!(reapply_if_port_changed(ctx).unwrap(), 0, "挪过一次就不再改写");

    disable_binding(ctx, &BackendSettings::default(), &agent).unwrap();
    assert_eq!(std::fs::read_to_string(&current).unwrap(), mine);
    assert!(!current_dir.join("codexplus-opencode.json").exists());
}
