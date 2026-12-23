//! 回归测试：
//! 1. Windows 下虚拟账号兼容服务（锁定模式、工作空间设置、wham 用户设置及多开包上下文 SPKI 透传）；
//! 2. macOS / 跨平台 Codex 原生生图工具（`image_gen`）占位头同步、拓展生图供应商保留与 `requires_openai_auth` 漂移自愈。

use std::path::Path;

use codex_plus_core::app_paths::find_bundled_codex_cli;
use codex_plus_core::chatgpt_compat::{ACCOUNT_ID, reply_for};
use codex_plus_core::gateway::apply::{
    ApplyContext, ProviderInput, create_provider, enable_binding, refresh_enabled,
    sync_codex_identity, sync_codex_identity_with_gateway_for_test,
};
use codex_plus_core::gateway::store::{AgentBinding, GatewayProvider, GatewayStore};
use codex_plus_core::packaged_launch::prepare_wrapper_script_with_port_args_and_env;
use codex_plus_core::settings::{BackendSettings, RelayProtocol, SettingsStore};
use codex_plus_core::tools::ToolId;
use codex_plus_core::tools::claude::ClaudeContext;
use serde_json::Value;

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
        settings: SettingsStore::new(state.join("settings.json")),
        backup_root: state.join("backups"),
        port,
        agent_env: codex_plus_core::gateway::agents::AgentEnv::at(temp.path().join("home")),
    };
    Fixture { _temp: temp, ctx }
}

fn base_provider_input(name: &str, model: &str) -> ProviderInput {
    ProviderInput {
        name: name.into(),
        base_url: "https://relay.example.test/v1".into(),
        protocol: RelayProtocol::Responses,
        keys: vec!["sk-relay".into()],
        model: model.into(),
        model_list: model.into(),
        max_output_tokens: None,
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
        custom_headers: None,
    }
}

fn read_codex_config(ctx: &ApplyContext) -> toml::Value {
    let text = std::fs::read_to_string(ctx.codex_home.join("config.toml")).unwrap();
    toml::from_str(&text).unwrap()
}

#[test]
fn packaged_multi_instance_wrapper_forwards_compat_spki_arg_without_duplicates() {
    let temp = tempfile::tempdir().unwrap();
    let state_dir = temp.path().join("state");
    let exe = Path::new(r"C:\Program Files\WindowsApps\OpenAI.Codex_26.1219.0.0_x64__2p2nqsd0c76g0\app\ChatGPT.exe");
    let codex_home = temp.path().join("codex-home");
    let user_data_dir = temp.path().join("user-data");
    let spki_arg = "--ignore-certificate-errors-spki-list=AbCdEf123456==".to_string();
    let extra_args = vec![
        "--user-data-dir".to_string(),
        "/should/not/duplicate".to_string(),
        "--remote-debugging-port=9999".to_string(),
        spki_arg.clone(),
        "--disable-backgrounding-occluded-windows".to_string(),
    ];
    let extra_env = vec![
        ("CODEX_API_BASE_URL", "https://localhost:8000/backend-api".to_string()),
        ("CODEX_CA_CERTIFICATE", r"C:\state\chatgpt-compat-cert.pem".to_string()),
        ("NODE_EXTRA_CA_CERTS", r"C:\state\chatgpt-compat-cert.pem".to_string()),
        ("CODEX_CLI_PATH", r"C:\state\codex-login-proxy\codex.exe".to_string()),
    ];

    let prepared = prepare_wrapper_script_with_port_args_and_env(
        &state_dir,
        exe,
        &codex_home,
        &codex_home,
        &user_data_dir,
        0,
        &[],
        &extra_args,
        &extra_env,
    )
    .unwrap();
    let script = std::fs::read_to_string(&prepared.path).unwrap();
    assert!(
        script.contains(&spki_arg),
        "Windows 打包多开 wrapper 必须透传虚拟账号 SPKI 参数：{script}"
    );
    assert!(
        script.contains("--disable-backgrounding-occluded-windows"),
        "其余附加参数应一并透传：{script}"
    );
    assert!(
        !script.contains("/should/not/duplicate") && !script.contains("--remote-debugging-port=9999"),
        "wrapper 自管参数不应被重复注入：{script}"
    );
    assert!(script.contains("set \"CODEX_API_BASE_URL=https://localhost:8000/backend-api\""));
    assert!(script.contains(r#"set "CODEX_CLI_PATH=C:\state\codex-login-proxy\codex.exe""#));
}

#[test]
fn chatgpt_compat_replies_valid_schemas_for_lockdown_workspace_and_wham_settings() {
    let (_, user_settings) = reply_for("GET", "/backend-api/settings/user");
    assert_eq!(user_settings.status, 200);
    let user_json: Value = serde_json::from_str(&user_settings.body).unwrap();
    assert_eq!(user_json["settings"]["lockdown_mode_enabled"], Value::Bool(false));

    let (_, workspace_settings) = reply_for("GET", &format!("/backend-api/accounts/{ACCOUNT_ID}/settings"));
    assert_eq!(workspace_settings.status, 200);
    let ws_json: Value = serde_json::from_str(&workspace_settings.body).unwrap();
    assert_eq!(ws_json["workspace_id"], ACCOUNT_ID);
    assert!(ws_json["beta_settings"].is_object());

    let (_, wham_settings) = reply_for("GET", "/backend-api/wham/settings/user");
    assert_eq!(wham_settings.status, 200);
    let wham_json: Value = serde_json::from_str(&wham_settings.body).unwrap();
    assert!(wham_json.get("custom_instructions").is_some());
    assert_eq!(wham_json["communication_guide"], "");
    assert_eq!(wham_json["communication_guide_enabled"], Value::Bool(false));
}

#[test]
fn sync_codex_identity_preserves_image_gen_header_for_extension_image_provider() {
    let fixture = fixture(58391);
    let ctx = &fixture.ctx;
    std::fs::create_dir_all(&ctx.codex_home).unwrap();
    let mut seeded = BackendSettings::default();
    seeded.relay_profiles_enabled = true;
    ctx.settings.save(&seeded).unwrap();

    // 主池只有聊天模型，生图模型由拓展供应商提供。
    let (_, chat_id) = create_provider(&ctx.gateway, &base_provider_input("Chat", "gpt-5.5"), "", None).unwrap();
    let binding = AgentBinding {
        enabled: true,
        model: format!("{chat_id}/gpt-5.5"),
        ..AgentBinding::default()
    };
    enable_binding(ctx, &ToolId::Codex, binding).unwrap();

    // 构造带拓展生图供应商的运行期网关视图，模拟启动后 `sync_codex_identity` 同步。
    let mut runtime_gateway = ctx.gateway.load().unwrap();
    let mut ext_relay = runtime_gateway.providers[0].relay.clone();
    ext_relay.id = "ext-image".into();
    ext_relay.name = "Extension Image".into();
    ext_relay.model = "gpt-image-2".into();
    ext_relay.model_list = "gpt-image-2".into();
    runtime_gateway
        .providers
        .push(GatewayProvider::new(ext_relay, "extension:test-ext"));

    assert!(sync_codex_identity_with_gateway_for_test(ctx, &runtime_gateway).unwrap());
    let cfg = read_codex_config(ctx);
    let custom = &cfg["model_providers"]["custom"];
    assert_eq!(custom["requires_openai_auth"].as_bool(), Some(false));
    assert_eq!(
        custom["http_headers"]["x-openai-actor-authorization"].as_str(),
        Some("codex-plus-gateway-image-generation"),
        "拓展生图供应商可用时必须写入 image_gen 占位头"
    );
    // 再次同步应保持幂等，不能把占位头摘掉。
    assert!(!sync_codex_identity_with_gateway_for_test(ctx, &runtime_gateway).unwrap());
}

#[test]
fn sync_codex_identity_repairs_drifted_requires_openai_auth_and_codex_image_toggle() {
    let fixture = fixture(58392);
    let ctx = &fixture.ctx;
    std::fs::create_dir_all(&ctx.codex_home).unwrap();
    let mut seeded = BackendSettings::default();
    seeded.relay_profiles_enabled = true;
    ctx.settings.save(&seeded).unwrap();

    let (_, chat_id) = create_provider(&ctx.gateway, &base_provider_input("Chat", "gpt-5.5"), "", None).unwrap();
    let _ = create_provider(&ctx.gateway, &base_provider_input("Images", "gpt-image-2"), "", None).unwrap();
    let binding = AgentBinding {
        enabled: true,
        model: format!("{chat_id}/gpt-5.5"),
        ..AgentBinding::default()
    };
    enable_binding(ctx, &ToolId::Codex, binding).unwrap();

    // 1. 模拟 live config.toml 的 requires_openai_auth 漂移为 true（例如历史文件模式残留）：
    //    此时 Codex 的 uses_openai_actor_authorization() 返回 false，会话内 image_gen 会消失。
    let config_path = ctx.codex_home.join("config.toml");
    let live = std::fs::read_to_string(&config_path).unwrap();
    assert!(live.contains("codex-plus-gateway-image-generation"));
    let drifted = live.replace("requires_openai_auth = false", "requires_openai_auth = true");
    assert_ne!(drifted, live);
    std::fs::write(&config_path, drifted).unwrap();

    assert!(
        sync_codex_identity(ctx).unwrap(),
        "未登录态下 requires_openai_auth=true 必须被 sync_codex_identity 识别并修复"
    );
    let repaired = read_codex_config(ctx);
    assert_eq!(
        repaired["model_providers"]["custom"]["requires_openai_auth"].as_bool(),
        Some(false)
    );
    assert_eq!(
        repaired["model_providers"]["custom"]["http_headers"]["x-openai-actor-authorization"].as_str(),
        Some("codex-plus-gateway-image-generation")
    );

    // 2. 模拟「生图工具」面板关闭再重新打开 Codex 原生生图并刷新配置：占位头必须同步增删。
    ctx.gateway
        .update(|gateway| {
            gateway.codex_image_disabled = true;
            Ok(())
        })
        .unwrap();
    assert_eq!(refresh_enabled(ctx).unwrap(), 1);
    let disabled = read_codex_config(ctx);
    assert!(
        disabled["model_providers"]["custom"]
            .get("http_headers")
            .and_then(|h| h.get("x-openai-actor-authorization"))
            .is_none()
    );

    ctx.gateway
        .update(|gateway| {
            gateway.codex_image_disabled = false;
            Ok(())
        })
        .unwrap();
    assert_eq!(refresh_enabled(ctx).unwrap(), 1);
    let reenabled = read_codex_config(ctx);
    assert_eq!(
        reenabled["model_providers"]["custom"]["http_headers"]["x-openai-actor-authorization"].as_str(),
        Some("codex-plus-gateway-image-generation")
    );
}

#[test]
fn find_bundled_codex_cli_handles_macos_app_bundle_and_windows_codex_cli_bin() {
    let temp = tempfile::tempdir().unwrap();

    let mac_app = temp.path().join("ChatGPT.app");
    let mac_cli = mac_app.join("Contents/Resources/codex-cli/CodexCLI.app/Contents/MacOS/codex");
    std::fs::create_dir_all(mac_cli.parent().unwrap()).unwrap();
    std::fs::write(&mac_cli, "bin").unwrap();
    assert_eq!(find_bundled_codex_cli(&mac_app), Some(mac_cli));

    let win_app = temp.path().join("WinCodex");
    let win_cli = win_app.join("resources/codex-cli/bin/codex.exe");
    std::fs::create_dir_all(win_cli.parent().unwrap()).unwrap();
    std::fs::write(&win_cli, "exe").unwrap();
    assert_eq!(find_bundled_codex_cli(&win_app), Some(win_cli));
}
