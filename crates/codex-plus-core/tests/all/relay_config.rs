use codex_plus_core::codex_sqlite::codex_session_db_path_from_home;
use codex_plus_core::relay_config::{
    apply_pure_api_config_to_home, apply_relay_config_file_to_home, apply_relay_config_to_home,
    apply_relay_files_to_home, apply_relay_files_to_home_with_common,
    apply_relay_profile_files_to_home_with_context, apply_relay_profile_to_home_with_switch_rules,
    apply_relay_profile_to_home_with_switch_rules_and_proxy_port, apply_relay_profile_with_preservation,
    backfill_relay_profile_from_home, backfill_relay_profile_from_home_with_common,
    chatgpt_auth_status_from_home, cleanup_unsupported_approval_policies_in_home,
    clear_managed_proxy_config_for_uninstall, clear_relay_config_to_home,
    clear_relay_config_to_home_with_auth,
    delete_context_entry_from_common_config, delete_context_entry_from_settings, ensure_active_protocol_proxy_config_in_home,
    extract_common_config_from_config, list_context_entries_from_common_config,
    merge_common_config_into_config, normalize_relay_profile_for_storage,
    prepare_common_config_for_apply, relay_config_status_from_home, relay_profile_api_key,
    relay_profile_test_model,
    sanitize_common_config_contents, set_codex_goals_feature_in_home,
    strip_common_config_from_config, sync_live_config_context_entries,
    upsert_context_entry_in_common_config,
};
use codex_plus_core::settings::{
    BackendSettings, RelayMode, RelayModelRoute, RelayProfile, RelayProtocol,
};

#[test]
fn hook_groups_survive_config_recovery_and_resync() {
    use codex_plus_core::extension_hooks::sync_config_text;
    use codex_plus_core::relay_config::normalize_config_text;

    let exe = std::path::Path::new("fixture/codex-plus-plus.exe");
    let events = ["Stop", "PostModelRequest"];
    let original = sync_config_text("[hooks]\n", exe, &events).unwrap();
    let mut snapshot = String::from("[hooks]\n");
    for event in events {
        let header = format!("[[hooks.{event}]]");
        assert!(original.contains(&header));
        snapshot.push_str(&format!("{header}\n"));
    }
    snapshot.push_str("[features]\ngoals = true\n");
    for event in events {
        let child = format!("[[hooks.{event}.hooks]]");
        let (_, body) = original.split_once(&child).unwrap();
        let body = body.split("[[").next().unwrap();
        snapshot.push_str(&format!("[hooks.state.'{event}:0']\ntrusted_hash = 'keep'\n{child}{body}\n"));
    }
    // 启动时拼接两份各自合法的配置，重叠的 MCP 表触发分块合并。
    snapshot.push_str("[mcp_servers.example]\ncommand = 'fixture'\n");
    let context = "[mcp_servers.example]\nenabled = true";
    let before: toml::Table = snapshot.parse().unwrap();
    assert!(events.iter().all(|event| before["hooks"][*event].is_array()));
    assert!(context.parse::<toml::Table>().is_ok());
    let joined = [snapshot.trim(), context].join("\n\n");
    assert!(joined.parse::<toml::Table>().is_err());
    let normalized = normalize_config_text(&joined);
    let doc: toml::Table = normalized.parse().unwrap();
    assert_eq!(doc["mcp_servers"]["example"]["command"].as_str(), Some("fixture"));
    assert_eq!(doc["mcp_servers"]["example"]["enabled"].as_bool(), Some(true));
    for event in events {
        let groups = doc["hooks"][event].as_array().expect("lost hook parent");
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0]["hooks"].as_array().unwrap().len(), 1);
        let state = format!("{event}:0");
        assert_eq!(doc["hooks"]["state"][state.as_str()]["trusted_hash"].as_str(), Some("keep"));
    }
    assert_eq!(sync_config_text(&normalized, exe, &events).unwrap(), normalized);
}

#[test]
fn sync_writes_header_only_repairs_without_duplicating_actions() {
    use codex_plus_core::extension_hooks::sync_config_text;

    let exe = std::path::Path::new("fixture/codex-plus-plus.exe");
    let events = ["Stop"];
    let original = sync_config_text("[hooks]\n", exe, &events).unwrap();
    let broken = original.replace("[[hooks.Stop]]", "");
    let fixed = sync_config_text(&broken, exe, &events).unwrap();
    let doc: toml::Table = fixed.parse().unwrap();
    let groups = doc["hooks"]["Stop"].as_array().expect("missing Stop header");
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0]["hooks"].as_array().unwrap().len(), 1);
    assert_eq!(sync_config_text(&fixed, exe, &events).unwrap(), fixed);
}

#[test]
fn relay_writes_repaired_dispatch_groups_and_rejects_foreign_orphans() {
    use codex_plus_core::extension_hooks::sync_config_text;

    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let path = home.join("config.toml");
    let exe = home.join("codex-plus-plus.exe");
    let events = ["Stop", "PostModelRequest"];
    let initial = sync_config_text("[hooks.state.'key']\ntrusted_hash = 'keep'\n", &exe, &events).unwrap();
    std::fs::write(&path, &initial).unwrap();
    let broken = initial.replace("[[hooks.Stop]]", "").replace("[[hooks.PostModelRequest]]", "");
    for template in [broken.as_str(), "model = 'fixture'\n"] {
        apply_relay_files_to_home(home, template, "{}").unwrap();
        let written = std::fs::read_to_string(&path).unwrap();
        let doc: toml::Table = written.parse().unwrap();
        for event in events {
            assert_eq!(doc["hooks"][event].as_array().unwrap().len(), 1);
        }
        assert_eq!(doc["hooks"]["state"]["key"]["trusted_hash"].as_str(), Some("keep"));
        assert_eq!(sync_config_text(&written, &exe, &events).unwrap(), written);
    }
    let before = std::fs::read(&path).unwrap();
    let auth = std::fs::read(home.join("auth.json")).unwrap();
    let foreign = "[[hooks.Stop.hooks]]\ncommand = 'foreign'\n";
    assert!(apply_relay_files_to_home(home, foreign, r#"{"fixture":true}"#).is_err());
    assert_eq!(std::fs::read(path).unwrap(), before);
    assert_eq!(std::fs::read(home.join("auth.json")).unwrap(), auth);
}

/// 把路径安全地写进 config.toml 的种子文本里。
///
/// 不能直接塞进 basic string（双引号）：Windows 路径里的反斜杠在那里是转义引导符，
/// `C:\Users\...` 会被解析成 `\U`（8 位 Unicode 转义）而让**整份** config.toml 失效，
/// 测试于是在 Windows 上炸、在 macOS 上（路径无反斜杠）永远不炸。
/// 改用 literal string（单引号）：不做任何转义处理，而 Windows 路径不可能含单引号。
fn toml_path_literal(path: &std::path::Path) -> String {
    format!("'{}'", path.display())
}

/// 解析 config.toml 后取出 model_catalog_json 指针。
///
/// 断言指针一律走这里，不要用 `config.contains(...)` 比对文本：生产用
/// `toml_edit::value()` 写回，Windows 上会把反斜杠转义成 `\\`，文本形态随平台而变，
/// 比对文本必然在某一端失灵。
fn model_catalog_pointer(contents: &str) -> Option<String> {
    contents
        .parse::<toml_edit::DocumentMut>()
        .ok()?
        .get("model_catalog_json")?
        .as_str()
        .map(str::to_string)
}

fn assert_managed_catalog_pointer(home: &std::path::Path, config: &str, filename: &str) {
    let pointer = model_catalog_pointer(config).expect("必须生成 model_catalog_json 指针");
    let path = std::path::Path::new(&pointer);
    assert!(path.is_absolute(), "受管 catalog 必须使用绝对路径：{pointer}");
    assert_eq!(path, home.join("model-catalogs").join(filename));
    assert!(path.is_file(), "catalog 文件必须已写入：{pointer}");
}

/// 同一供应商再次发布后，当前配置可能引用按内容生成的版本文件。
fn active_managed_catalog(home: &std::path::Path, stem: &str) -> serde_json::Value {
    use sha2::{Digest, Sha256};
    let config = std::fs::read_to_string(home.join("config.toml")).unwrap();
    let pointer = model_catalog_pointer(&config).expect("缺少受管模型目录指针");
    let bytes = std::fs::read(&pointer).unwrap();
    let original = format!("{stem}.json");
    if std::path::Path::new(&pointer).ends_with(&original) {
        assert_managed_catalog_pointer(home, &config, &original);
    } else {
        let version = format!("{stem}-context-{:x}.json", Sha256::digest(&bytes));
        assert_managed_catalog_pointer(home, &config, &version);
    }
    serde_json::from_slice(&bytes).unwrap()
}

/// 回归（issue #2147）：通用配置里混进「只有 `enabled_tools`、没有 `command`/`url`」
/// 的残缺 MCP 条目时，合并后必须把它丢掉——codex 对缺传输方式的条目不是跳过，
/// 而是拒载**整份** config.toml（`invalid transport`），用户表现是「编辑通用配置后
/// MCP 连接配置全没了」。
#[test]
fn merge_common_config_drops_incomplete_mcp_server_entries() {
    let profile = r#"model = "gpt-5"
model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://relay.example/v1"

[mcp_servers.obsidian]
url = "http://127.0.0.1:27123/mcp"
"#;
    let common = r#"[mcp_servers.codex_app]
enabled_tools = ["search"]

[mcp_servers.context7]
command = "npx"
"#;

    let merged = merge_common_config_into_config(profile, common).unwrap();
    let doc = merged.parse::<toml_edit::DocumentMut>().unwrap();
    let servers = doc["mcp_servers"]
        .as_table()
        .expect("mcp_servers must stay");

    assert!(
        servers.get("codex_app").is_none(),
        "残缺条目必须丢弃，否则 codex 拒载整份配置：{merged}"
    );
    // 合法条目一律不动。
    assert_eq!(
        servers["obsidian"]["url"].as_str(),
        Some("http://127.0.0.1:27123/mcp")
    );
    assert_eq!(servers["context7"]["command"].as_str(), Some("npx"));
}

/// 回归（issue #2765）：不走通用配置合并时（没有通用配置、或 profile 不用通用配置），
/// 写盘前也要兜底——模板里减出来的残表用 live 补齐，补不上的（包括 live 里本来就坏的）
/// 去掉，否则 codex 以 `invalid transport` 拒载整份 config.toml、桌面版起不来。
#[test]
fn preserve_live_app_settings_drops_mcp_entries_without_transport() {
    // 去掉条目会写诊断日志：日志路径是进程级状态，拿锁并指到临时目录，不写进真实日志。
    let _state = crate::common::global_state_lock();
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    codex_plus_core::diagnostic_log::set_diagnostic_log_path_for_tests(Some(
        dir.path().join("codex-plus.log"),
    ));
    std::fs::write(
        home.join("config.toml"),
        r#"[mcp_servers.filled]
command = "npx"
args = ["-y", "filled-mcp"]

[mcp_servers.broken_live]
startup_timeout_sec = 30

[mcp_servers.remote]
url = "https://mcp.example/mcp"
"#,
    )
    .unwrap();
    // 模板里 filled 只剩 env 子表（逐键减掉 command 后的残表），stale 在 live 里也没有。
    let template = r#"model = "gpt-5"

[mcp_servers.filled.env]
TOKEN = "x"

[mcp_servers.stale]
enabled = false

[mcp_servers.blank]
command = ""
"#;

    let preserved =
        codex_plus_core::relay_config::preserve_live_app_settings_for_test(home, template)
            .unwrap();
    codex_plus_core::diagnostic_log::set_diagnostic_log_path_for_tests(None);
    let doc = preserved.parse::<toml_edit::DocumentMut>().unwrap();
    let servers = doc["mcp_servers"].as_table().expect("合法条目要保留");

    assert_eq!(servers["filled"]["command"].as_str(), Some("npx"), "{preserved}");
    assert_eq!(servers["filled"]["env"]["TOKEN"].as_str(), Some("x"));
    assert!(servers.get("stale").is_none(), "补不上的残表要去掉：{preserved}");
    assert!(
        servers.get("broken_live").is_none(),
        "live 里本来就坏的条目也要去掉，Codex 才能启动：{preserved}"
    );
    assert_eq!(servers["remote"]["url"].as_str(), Some("https://mcp.example/mcp"));
    assert_eq!(
        servers["blank"]["command"].as_str(),
        Some(""),
        "空串 Codex 也能加载，不算残缺：{preserved}"
    );
}

/// 回归（issue #2147）：profile 里本来完整的 MCP 条目，不能被通用配置里的残缺
/// 同名条目覆盖掉——合并前备份、合并后按备份回填缺键。
#[test]
fn merge_common_config_restores_profile_mcp_server_entry_clobbered_by_common() {
    let profile = r#"model = "gpt-5"

[mcp_servers.obsidian]
url = "http://127.0.0.1:27123/mcp"
bearer_token = "sk-obsidian"
"#;
    // 通用配置里同名条目只剩一个残留子表（历史脚本/手改留下的形状）。
    let common = r#"[mcp_servers.obsidian.env]
CODEX_HOME = "/home/user/.codex"
"#;

    let merged = merge_common_config_into_config(profile, common).unwrap();
    let doc = merged.parse::<toml_edit::DocumentMut>().unwrap();
    let obsidian = &doc["mcp_servers"]["obsidian"];

    assert_eq!(
        obsidian["url"].as_str(),
        Some("http://127.0.0.1:27123/mcp"),
        "profile 的传输配置必须还在：{merged}"
    );
    assert_eq!(
        obsidian["env"]["CODEX_HOME"].as_str(),
        Some("/home/user/.codex"),
        "通用配置新增的子表不能丢：{merged}"
    );
}

/// 合并不得因为校验而误伤：丢弃残缺条目后不应留下空表。
#[test]
fn merge_common_config_removes_empty_mcp_servers_table() {
    let merged = merge_common_config_into_config(
        "model = \"gpt-5\"\n",
        "[mcp_servers.codex_app]\nenabled_tools = [\"search\"]\n",
    )
    .unwrap();

    assert!(
        !merged.contains("[mcp_servers"),
        "丢弃残缺条目后不应留下空表：{merged}"
    );
}

/// 回归（issue #1685）：自定义请求头在保存时做结构校验，传输头不允许覆盖。
#[test]
fn normalize_relay_profile_rejects_forbidden_custom_headers() {
    let mut profile = RelayProfile {
        custom_headers: vec![codex_plus_core::settings::RelayHeaderKeyValue {
            key: "Host".to_string(),
            value: "evil.example".to_string(),
        }],
        ..RelayProfile::default()
    };

    let error = normalize_relay_profile_for_storage(&mut profile).unwrap_err();
    assert!(format!("{error:#}").contains("不允许覆盖"));
}

/// 回归（issue #1685）：合法自定义头保留，空行被丢掉，首尾空白被压缩。
#[test]
fn normalize_relay_profile_keeps_custom_headers() {
    let mut profile = RelayProfile {
        custom_headers: vec![
            codex_plus_core::settings::RelayHeaderKeyValue {
                key: " X-Tenant ".to_string(),
                value: " acme ".to_string(),
            },
            codex_plus_core::settings::RelayHeaderKeyValue {
                key: String::new(),
                value: String::new(),
            },
        ],
        ..RelayProfile::default()
    };

    normalize_relay_profile_for_storage(&mut profile).unwrap();
    assert_eq!(profile.custom_headers.len(), 1);
    assert_eq!(profile.custom_headers[0].key, "X-Tenant");
    assert_eq!(profile.custom_headers[0].value, "acme");
}

fn write_remote_plugin_marketplace_snapshot(home: &std::path::Path) {
    let root = home.join(".tmp").join("plugins-remote");
    std::fs::create_dir_all(root.join(".agents").join("plugins")).unwrap();
    std::fs::create_dir_all(
        root.join("plugins")
            .join("product-design")
            .join(".codex-plugin"),
    )
    .unwrap();
    std::fs::write(
        root.join(".agents")
            .join("plugins")
            .join("marketplace.json"),
        r#"{"name":"openai-curated-remote","plugins":[{"name":"product-design","path":"./plugins/product-design"}]}"#,
    )
    .unwrap();
    std::fs::write(
        root.join("plugins")
            .join("product-design")
            .join(".codex-plugin")
            .join("plugin.json"),
        r#"{"name":"product-design"}"#,
    )
    .unwrap();
}

#[test]
fn codex_session_db_path_prefers_new_sqlite_directory_threads_db() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let sqlite_dir = home.join("sqlite");
    std::fs::create_dir(&sqlite_dir).unwrap();
    std::fs::write(home.join("state_5.sqlite"), b"legacy").unwrap();

    let ignored = rusqlite::Connection::open(sqlite_dir.join("other.db")).unwrap();
    ignored
        .execute("CREATE TABLE metadata (id TEXT PRIMARY KEY)", [])
        .unwrap();
    drop(ignored);

    let selected_path = sqlite_dir.join("codex-dev.db");
    let selected = rusqlite::Connection::open(&selected_path).unwrap();
    selected
        .execute("CREATE TABLE threads (id TEXT PRIMARY KEY, cwd TEXT)", [])
        .unwrap();
    drop(selected);

    assert_eq!(codex_session_db_path_from_home(home), selected_path);
}

#[test]
fn apply_relay_config_does_not_register_or_modify_retired_plugin_cache() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    write_remote_plugin_marketplace_snapshot(home);
    let snapshot_path = home.join(".tmp/plugins-remote/.agents/plugins/marketplace.json");
    let snapshot_before = std::fs::read(&snapshot_path).unwrap();

    apply_relay_files_to_home(
        home,
        r#"model = "gpt-5"
model_provider = "chatgpt"
"#,
        r#"{"auth_mode":"chatgpt"}"#,
    )
    .unwrap();

    let config = std::fs::read_to_string(home.join("config.toml")).unwrap();
    assert!(!config.contains("[marketplaces."));
    assert!(!config.contains("plugins-remote"));
    assert_eq!(std::fs::read(&snapshot_path).unwrap(), snapshot_before);
    assert!(
        home.join(".tmp/plugins-remote/plugins/product-design/.codex-plugin/plugin.json")
            .is_file()
    );
}

#[test]
fn codex_session_db_path_accepts_new_automation_runs_schema() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let sqlite_dir = home.join("sqlite");
    std::fs::create_dir(&sqlite_dir).unwrap();

    let selected_path = sqlite_dir.join("codex-dev.db");
    let selected = rusqlite::Connection::open(&selected_path).unwrap();
    selected
        .execute(
            "CREATE TABLE automation_runs (thread_id TEXT PRIMARY KEY)",
            [],
        )
        .unwrap();
    drop(selected);

    assert_eq!(codex_session_db_path_from_home(home), selected_path);
}

#[test]
fn codex_session_db_path_prefers_threads_db_over_codex_dev_inbox_db() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let sqlite_dir = home.join("sqlite");
    std::fs::create_dir(&sqlite_dir).unwrap();

    let inbox_path = sqlite_dir.join("codex-dev.db");
    let inbox = rusqlite::Connection::open(&inbox_path).unwrap();
    inbox
        .execute(
            "CREATE TABLE automation_runs (thread_id TEXT PRIMARY KEY)",
            [],
        )
        .unwrap();
    inbox
        .execute("CREATE TABLE inbox_items (id TEXT PRIMARY KEY)", [])
        .unwrap();
    drop(inbox);

    let threads_path = sqlite_dir.join("state_5.sqlite");
    let threads = rusqlite::Connection::open(&threads_path).unwrap();
    threads
        .execute(
            "CREATE TABLE threads (id TEXT PRIMARY KEY, rollout_path TEXT, cwd TEXT, title TEXT)",
            [],
        )
        .unwrap();
    drop(threads);

    assert_eq!(codex_session_db_path_from_home(home), threads_path);
}

#[test]
fn codex_session_db_path_falls_back_to_legacy_state_db() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();

    assert_eq!(
        codex_session_db_path_from_home(home),
        home.join("state_5.sqlite")
    );
}

#[test]
fn detects_chatgpt_login_from_auth_json_and_config_provider() {
    let temp = tempfile::tempdir().unwrap();
    let id_token = format!(
        "header.{}.signature",
        base64_url_no_pad(r#"{"email":"user@example.test","name":"Codex User"}"#)
    );
    std::fs::write(
        temp.path().join("auth.json"),
        format!(
            r#"{{"auth_mode":"chatgpt","tokens":{{"id_token":"{id_token}","access_token":"access-token","refresh_token":"refresh-token"}}}}"#
        ),
    )
    .unwrap();
    std::fs::write(
        temp.path().join("config.toml"),
        r#"model_provider = "chatgpt"
"#,
    )
    .unwrap();

    let status = chatgpt_auth_status_from_home(temp.path());

    assert!(status.authenticated);
    assert!(status.source.contains("auth.json"));
    assert_eq!(status.account_label.as_deref(), Some("user@example.test"));
}

#[test]
fn detects_chatgpt_login_when_config_exists_without_model_provider() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("auth.json"),
        r#"{"auth_mode":"chatgpt","tokens":{"access_token":"access-token"}}"#,
    )
    .unwrap();
    std::fs::write(temp.path().join("config.toml"), r#"model = "gpt-5""#).unwrap();

    let status = chatgpt_auth_status_from_home(temp.path());

    assert!(status.authenticated);
    assert!(status.source.contains("auth.json"));
}

#[test]
fn rejects_auth_json_tokens_without_chatgpt_auth_mode() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("auth.json"),
        r#"{"auth_mode":"apikey","tokens":{"access_token":"access-token"}}"#,
    )
    .unwrap();
    std::fs::write(
        temp.path().join("config.toml"),
        r#"model_provider = "chatgpt""#,
    )
    .unwrap();

    let status = chatgpt_auth_status_from_home(temp.path());

    assert!(!status.authenticated);
}

#[test]
fn detects_chatgpt_login_from_auth_json_without_config_toml() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("auth.json"),
        r#"{"auth_mode":"chatgpt","tokens":{"access_token":"access-token"}}"#,
    )
    .unwrap();

    let status = chatgpt_auth_status_from_home(temp.path());

    assert!(status.authenticated);
    assert!(status.source.contains("auth.json"));
}

#[test]
fn reports_relay_configured_when_required_keys_exist() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("config.toml"),
        r#"model = "gpt-5"
model_provider = "custom"
OPENAI_API_KEY = "sk-should-be-removed"
[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "http://192.168.188.245:3001/v1"
experimental_bearer_token = "sk-test-redacted"
"#,
    )
    .unwrap();

    let status = relay_config_status_from_home(temp.path());

    assert!(status.configured);
    assert!(status.requires_openai_auth);
    assert!(status.has_bearer_token);
}

#[test]
fn reports_openai_session_configured_from_custom_transport_table() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("config.toml"),
        r#"model_provider = "openai"
openai_base_url = "http://127.0.0.1:57321/v1"

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://relay.example.test/v1"
experimental_bearer_token = "sk-test-redacted"
"#,
    )
    .unwrap();

    let status = relay_config_status_from_home(temp.path());

    assert!(status.configured);
    assert!(status.requires_openai_auth);
    assert!(status.has_bearer_token);
}

#[test]
fn reports_openai_session_configured_when_empty_openai_table_precedes_custom_transport() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("config.toml"),
        r#"model_provider = "openai"
openai_base_url = "http://127.0.0.1:57321/v1"

[model_providers.openai]

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://relay.example.test/v1"
experimental_bearer_token = "sk-test-redacted"
"#,
    )
    .unwrap();

    let status = relay_config_status_from_home(temp.path());

    assert!(status.configured);
    assert!(status.requires_openai_auth);
    assert!(status.has_bearer_token);
}

#[test]
fn reports_complete_openai_provider_before_incomplete_custom_transport() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("config.toml"),
        r#"model_provider = "openai"
openai_base_url = "http://127.0.0.1:57321/v1"

[model_providers.openai]
name = "openai"
wire_api = "responses"
requires_openai_auth = false
base_url = "https://openai.example.test/v1"
experimental_bearer_token = "sk-openai"

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://stale-relay.example.test/v1"
"#,
    )
    .unwrap();

    let status = relay_config_status_from_home(temp.path());

    assert!(status.configured);
    assert!(!status.requires_openai_auth);
    assert!(status.has_bearer_token);
}

#[test]
fn reports_complete_openai_provider_before_complete_custom_transport() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("config.toml"),
        r#"model_provider = "openai"
openai_base_url = "http://127.0.0.1:57321/v1"

[model_providers.openai]
name = "openai"
wire_api = "responses"
requires_openai_auth = false
base_url = "https://openai.example.test/v1"
experimental_bearer_token = "sk-openai"

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://relay.example.test/v1"
experimental_bearer_token = "sk-custom"
"#,
    )
    .unwrap();

    let status = relay_config_status_from_home(temp.path());

    assert!(status.configured);
    assert!(!status.requires_openai_auth);
    assert!(status.has_bearer_token);
}

#[test]
fn does_not_use_custom_transport_without_managed_openai_identity() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("config.toml"),
        r#"model_provider = "openai"
openai_base_url = "https://user-openai.example.test/v1"

[model_providers.openai]

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://stale-relay.example.test/v1"
experimental_bearer_token = "sk-stale"
"#,
    )
    .unwrap();

    let status = relay_config_status_from_home(temp.path());

    assert!(!status.configured);
    assert!(!status.requires_openai_auth);
    assert!(!status.has_bearer_token);
}

#[test]
fn managed_openai_identity_requires_custom_transport_credentials() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("config.toml"),
        r#"model_provider = "openai"
openai_base_url = "http://127.0.0.1:57321/v1"

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://relay.example.test/v1"
"#,
    )
    .unwrap();
    std::fs::write(
        temp.path().join("auth.json"),
        r#"{"auth_mode":"chatgpt","tokens":{"access_token":"oauth-token"}}"#,
    )
    .unwrap();

    let status = relay_config_status_from_home(temp.path());

    assert!(!status.configured);
    assert!(!status.requires_openai_auth);
    assert!(!status.has_bearer_token);
}

#[test]
fn managed_openai_identity_accepts_auth_api_key_for_custom_transport() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("config.toml"),
        r#"model_provider = "openai"
openai_base_url = "http://127.0.0.1:57321/v1"

[model_providers.custom]
name = "custom"
wire_api = "responses"
base_url = "https://relay.example.test/v1"
"#,
    )
    .unwrap();
    std::fs::write(
        temp.path().join("auth.json"),
        r#"{"OPENAI_API_KEY":"sk-pure-api"}"#,
    )
    .unwrap();

    let status = relay_config_status_from_home(temp.path());

    assert!(status.configured);
    assert!(!status.requires_openai_auth);
    assert!(!status.has_bearer_token);
}

#[test]
fn reports_pure_api_configured_from_auth_api_key_without_bearer_token() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("config.toml"),
        r#"model = "deepseek-v4-flash"
model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
base_url = "http://127.0.0.1:57321/v1"
"#,
    )
    .unwrap();
    std::fs::write(
        temp.path().join("auth.json"),
        r#"{"OPENAI_API_KEY":"sk-test-redacted"}"#,
    )
    .unwrap();

    let status = relay_config_status_from_home(temp.path());

    assert!(status.configured);
    assert!(!status.requires_openai_auth);
    assert!(!status.has_bearer_token);
}

#[test]
fn reports_internal_no_auth_proxy_provider_configured() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("config.toml"),
        r#"model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "http://127.0.0.1:57321/v1"
experimental_bearer_token = "codex-plus-no-auth"
"#,
    )
    .unwrap();

    let status = relay_config_status_from_home(temp.path());

    assert!(status.configured);
    assert!(status.requires_openai_auth);
    assert!(status.has_bearer_token);
}

#[test]
fn apply_relay_config_writes_isolated_provider_without_live_config_carryover() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("config.toml"),
        r#"model = "gpt-5"
model_catalog_json = 'C:\Users\Administrator\.codex\model-catalogs\relay-mpgm24lf.json'
model_provider = "custom1"
[model_providers.custom1]
name = "custom1"
wire_api = "responses"
requires_openai_auth = true
base_url = "http://192.168.188.245:3001/v1"
[profiles.default]
model = "gpt-5-mini"
"#,
    )
    .unwrap();

    let result = apply_relay_config_to_home(
        temp.path(),
        "https://relay.example.test/v1",
        "sk-test-redacted",
    )
    .unwrap();
    let updated = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();

    assert!(result.configured);
    assert!(!updated.contains(r#"model = "gpt-5""#));
    assert!(!updated.contains("model_catalog_json"));
    assert!(!updated.contains(r#"model_provider = "custom1""#));
    assert!(!updated.contains("[model_providers.custom1]"));
    assert!(!updated.contains("[profiles.default]"));
    assert!(updated.contains(r#"model_provider = "custom""#));
    assert!(updated.contains("[model_providers.custom]"));
    assert!(updated.contains(r#"name = "custom""#));
    assert!(updated.contains(r#"wire_api = "responses""#));
    assert!(updated.contains("requires_openai_auth = true"));
    assert!(updated.contains(r#"base_url = "https://relay.example.test/v1""#));
    assert!(updated.contains(r#"experimental_bearer_token = "sk-test-redacted""#));
}

/// 回归（#890 / #597 / #609）：模板里没有 `[plugins.*]` 时，重写 config.toml
/// 必须从 live 补回用户的插件条目（含带引号的 dotted key），否则切换供应商
/// 会把插件表整段丢掉、界面显示为「未安装」。
#[test]
fn apply_relay_config_preserves_live_plugin_entries() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("config.toml"),
        r#"[plugins."figma@openai-curated"]
enabled = true

[plugins."trello@openai-curated"]
enabled = false
"#,
    )
    .unwrap();

    apply_relay_config_to_home(
        temp.path(),
        "https://relay.example.test/v1",
        "sk-test-redacted",
    )
    .unwrap();
    let updated = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();

    assert!(
        updated.contains(r#"[plugins."figma@openai-curated"]"#),
        "带引号的插件条目必须保留，实际：{updated}"
    );
    assert!(updated.contains(r#"[plugins."trello@openai-curated"]"#));
    // 值也要原样保留，不能只留下空表头。
    assert!(updated.contains("enabled = false"));
    // 同时不能破坏既有的供应商隔离行为。
    assert!(updated.contains("[model_providers.custom]"));
}

/// 回归（#3016，opt-in）：打开「切换时保留」后，profile 快照里同 id 的
/// 旧 MCP 条目不能让用户在 live 里改好的配置回退；live 的完整条目覆盖模板副本。
#[test]
fn preserved_apply_keeps_live_mcp_entry_over_stale_snapshot() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("config.toml"),
        r#"model = "gpt-5"

[mcp_servers.my_tool]
command = "/opt/tools/new/bin"
args = ["--config", "/opt/tools/new/config.json"]

[mcp_servers.my_tool.env]
API_TOKEN = "new-token"
"#,
    )
    .unwrap();
    let profile = pure_api_profile_named(
        "中转",
        r#"model = "qwen3-coder"

[mcp_servers.my_tool]
command = "/opt/tools/old/bin"
args = ["--config", "/opt/tools/old/config.json"]
"#,
    );

    apply_relay_profile_with_preservation(temp.path(), &profile, "", 57321, true).unwrap();
    let updated = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();

    assert!(updated.contains("/opt/tools/new/bin"), "{updated}");
    assert!(updated.contains("/opt/tools/new/config.json"));
    assert!(updated.contains("API_TOKEN"));
    assert!(
        !updated.contains("/opt/tools/old"),
        "模板里的旧路径不能回退 live 的新配置：{updated}"
    );
}

/// #3016 例外：Codex++ 自己生成并按实例补全的 MCP 条目仍以目标（模板）为准，
/// 不能被 live 里的旧端口 / 旧路径盖回。
#[test]
fn preserved_apply_keeps_snapshot_for_owned_mcp_entries() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("config.toml"),
        r#"model = "gpt-5"

[mcp_servers.codex_plus_collaboration]
command = "/old/codex-plus"
args = ["--codex-plus-agent-mcp", "--port", "1111"]
"#,
    )
    .unwrap();
    let profile = pure_api_profile_named(
        "中转",
        r#"model = "qwen3-coder"

[mcp_servers.codex_plus_collaboration]
command = "/current/codex-plus"
args = ["--codex-plus-agent-mcp", "--port", "2222"]
"#,
    );

    apply_relay_profile_with_preservation(temp.path(), &profile, "", 57321, true).unwrap();
    let updated = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();

    assert!(updated.contains("/current/codex-plus"), "{updated}");
    assert!(updated.contains("2222"));
    assert!(
        !updated.contains("/old/codex-plus"),
        "托管条目不能被 live 的旧副本覆盖：{updated}"
    );
}

/// #3016 默认行为不变：不开「切换时保留」时模板快照里的同 id 条目仍胜出。
#[test]
fn unpreserved_apply_keeps_snapshot_mcp_entry() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("config.toml"),
        r#"model = "gpt-5"

[mcp_servers.my_tool]
command = "/opt/tools/new/bin"
"#,
    )
    .unwrap();
    let profile = pure_api_profile_named(
        "中转",
        r#"model = "qwen3-coder"

[mcp_servers.my_tool]
command = "/opt/tools/old/bin"
"#,
    );

    apply_relay_profile_with_preservation(temp.path(), &profile, "", 57321, false).unwrap();
    let updated = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();

    assert!(updated.contains("/opt/tools/old/bin"), "{updated}");
    assert!(
        !updated.contains("/opt/tools/new/bin"),
        "未开保留时模板仍胜出：{updated}"
    );
}

/// 上式负例：live 里本来就没有 plugins 时不得凭空注入空段。
#[test]
fn apply_relay_config_does_not_invent_empty_plugins_table() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("config.toml"), "model = \"gpt-5\"\n").unwrap();

    apply_relay_config_to_home(
        temp.path(),
        "https://relay.example.test/v1",
        "sk-test-redacted",
    )
    .unwrap();
    let updated = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();

    assert!(
        !updated.contains("[plugins]"),
        "live 无 plugins 时不得注入该段，实际：{updated}"
    );
}

#[test]
fn apply_chat_protocol_relay_points_codex_to_local_responses_proxy() {
    let temp = tempfile::tempdir().unwrap();

    let result = codex_plus_core::relay_config::apply_relay_config_to_home_with_protocol(
        temp.path(),
        "https://chat-only.example.test/v1",
        "sk-test-redacted",
        RelayProtocol::ChatCompletions,
        57321,
    )
    .unwrap();
    let updated = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();

    assert!(result.configured);
    assert!(updated.contains(r#"wire_api = "responses""#));
    assert!(updated.contains(r#"base_url = "http://127.0.0.1:57321/v1""#));
    assert!(updated.contains(r#"experimental_bearer_token = "sk-test-redacted""#));
    assert!(!updated.contains("codex_plus_chat_base_url"));
}

/// 回归（issue #1604）：重启/注入路径写入聚合代理配置时，
/// 必须保留 live auth.json 里已有的官方 OAuth token，不能整体覆盖。
#[test]
fn apply_relay_config_with_session_provider_keeps_live_oauth_tokens() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("auth.json"),
        r#"{"auth_mode":"chatgpt","tokens":{"access_token":"access-token","refresh_token":"refresh-token"}}"#,
    )
    .unwrap();

    codex_plus_core::relay_config::apply_relay_config_to_home_with_session_provider(
        temp.path(),
        "http://127.0.0.1:57321/v1",
        "codex-plus-aggregate",
        RelayProtocol::Responses,
        57321,
        codex_plus_core::settings::RelaySessionProvider::Custom,
    )
    .unwrap();

    let auth: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(temp.path().join("auth.json")).unwrap())
            .unwrap();
    assert_eq!(
        auth.get("tokens")
            .and_then(|tokens| tokens.get("access_token"))
            .and_then(|token| token.as_str()),
        Some("access-token"),
        "重启/注入路径不能清掉官方 OAuth token"
    );
    assert_eq!(
        auth.get("OPENAI_API_KEY").and_then(|item| item.as_str()),
        Some("codex-plus-aggregate")
    );
}

/// 回归（issue #1604）：现场用户手上已经是历史遗留的 0 字节 auth.json，
/// 只重启（走注入路径）也必须自愈为合法 JSON，否则依旧停在登录页。
#[test]
fn apply_relay_config_with_session_provider_repairs_empty_auth_json() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("auth.json"), "").unwrap();

    codex_plus_core::relay_config::apply_relay_config_to_home_with_session_provider(
        temp.path(),
        "http://127.0.0.1:57321/v1",
        "codex-plus-aggregate",
        RelayProtocol::Responses,
        57321,
        codex_plus_core::settings::RelaySessionProvider::Custom,
    )
    .unwrap();

    let raw = std::fs::read_to_string(temp.path().join("auth.json")).unwrap();
    let auth: serde_json::Value =
        serde_json::from_str(&raw).expect("空 auth.json 必须被修复成合法 JSON");
    assert_eq!(
        auth.get("OPENAI_API_KEY").and_then(|item| item.as_str()),
        Some("codex-plus-aggregate")
    );
}

#[test]
fn openai_session_provider_rejects_chat_completions() {
    let temp = tempfile::tempdir().unwrap();

    let error = codex_plus_core::relay_config::apply_relay_config_to_home_with_session_provider(
        temp.path(),
        "https://chat-only.example.test/v1",
        "sk-test-redacted",
        RelayProtocol::ChatCompletions,
        57321,
        codex_plus_core::settings::RelaySessionProvider::Openai,
    )
    .unwrap_err();

    assert!(
        error
            .to_string()
            .contains("OpenAI 会话身份仅支持 Responses API")
    );
    assert!(!temp.path().join("config.toml").exists());
}

#[test]
fn responses_profile_stays_direct_and_backfill_repairs_legacy_local_proxy() {
    let temp = tempfile::tempdir().unwrap();
    let profile = RelayProfile {
        id: "custom".to_string(),
        relay_mode: RelayMode::PureApi,
        protocol: RelayProtocol::Responses,
        config_contents: r#"model = "gpt-5.6-sol"
model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://responses.example.test/v1"
"#
        .to_string(),
        auth_contents: r#"{"OPENAI_API_KEY":"sk-test-redacted"}"#.to_string(),
        ..RelayProfile::default()
    };

    apply_relay_profile_to_home_with_switch_rules(temp.path(), &profile, "").unwrap();
    let config_path = temp.path().join("config.toml");
    let updated = std::fs::read_to_string(&config_path).unwrap();

    assert!(updated.contains("https://responses.example.test/v1"));
    assert!(!updated.contains(r#"base_url = "http://127.0.0.1:57321/v1""#));
    assert_eq!(
        codex_plus_core::relay_config::relay_profile_base_url(&profile),
        "https://responses.example.test/v1"
    );

    std::fs::write(
        &config_path,
        updated.replace(
            "https://responses.example.test/v1",
            "http://127.0.0.1:57321/v1",
        ),
    )
    .unwrap();
    let mut backfilled = profile.clone();
    let mut common = String::new();
    backfill_relay_profile_from_home_with_common(temp.path(), &mut backfilled, &mut common)
        .unwrap();
    assert_eq!(
        codex_plus_core::relay_config::relay_profile_base_url(&backfilled),
        "https://responses.example.test/v1"
    );
}

#[test]
fn non_openai_session_renames_openai_provider_name_to_avoid_remote_compaction_v2() {
    let temp = tempfile::tempdir().unwrap();
    let mut profile = RelayProfile {
        id: "custom".to_string(),
        relay_mode: RelayMode::MixedApi,
        protocol: RelayProtocol::Responses,
        base_url: "https://relay.example.test/v1".to_string(),
        upstream_base_url: "https://relay.example.test/v1".to_string(),
        api_key: "sk-test-redacted".to_string(),
        config_contents: r#"model = "deepseek-v4-flash"
model_provider = "custom"

[model_providers.custom]
name = "OpenAI"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://relay.example.test/v1"
"#
        .to_string(),
        auth_contents: r#"{"OPENAI_API_KEY":"sk-test-redacted"}"#.to_string(),
        ..RelayProfile::default()
    };

    normalize_relay_profile_for_storage(&mut profile).unwrap();

    // name = "OpenAI" 会让 codex 误判官方身份启用 v2 远程压缩（issue #2217），
    // 非官方会话身份必须改写为中性名（优先用供应商显示名，issue #192）。
    assert!(profile.config_contents.contains(r#"name = "默认中转""#));
    assert!(!profile.config_contents.contains(r#"name = "OpenAI""#));
    let _ = temp;
}

/// 读 live config 里活动传输 provider 的 name（解析 TOML，校验转义后的真实值）。
fn live_transport_provider_name(home: &std::path::Path) -> String {
    let doc = std::fs::read_to_string(home.join("config.toml"))
        .unwrap()
        .parse::<toml_edit::DocumentMut>()
        .unwrap();
    let provider = doc["model_provider"].as_str().unwrap().to_string();
    let provider = if provider == "openai" {
        "custom".to_string()
    } else {
        provider
    };
    doc["model_providers"][provider.as_str()]["name"]
        .as_str()
        .unwrap()
        .to_string()
}

fn pure_api_profile_named(name: &str, config_contents: &str) -> RelayProfile {
    RelayProfile {
        id: "relay-a".to_string(),
        name: name.to_string(),
        model: "qwen3-coder".to_string(),
        base_url: "https://relay.example/v1".to_string(),
        api_key: "sk-test-redacted".to_string(),
        relay_mode: RelayMode::PureApi,
        config_contents: config_contents.to_string(),
        auth_contents: r#"{"OPENAI_API_KEY":"sk-test-redacted"}"#.to_string(),
        ..RelayProfile::default()
    }
}

/// issue #192：纯 API 模式下 provider name 跟供应商列表的显示名同步，
/// 引号、反斜杠、换行等字符要经过 TOML 转义，不能写坏 config.toml。
#[test]
fn pure_api_provider_name_follows_profile_display_name_with_toml_escaping() {
    let temp = tempfile::tempdir().unwrap();
    let profile = pure_api_profile_named(
        "  我的\"中转\" \\ A\nB  ",
        "model_provider = \"custom\"\n\n[model_providers.custom]\nname = \"custom\"\n",
    );

    apply_relay_profile_to_home_with_switch_rules(temp.path(), &profile, "").unwrap();

    assert_eq!(
        live_transport_provider_name(temp.path()),
        "我的\"中转\" \\ A B"
    );
}

/// issue #192：自定义 provider id 的表名也会被显示名接管（name 原本等于表名）。
#[test]
fn pure_api_provider_name_replaces_generated_custom_provider_id() {
    let temp = tempfile::tempdir().unwrap();
    let profile = pure_api_profile_named(
        "Max 中转",
        "model_provider = \"max_ai\"\n\n[model_providers.max_ai]\nname = \"max_ai\"\nbase_url = \"https://relay.example/v1\"\n",
    );

    apply_relay_profile_to_home_with_switch_rules(temp.path(), &profile, "").unwrap();

    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    assert!(config.contains("[model_providers.max_ai]"));
    assert_eq!(live_transport_provider_name(temp.path()), "Max 中转");
}

/// 用户在配置里手写的 name 是自定义标签（issue #1886 / #2682），不被显示名覆盖。
#[test]
fn pure_api_provider_name_keeps_user_customized_label() {
    let temp = tempfile::tempdir().unwrap();
    let profile = pure_api_profile_named(
        "列表里的名字",
        "model_provider = \"custom\"\n\n[model_providers.custom]\nname = \"My relay\"\n",
    );

    apply_relay_profile_to_home_with_switch_rules(temp.path(), &profile, "").unwrap();

    assert_eq!(live_transport_provider_name(temp.path()), "My relay");
}

/// 显示名为空或是 OpenAI 的大小写 / 空白变体时不能写进 name（issue #2217），退回 provider id。
#[test]
fn pure_api_provider_name_falls_back_when_display_name_is_empty_or_openai() {
    for display_name in [
        "", "   ", "OpenAI", "openai", " OPENAI ", "Open AI", "open\tai",
    ] {
        let temp = tempfile::tempdir().unwrap();
        let profile = pure_api_profile_named(
            display_name,
            "model_provider = \"custom\"\n\n[model_providers.custom]\nname = \"OpenAI\"\n",
        );

        apply_relay_profile_to_home_with_switch_rules(temp.path(), &profile, "").unwrap();

        assert_eq!(
            live_transport_provider_name(temp.path()),
            "custom",
            "display name {display_name:?}"
        );
    }
}

/// 回填 live config 不能把 Codex++ 写进去的显示名固化进快照，否则改名后不再同步（issue #192）。
#[test]
fn backfill_does_not_freeze_synced_display_name_so_rename_still_syncs() {
    let temp = tempfile::tempdir().unwrap();
    let mut profile = pure_api_profile_named(
        "旧名字",
        "model_provider = \"custom\"\n\n[model_providers.custom]\nname = \"custom\"\n",
    );
    apply_relay_profile_to_home_with_switch_rules(temp.path(), &profile, "").unwrap();
    assert_eq!(live_transport_provider_name(temp.path()), "旧名字");

    let mut common = String::new();
    backfill_relay_profile_from_home_with_common(temp.path(), &mut profile, &mut common).unwrap();
    assert!(!profile.config_contents.contains("旧名字"));
    let mut simple = profile.clone();
    backfill_relay_profile_from_home(temp.path(), &mut simple).unwrap();
    assert!(!simple.config_contents.contains("旧名字"));

    profile.name = "新名字".to_string();
    apply_relay_profile_to_home_with_switch_rules(temp.path(), &profile, "").unwrap();
    assert_eq!(live_transport_provider_name(temp.path()), "新名字");
}

/// issue #1097 问题 2：live config 的 `model =` 被污染成整段转义后的供应商配置时，
/// backfill 不得把脏值固化进 profile.model（否则随保存/切换逐轮转义放大）。
#[test]
fn backfill_rejects_polluted_model_line() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    std::fs::write(
        home.join("config.toml"),
        r#"model = "gpt-5.6-sol\n\nmodel_provider = \"custom\"\nbase_url = \"https://relay.example.test/v1\"\n"
model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
base_url = "https://relay.example.test/v1"
"#,
    )
    .unwrap();
    std::fs::write(
        home.join("auth.json"),
        r#"{"OPENAI_API_KEY":"sk-test-redacted"}"#,
    )
    .unwrap();

    let mut profile = RelayProfile::default();
    backfill_relay_profile_from_home(home, &mut profile).unwrap();

    assert!(profile.model.trim().is_empty());
}

/// issue #1097 问题 2：normalize 重写快照时剥掉/替换 config_contents 里被污染的
/// `model =`，且多轮 normalize 幂等——修复前读侧不反转义，每轮写侧再转义一层，
/// settings.json 会指数膨胀。
#[test]
fn normalize_drops_polluted_model_and_stays_idempotent() {
    let polluted_config = r#"model = "gpt-5.6-sol\n\nmodel_provider = \"custom\"\nbase_url = \"https://relay.example.test/v1\"\n"
model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://relay.example.test/v1"
"#
    .to_string();

    // model_list 有合法条目时，污染值被替换为 model_list 第一条
    let mut profile = RelayProfile {
        id: "custom".to_string(),
        relay_mode: RelayMode::MixedApi,
        protocol: RelayProtocol::Responses,
        base_url: "https://relay.example.test/v1".to_string(),
        upstream_base_url: "https://relay.example.test/v1".to_string(),
        api_key: "sk-test-redacted".to_string(),
        config_contents: polluted_config.clone(),
        auth_contents: r#"{"OPENAI_API_KEY":"sk-test-redacted"}"#.to_string(),
        model_list: "deepseek-v4-flash\ngpt-5.6-sol".to_string(),
        ..RelayProfile::default()
    };
    normalize_relay_profile_for_storage(&mut profile).unwrap();

    assert!(profile.config_contents.contains(r#"model = "deepseek-v4-flash""#));
    assert!(!profile.config_contents.contains(r"\nmodel_provider"));
    // modelList 不被污染值侵入
    assert!(!profile.model_list.contains('\\'));

    // 幂等：再次 normalize 输出稳定（修复前每轮转义翻倍增长）
    let once = profile.config_contents.clone();
    normalize_relay_profile_for_storage(&mut profile).unwrap();
    assert_eq!(profile.config_contents, once);

    // model_list 也为空时，污染的 model 键直接剥除而非保留
    let mut bare = RelayProfile {
        id: "custom".to_string(),
        relay_mode: RelayMode::MixedApi,
        protocol: RelayProtocol::Responses,
        base_url: "https://relay.example.test/v1".to_string(),
        upstream_base_url: "https://relay.example.test/v1".to_string(),
        api_key: "sk-test-redacted".to_string(),
        config_contents: polluted_config,
        auth_contents: r#"{"OPENAI_API_KEY":"sk-test-redacted"}"#.to_string(),
        ..RelayProfile::default()
    };
    normalize_relay_profile_for_storage(&mut bare).unwrap();
    assert!(!bare.config_contents.contains("model = "));
    assert!(!bare.config_contents.contains(r"\nmodel_provider"));
}

#[test]
fn openai_session_provider_keeps_openai_name_for_official_identity() {
    let temp = tempfile::tempdir().unwrap();
    let mut profile = RelayProfile {
        id: "custom".to_string(),
        relay_mode: RelayMode::Official,
        official_mix_api_key: true,
        protocol: RelayProtocol::Responses,
        base_url: "https://responses.example.test/v1".to_string(),
        upstream_base_url: "https://responses.example.test/v1".to_string(),
        api_key: "sk-test-redacted".to_string(),
        config_contents: r#"model = "gpt-5.6-sol"
model_provider = "openai"

[model_providers.custom]
name = "OpenAI"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://responses.example.test/v1"
"#
        .to_string(),
        ..RelayProfile::default()
    };

    normalize_relay_profile_for_storage(&mut profile).unwrap();

    // 官方会话身份走 OpenAI 后端，v2 远程压缩是正常路径，name 保留。
    assert!(profile.config_contents.contains(r#"name = "OpenAI""#));
    let _ = temp;
}

#[test]
fn openai_session_provider_keeps_custom_relay_transport() {
    let temp = tempfile::tempdir().unwrap();
    let mut profile = RelayProfile {
        id: "custom".to_string(),
        relay_mode: RelayMode::Official,
        official_mix_api_key: true,
        protocol: RelayProtocol::Responses,
        base_url: "https://responses.example.test/v1".to_string(),
        upstream_base_url: "https://responses.example.test/v1".to_string(),
        api_key: "sk-test-redacted".to_string(),
        config_contents: r#"model = "gpt-5.6-sol"
model_provider = "openai"

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://responses.example.test/v1"
experimental_bearer_token = "sk-test-redacted"
"#
        .to_string(),
        ..RelayProfile::default()
    };

    normalize_relay_profile_for_storage(&mut profile).unwrap();

    assert!(
        profile
            .config_contents
            .contains(r#"model_provider = "openai""#)
    );
    assert!(
        profile
            .config_contents
            .contains(r#"openai_base_url = "http://127.0.0.1:57321/v1""#)
    );
    assert!(profile.config_contents.contains("[model_providers.custom]"));
    assert!(!profile.config_contents.contains("[model_providers.openai]"));
    assert!(
        profile
            .config_contents
            .contains(r#"base_url = "https://responses.example.test/v1""#)
    );

    apply_relay_profile_to_home_with_switch_rules(temp.path(), &profile, "").unwrap();
    let live = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    assert!(live.contains(r#"model_provider = "openai""#));
    assert!(live.contains(r#"openai_base_url = "http://127.0.0.1:57321/v1""#));
    assert!(live.contains("[model_providers.custom]"));
    assert!(!live.contains("[model_providers.openai]"));
}

#[test]
fn responses_profile_with_model_routes_uses_local_proxy_and_preserves_upstream() {
    let temp = tempfile::tempdir().unwrap();
    let mut profile = RelayProfile {
        id: "source".to_string(),
        relay_mode: RelayMode::PureApi,
        protocol: RelayProtocol::Responses,
        base_url: "https://responses.example.test/v1".to_string(),
        upstream_base_url: "https://responses.example.test/v1".to_string(),
        api_key: "sk-test-redacted".to_string(),
        config_contents: r#"model = "gpt-5.6-sol"
model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://responses.example.test/v1"
"#
        .to_string(),
        auth_contents: r#"{"OPENAI_API_KEY":"sk-test-redacted"}"#.to_string(),
        model_routes: vec![RelayModelRoute {
            model: "gpt-5.6-luna".to_string(),
            target_relay_id: "target".to_string(),
            target_model: String::new(),
        }],
        ..RelayProfile::default()
    };

    normalize_relay_profile_for_storage(&mut profile).unwrap();
    assert_eq!(
        codex_plus_core::relay_config::relay_profile_base_url(&profile),
        "https://responses.example.test/v1"
    );
    assert!(
        profile
            .config_contents
            .contains(r#"base_url = "http://127.0.0.1:57321/v1""#)
    );

    apply_relay_profile_to_home_with_switch_rules(temp.path(), &profile, "").unwrap();
    let live = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    assert!(live.contains(r#"base_url = "http://127.0.0.1:57321/v1""#));

    let mut backfilled = profile.clone();
    let mut common = String::new();
    backfill_relay_profile_from_home_with_common(temp.path(), &mut backfilled, &mut common)
        .unwrap();
    assert_eq!(
        codex_plus_core::relay_config::relay_profile_base_url(&backfilled),
        "https://responses.example.test/v1"
    );
    assert_eq!(backfilled.model_routes, profile.model_routes);
}

#[test]
fn launcher_repairs_only_the_live_model_route_proxy_endpoint() {
    let temp = tempfile::tempdir().unwrap();
    let config_path = temp.path().join("config.toml");
    std::fs::write(
        &config_path,
        r#"model = "gpt-5.6-sol"
model_provider = "relay-source"
custom_setting = "preserve-me"

[model_providers.relay-source]
name = "Source"
wire_api = "responses"
base_url = "https://source.example.test/v1"
experimental_bearer_token = "sk-preserve"

[plugins.example]
enabled = true
"#,
    )
    .unwrap();
    let settings = BackendSettings {
        active_relay_id: "source".to_string(),
        relay_profiles: vec![
            RelayProfile {
                id: "source".to_string(),
                config_contents: r#"model_provider = "relay-source"

[model_providers.relay-source]
base_url = "https://source.example.test/v1"
"#
                .to_string(),
                model_routes: vec![RelayModelRoute {
                    model: "gpt-5.6-luna".to_string(),
                    target_relay_id: "target".to_string(),
                    target_model: String::new(),
                }],
                ..RelayProfile::default()
            },
            RelayProfile {
                id: "target".to_string(),
                ..RelayProfile::default()
            },
        ],
        ..BackendSettings::default()
    };

    assert!(ensure_active_protocol_proxy_config_in_home(temp.path(), &settings).unwrap());
    let updated = std::fs::read_to_string(&config_path).unwrap();
    assert!(updated.contains(r#"base_url = "http://127.0.0.1:57321/v1""#));
    assert!(updated.contains(r#"experimental_bearer_token = "sk-preserve""#));
    assert!(updated.contains(r#"custom_setting = "preserve-me""#));
    assert!(updated.contains("[plugins.example]"));
    assert!(!ensure_active_protocol_proxy_config_in_home(temp.path(), &settings).unwrap());
}

#[test]
fn launcher_does_not_rewrite_pure_responses_profiles_without_proxy_features() {
    let temp = tempfile::tempdir().unwrap();
    let config_path = temp.path().join("config.toml");
    let original = r#"model_provider = "custom"

[model_providers.custom]
base_url = "https://responses.example.test/v1"
"#;
    std::fs::write(&config_path, original).unwrap();
    let settings = BackendSettings {
        relay_profiles: vec![RelayProfile {
            base_url: "https://responses.example.test/v1".to_string(),
            protocol: RelayProtocol::Responses,
            ..RelayProfile::default()
        }],
        ..BackendSettings::default()
    };

    assert!(!ensure_active_protocol_proxy_config_in_home(temp.path(), &settings).unwrap());
    assert_eq!(std::fs::read_to_string(config_path).unwrap(), original);
}

#[test]
fn web_search_history_opt_in_routes_through_proxy_and_disable_restores_upstream() {
    let mut profile = RelayProfile {
        id: "search-compat".to_string(),
        relay_mode: RelayMode::PureApi,
        base_url: "https://responses.example.test/v1".to_string(),
        upstream_base_url: "https://responses.example.test/v1".to_string(),
        api_key: "sk-test".to_string(),
        ..RelayProfile::default()
    };
    codex_plus_core::relay_config::normalize_relay_profile_for_storage(&mut profile).unwrap();
    assert!(profile.config_contents.contains("https://responses.example.test/v1"));
    profile.web_search_history_compat = true;
    codex_plus_core::relay_config::normalize_relay_profile_for_storage(&mut profile).unwrap();
    assert!(profile.config_contents.contains("http://127.0.0.1:57321/v1"));
    assert_eq!(profile.upstream_base_url, "https://responses.example.test/v1");

    let temp = tempfile::tempdir().unwrap();
    let config_path = temp.path().join("config.toml");
    std::fs::write(&config_path, profile.config_contents.replace(
        "http://127.0.0.1:57321/v1", "https://responses.example.test/v1",
    )).unwrap();
    let settings = BackendSettings {
        active_relay_id: profile.id.clone(),
        relay_profiles: vec![profile.clone()],
        ..BackendSettings::default()
    };
    assert!(ensure_active_protocol_proxy_config_in_home(temp.path(), &settings).unwrap());
    assert!(!ensure_active_protocol_proxy_config_in_home(temp.path(), &settings).unwrap());

    profile.web_search_history_compat = false;
    codex_plus_core::relay_config::normalize_relay_profile_for_storage(&mut profile).unwrap();
    assert!(profile.config_contents.contains("https://responses.example.test/v1"));
    assert!(!profile.config_contents.contains("http://127.0.0.1:57321/v1"));
    assert_eq!(profile.base_url, "https://responses.example.test/v1");
}

#[test]
fn launcher_repairs_stale_openai_provider_name_for_non_openai_identity() {
    let temp = tempfile::tempdir().unwrap();
    let config_path = temp.path().join("config.toml");
    std::fs::write(
        &config_path,
        r#"model_provider = "custom"

[model_providers.custom]
name = "OpenAI"
wire_api = "responses"
base_url = "https://relay.example.test/v1"
experimental_bearer_token = "sk-test-redacted"
"#,
    )
    .unwrap();
    let settings = BackendSettings::default();

    assert!(ensure_active_protocol_proxy_config_in_home(temp.path(), &settings).unwrap());
    let updated = std::fs::read_to_string(&config_path).unwrap();
    assert!(updated.contains(r#"name = "默认中转""#));
    assert!(!updated.contains(r#"name = "OpenAI""#));
    assert!(updated.contains(r#"experimental_bearer_token = "sk-test-redacted""#));
    assert!(!ensure_active_protocol_proxy_config_in_home(temp.path(), &settings).unwrap());
}

#[test]
fn launcher_repairs_no_auth_transport_without_rewriting_managed_credentials() {
    let temp = tempfile::tempdir().unwrap();
    let config_path = temp.path().join("config.toml");
    std::fs::write(
        &config_path,
        r#"model_provider = "custom"

[model_providers.custom]
base_url = "https://no-auth.example.test/v1"
experimental_bearer_token = "codex-plus-no-auth"
custom_setting = "preserve-me"
"#,
    )
    .unwrap();
    let settings = BackendSettings {
        relay_profiles: vec![RelayProfile {
            relay_mode: RelayMode::PureApi,
            no_auth: true,
            base_url: "https://no-auth.example.test/v1".to_string(),
            protocol: RelayProtocol::Responses,
            ..RelayProfile::default()
        }],
        ..BackendSettings::default()
    };

    assert!(ensure_active_protocol_proxy_config_in_home(temp.path(), &settings).unwrap());
    let updated = std::fs::read_to_string(&config_path).unwrap();
    assert!(updated.contains(r#"base_url = "http://127.0.0.1:57321/v1""#));
    assert!(updated.contains(r#"experimental_bearer_token = "codex-plus-no-auth""#));
    assert!(updated.contains(r#"custom_setting = "preserve-me""#));
    assert!(!ensure_active_protocol_proxy_config_in_home(temp.path(), &settings).unwrap());
}

#[test]
fn launcher_repairs_route_transport_and_openai_identity_endpoints_together() {
    let temp = tempfile::tempdir().unwrap();
    let config_path = temp.path().join("config.toml");
    std::fs::write(
        &config_path,
        r#"model_provider = "openai"

[model_providers.custom]
base_url = "https://source.example.test/v1"
experimental_bearer_token = "sk-preserve"
"#,
    )
    .unwrap();
    let settings = BackendSettings {
        active_relay_id: "source".to_string(),
        relay_profiles: vec![
            RelayProfile {
                id: "source".to_string(),
                config_contents: "model_provider = \"openai\"\n".to_string(),
                model_routes: vec![RelayModelRoute {
                    model: "gpt-5.6-luna".to_string(),
                    target_relay_id: "target".to_string(),
                    target_model: String::new(),
                }],
                ..RelayProfile::default()
            },
            RelayProfile {
                id: "target".to_string(),
                ..RelayProfile::default()
            },
        ],
        ..BackendSettings::default()
    };

    assert!(ensure_active_protocol_proxy_config_in_home(temp.path(), &settings).unwrap());
    let updated = std::fs::read_to_string(config_path).unwrap();
    assert!(updated.contains(r#"openai_base_url = "http://127.0.0.1:57321/v1""#));
    assert!(updated.contains("[model_providers.custom]"));
    assert!(updated.contains(r#"base_url = "http://127.0.0.1:57321/v1""#));
    assert!(updated.contains(r#"experimental_bearer_token = "sk-preserve""#));
}

#[test]
fn launcher_official_mix_repairs_only_managed_openai_endpoint() {
    let temp = tempfile::tempdir().unwrap();
    let config_path = temp.path().join("config.toml");
    std::fs::write(
        &config_path,
        r#"model_provider = "custom"

[model_providers.custom]
base_url = "https://responses.example.test/v1"
"#,
    )
    .unwrap();
    let settings = BackendSettings {
        active_relay_id: "official-mix".to_string(),
        relay_profiles: vec![RelayProfile {
            id: "official-mix".to_string(),
            relay_mode: RelayMode::Official,
            official_mix_api_key: true,
            protocol: RelayProtocol::Responses,
            ..RelayProfile::default()
        }],
        ..BackendSettings::default()
    };

    assert!(ensure_active_protocol_proxy_config_in_home(temp.path(), &settings).unwrap());
    let updated = std::fs::read_to_string(config_path).unwrap();
    assert!(updated.contains(r#"openai_base_url = "http://127.0.0.1:57321/v1""#));
    assert!(updated.contains(r#"base_url = "https://responses.example.test/v1""#));
}

#[test]
fn apply_aggregate_relay_points_codex_to_local_responses_proxy_without_snapshot() {
    let temp = tempfile::tempdir().unwrap();
    let profile = RelayProfile {
        id: "agg".to_string(),
        name: "聚合供应商 1".to_string(),
        relay_mode: RelayMode::Aggregate,
        config_contents: String::new(),
        auth_contents: String::new(),
        ..RelayProfile::default()
    };

    let result = apply_relay_profile_to_home_with_switch_rules(temp.path(), &profile, "").unwrap();
    let updated = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();

    assert!(result.configured);
    assert!(updated.contains(r#"wire_api = "responses""#));
    assert!(updated.contains("requires_openai_auth = false"));
    assert!(updated.contains(r#"base_url = "http://127.0.0.1:57321/v1""#));
    assert!(updated.contains(r#"experimental_bearer_token = "codex-plus-aggregate""#));
    let doc = updated.parse::<toml_edit::DocumentMut>().unwrap();
    assert_eq!(doc["model_provider"].as_str(), Some("custom"));
    assert_eq!(
        doc["model_providers"]["codex_plus_managed"].to_string(),
        doc["model_providers"]["custom"].to_string(),
        "聚合会话的内部 provider 必须能由原生恢复入口直接解析"
    );
}

#[test]
fn managed_session_provider_official_native_resume_config_preserves_login_and_transport() {
    for official_http in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        let rollout = home.join("legacy.jsonl");
        let metadata = r#"{"type":"session_meta","payload":{"model_provider":"codex_plus_managed"}}"#;
        std::fs::write(&rollout, metadata).unwrap();
        let db = rusqlite::Connection::open(home.join("state_5.sqlite")).unwrap();
        db.execute_batch("CREATE TABLE threads (model_provider TEXT); INSERT INTO threads VALUES ('codex_plus_managed');").unwrap();
        let login = r#"{"auth_mode":"chatgpt","tokens":{"access_token":"synthetic-official-login"}}"#;
        std::fs::write(home.join("auth.json"), login).unwrap();
        std::fs::write(home.join("config.toml"), r#"
model_provider = "custom"
[model_providers.custom]
name = "Relay"
wire_api = "responses"
base_url = "https://old.invalid/v1"
experimental_bearer_token = "synthetic-old-key"
[model_providers.codex_plus_managed]
experimental_bearer_token = "synthetic-old-key"
"#).unwrap();
        let settings = BackendSettings::default();
        let snapshot = if official_http {
            "model_provider = 'openai-http'\n[model_providers.openai-http]\nname = 'OpenAI (HTTP)'\nwire_api = 'responses'\nrequires_openai_auth = true\nsupports_websockets = false\n"
        } else {
            ""
        };
        if official_http {
            apply_relay_config_file_to_home(home, snapshot).unwrap();
        }
        clear_relay_config_to_home_with_auth(home, Some(login)).unwrap();
        for _ in 0..2 {
            codex_plus_core::relay_config::ensure_managed_session_provider_in_home(home, &settings).unwrap();
            let text = std::fs::read_to_string(home.join("config.toml")).unwrap();
            let doc = text.parse::<toml_edit::DocumentMut>().unwrap();
            assert_eq!(doc.get("model_provider").and_then(toml_edit::Item::as_str), official_http.then_some("openai-http"));
            let provider = &doc["model_providers"]["codex_plus_managed"];
            assert_eq!(provider["requires_openai_auth"].as_bool(), Some(true));
            assert_eq!(provider["wire_api"].as_str(), Some("responses"));
            assert_eq!(provider.get("supports_websockets").and_then(toml_edit::Item::as_bool), official_http.then_some(false));
            for credential in ["base_url", "experimental_bearer_token", "env_key", "http_headers"] {
                assert!(provider.get(credential).is_none());
            }
            assert!(!text.contains("synthetic-old-key"));
            assert!(!text.contains("old.invalid"));
            assert_eq!(std::fs::read_to_string(home.join("auth.json")).unwrap(), login);
            assert_eq!(std::fs::read_to_string(&rollout).unwrap(), metadata);
            assert_eq!(db.query_row("SELECT model_provider FROM threads", [], |row| row.get::<_, String>(0)).unwrap(), "codex_plus_managed");
            clear_relay_config_to_home_with_auth(home, Some(login)).unwrap();
        }
    }
}

#[test]
fn relay_config_status_treats_aggregate_provider_as_configured_without_openai_auth() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("config.toml"),
        r#"model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = false
base_url = "http://127.0.0.1:57321/v1"
experimental_bearer_token = "codex-plus-aggregate"
"#,
    )
    .unwrap();

    let status = relay_config_status_from_home(temp.path());

    assert!(status.configured);
    assert!(!status.requires_openai_auth);
    assert!(status.has_bearer_token);
}

#[test]
fn chat_protocol_profile_keeps_upstream_base_url_separate_from_codex_proxy() {
    let temp = tempfile::tempdir().unwrap();
    let mut profile = RelayProfile {
        id: "relay-chat".to_string(),
        model: "deepseek-chat".to_string(),
        upstream_base_url: "https://api.deepseek.com".to_string(),
        api_key: "sk-test-redacted".to_string(),
        protocol: RelayProtocol::ChatCompletions,
        relay_mode: RelayMode::PureApi,
        config_contents: r#"model = "deepseek-chat"
model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "http://127.0.0.1:57321/v1"
"#
        .to_string(),
        auth_contents: r#"{"OPENAI_API_KEY":"sk-test-redacted"}"#.to_string(),
        ..RelayProfile::default()
    };

    normalize_relay_profile_for_storage(&mut profile).unwrap();

    assert_eq!(profile.upstream_base_url, "https://api.deepseek.com");
    assert_eq!(profile.base_url, "https://api.deepseek.com");
    assert!(!profile.config_contents.contains("codex_plus_chat_base_url"));
    assert!(
        profile
            .config_contents
            .contains(r#"base_url = "http://127.0.0.1:57321/v1""#)
    );

    apply_relay_profile_to_home_with_switch_rules(temp.path(), &profile, "").unwrap();
    let live = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    assert!(!live.contains("codex_plus_chat_base_url"));
    assert!(live.contains(r#"base_url = "http://127.0.0.1:57321/v1""#));
}

#[test]
fn chat_protocol_profile_uses_supplied_multi_instance_proxy_port() {
    let temp = tempfile::tempdir().unwrap();
    let profile = RelayProfile {
        id: "relay-chat-multi".to_string(),
        model: "glm-4.5".to_string(),
        base_url: "https://open.bigmodel.cn/api/paas/v4".to_string(),
        upstream_base_url: "https://open.bigmodel.cn/api/paas/v4".to_string(),
        api_key: "sk-test-redacted".to_string(),
        protocol: RelayProtocol::ChatCompletions,
        relay_mode: RelayMode::PureApi,
        config_contents: r#"model = "glm-4.5"
model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://open.bigmodel.cn/api/paas/v4"
"#
        .to_string(),
        auth_contents: r#"{"OPENAI_API_KEY":"sk-test-redacted"}"#.to_string(),
        ..RelayProfile::default()
    };

    apply_relay_profile_to_home_with_switch_rules_and_proxy_port(
        temp.path(),
        &profile,
        "",
        61234,
    )
    .unwrap();
    let live = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    assert!(live.contains(r#"base_url = "http://127.0.0.1:61234/v1""#));
    assert!(!live.contains("open.bigmodel.cn"));
}

/// 「不发送 output.encrypted_content」只在本地代理里执行（#3204）：打开后直连的 Responses 供应商
/// 写进 config.toml 的地址必须是本地代理，否则开关不生效。关着时照旧直连上游。
#[test]
fn stripping_output_encrypted_content_routes_responses_profile_through_proxy() {
    let live_config_with = |strip: bool| {
        let temp = tempfile::tempdir().unwrap();
        let profile = RelayProfile {
            id: "relay-strict".to_string(),
            model: "strict-model".to_string(),
            base_url: "https://strict.example.test/v1".to_string(),
            upstream_base_url: "https://strict.example.test/v1".to_string(),
            api_key: "sk-test-redacted".to_string(),
            protocol: RelayProtocol::Responses,
            relay_mode: RelayMode::PureApi,
            strip_responses_output_encrypted_content: strip,
            config_contents: r#"model = "strict-model"
model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://strict.example.test/v1"
"#
            .to_string(),
            auth_contents: r#"{"OPENAI_API_KEY":"sk-test-redacted"}"#.to_string(),
            ..RelayProfile::default()
        };
        apply_relay_profile_to_home_with_switch_rules_and_proxy_port(temp.path(), &profile, "", 61234)
            .unwrap();
        std::fs::read_to_string(temp.path().join("config.toml")).unwrap()
    };

    let proxied = live_config_with(true);
    assert!(proxied.contains(r#"base_url = "http://127.0.0.1:61234/v1""#), "{proxied}");
    let direct = live_config_with(false);
    assert!(direct.contains(r#"base_url = "https://strict.example.test/v1""#), "{direct}");
}

#[test]
fn official_mix_api_profile_does_not_generate_auth_api_key() {
    let mut profile = RelayProfile {
        relay_mode: RelayMode::Official,
        official_mix_api_key: true,
        hide_official_usage_alert: false,
        base_url: "https://relay.example/v1".to_string(),
        api_key: "sk-mix".to_string(),
        ..RelayProfile::default()
    };

    normalize_relay_profile_for_storage(&mut profile).unwrap();

    assert!(profile.auth_contents.trim().is_empty());
    assert!(
        profile
            .config_contents
            .contains(r#"wire_api = "responses""#)
    );
    assert!(
        profile
            .config_contents
            .contains("requires_openai_auth = true")
    );
    assert!(
        profile
            .config_contents
            .contains(r#"experimental_bearer_token = "sk-mix""#)
    );
    assert!(
        profile
            .config_contents
            .contains(r#"openai_base_url = "http://127.0.0.1:57321/v1""#)
    );
}

#[test]
fn pure_api_profile_does_not_write_remote_control_openai_base_url() {
    let mut profile = RelayProfile {
        relay_mode: RelayMode::PureApi,
        base_url: "https://relay.example/v1".to_string(),
        api_key: "sk-pure".to_string(),
        config_contents: r#"openai_base_url = "http://127.0.0.1:57321/v1"
model_provider = "custom"
"#
        .to_string(),
        ..RelayProfile::default()
    };

    normalize_relay_profile_for_storage(&mut profile).unwrap();

    assert!(!profile.config_contents.contains("openai_base_url"));
}

#[test]
fn no_auth_pure_api_profile_clears_credentials_and_applies_without_auth_key() {
    let temp = tempfile::tempdir().unwrap();
    let mut profile = RelayProfile {
        relay_mode: RelayMode::PureApi,
        no_auth: true,
        base_url: "https://relay.example/v1".to_string(),
        api_key: "sk-stale".to_string(),
        sub2api_enabled: true,
        sub2api_multiplier: "0.5".to_string(),
        config_contents: r#"model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://relay.example/v1"
experimental_bearer_token = "sk-stale"
"#
        .to_string(),
        auth_contents: r#"{"OPENAI_API_KEY":"sk-stale","auth_mode":"chatgpt","tokens":{"access_token":"keep"}}"#.to_string(),
        ..RelayProfile::default()
    };

    normalize_relay_profile_for_storage(&mut profile).unwrap();

    assert!(profile.no_auth);
    assert!(profile.api_key.is_empty());
    assert!(!profile.sub2api_enabled);
    assert!(profile.sub2api_multiplier.is_empty());
    assert!(
        profile
            .config_contents
            .contains("requires_openai_auth = true")
    );
    assert!(
        profile
            .config_contents
            .contains(r#"experimental_bearer_token = "codex-plus-no-auth""#)
    );
    assert!(
        profile
            .config_contents
            .contains(r#"base_url = "http://127.0.0.1:57321/v1""#)
    );
    let stored_auth: serde_json::Value = serde_json::from_str(&profile.auth_contents).unwrap();
    assert!(stored_auth.get("OPENAI_API_KEY").is_none());
    assert_eq!(stored_auth["tokens"]["access_token"], "keep");

    apply_relay_profile_to_home_with_switch_rules(temp.path(), &profile, "").unwrap();
    let live_config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    let live_auth: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(temp.path().join("auth.json")).unwrap())
            .unwrap();
    assert!(live_config.contains("requires_openai_auth = true"));
    assert!(live_config.contains(r#"experimental_bearer_token = "codex-plus-no-auth""#));
    assert!(live_config.contains(r#"base_url = "http://127.0.0.1:57321/v1""#));
    assert!(live_auth.get("OPENAI_API_KEY").is_none());
    assert_eq!(live_auth["tokens"]["access_token"], "keep");
}

#[test]
fn no_auth_is_disabled_outside_pure_api_mode() {
    for relay_mode in [
        RelayMode::Official,
        RelayMode::MixedApi,
        RelayMode::Aggregate,
    ] {
        let mut profile = RelayProfile {
            relay_mode,
            no_auth: true,
            ..RelayProfile::default()
        };

        normalize_relay_profile_for_storage(&mut profile).unwrap();

        assert!(!profile.no_auth);
    }
}

#[test]
fn official_mix_profile_preserves_user_openai_base_url_override() {
    let mut profile = RelayProfile {
        relay_mode: RelayMode::Official,
        official_mix_api_key: true,
        hide_official_usage_alert: false,
        base_url: "https://relay.example/v1".to_string(),
        api_key: "sk-mix".to_string(),
        config_contents: r#"openai_base_url = "https://user-openai.example/v1"
model_provider = "custom"
"#
        .to_string(),
        ..RelayProfile::default()
    };

    normalize_relay_profile_for_storage(&mut profile).unwrap();

    assert!(
        profile
            .config_contents
            .contains(r#"openai_base_url = "https://user-openai.example/v1""#)
    );
    assert!(!profile.config_contents.contains("127.0.0.1:57321"));
}

#[test]
fn official_mix_api_profile_does_not_take_api_key_from_auth() {
    let mut profile = RelayProfile {
        relay_mode: RelayMode::Official,
        official_mix_api_key: true,
        hide_official_usage_alert: false,
        auth_contents: r#"{"OPENAI_API_KEY":"sk-pure-api"}"#.to_string(),
        config_contents: r#"model_provider = "custom"

[model_providers.custom]
base_url = "https://relay.example/v1"
experimental_bearer_token = "sk-mix"
"#
        .to_string(),
        ..RelayProfile::default()
    };

    normalize_relay_profile_for_storage(&mut profile).unwrap();

    assert_eq!(profile.api_key, "sk-mix");
    assert!(
        profile
            .config_contents
            .contains(r#"experimental_bearer_token = "sk-mix""#)
    );
    assert!(!profile.config_contents.contains("sk-pure-api"));
}

#[test]
fn official_mix_api_profile_removes_auth_api_key_on_storage() {
    let mut profile = RelayProfile {
        relay_mode: RelayMode::Official,
        official_mix_api_key: true,
        hide_official_usage_alert: false,
        api_key: "sk-official-mix".to_string(),
        base_url: "https://relay.example/v1".to_string(),
        auth_contents: r#"{"OPENAI_API_KEY":"sk-pure-api","auth_mode":"chatgpt","tokens":{"access_token":"official"}}"#.to_string(),
        ..RelayProfile::default()
    };

    normalize_relay_profile_for_storage(&mut profile).unwrap();

    let auth: serde_json::Value = serde_json::from_str(&profile.auth_contents).unwrap();
    assert!(auth.get("OPENAI_API_KEY").is_none());
    assert_eq!(auth["auth_mode"], "chatgpt");
    assert_eq!(auth["tokens"]["access_token"], "official");
}

#[test]
fn legacy_pure_api_config_writes_api_auth_and_provider_token() {
    let temp = tempfile::tempdir().unwrap();
    let original_auth = r#"{"auth_mode":"chatgpt","tokens":{"access_token":"old"}}"#;
    std::fs::write(
        temp.path().join("auth.json"),
        original_auth,
    )
    .unwrap();
    std::fs::write(temp.path().join("config.toml"), r#"model = "gpt-5""#).unwrap();

    let result = apply_pure_api_config_to_home(
        temp.path(),
        "http://192.168.188.245:3001/v1",
        "sk-test-redacted",
    )
    .unwrap();

    let auth: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(temp.path().join("auth.json")).unwrap())
            .unwrap();
    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    assert!(result.configured);
    assert!(!config.contains(r#"model = "gpt-5""#));
    assert_eq!(auth, serde_json::json!({"OPENAI_API_KEY": "sk-test-redacted"}));
    assert!(config.contains(r#"model_provider = "custom""#));
    assert!(config.contains("[model_providers.custom]"));
    assert!(config.contains(r#"name = "custom""#));
    assert!(config.contains(r#"wire_api = "responses""#));
    assert!(!config.contains("requires_openai_auth"));
    assert!(config.contains(r#"base_url = "http://192.168.188.245:3001/v1""#));
    assert!(config.contains(r#"experimental_bearer_token = "sk-test-redacted""#));
}

#[test]
fn apply_relay_files_switches_complete_config_and_auth_json() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("config.toml"), r#"model = "old""#).unwrap();
    std::fs::write(temp.path().join("auth.json"), r#"{"old":true}"#).unwrap();

    let result = apply_relay_files_to_home(
        temp.path(),
        r#"model_provider = "custom"
[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://relay-a.example/v1"
experimental_bearer_token = "sk-a"
"#,
        r#"{"OPENAI_API_KEY":"sk-a"}"#,
    )
    .unwrap();

    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    let auth = std::fs::read_to_string(temp.path().join("auth.json")).unwrap();

    assert!(result.configured);
    let backup_path = result.backup_path.as_ref().expect("backup path");
    assert!(backup_path.contains("codex-plus-live-"));
    assert_eq!(
        std::fs::read_to_string(std::path::Path::new(backup_path).join("config.toml")).unwrap(),
        r#"model = "old""#
    );
    assert_eq!(
        std::fs::read_to_string(std::path::Path::new(backup_path).join("auth.json")).unwrap(),
        r#"{"old":true}"#
    );
    assert!(config.contains(r#"base_url = "https://relay-a.example/v1""#));
    assert_eq!(auth, r#"{"OPENAI_API_KEY":"sk-a"}"#);
}

#[test]
fn apply_relay_files_preserves_live_windows_sandbox_across_profile_switches() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("config.toml"),
        "[windows]\nsandbox = \"unelevated\"\nsandbox_private_desktop = false\n",
    )
    .unwrap();
    apply_relay_files_to_home(
        temp.path(),
        "model = \"new\"\n[windows]\nsandbox = \"elevated\"\nsandbox_private_desktop = true\n",
        "{}",
    )
    .unwrap();
    let parsed: toml::Value = std::fs::read_to_string(temp.path().join("config.toml"))
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(parsed["windows"]["sandbox"].as_str(), Some("unelevated"));
    assert_eq!(parsed["windows"]["sandbox_private_desktop"].as_bool(), Some(false));
}

/// #3144 用：在 home 下写 config.toml 并返回 home 路径。
fn home_with_config(root: &std::path::Path, name: &str, config: &str) -> std::path::PathBuf {
    let home = root.join(name);
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(home.join("config.toml"), config).unwrap();
    home
}

fn windows_sandbox_of(home: &std::path::Path) -> Option<String> {
    let parsed: toml::Value = std::fs::read_to_string(home.join("config.toml"))
        .unwrap()
        .parse()
        .unwrap();
    parsed
        .get("windows")
        .and_then(|windows| windows.get("sandbox"))
        .and_then(|value| value.as_str())
        .map(str::to_string)
}

#[test]
fn isolated_instance_windows_settings_follow_main_instance() {
    // #3144：profile 快照带进来的 elevated 被主实例当前的 unelevated 整段替换。
    let temp = tempfile::tempdir().unwrap();
    let main_config = "[windows]\nsandbox = \"unelevated\"\nsandbox_private_desktop = false\n";
    let main = home_with_config(temp.path(), "main", main_config);
    let instance = home_with_config(
        temp.path(),
        "instance",
        "model = \"m\"\n\n[windows]\nsandbox = \"elevated\"\nsandbox_private_desktop = true\n",
    );

    let changed = codex_plus_core::relay_config::align_isolated_instance_windows_settings(
        &instance, &main, "",
    )
    .unwrap();

    assert!(changed);
    let parsed: toml::Value = std::fs::read_to_string(instance.join("config.toml"))
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(parsed["windows"]["sandbox"].as_str(), Some("unelevated"));
    assert_eq!(parsed["windows"]["sandbox_private_desktop"].as_bool(), Some(false));
    assert_eq!(parsed["model"].as_str(), Some("m"));
    // 主实例不动；再对齐一次不再改写。
    assert_eq!(std::fs::read_to_string(main.join("config.toml")).unwrap(), main_config);
    assert!(
        !codex_plus_core::relay_config::align_isolated_instance_windows_settings(
            &instance, &main, "",
        )
        .unwrap()
    );
}

#[test]
fn isolated_instance_windows_settings_keep_instance_choice_when_main_has_none() {
    // 主实例没有 `[windows]`：实例写入前自己的设置保留，快照里的旧值不生效。
    let temp = tempfile::tempdir().unwrap();
    let main = home_with_config(temp.path(), "main", "model = \"m\"\n");
    let instance = home_with_config(
        temp.path(),
        "instance",
        "model = \"m\"\n\n[windows]\nsandbox = \"elevated\"\n",
    );

    codex_plus_core::relay_config::align_isolated_instance_windows_settings(
        &instance,
        &main,
        "[windows]\nsandbox = \"unelevated\"\n",
    )
    .unwrap();

    assert_eq!(windows_sandbox_of(&instance).as_deref(), Some("unelevated"));
}

#[test]
fn isolated_instance_windows_settings_drop_snapshot_value_when_nobody_set_one() {
    // 主实例和实例原先都没有：去掉 profile 快照带进来的 `[windows]`，交给 Codex 自己决定。
    let temp = tempfile::tempdir().unwrap();
    let main = home_with_config(temp.path(), "main", "");
    let instance = home_with_config(
        temp.path(),
        "instance",
        "model = \"m\"\n\n[windows]\nsandbox = \"elevated\"\n",
    );

    assert!(
        codex_plus_core::relay_config::align_isolated_instance_windows_settings(
            &instance, &main, "model = \"m\"\n",
        )
        .unwrap()
    );

    assert_eq!(windows_sandbox_of(&instance), None);
    let config = std::fs::read_to_string(instance.join("config.toml")).unwrap();
    assert!(config.contains("model = \"m\""), "{config}");
}

#[test]
fn apply_relay_files_preserves_live_desktop_personalization_settings() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("config.toml"),
        r#"model = "old"
sandbox_mode = "danger-full-access"
approval_policy = "never"
sandbox_workspace_write = ["C:/workspace"]

[desktop]
composerEnterBehavior = "cmdAlways"
followUpQueueMode = "queue"
selected-avatar-id = "avatar-local"

[hooks]
live_only_setting = "do-not-copy"

[hooks.state."plugin-a@personal:hooks/hooks.json:pre_tool_use:0:0"]
trusted_hash = "live-a-hash"

[hooks.state."plugin-b@openai-bundled:hooks/hooks.json:user_prompt_submit:1:0"]
trusted_hash = "live-b-hash"
enabled = false
"#,
    )
    .unwrap();

    apply_relay_files_to_home(
        temp.path(),
        r#"model_provider = "custom"
sandbox_mode = "read-only"
approval_policy = "on-request"
sandbox_workspace_write = []

[desktop]
composerEnterBehavior = "enter"
selected-avatar-id = "avatar-from-profile"

[hooks]
target_only_setting = "keep-me"

[hooks.state."plugin-a@personal:hooks/hooks.json:pre_tool_use:0:0"]
trusted_hash = "stale-a-hash"

[hooks.state."profile-only-hook"]
trusted_hash = "stale-profile-only-hash"

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://relay-a.example/v1"
experimental_bearer_token = "sk-a"
"#,
        r#"{"OPENAI_API_KEY":"sk-a"}"#,
    )
    .unwrap();

    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    let parsed: toml::Value = config.parse().unwrap();
    assert_eq!(
        parsed["desktop"]["composerEnterBehavior"].as_str(),
        Some("cmdAlways")
    );
    assert_eq!(
        parsed["desktop"]["followUpQueueMode"].as_str(),
        Some("queue")
    );
    assert_eq!(
        parsed["desktop"]["selected-avatar-id"].as_str(),
        Some("avatar-local")
    );
    assert_eq!(parsed["sandbox_mode"].as_str(), Some("danger-full-access"));
    assert_eq!(parsed["approval_policy"].as_str(), Some("never"));
    assert_eq!(
        parsed["sandbox_workspace_write"].as_array().unwrap(),
        &[toml::Value::String("C:/workspace".to_string())]
    );
    assert_eq!(
        parsed["hooks"]["state"]["plugin-a@personal:hooks/hooks.json:pre_tool_use:0:0"]
            ["trusted_hash"]
            .as_str(),
        Some("live-a-hash")
    );
    assert_eq!(
        parsed["hooks"]["state"]["plugin-b@openai-bundled:hooks/hooks.json:user_prompt_submit:1:0"]
            ["trusted_hash"]
            .as_str(),
        Some("live-b-hash")
    );
    assert_eq!(
        parsed["hooks"]["state"]["plugin-b@openai-bundled:hooks/hooks.json:user_prompt_submit:1:0"]
            ["enabled"]
            .as_bool(),
        Some(false)
    );
    assert!(parsed["hooks"]["state"].get("profile-only-hook").is_none());
    assert_eq!(
        parsed["hooks"]["target_only_setting"].as_str(),
        Some("keep-me")
    );
    assert!(parsed["hooks"].get("live_only_setting").is_none());
    assert_eq!(
        parsed["model_providers"]["custom"]["base_url"].as_str(),
        Some("https://relay-a.example/v1")
    );
}

#[test]
fn apply_relay_files_removes_stale_profile_hook_state_when_live_config_has_none() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("config.toml"), "model = \"old\"\n").unwrap();

    apply_relay_files_to_home(
        temp.path(),
        r#"model_provider = "custom"

[hooks]
target_only_setting = "keep-me"

[hooks.state."stale-profile-hook"]
trusted_hash = "stale-hash"

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://relay-a.example/v1"
experimental_bearer_token = "sk-a"
"#,
        r#"{"OPENAI_API_KEY":"sk-a"}"#,
    )
    .unwrap();

    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    let parsed: toml::Value = config.parse().unwrap();
    assert_eq!(
        parsed["hooks"]["target_only_setting"].as_str(),
        Some("keep-me")
    );
    assert!(parsed["hooks"].get("state").is_none());
}

#[test]
fn apply_relay_files_enables_context_usage_when_neither_config_has_a_preference() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("config.toml"), r#"model = "old""#).unwrap();

    apply_relay_files_to_home(
        temp.path(),
        r#"model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://relay-a.example/v1"
experimental_bearer_token = "sk-a"
"#,
        r#"{"OPENAI_API_KEY":"sk-a"}"#,
    )
    .unwrap();

    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    let parsed: toml::Value = config.parse().unwrap();
    assert_eq!(
        parsed["desktop"]["show-context-window-usage"].as_bool(),
        Some(true)
    );
}

#[test]
fn apply_relay_files_allows_empty_isolated_auth_json() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("auth.json"), r#"{"OPENAI_API_KEY":"old"}"#).unwrap();

    let result = apply_relay_files_to_home(
        temp.path(),
        r#"model_provider = "chatgpt"
"#,
        "",
    )
    .unwrap();

    assert!(!result.configured);
    assert_eq!(
        std::fs::read_to_string(temp.path().join("auth.json")).unwrap(),
        ""
    );
}

/// 回归（issue #1604）：低层 apply API 处理聚合 profile 时不能把 auth.json 写成空文件，
/// 并且要保留 live 里已有的官方 OAuth token。
#[test]
fn apply_relay_profile_files_for_aggregate_keeps_live_oauth_tokens() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("auth.json"),
        r#"{"auth_mode":"chatgpt","tokens":{"access_token":"access-token"}}"#,
    )
    .unwrap();
    let profile = RelayProfile {
        id: "agg".to_string(),
        name: "聚合".to_string(),
        relay_mode: RelayMode::Aggregate,
        ..RelayProfile::default()
    };

    apply_relay_profile_files_to_home_with_context(temp.path(), &profile, "").unwrap();

    let auth: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(temp.path().join("auth.json")).unwrap())
            .expect("聚合 apply 后 auth.json 必须是合法 JSON");
    assert_eq!(
        auth.get("tokens")
            .and_then(|tokens| tokens.get("access_token"))
            .and_then(|token| token.as_str()),
        Some("access-token"),
        "聚合 apply 不能清掉官方 OAuth token"
    );
    assert_eq!(
        auth.get("OPENAI_API_KEY").and_then(|item| item.as_str()),
        Some("codex-plus-aggregate")
    );
}

#[test]
fn apply_pure_api_profile_with_openai_session_keeps_live_oauth_tokens() {
    // issue #2173：PureApi 分支过去直接写 profile 快照，而 Aggregate / Official
    // 都会先读 live auth.json 再合并。会话身份是 openai 的纯 API 供应商每切换一次
    // 就可能把 live 里的 `tokens` 抹掉，从而静默摧毁「OpenAI 会话身份」这个唯一能让
    // CUA 浏览器插件可用的前提——用户表现为「本来能用，某天开始报 apikey」且无任何
    // 配置报错。注意只对 openai 会话身份生效：普通纯 API 供应商本就该清掉官方凭据。
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("auth.json"),
        r#"{"auth_mode":"chatgpt","tokens":{"access_token":"access-token"},"extra_live_key":"keep-me"}"#,
    )
    .unwrap();
    let profile = RelayProfile {
        id: "pure".to_string(),
        name: "纯 API".to_string(),
        relay_mode: RelayMode::PureApi,
        // 会话身份是 openai（model_provider = "openai"）时才需要保留登录态。
        config_contents: r#"model = "gpt-5.5"
model_provider = "openai"
"#
        .to_string(),
        auth_contents: r#"{"OPENAI_API_KEY":"sk-pure-api"}"#.to_string(),
        ..RelayProfile::default()
    };

    apply_relay_profile_to_home_with_switch_rules(temp.path(), &profile, "").unwrap();

    let auth: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(temp.path().join("auth.json")).unwrap())
            .expect("纯 API apply 后 auth.json 必须是合法 JSON");
    assert_eq!(
        auth.get("tokens")
            .and_then(|tokens| tokens.get("access_token"))
            .and_then(|token| token.as_str()),
        Some("access-token"),
        "纯 API apply 不能清掉官方 OAuth token"
    );
    assert_eq!(
        auth.get("auth_mode").and_then(|mode| mode.as_str()),
        Some("chatgpt"),
        "auth_mode 必须保留，否则 auth_contents_looks_like_chatgpt_auth 判否"
    );
    assert_eq!(
        auth.get("extra_live_key").and_then(|value| value.as_str()),
        Some("keep-me"),
        "live 里本 profile 未声明的键也应继承，与 Aggregate / Official 对齐"
    );
    assert_eq!(
        auth.get("OPENAI_API_KEY").and_then(|value| value.as_str()),
        Some("sk-pure-api"),
        "本 profile 声明的字段仍以快照为准"
    );
}

#[test]
fn lists_codex_context_entries_from_common_config() {
    let entries = list_context_entries_from_common_config(
        r#"[mcp_servers.context7]
command = "npx"
args = ["-y", "@upstash/context7-mcp"]

[plugins.local]
path = "plugin.js"
"#,
    )
    .unwrap();

    assert_eq!(entries.mcp_servers[0].id, "context7");
    assert_eq!(entries.mcp_servers[0].summary, r#"command = "npx""#);
    assert_eq!(entries.plugins[0].id, "local");
}

/// `[skills.<id>]` 是早期把 skill 当 config.toml 注册表管留下的死数据，
/// codex 从来没读过。它不该再出现在上下文条目里。
#[test]
fn legacy_skill_tables_are_dropped_from_context_entries() {
    let cleaned = codex_plus_core::relay_config::strip_legacy_skill_tables(
        r#"[skills]
include_instructions = true

[skills.writer]
enabled = true

[mcp_servers.context7]
command = "npx"
"#,
    );

    assert!(!cleaned.contains("[skills.writer]"));
    // `[skills]` 本身是合法配置（bundled / include_instructions / max_context_tokens）
    assert!(cleaned.contains("include_instructions = true"));
    assert!(cleaned.contains("[mcp_servers.context7]"));
}

#[test]
fn lists_codex_context_entries_with_parent_mcp_table() {
    let entries = list_context_entries_from_common_config(
        r#"[mcp_servers]

[mcp_servers.ida-pro-mcp]
type = "stdio"
command = 'C:\Users\Administrator\AppData\Local\Programs\Python\Python313\python.exe'
args = ['C:\Users\Administrator\AppData\Local\Programs\Python\Python313\Lib\site-packages\ida_pro_mcp\server.py']
disabled = false
timeout = 1800
"#,
    )
    .unwrap();

    assert_eq!(entries.mcp_servers.len(), 1);
    assert_eq!(entries.mcp_servers[0].id, "ida-pro-mcp");
    assert!(entries.mcp_servers[0].enabled);
    assert!(
        entries.mcp_servers[0]
            .toml_body
            .contains("disabled = false")
    );
}

#[test]
fn lists_codex_context_entries_with_enabled_state() {
    let entries = list_context_entries_from_common_config(
        r#"[mcp_servers.enabled_mcp]
disabled = false

[mcp_servers.disabled_mcp]
disabled = true

[plugins.enabled_plugin]
enabled = true

[plugins.disabled_plugin]
enabled = false
"#,
    )
    .unwrap();

    assert!(entries.mcp_servers[0].enabled);
    assert!(!entries.mcp_servers[1].enabled);
    assert!(entries.plugins[0].enabled);
    assert!(!entries.plugins[1].enabled);
}

#[test]
fn sync_live_config_context_entries_toggles_live_context_by_enabled_state() {
    let live = r#"model = "gpt-5"

[mcp_servers]

[mcp_servers.ida-pro-mcp]
command = "python"
enabled = true

[plugins."browser@openai-bundled"]
enabled = true
"#;
    let disabled = r#"[mcp_servers.ida-pro-mcp]
command = "python"
enabled = false

[plugins."browser@openai-bundled"]
enabled = true
"#;

    let updated = sync_live_config_context_entries(live, disabled).unwrap();

    assert!(updated.contains(r#"model = "gpt-5""#));
    assert!(!updated.contains("[mcp_servers.ida-pro-mcp]"));
    assert!(updated.contains("[plugins.\"browser@openai-bundled\"]"));

    let enabled = r#"[mcp_servers.ida-pro-mcp]
command = "python"
enabled = true
"#;

    let updated = sync_live_config_context_entries(&updated, enabled).unwrap();

    assert!(updated.contains("[mcp_servers.ida-pro-mcp]"));
    assert!(updated.contains(r#"command = "python""#));
    assert!(updated.contains("[plugins.\"browser@openai-bundled\"]"));
}

#[test]
fn upserts_and_deletes_context_entry_in_common_config() {
    let common = upsert_context_entry_in_common_config(
        "",
        "mcp",
        "context7",
        r#"command = "npx"
args = ["-y", "@upstash/context7-mcp"]
"#,
    )
    .unwrap();

    assert!(common.contains("[mcp_servers.context7]"));
    assert!(common.contains(r#"command = "npx""#));

    let updated =
        upsert_context_entry_in_common_config(&common, "mcp", "context7", r#"command = "bunx""#)
            .unwrap();

    assert!(updated.contains(r#"command = "bunx""#));
    assert!(!updated.contains(r#"command = "npx""#));

    let deleted = delete_context_entry_from_common_config(&updated, "mcp", "context7").unwrap();
    assert!(!deleted.contains("[mcp_servers.context7]"));
}

#[test]
fn upserts_context_entry_tolerates_duplicate_existing_context_tables() {
    let common = r#"[plugins."browser@openai-bundled"]
enabled = true

[plugins."browser@openai-bundled"]
enabled = true
"#;

    let updated = upsert_context_entry_in_common_config(
        common,
        "plugin",
        "browser@openai-bundled",
        "enabled = false",
    )
    .unwrap();

    assert_eq!(
        updated
            .matches("[plugins.\"browser@openai-bundled\"]")
            .count(),
        1
    );
    assert!(updated.contains("enabled = false"));
}

#[test]
fn global_common_config_drops_only_disabled_context_entries() {
    let filtered = prepare_common_config_for_apply(
        r#"disable_response_storage = true

[features]
goals = true

[mcp_servers.context7]
command = "npx"
enabled = false

[mcp_servers.memory]
command = "memory"

[skills.writer]
enabled = true

[plugins.local]
path = "plugin.js"
"#,
    )
    .unwrap();

    assert!(filtered.contains("disable_response_storage = true"));
    assert!(filtered.contains("[features]"));
    assert!(filtered.contains("goals = true"));
    assert!(!filtered.contains("[mcp_servers.context7]"));
    assert!(filtered.contains("[mcp_servers.memory]"));
    // 遗留的 [skills.<id>] 是死数据，codex 不读，顺手清掉
    assert!(!filtered.contains("[skills.writer]"));
    assert!(filtered.contains("[plugins.local]"));
}

#[test]
fn extracts_codex_common_config_without_provider_fields() {
    let extracted = extract_common_config_from_config(
        r#"model = "gpt-5"
model_provider = "custom"
base_url = "https://root-provider.example/v1"
openai_base_url = "https://openai-provider.example/v1"
chatgpt_base_url = "https://chatgpt-provider.example/backend-api"
model_catalog_json = "C:\\Users\\Administrator\\.codex\\model-catalogs\\relay-a.json"
OPENAI_API_KEY = "sk-root"
CUSTOM_API_KEY = "sk-custom"
model_reasoning_effort = "high"

[model_providers.custom]
name = "custom"
base_url = "https://relay.example/v1"

[mcp_servers.context7]
command = "npx"
args = ["-y", "@upstash/context7-mcp"]

[skills.writer]
enabled = true

[plugins.local]
path = "C:\\Tools\\plugin"
"#,
    )
    .unwrap();

    assert!(extracted.contains("[mcp_servers.context7]"));
    assert!(extracted.contains("[skills.writer]"));
    assert!(extracted.contains("[plugins.local]"));
    assert!(!extracted.contains("model_provider"));
    assert!(!extracted.contains("model ="));
    assert!(!extracted.contains("model_catalog_json"));
    assert!(!extracted.contains("base_url = \"https://root-provider.example/v1\""));
    assert!(!extracted.contains("openai_base_url"));
    assert!(!extracted.contains("chatgpt_base_url"));
    assert!(!extracted.contains("OPENAI_API_KEY"));
    assert!(!extracted.contains("CUSTOM_API_KEY"));
    assert!(extracted.contains("model_reasoning_effort = \"high\""));
    assert!(!extracted.contains("[model_providers"));
}

#[test]
fn excluded_provider_fields_remain_in_profile_config_after_extraction() {
    let config = r#"model_provider = "custom"
openai_base_url = "https://openai-provider.example/v1"
chatgpt_base_url = "https://chatgpt-provider.example/backend-api"
OPENAI_API_KEY = "sk-root"
CUSTOM_API_KEY = "sk-custom"
approval_policy = "never"

[model_providers.custom]
base_url = "https://relay.example/v1"
"#;
    let common = extract_common_config_from_config(config).unwrap();
    let profile = strip_common_config_from_config(config, &common).unwrap();

    assert_eq!(common, "approval_policy = \"never\"\n");
    assert!(profile.contains("openai_base_url"));
    assert!(profile.contains("chatgpt_base_url"));
    assert!(profile.contains("OPENAI_API_KEY"));
    assert!(profile.contains("CUSTOM_API_KEY"));
    assert!(profile.contains("[model_providers.custom]"));
    assert!(!profile.contains("approval_policy"));
}

#[test]
fn sanitizes_model_catalog_json_from_common_config() {
    let sanitized = sanitize_common_config_contents(
        r#"model_catalog_json = "C:\\Users\\Administrator\\.codex\\model-catalogs\\relay-a.json"
openai_base_url = "https://openai-provider.example/v1"
chatgpt_base_url = "https://chatgpt-provider.example/backend-api"
OPENAI_API_KEY = "sk-root"
CUSTOM_API_KEY = "sk-custom"
model_reasoning_effort = "high"

[features]
goals = true
"#,
    );

    assert!(!sanitized.contains("model_catalog_json"));
    assert!(!sanitized.contains("openai_base_url"));
    assert!(!sanitized.contains("chatgpt_base_url"));
    assert!(!sanitized.contains("OPENAI_API_KEY"));
    assert!(!sanitized.contains("CUSTOM_API_KEY"));
    assert!(sanitized.contains("model_reasoning_effort = \"high\""));
    assert!(sanitized.contains("[features]"));
    assert!(sanitized.contains("goals = true"));
}

#[test]
fn sanitizes_model_catalog_json_from_invalid_common_config() {
    let sanitized = sanitize_common_config_contents(
        r#"model_catalog_json = "C:\\Users\\Administrator\\.codex\\model-catalogs\\relay-a.json"
model_catalog_json = 'C:\Users\Administrator\.codex\model-catalogs\relay-b.json'
"openai_base_url" = "https://openai-provider.example/v1"
chatgpt_base_url = "https://chatgpt-provider.example/backend-api"
OPENAI_API_KEY = "sk-root"
CUSTOM_API_KEY = "sk-custom"
model_reasoning_effort = "high"
"#,
    );

    assert!(!sanitized.contains("model_catalog_json"));
    assert!(!sanitized.contains("openai_base_url"));
    assert!(!sanitized.contains("chatgpt_base_url"));
    assert!(!sanitized.contains("OPENAI_API_KEY"));
    assert!(!sanitized.contains("CUSTOM_API_KEY"));
    assert!(sanitized.contains("model_reasoning_effort = \"high\""));
}

#[test]
fn strips_common_config_from_provider_config_only_when_values_match() {
    let common = r#"[mcp_servers.context7]
command = "npx"
args = ["-y", "@upstash/context7-mcp"]

[skills.writer]
enabled = true
"#;
    let stripped = strip_common_config_from_config(
        r#"model = "gpt-5"
model_provider = "custom"

[model_providers.custom]
base_url = "https://relay.example/v1"

[mcp_servers.context7]
command = "npx"
args = ["-y", "@upstash/context7-mcp"]

[skills.writer]
enabled = false
"#,
        common,
    )
    .unwrap();

    assert!(stripped.contains(r#"model = "gpt-5""#));
    assert!(stripped.contains("[model_providers.custom]"));
    assert!(!stripped.contains("[mcp_servers.context7]"));
    assert!(stripped.contains("[skills.writer]"));
    assert!(stripped.contains("enabled = false"));
}

#[test]
fn apply_relay_files_with_common_preserves_mcp_skills_and_plugins() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("config.toml"),
        r#"model = "old"
[mcp_servers.old]
command = "old"
"#,
    )
    .unwrap();

    apply_relay_files_to_home_with_common(
        temp.path(),
        r#"model = "gpt-5"
model_provider = "custom"
model_catalog_json = 'C:\Users\Administrator\.codex\model-catalogs\relay-mpgm24lf.json'
[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://relay.example/v1"
experimental_bearer_token = "sk-new"
"#,
        r#"{"OPENAI_API_KEY":"sk-new"}"#,
        r#"[mcp_servers.context7]
command = "npx"

[skills.writer]
enabled = true

[plugins.local]
path = "plugin.js"
"#,
    )
    .unwrap();

    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    assert!(config.contains(r#"model = "gpt-5""#));
    assert!(config.contains(r#"base_url = "https://relay.example/v1""#));
    assert!(config.contains("[mcp_servers.context7]"));
    assert!(config.contains("[skills.writer]"));
    assert!(config.contains("[plugins.local]"));
}

#[test]
fn apply_relay_files_with_context_writes_all_enabled_global_context() {
    let temp = tempfile::tempdir().unwrap();

    codex_plus_core::relay_config::apply_relay_files_to_home_with_context(
        temp.path(),
        r#"model_provider = "custom"
[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://relay.example/v1"
experimental_bearer_token = "sk-new"
"#,
        r#"{"OPENAI_API_KEY":"sk-new"}"#,
        r#"[mcp_servers.context7]
command = "npx"

[mcp_servers.memory]
command = "memory"

[skills.writer]
enabled = true

[plugins.local]
path = "plugin.js"
"#,
        "200000",
        "160000",
    )
    .unwrap();

    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    assert!(config.contains("[mcp_servers.memory]"));
    assert!(config.contains("[mcp_servers.context7]"));
    assert!(!config.contains("[skills.writer]"));
    assert!(config.contains("[plugins.local]"));
    assert!(config.contains("model_context_window = 200000"));
    assert!(config.contains("model_auto_compact_token_limit = 160000"));
}

#[test]
fn apply_relay_files_with_context_skips_disabled_global_context() {
    let temp = tempfile::tempdir().unwrap();

    codex_plus_core::relay_config::apply_relay_files_to_home_with_context(
        temp.path(),
        r#"model_provider = "custom"
[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://relay.example/v1"
experimental_bearer_token = "sk-new"
"#,
        r#"{"OPENAI_API_KEY":"sk-new"}"#,
        r#"[mcp_servers.enabled_one]
command = "npx"

[plugins.disabled_one]
enabled = false

[skills.disabled_skill]
enabled = false

[plugins.enabled_two]
enabled = true
"#,
        "",
        "",
    )
    .unwrap();

    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    assert!(config.contains("[mcp_servers.enabled_one]"));
    assert!(config.contains("[plugins.enabled_two]"));
    // 插件停用要写成 `enabled = false`：条目被删掉，Codex 就当它没装（#3115）。
    let doc = config.parse::<toml_edit::DocumentMut>().unwrap();
    assert_eq!(doc["plugins"]["disabled_one"]["enabled"].as_bool(), Some(false), "{config}");
    assert!(!config.contains("[skills.disabled_skill]"));
}

#[test]
fn apply_relay_profile_writes_catalog_for_profile_context_window() {
    let temp = tempfile::tempdir().unwrap();
    let profile = RelayProfile {
        id: "relay-a".to_string(),
        name: "Relay A".to_string(),
        model: "qwen3-coder".to_string(),
        relay_mode: RelayMode::PureApi,
        config_contents: r#"model = "qwen3-coder"
model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://relay.example/v1"
experimental_bearer_token = "sk-new"
"#
        .to_string(),
        auth_contents: r#"{"OPENAI_API_KEY":"sk-new"}"#.to_string(),
        model_insert_mode: Default::default(),
        model_list: "deepseek-coder\nqwen3-coder".to_string(),
        context_window: "200000".to_string(),
        auto_compact_limit: "160000".to_string(),
        ..RelayProfile::default()
    };

    apply_relay_profile_files_to_home_with_context(temp.path(), &profile, "").unwrap();

    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    // profile 级窗口必须落进 catalog，否则 Codex 继续按内置 272k 压缩（#2590）。
    assert!(config.contains("model_catalog_json"));
    assert!(config.contains("model_context_window = 200000"));
    assert!(config.contains("model_auto_compact_token_limit = 160000"));
    let catalog = std::fs::read_to_string(
        temp.path().join("model-catalogs").join("relay-a.json"),
    )
    .unwrap();
    assert!(catalog.contains(r#""context_window": 200000"#), "{catalog}");
    assert!(catalog.contains(r#""max_context_window": null"#), "{catalog}");
}

#[test]
fn apply_relay_profile_preserves_user_model_catalog_json() {
    let temp = tempfile::tempdir().unwrap();
    // 外部 catalog 必须真实存在才谈得上「保留」：#2123 起，指向不存在文件的
    // 指针会被当作坏指针丢弃（否则 codex 拒载整份 config.toml）。
    let external_catalog = temp.path().join("user-catalog.json");
    std::fs::write(&external_catalog, r#"{"models":[]}"#).unwrap();
    let profile = RelayProfile {
        id: "relay-a".to_string(),
        relay_mode: RelayMode::PureApi,
        config_contents: format!(
            r#"model = "qwen3-coder"
model_catalog_json = {}
model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://relay.example/v1"
experimental_bearer_token = "sk-new"
"#,
            toml_path_literal(&external_catalog)
        ),
        auth_contents: r#"{"OPENAI_API_KEY":"sk-new"}"#.to_string(),
        model_insert_mode: Default::default(),
        model_list: "deepseek-coder".to_string(),
        ..RelayProfile::default()
    };

    apply_relay_profile_files_to_home_with_context(temp.path(), &profile, "").unwrap();

    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    assert_eq!(
        model_catalog_pointer(&config).as_deref(),
        Some(external_catalog.to_string_lossy().as_ref()),
        "存在的外部 catalog 必须原样保留：{config}"
    );
    assert!(
        !temp
            .path()
            .join("model-catalogs")
            .join("relay-a.json")
            .exists()
    );
}

/// #2123：指针指向不存在的文件时，codex 会拒绝加载**整份** config.toml，用户侧
/// 表现是「配置加载失败，此对话串无法继续」，与真正的故障点毫无关系。这种指针
/// 反正从未生效过，去掉它并照常生成本 profile 的托管 catalog。
#[test]
fn apply_relay_profile_drops_model_catalog_json_pointing_at_missing_file() {
    let temp = tempfile::tempdir().unwrap();
    let missing = temp.path().join("gone").join("catalog.json");
    assert!(!missing.exists());
    let profile = RelayProfile {
        id: "relay-a".to_string(),
        relay_mode: RelayMode::PureApi,
        config_contents: format!(
            r#"model = "deepseek-v4-pro"
model_catalog_json = {}
model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://relay.example/v1"
experimental_bearer_token = "sk-new"
"#,
            toml_path_literal(&missing)
        ),
        auth_contents: r#"{"OPENAI_API_KEY":"sk-new"}"#.to_string(),
        model_list: "deepseek-v4-pro[1M]".to_string(),
        ..RelayProfile::default()
    };

    apply_relay_profile_files_to_home_with_context(temp.path(), &profile, "").unwrap();

    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    assert_ne!(
        model_catalog_pointer(&config).as_deref(),
        Some(missing.to_string_lossy().as_ref()),
        "坏 catalog 指针不得落盘：{config}"
    );
    // 降级而非拒载：本 profile 的托管 catalog 照常生成，每模型窗口仍然生效。
    assert_managed_catalog_pointer(temp.path(), &config, "relay-a.json");
    assert!(
        temp.path()
            .join("model-catalogs")
            .join("relay-a.json")
            .exists()
    );
}

/// #2123 的第二处入口：坏指针只在 live config.toml 里（模板里没有）时的降级。
#[test]
fn apply_relay_profile_ignores_live_model_catalog_json_pointing_at_missing_file() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("config.toml"),
        r#"model = "gpt-5.5"
model_catalog_json = "/nonexistent/codex-plus-test/gpt56-model-catalog.json"
"#,
    )
    .unwrap();
    let profile = RelayProfile {
        id: "relay-a".to_string(),
        model: "deepseek-v4-pro".to_string(),
        relay_mode: RelayMode::PureApi,
        config_contents: r#"model = "deepseek-v4-pro"
model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://relay.example/v1"
experimental_bearer_token = "sk-new"
"#
        .to_string(),
        auth_contents: r#"{"OPENAI_API_KEY":"sk-new"}"#.to_string(),
        model_list: "deepseek-v4-pro[1M]".to_string(),
        ..RelayProfile::default()
    };

    apply_relay_profile_files_to_home_with_context(temp.path(), &profile, "").unwrap();

    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    assert!(!config.contains("/nonexistent/codex-plus-test/"));
    assert_managed_catalog_pointer(temp.path(), &config, "relay-a.json");
}

#[test]
fn apply_relay_profile_preserves_live_external_model_catalog() {
    let temp = tempfile::tempdir().unwrap();
    // 同 preserves_user_model_catalog_json：外部目录必须真实存在（#2123）。
    let external_catalog = temp.path().join("gpt56-model-catalog.json");
    std::fs::write(&external_catalog, r#"{"models":[]}"#).unwrap();
    std::fs::write(
        temp.path().join("config.toml"),
        format!(
            "model = \"gpt-5.5\"\nmodel_catalog_json = {}\n",
            toml_path_literal(&external_catalog)
        ),
    )
    .unwrap();
    let profile = RelayProfile {
        id: "relay-a".to_string(),
        model: "gpt-5.6-sol".to_string(),
        relay_mode: RelayMode::PureApi,
        config_contents: r#"model = "gpt-5.6-sol"
model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://relay.example/v1"
experimental_bearer_token = "sk-new"
"#
        .to_string(),
        auth_contents: r#"{"OPENAI_API_KEY":"sk-new"}"#.to_string(),
        model_list: "gpt-5.6-sol\ngpt-5.6-terra\ngpt-5.6-luna".to_string(),
        ..RelayProfile::default()
    };

    apply_relay_profile_files_to_home_with_context(temp.path(), &profile, "").unwrap();

    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    assert_eq!(
        model_catalog_pointer(&config).as_deref(),
        Some(external_catalog.to_string_lossy().as_ref())
    );
    assert!(!temp.path().join("model-catalogs").exists());
}

#[test]
fn apply_relay_profile_replaces_cc_switch_catalog_from_profile_config() {
    let temp = tempfile::tempdir().unwrap();
    let profile = RelayProfile {
        id: "relay-a".to_string(),
        model: "deepseek-v4-pro".to_string(),
        relay_mode: RelayMode::PureApi,
        config_contents: r#"model = "deepseek-v4-pro"
model_catalog_json = "cc-switch-model-catalog.json"
model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://relay.example/v1"
experimental_bearer_token = "sk-new"
"#
        .to_string(),
        auth_contents: r#"{"OPENAI_API_KEY":"sk-new"}"#.to_string(),
        model_list: "deepseek-v4-pro".to_string(),
        model_windows: r#"{"deepseek-v4-pro":"1000000"}"#.to_string(),
        ..RelayProfile::default()
    };

    apply_relay_profile_files_to_home_with_context(temp.path(), &profile, "").unwrap();

    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    assert_managed_catalog_pointer(temp.path(), &config, "relay-a.json");
    assert!(!config.contains("cc-switch-model-catalog.json"));

    let catalog: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(temp.path().join("model-catalogs/relay-a.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(catalog["models"][0]["slug"], "deepseek-v4-pro");
    assert_eq!(catalog["models"][0]["context_window"], 1_000_000);
}

#[test]
fn apply_relay_profile_replaces_cc_switch_catalog_from_live_config() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("config.toml"),
        "model_catalog_json = \"C:\\\\Users\\\\test\\\\.codex\\\\cc-switch-model-catalog.json\"\n",
    )
    .unwrap();
    let profile = RelayProfile {
        id: "relay-a".to_string(),
        model: "deepseek-v4-pro".to_string(),
        relay_mode: RelayMode::PureApi,
        config_contents: r#"model = "deepseek-v4-pro"
model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://relay.example/v1"
experimental_bearer_token = "sk-new"
"#
        .to_string(),
        auth_contents: r#"{"OPENAI_API_KEY":"sk-new"}"#.to_string(),
        model_list: "deepseek-v4-pro".to_string(),
        model_windows: r#"{"deepseek-v4-pro":"500000"}"#.to_string(),
        ..RelayProfile::default()
    };

    apply_relay_profile_files_to_home_with_context(temp.path(), &profile, "").unwrap();

    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    assert_managed_catalog_pointer(temp.path(), &config, "relay-a.json");
    assert!(!config.contains("cc-switch-model-catalog.json"));
}

#[test]
fn apply_relay_profile_replaces_cc_switch_catalog_without_custom_model_windows() {
    let temp = tempfile::tempdir().unwrap();
    let profile = RelayProfile {
        id: "relay-a".to_string(),
        model: "qwen3-coder".to_string(),
        relay_mode: RelayMode::PureApi,
        config_contents: r#"model = "qwen3-coder"
model_catalog_json = "cc-switch-model-catalog.json"
model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://relay.example/v1"
experimental_bearer_token = "sk-new"
"#
        .to_string(),
        auth_contents: r#"{"OPENAI_API_KEY":"sk-new"}"#.to_string(),
        model_list: "qwen3-coder".to_string(),
        ..RelayProfile::default()
    };

    apply_relay_profile_files_to_home_with_context(temp.path(), &profile, "").unwrap();

    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    assert!(!config.contains("model_catalog_json"));
    assert!(!config.contains("cc-switch-model-catalog.json"));
    assert!(!temp.path().join("model-catalogs").exists());
}

#[test]
fn apply_relay_profile_does_not_carry_previous_managed_model_catalog() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("config.toml"),
        "model_catalog_json = \"model-catalogs/previous.json\"\n",
    )
    .unwrap();
    let profile = RelayProfile {
        id: "relay-a".to_string(),
        model: "qwen3-coder".to_string(),
        relay_mode: RelayMode::PureApi,
        config_contents: r#"model = "qwen3-coder"
model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://relay.example/v1"
experimental_bearer_token = "sk-new"
"#
        .to_string(),
        auth_contents: r#"{"OPENAI_API_KEY":"sk-new"}"#.to_string(),
        model_list: "qwen3-coder".to_string(),
        ..RelayProfile::default()
    };

    apply_relay_profile_files_to_home_with_context(temp.path(), &profile, "").unwrap();

    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    assert!(!config.contains("model_catalog_json"));
}

#[test]
fn apply_relay_profile_skips_common_config_when_disabled() {
    let temp = tempfile::tempdir().unwrap();
    let profile = RelayProfile {
        id: "relay-a".to_string(),
        relay_mode: RelayMode::PureApi,
        use_common_config: false,
        config_contents: r#"model = "qwen3-coder"
model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://relay.example/v1"
experimental_bearer_token = "sk-new"
"#
        .to_string(),
        auth_contents: r#"{"OPENAI_API_KEY":"sk-new"}"#.to_string(),
        ..RelayProfile::default()
    };

    apply_relay_profile_files_to_home_with_context(
        temp.path(),
        &profile,
        r#"disable_response_storage = true

[mcp_servers.context7]
command = "npx"
"#,
    )
    .unwrap();

    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    assert!(!config.contains("disable_response_storage = true"));
    assert!(!config.contains("[mcp_servers.context7]"));
}

#[test]
fn set_codex_goals_feature_writes_and_removes_feature_flag() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("config.toml"),
        r#"model = "gpt-5.4-mini"

[features]
other = true
"#,
    )
    .unwrap();

    set_codex_goals_feature_in_home(temp.path(), true).unwrap();
    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    assert!(config.contains("[features]"));
    assert!(config.contains("goals = true"));
    assert!(config.contains("other = true"));

    set_codex_goals_feature_in_home(temp.path(), false).unwrap();
    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    assert!(config.contains("[features]"));
    assert!(config.contains("other = true"));
    assert!(!config.contains("goals = true"));
}

#[test]
fn set_codex_goals_feature_tolerates_invalid_existing_toml() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("config.toml"),
        r#"model = "gpt-5"

[marketplaces.openai-bundled]
last_updated = "2026-05-25T11:52:46Z"

[marketplaces.openai-bundled]
last_updated = "2026-05-25T11:52:46Z"
"#,
    )
    .unwrap();

    set_codex_goals_feature_in_home(temp.path(), true).unwrap();

    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    assert!(config.contains("[features]"));
    assert!(config.contains("goals = true"));
}

#[test]
fn apply_relay_files_with_context_rejects_invalid_context_token_values() {
    let temp = tempfile::tempdir().unwrap();

    let error = codex_plus_core::relay_config::apply_relay_files_to_home_with_context(
        temp.path(),
        r#"model_provider = "custom""#,
        r#"{"OPENAI_API_KEY":"sk-new"}"#,
        "",
        "abc",
        "",
    )
    .unwrap_err();

    assert!(error.to_string().contains("上下文大小"));
}

#[test]
fn apply_relay_files_uses_custom_provider_id_and_updates_profile_refs() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("config.toml"),
        r#"model_provider = "stable-live"
[model_providers.stable-live]
name = "stable-live"
base_url = "https://old.example/v1"
"#,
    )
    .unwrap();

    apply_relay_files_to_home(
        temp.path(),
        r#"model_provider = "custom"
[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://new.example/v1"
experimental_bearer_token = "sk-new"

[profiles.default]
model_provider = "custom"
"#,
        r#"{"OPENAI_API_KEY":"sk-new"}"#,
    )
    .unwrap();

    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    assert!(config.contains(r#"model_provider = "custom""#));
    assert!(config.contains("[model_providers.custom]"));
    assert!(config.contains(r#"base_url = "https://new.example/v1""#));
    assert!(config.contains("[profiles.default]"));
    assert!(config.contains(r#"model_provider = "custom""#));
    assert!(!config.contains("[model_providers.stable-live]"));
}

#[test]
fn backfill_relay_profile_restores_template_provider_id_from_stable_live_config() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("config.toml"),
        r#"model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://new.example/v1"
experimental_bearer_token = "sk-new"

[profiles.default]
model_provider = "custom"
"#,
    )
    .unwrap();
    let mut profile = RelayProfile {
        relay_mode: RelayMode::PureApi,
        config_contents: r#"model_provider = "vendor_alpha"

[model_providers.vendor_alpha]
name = "vendor_alpha"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://new.example/v1"

[profiles.default]
model_provider = "vendor_alpha"
"#
        .to_string(),
        auth_contents: r#"{"OPENAI_API_KEY":"old"}"#.to_string(),
        ..RelayProfile::default()
    };
    let mut common = String::new();

    backfill_relay_profile_from_home_with_common(temp.path(), &mut profile, &mut common).unwrap();

    assert!(
        profile
            .config_contents
            .contains(r#"model_provider = "vendor_alpha""#)
    );
    assert!(
        profile
            .config_contents
            .contains("[model_providers.vendor_alpha]")
    );
    assert!(!profile.config_contents.contains("[model_providers.custom]"));
    assert!(
        profile
            .config_contents
            .contains(r#"model_provider = "vendor_alpha""#)
    );
    let auth: serde_json::Value = serde_json::from_str(&profile.auth_contents).unwrap();
    assert_eq!(auth["OPENAI_API_KEY"], "old");
}

#[test]
fn apply_relay_files_rejects_invalid_toml_before_auth_write() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("config.toml"), "model = \"old\"\n").unwrap();
    std::fs::write(temp.path().join("auth.json"), r#"{"old":true}"#).unwrap();

    let error =
        apply_relay_files_to_home(temp.path(), "model = [", r#"{"OPENAI_API_KEY":"sk-new"}"#)
            .unwrap_err();

    assert!(error.to_string().contains("TOML"));
    assert_eq!(
        std::fs::read_to_string(temp.path().join("config.toml")).unwrap(),
        "model = \"old\"\n"
    );
    assert_eq!(
        std::fs::read_to_string(temp.path().join("auth.json")).unwrap(),
        r#"{"old":true}"#
    );
}

#[test]
fn apply_relay_files_rejects_invalid_auth_json_before_config_write() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("config.toml"), "model = \"old\"\n").unwrap();
    std::fs::write(temp.path().join("auth.json"), r#"{"old":true}"#).unwrap();

    let error = apply_relay_files_to_home(
        temp.path(),
        r#"model_provider = "custom"
[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://relay.example/v1"
experimental_bearer_token = "sk-new"
"#,
        "{",
    )
    .unwrap_err();

    assert!(error.to_string().contains("JSON"));
    assert_eq!(
        std::fs::read_to_string(temp.path().join("config.toml")).unwrap(),
        "model = \"old\"\n"
    );
    assert_eq!(
        std::fs::read_to_string(temp.path().join("auth.json")).unwrap(),
        r#"{"old":true}"#
    );
}

#[test]
fn apply_relay_config_file_switches_config_without_touching_auth_json() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    std::fs::write(
        home.join("config.toml"),
        "model_provider = \"CodexPlusPlus\"\nbase_url = \"old\"\n",
    )
    .unwrap();
    std::fs::write(home.join("auth.json"), "{\"auth_mode\":\"chatgpt\"}\n").unwrap();

    let result = apply_relay_config_file_to_home(
        home,
        "model_provider = \"custom\"\n\n[model_providers.custom]\nname = \"custom\"\nwire_api = \"responses\"\nrequires_openai_auth = true\nbase_url = \"http://127.0.0.1:57321/v1\"\nexperimental_bearer_token = \"sk-new\"\n",
    )
    .unwrap();

    assert!(result.configured);
    assert!(
        std::fs::read_to_string(home.join("config.toml"))
            .unwrap()
            .contains("http://127.0.0.1:57321/v1")
    );
    assert_eq!(
        std::fs::read_to_string(home.join("auth.json")).unwrap(),
        "{\"auth_mode\":\"chatgpt\"}\n"
    );
}

#[test]
fn apply_relay_config_file_accepts_utf8_bom_config() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    std::fs::write(home.join("config.toml"), "\u{feff}model = \"old\"\n").unwrap();
    std::fs::write(home.join("auth.json"), "{\"auth_mode\":\"chatgpt\"}\n").unwrap();

    let result = apply_relay_config_file_to_home(
        home,
        "\u{feff}model_provider = \"custom\"\n\n[model_providers.custom]\nname = \"custom\"\nwire_api = \"responses\"\nrequires_openai_auth = true\nbase_url = \"http://127.0.0.1:57321/v1\"\nexperimental_bearer_token = \"sk-new\"\n",
    )
    .unwrap();

    let config = std::fs::read_to_string(home.join("config.toml")).unwrap();
    assert!(result.configured);
    assert!(config.contains(r#"model_provider = "custom""#));
    assert!(config.contains("http://127.0.0.1:57321/v1"));
}

#[test]
fn apply_relay_config_does_not_carry_profiles_from_live_config() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("config.toml"),
        r#"model = "gpt-5"
[profiles.default]
model = "gpt-5-mini"
"#,
    )
    .unwrap();

    apply_relay_config_to_home(
        temp.path(),
        "https://relay.example.test/v1",
        "sk-test-redacted",
    )
    .unwrap();
    let updated = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    let provider_index = updated.find(r#"model_provider = "custom""#).unwrap();
    let codexpp_index = updated.find("[model_providers.custom]").unwrap();

    assert!(provider_index < codexpp_index);
    assert!(!updated.contains("[profiles.default]"));
    assert!(!updated.contains(r#"model = "gpt-5""#));
}

#[test]
fn apply_relay_config_removes_legacy_codexpp_provider_table() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("config.toml"),
        r#"model_provider = "CodexPP"
[model_providers.CodexPP]
name = "CodexPP"
base_url = "https://old.example.test/v1"
"#,
    )
    .unwrap();

    apply_relay_config_to_home(
        temp.path(),
        "https://relay.example.test/v1",
        "sk-test-redacted",
    )
    .unwrap();
    let updated = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();

    assert!(updated.contains(r#"model_provider = "custom""#));
    assert!(updated.contains("[model_providers.custom]"));
    assert!(!updated.contains("[model_providers.CodexPP]"));
}

#[test]
fn clear_relay_config_preserves_explicit_official_http_transport_across_restarts() {
    // “重启 Codex”会调用 clear_relay_config_to_home_with_auth；重复同步不能取消 HTTP 选择。
    for provider_id in ["openai-http", "custom", "CodexPP"] {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(
            temp.path().join("config.toml"),
            format!(
                "model_provider = \"{provider_id}\"\nmodel = \"gpt-5\"\n\n[model_providers.{provider_id}]\nname = \"OpenAI (HTTP)\"\nwire_api = \"responses\"\nrequires_openai_auth = true\nsupports_websockets = false\n"
            ),
        )
        .unwrap();
        let auth = r#"{"auth_mode":"chatgpt","tokens":{"access_token":"fixture-oauth"}}"#;
        for _ in 0..2 {
            clear_relay_config_to_home_with_auth(temp.path(), Some(auth)).unwrap();
            let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
            let parsed = config.parse::<toml::Table>().unwrap();
            assert_eq!(
                parsed.get("model_provider").and_then(toml::Value::as_str),
                Some(provider_id)
            );
            assert_eq!(parsed["model"].as_str(), Some("gpt-5"));
            assert_eq!(
                parsed["model_providers"][provider_id]["supports_websockets"].as_bool(),
                Some(false)
            );
            assert_eq!(
                std::fs::read_to_string(temp.path().join("auth.json")).unwrap(),
                auth
            );
        }
    }
}

#[test]
fn clear_relay_config_does_not_preserve_http_selection_with_relay_overrides() {
    for (wire_api, requires_auth, websockets, extra) in [
        (
            "responses",
            true,
            false,
            "base_url = \"https://relay.example.test/v1\"",
        ),
        (
            "responses",
            true,
            false,
            "experimental_bearer_token = \"fixture-api\"",
        ),
        ("responses", true, false, "env_key = \"RELAY_KEY\""),
        (
            "responses",
            true,
            false,
            "http_headers = { X-Custom = \"fixture\" }",
        ),
        ("responses", false, false, ""),
        ("responses", true, true, ""),
        ("chat", true, false, ""),
    ] {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(
            temp.path().join("config.toml"),
            format!(
                "model_provider = \"custom\"\n[model_providers.custom]\nname = \"OpenAI (HTTP)\"\nwire_api = \"{wire_api}\"\nrequires_openai_auth = {requires_auth}\nsupports_websockets = {websockets}\n{extra}\n"
            ),
        )
        .unwrap();
        clear_relay_config_to_home(temp.path()).unwrap();
        let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
        assert!(!config.contains("model_provider"), "{extra}: {config}");
        assert!(!config.contains("fixture"), "{extra}: {config}");
    }
}

#[test]
fn clear_relay_config_removes_model_provider_and_preserves_other_config() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("config.toml"),
        r#"model = "gpt-5"
model_provider = "custom"
model_context_window = 262144
model_auto_compact_token_limit = 200000
[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://relay.example.test/v1"
experimental_bearer_token = "sk-test-redacted"
env_key = "CUSTOM_API_KEY"

[model_providers.CodexPP]
name = "CodexPP"
base_url = "https://old.example.test/v1"

[model_providers.custom1]
name = "custom1"
wire_api = "responses"
base_url = "https://keep.example.test/v1"

[profiles.default]
model = "gpt-5-mini"
"#,
    )
    .unwrap();

    let result = clear_relay_config_to_home(temp.path()).unwrap();
    let updated = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();

    assert!(!result.configured);
    assert!(
        result
            .backup_path
            .as_ref()
            .is_some_and(|path| path.contains("codex-plus-live-"))
    );
    assert!(updated.contains(r#"model = "gpt-5-mini""#));
    assert!(!updated.contains("model_provider ="));
    assert!(!updated.contains("model_catalog_json"));
    assert!(!updated.contains("model_context_window"));
    assert!(!updated.contains("model_auto_compact_token_limit"));
    assert!(!updated.contains("OPENAI_API_KEY"));
    // 激活的中转站 provider 整段移除（#2216）：只删认证字段会留下 base_url，
    // 切回官方后请求仍发往中转站。
    assert!(!updated.contains("[model_providers.custom]"));
    assert!(!updated.contains(r#"base_url = "https://relay.example.test/v1""#));
    // 根级 model 由中转站写入，也要清掉，否则模型选择器仍显示中转站模型。
    assert!(!updated.contains(r#"model = "gpt-5""#));
    assert!(!updated.contains("[model_providers.CodexPP]"));
    assert!(!updated.contains("experimental_bearer_token"));
    assert!(!updated.contains("requires_openai_auth"));
    assert!(!updated.contains("env_key"));
    // 未被激活的用户自定义 provider 不受影响。
    assert!(updated.contains("[model_providers.custom1]"));
    assert!(updated.contains(r#"base_url = "https://keep.example.test/v1""#));
    assert!(updated.contains("[profiles.default]"));
}

#[test]
fn cleanup_unsupported_approval_policies_removes_only_untrusted_values() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("config.toml"),
        r#"approval_policy = "untrusted"
sandbox_mode = "workspace-write"

[profiles.legacy]
approval_policy = "untrusted"
model = "gpt-5"

[profiles.current]
approval_policy = "on-request"

[profiles.automatic]
approval_policy = "never"
"#,
    )
    .unwrap();

    assert!(cleanup_unsupported_approval_policies_in_home(temp.path()).unwrap());
    let updated = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    let parsed = updated.parse::<toml::Table>().unwrap();

    assert!(parsed.get("approval_policy").is_none());
    assert_eq!(parsed["sandbox_mode"].as_str(), Some("workspace-write"));
    assert!(
        parsed["profiles"]["legacy"]
            .get("approval_policy")
            .is_none()
    );
    assert_eq!(
        parsed["profiles"]["legacy"]["model"].as_str(),
        Some("gpt-5")
    );
    assert_eq!(
        parsed["profiles"]["current"]["approval_policy"].as_str(),
        Some("on-request")
    );
    assert_eq!(
        parsed["profiles"]["automatic"]["approval_policy"].as_str(),
        Some("never")
    );
    assert!(!cleanup_unsupported_approval_policies_in_home(temp.path()).unwrap());
}

#[test]
fn cleanup_unsupported_approval_policies_preserves_invalid_toml() {
    let temp = tempfile::tempdir().unwrap();
    let invalid = b"approval_policy = [\"untrusted\"\n";
    std::fs::write(temp.path().join("config.toml"), invalid).unwrap();

    assert!(cleanup_unsupported_approval_policies_in_home(temp.path()).is_err());
    assert_eq!(
        std::fs::read(temp.path().join("config.toml")).unwrap(),
        invalid
    );
}

#[test]
fn config_write_removes_untrusted_policy_from_new_config() {
    let temp = tempfile::tempdir().unwrap();

    apply_relay_config_file_to_home(
        temp.path(),
        r#"approval_policy = "untrusted"
model = "gpt-5"

[profiles.legacy]
approval_policy = "untrusted"
model = "gpt-5-mini"
"#,
    )
    .unwrap();

    let updated = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    assert!(!updated.contains("untrusted"));
    assert!(updated.contains(r#"model = "gpt-5""#));
    assert!(updated.contains("[profiles.legacy]"));
}

#[test]
fn clear_relay_config_removes_pure_api_auth_json_key_and_preserves_other_auth_fields() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("auth.json"),
        r#"{"OPENAI_API_KEY":"sk-test-redacted","auth_mode":"chatgpt","tokens":{"access_token":"keep"}}"#,
    )
    .unwrap();
    std::fs::write(
        temp.path().join("config.toml"),
        r#"model = "gpt-5"
model_provider = "custom"
[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://relay.example.test/v1"
experimental_bearer_token = "sk-test-redacted"
"#,
    )
    .unwrap();

    clear_relay_config_to_home(temp.path()).unwrap();

    let auth: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(temp.path().join("auth.json")).unwrap())
            .unwrap();
    let auth_object = auth.as_object().unwrap();
    assert!(!auth_object.contains_key("OPENAI_API_KEY"));
    assert_eq!(auth["auth_mode"], "chatgpt");
    assert_eq!(auth["tokens"]["access_token"], "keep");
}

#[test]
fn clear_relay_config_removes_openai_api_key_when_auth_json_only_contains_pure_api_key() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("auth.json"),
        r#"{"OPENAI_API_KEY":"sk-test-redacted"}"#,
    )
    .unwrap();

    clear_relay_config_to_home(temp.path()).unwrap();

    let auth: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(temp.path().join("auth.json")).unwrap())
            .unwrap();
    let auth_object = auth.as_object().unwrap();
    assert!(!auth_object.contains_key("OPENAI_API_KEY"));
    assert!(auth_object.is_empty());
}

#[test]
fn clear_relay_config_with_auth_restores_official_profile_auth_json() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("auth.json"),
        r#"{"OPENAI_API_KEY":"sk-relay"}"#,
    )
    .unwrap();
    std::fs::write(
        temp.path().join("config.toml"),
        r#"model_provider = "custom"
[model_providers.custom]
base_url = "https://relay.example.test/v1"
experimental_bearer_token = "sk-relay"
"#,
    )
    .unwrap();

    clear_relay_config_to_home_with_auth(
        temp.path(),
        Some(r#"{"auth_mode":"chatgpt","tokens":{"access_token":"official-edited"}}"#),
    )
    .unwrap();

    let auth: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(temp.path().join("auth.json")).unwrap())
            .unwrap();
    assert_eq!(auth["auth_mode"], "chatgpt");
    assert_eq!(auth["tokens"]["access_token"], "official-edited");
    assert!(auth.get("OPENAI_API_KEY").is_none());
}

#[test]
fn backfill_relay_profile_reads_live_files_and_model() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("config.toml"),
        "model = \"gpt-5\"\nmodel_provider = \"live\"\n",
    )
    .unwrap();
    std::fs::write(
        temp.path().join("auth.json"),
        r#"{"OPENAI_API_KEY":"sk-live"}"#,
    )
    .unwrap();
    let mut profile = RelayProfile::default();

    backfill_relay_profile_from_home(temp.path(), &mut profile).unwrap();

    assert_eq!(profile.model, "gpt-5");
    assert!(
        profile
            .config_contents
            .contains(r#"model_provider = "live""#)
    );
    assert_eq!(profile.auth_contents, r#"{"OPENAI_API_KEY":"sk-live"}"#);
}

#[test]
fn backfill_relay_profile_reads_live_context_limits() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("config.toml"),
        r#"model = "mimo-v2.5-pro"
model_provider = "custom"
model_context_window = 1000000
model_auto_compact_token_limit = 900000

[model_providers.custom]
base_url = "http://127.0.0.1:57321/v1"
"#,
    )
    .unwrap();
    let mut profile = RelayProfile::default();

    backfill_relay_profile_from_home(temp.path(), &mut profile).unwrap();

    assert_eq!(profile.context_window, "1000000");
    assert_eq!(profile.auto_compact_limit, "900000");
    assert!(
        profile
            .config_contents
            .contains("model_context_window = 1000000")
    );
    assert!(
        profile
            .config_contents
            .contains("model_auto_compact_token_limit = 900000")
    );
}

#[test]
fn backfill_relay_profile_with_common_strips_common_config_for_switching() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("config.toml"),
        r#"model = "gpt-5"
model_provider = "live"
[model_providers.live]
base_url = "https://relay.example/v1"

[mcp_servers.context7]
command = "npx"
"#,
    )
    .unwrap();
    std::fs::write(
        temp.path().join("auth.json"),
        r#"{"OPENAI_API_KEY":"sk-live"}"#,
    )
    .unwrap();
    let mut profile = RelayProfile::default();
    let mut common = r#"[mcp_servers.context7]
command = "npx"
"#
    .to_string();

    backfill_relay_profile_from_home_with_common(temp.path(), &mut profile, &mut common).unwrap();

    assert_eq!(profile.model, "gpt-5");
    assert!(!profile.config_contents.contains("[mcp_servers.context7]"));
    assert!(
        profile
            .config_contents
            .contains(r#"model_provider = "live""#)
    );
    assert_eq!(profile.auth_contents, r#"{"OPENAI_API_KEY":"sk-live"}"#);
}

#[test]
fn backfill_pure_api_profile_preserves_archived_credentials() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("config.toml"),
        r#"model = "gpt-live"
model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://relay.example/v1"
"#,
    )
    .unwrap();
    std::fs::write(
        temp.path().join("auth.json"),
        r#"{"OPENAI_API_KEY":"sk-login","tokens":{"access_token":"live"}}"#,
    )
    .unwrap();
    let mut profile = RelayProfile {
        relay_mode: RelayMode::PureApi,
        config_contents: r#"model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://relay.example/v1"
"#
        .to_string(),
        auth_contents: r#"{"OPENAI_API_KEY":"sk-provider","vendor":"stored"}"#.to_string(),
        ..RelayProfile::default()
    };
    let mut common = String::new();

    backfill_relay_profile_from_home_with_common(temp.path(), &mut profile, &mut common).unwrap();

    let auth: serde_json::Value = serde_json::from_str(&profile.auth_contents).unwrap();
    assert_eq!(auth["OPENAI_API_KEY"], "sk-provider");
    assert_eq!(auth["vendor"], "stored");
    assert!(auth.get("tokens").is_none());
    assert_eq!(relay_profile_api_key(&profile), "sk-provider");
}

#[test]
fn backfill_official_mix_profile_preserves_provider_key_and_live_login() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("config.toml"),
        r#"model = "gpt-live"
model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://relay.example/v1"
experimental_bearer_token = "sk-login"
"#,
    )
    .unwrap();
    std::fs::write(
        temp.path().join("auth.json"),
        r#"{"OPENAI_API_KEY":"sk-login","tokens":{"access_token":"live"}}"#,
    )
    .unwrap();
    let mut profile = RelayProfile {
        relay_mode: RelayMode::Official,
        official_mix_api_key: true,
        config_contents: r#"model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://relay.example/v1"
experimental_bearer_token = "sk-provider"
"#
        .to_string(),
        auth_contents: r#"{"tokens":{"access_token":"stored"}}"#.to_string(),
        ..RelayProfile::default()
    };
    let mut common = String::new();

    backfill_relay_profile_from_home_with_common(temp.path(), &mut profile, &mut common).unwrap();

    let auth: serde_json::Value = serde_json::from_str(&profile.auth_contents).unwrap();
    assert_eq!(auth["tokens"]["access_token"], "live");
    assert!(auth.get("OPENAI_API_KEY").is_none());
    assert_eq!(relay_profile_api_key(&profile), "sk-provider");
    assert!(
        profile
            .config_contents
            .contains("experimental_bearer_token = \"sk-provider\"")
    );
    assert!(
        !profile
            .config_contents
            .contains("experimental_bearer_token = \"sk-login\"")
    );
}

#[test]
fn backfill_relay_profile_with_common_reads_live_context_limits() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("config.toml"),
        r#"model = "mimo-v2.5-pro"
model_provider = "custom"
model_context_window = 1000000
model_auto_compact_token_limit = 900000

[model_providers.custom]
base_url = "http://127.0.0.1:57321/v1"

[mcp_servers.context7]
command = "npx"
"#,
    )
    .unwrap();
    let mut profile = RelayProfile::default();
    let mut common = r#"[mcp_servers.context7]
command = "npx"
"#
    .to_string();

    backfill_relay_profile_from_home_with_common(temp.path(), &mut profile, &mut common).unwrap();
    apply_relay_profile_files_to_home_with_context(temp.path(), &profile, &common).unwrap();

    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    assert_eq!(profile.context_window, "1000000");
    assert_eq!(profile.auto_compact_limit, "900000");
    assert!(config.contains("model_context_window = 1000000"));
    assert!(config.contains("model_auto_compact_token_limit = 900000"));
}

#[test]
fn backfill_relay_profile_with_common_tolerates_duplicate_live_toml() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("config.toml"),
        r#"model = "gpt-5.5"
model_reasoning_effort = "high"
model_provider = "aaa"
model_reasoning_effort = "high"

[model_providers.aaa]
base_url = "https://relay.example/v1"
experimental_bearer_token = "sk-live-token"

[marketplaces.openai-bundled]
last_updated = "new"

[marketplaces.openai-bundled]
last_updated = "old"

[plugins."superpowers@openai-curated"]
enabled = true
"#,
    )
    .unwrap();
    let mut profile = RelayProfile::default();
    let mut common = r#"[plugins."superpowers@openai-curated"]
enabled = true
"#
    .to_string();

    backfill_relay_profile_from_home_with_common(temp.path(), &mut profile, &mut common).unwrap();

    assert_eq!(profile.model, "gpt-5.5");
    assert!(
        profile
            .config_contents
            .contains(r#"model_reasoning_effort = "high""#)
    );
    assert_eq!(
        profile
            .config_contents
            .matches("model_reasoning_effort")
            .count(),
        1
    );
    assert_eq!(
        profile
            .config_contents
            .matches("[marketplaces.openai-bundled]")
            .count(),
        1
    );
    assert!(
        !profile
            .config_contents
            .contains("[plugins.\"superpowers@openai-curated\"]")
    );
    let auth: serde_json::Value = serde_json::from_str(&profile.auth_contents).unwrap();
    assert_eq!(auth["OPENAI_API_KEY"], "sk-live-token");
}

#[test]
fn backfill_relay_profile_with_common_lifts_bearer_token_to_auth() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("config.toml"),
        r#"model = "gpt-5"
model_provider = "live"
[model_providers.live]
base_url = "https://relay.example/v1"
experimental_bearer_token = "sk-live-token"
"#,
    )
    .unwrap();
    let mut profile = RelayProfile::default();
    let mut common = String::new();

    backfill_relay_profile_from_home_with_common(temp.path(), &mut profile, &mut common).unwrap();

    assert!(
        !profile
            .config_contents
            .contains("experimental_bearer_token")
    );
    let auth: serde_json::Value = serde_json::from_str(&profile.auth_contents).unwrap();
    assert_eq!(auth["OPENAI_API_KEY"], "sk-live-token");
}

#[test]
fn backfill_relay_profile_preserves_provider_auth_over_live_login_key() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("config.toml"),
        r#"model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://relay.example/v1"
experimental_bearer_token = "sk-old"
"#,
    )
    .unwrap();
    std::fs::write(
        temp.path().join("auth.json"),
        r#"{"OPENAI_API_KEY":"sk-edited"}"#,
    )
    .unwrap();
    let mut profile = RelayProfile {
        relay_mode: RelayMode::PureApi,
        base_url: "https://relay.example/v1".to_string(),
        auth_contents: r#"{"OPENAI_API_KEY":"sk-old"}"#.to_string(),
        ..RelayProfile::default()
    };
    let mut common = String::new();

    backfill_relay_profile_from_home_with_common(temp.path(), &mut profile, &mut common).unwrap();

    let auth: serde_json::Value = serde_json::from_str(&profile.auth_contents).unwrap();
    assert_eq!(auth["OPENAI_API_KEY"], "sk-old");
    assert!(
        profile
            .config_contents
            .contains(r#"experimental_bearer_token = "sk-old""#)
    );
}

#[test]
fn apply_relay_profile_preserves_provider_specific_id_in_live_config() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("auth.json"),
        r#"{"auth_mode":"chatgpt","tokens":{"access_token":"official"}}"#,
    )
    .unwrap();
    let mut provider_b = RelayProfile {
        id: "provider-b".to_string(),
        relay_mode: RelayMode::PureApi,
        config_contents: r#"model_provider = "aihubmix"
model = "gpt-5.4"
profile = "work"

[model_providers.aihubmix]
name = "AiHubMix"
base_url = "https://aihubmix.example/v1"
wire_api = "responses"
requires_openai_auth = true

[profiles.work]
model_provider = "aihubmix"
model = "gpt-5.4"
"#
        .to_string(),
        auth_contents: r#"{"OPENAI_API_KEY":"aihubmix-key"}"#.to_string(),
        ..RelayProfile::default()
    };

    apply_relay_profile_to_home_with_switch_rules(temp.path(), &provider_b, "").unwrap();
    let live_config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    assert!(live_config.contains(r#"model_provider = "aihubmix""#));
    assert!(live_config.contains("[model_providers.aihubmix]"));
    assert!(!live_config.contains("[model_providers.custom]"));

    let mut common = String::new();
    backfill_relay_profile_from_home_with_common(temp.path(), &mut provider_b, &mut common)
        .unwrap();

    assert!(
        provider_b
            .config_contents
            .contains(r#"model_provider = "aihubmix""#)
    );
    assert!(
        provider_b
            .config_contents
            .contains("[model_providers.aihubmix]")
    );
    assert!(provider_b.config_contents.contains(r#"name = "AiHubMix""#));
    assert!(
        provider_b
            .config_contents
            .contains(r#"model_provider = "aihubmix""#)
    );
    assert!(
        !provider_b
            .config_contents
            .contains("[model_providers.custom]")
    );
    let auth: serde_json::Value = serde_json::from_str(&provider_b.auth_contents).unwrap();
    assert_eq!(auth["OPENAI_API_KEY"], "aihubmix-key");
    assert!(auth.get("tokens").is_none());
}

#[test]
fn explicit_backfill_preserves_manual_provider_id_and_its_live_credentials() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("config.toml"),
        r#"model_provider = "manual_edit"
model = "gpt-5.4"

[model_providers.manual_edit]
name = "Manual Edit"
base_url = "https://manual.example/v1"
wire_api = "responses"
requires_openai_auth = true
"#,
    )
    .unwrap();
    std::fs::write(
        temp.path().join("auth.json"),
        r#"{"OPENAI_API_KEY":"sk-live"}"#,
    )
    .unwrap();

    let mut current = RelayProfile {
        id: "provider-a".to_string(),
        relay_mode: RelayMode::PureApi,
        config_contents: r#"model_provider = "old_snapshot"
model = "gpt-5.4"

[model_providers.old_snapshot]
name = "Old Snapshot"
base_url = "https://old.example/v1"
wire_api = "responses"
requires_openai_auth = true
"#
        .to_string(),
        auth_contents: r#"{"OPENAI_API_KEY":"sk-old"}"#.to_string(),
        ..RelayProfile::default()
    };
    let mut common = String::new();

    codex_plus_core::relay_config::backfill_relay_profile_from_home_with_common_and_policy(
        temp.path(), &mut current, &mut common,
        codex_plus_core::relay_config::RelayBackfillPolicy::AdoptLiveIdentity,
    ).unwrap();

    assert!(
        current
            .config_contents
            .contains(r#"model_provider = "manual_edit""#)
    );
    assert!(
        current
            .config_contents
            .contains("[model_providers.manual_edit]")
    );
    assert!(current.config_contents.contains(r#"name = "Manual Edit""#));
    assert!(!current.config_contents.contains("old_snapshot"));
    let auth: serde_json::Value = serde_json::from_str(&current.auth_contents).unwrap();
    assert_eq!(auth["OPENAI_API_KEY"], "sk-live");
}

#[test]
fn backfill_official_profile_promotes_external_pure_api_live_edit_before_switch() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("config.toml"),
        r#"model = "deepseek-chat"
model_provider = "manual_api"

[model_providers.manual_api]
name = "Manual API"
base_url = "https://manual.example/v1"
wire_api = "responses"
requires_openai_auth = true
"#,
    )
    .unwrap();
    std::fs::write(
        temp.path().join("auth.json"),
        r#"{"OPENAI_API_KEY":"sk-manual"}"#,
    )
    .unwrap();
    let mut current = RelayProfile {
        id: "official".to_string(),
        relay_mode: RelayMode::Official,
        official_mix_api_key: false,
        hide_official_usage_alert: false,
        config_contents: String::new(),
        auth_contents: r#"{"auth_mode":"chatgpt","tokens":{"access_token":"official"}}"#
            .to_string(),
        ..RelayProfile::default()
    };
    let mut common = String::new();

    backfill_relay_profile_from_home_with_common(temp.path(), &mut current, &mut common).unwrap();
    normalize_relay_profile_for_storage(&mut current).unwrap();

    assert_eq!(current.relay_mode, RelayMode::Official);
    assert!(!current.official_mix_api_key);
    assert!(current.config_contents.is_empty());
    assert!(current.api_key.is_empty());
    assert!(!current.auth_contents.contains("OPENAI_API_KEY"));
}

#[test]
fn backfill_official_profile_promotes_external_official_mix_live_edit_before_switch() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("config.toml"),
        r#"model = "deepseek-chat"
model_provider = "manual_mix"

[model_providers.manual_mix]
name = "Manual Mix"
base_url = "https://manual.example/v1"
wire_api = "responses"
requires_openai_auth = true
experimental_bearer_token = "sk-mix"
"#,
    )
    .unwrap();
    std::fs::write(
        temp.path().join("auth.json"),
        r#"{"auth_mode":"chatgpt","tokens":{"access_token":"official"}}"#,
    )
    .unwrap();
    let mut current = RelayProfile {
        id: "official".to_string(),
        relay_mode: RelayMode::Official,
        official_mix_api_key: false,
        hide_official_usage_alert: false,
        config_contents: String::new(),
        auth_contents: r#"{"auth_mode":"chatgpt","tokens":{"access_token":"old"}}"#.to_string(),
        ..RelayProfile::default()
    };
    let mut common = String::new();

    backfill_relay_profile_from_home_with_common(temp.path(), &mut current, &mut common).unwrap();
    normalize_relay_profile_for_storage(&mut current).unwrap();

    assert_eq!(current.relay_mode, RelayMode::Official);
    assert!(!current.official_mix_api_key);
    assert!(current.config_contents.is_empty());
    assert!(current.api_key.is_empty());
    assert!(!current.auth_contents.contains("OPENAI_API_KEY"));
}

#[test]
fn backfill_official_profile_does_not_promote_codex_plus_switch_live_config() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("config.toml"),
        r#"model = "deepseek-chat"
model_provider = "custom"

[model_providers.custom]
name = "custom"
base_url = "https://third-party.example/v1"
wire_api = "responses"
requires_openai_auth = true
"#,
    )
    .unwrap();
    std::fs::write(
        temp.path().join("auth.json"),
        r#"{"OPENAI_API_KEY":"sk-third-party"}"#,
    )
    .unwrap();
    let mut current = RelayProfile {
        id: "official".to_string(),
        relay_mode: RelayMode::Official,
        official_mix_api_key: false,
        hide_official_usage_alert: false,
        config_contents: String::new(),
        auth_contents: r#"{"auth_mode":"chatgpt","tokens":{"access_token":"official"}}"#
            .to_string(),
        ..RelayProfile::default()
    };
    let mut common = String::new();

    backfill_relay_profile_from_home_with_common(temp.path(), &mut current, &mut common).unwrap();
    normalize_relay_profile_for_storage(&mut current).unwrap();

    assert_eq!(current.relay_mode, RelayMode::Official);
    assert!(!current.official_mix_api_key);
    assert!(current.config_contents.is_empty());
    assert!(current.api_key.is_empty());
    assert!(!current.auth_contents.contains("OPENAI_API_KEY"));
}

#[test]
fn backfill_official_profile_does_not_promote_custom_numbered_live_config() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("config.toml"),
        r#"model = "gpt-5.5"
model_provider = "custom1"

[model_providers.custom1]
name = "custom1"
base_url = "https://third-party.example/v1"
wire_api = "responses"
requires_openai_auth = true
"#,
    )
    .unwrap();
    std::fs::write(
        temp.path().join("auth.json"),
        r#"{"OPENAI_API_KEY":"sk-third-party"}"#,
    )
    .unwrap();
    let mut current = RelayProfile {
        id: "official".to_string(),
        relay_mode: RelayMode::Official,
        official_mix_api_key: false,
        hide_official_usage_alert: false,
        config_contents: String::new(),
        auth_contents: r#"{"auth_mode":"chatgpt","tokens":{"access_token":"official"}}"#
            .to_string(),
        ..RelayProfile::default()
    };
    let mut common = String::new();

    backfill_relay_profile_from_home_with_common(temp.path(), &mut current, &mut common).unwrap();
    normalize_relay_profile_for_storage(&mut current).unwrap();

    assert_eq!(current.relay_mode, RelayMode::Official);
    assert!(!current.official_mix_api_key);
    assert!(current.config_contents.is_empty());
    assert!(current.api_key.is_empty());
    assert!(!current.auth_contents.contains("OPENAI_API_KEY"));
}

#[test]
fn backfill_official_mix_profile_keeps_key_after_switch_roundtrip_storage() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("config.toml"),
        r#"model = "gpt-5"
model_provider = "custom"

[model_providers.custom]
name = "custom"
base_url = "https://relay.example/v1"
wire_api = "responses"
requires_openai_auth = true
experimental_bearer_token = "sk-saved-mix"
"#,
    )
    .unwrap();
    std::fs::write(
        temp.path().join("auth.json"),
        r#"{"auth_mode":"chatgpt","tokens":{"access_token":"official"}}"#,
    )
    .unwrap();
    let mut profile = RelayProfile {
        id: "official-mix".to_string(),
        relay_mode: RelayMode::Official,
        official_mix_api_key: true,
        hide_official_usage_alert: false,
        config_contents: r#"model = "gpt-5"
model_provider = "custom"

[model_providers.custom]
name = "custom"
base_url = "https://relay.example/v1"
wire_api = "responses"
requires_openai_auth = true
experimental_bearer_token = "sk-saved-mix"
"#
        .to_string(),
        auth_contents: r#"{"auth_mode":"chatgpt","tokens":{"access_token":"official"}}"#
            .to_string(),
        ..RelayProfile::default()
    };
    let mut common = String::new();

    backfill_relay_profile_from_home_with_common(temp.path(), &mut profile, &mut common).unwrap();
    normalize_relay_profile_for_storage(&mut profile).unwrap();

    assert_eq!(profile.relay_mode, RelayMode::Official);
    assert!(profile.official_mix_api_key);
    assert_eq!(profile.api_key, "sk-saved-mix");
    assert!(
        profile
            .config_contents
            .contains(r#"experimental_bearer_token = "sk-saved-mix""#)
    );
    let auth: serde_json::Value = serde_json::from_str(&profile.auth_contents).unwrap();
    assert!(auth.get("OPENAI_API_KEY").is_none());
    assert_eq!(auth["tokens"]["access_token"], "official");
}

#[test]
fn backfill_official_mix_profile_keeps_mix_mode_when_live_auth_has_api_key() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("config.toml"),
        r#"model = "gpt-5"
model_provider = "custom"

[model_providers.custom]
name = "custom"
base_url = "https://relay.example/v1"
wire_api = "responses"
requires_openai_auth = true
experimental_bearer_token = "333333333333333333333"
"#,
    )
    .unwrap();
    std::fs::write(
        temp.path().join("auth.json"),
        r#"{"OPENAI_API_KEY":"333333333333333333333","auth_mode":"chatgpt","tokens":{"access_token":"official"}}"#,
    )
    .unwrap();
    let mut profile = RelayProfile {
        id: "official-mix".to_string(),
        relay_mode: RelayMode::Official,
        official_mix_api_key: true,
        hide_official_usage_alert: false,
        config_contents: r#"model = "gpt-5"
model_provider = "custom"

[model_providers.custom]
name = "custom"
base_url = "https://relay.example/v1"
wire_api = "responses"
requires_openai_auth = true
experimental_bearer_token = "22222222222222222222222222222222222"
"#
        .to_string(),
        auth_contents: r#"{"auth_mode":"chatgpt","tokens":{"access_token":"official"}}"#
            .to_string(),
        ..RelayProfile::default()
    };
    let mut common = String::new();

    backfill_relay_profile_from_home_with_common(temp.path(), &mut profile, &mut common).unwrap();
    normalize_relay_profile_for_storage(&mut profile).unwrap();

    assert_eq!(profile.relay_mode, RelayMode::Official);
    assert!(profile.official_mix_api_key);
    assert_eq!(profile.api_key, "22222222222222222222222222222222222");
    assert!(
        profile
            .config_contents
            .contains(r#"experimental_bearer_token = "22222222222222222222222222222222222""#)
    );
    assert!(!profile.auth_contents.contains("OPENAI_API_KEY"));
}

#[test]
fn apply_relay_profile_to_home_with_switch_rules_switches_auth_and_writes_provider_token() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("auth.json"),
        r#"{"auth_mode":"chatgpt","tokens":{"access_token":"official"}}"#,
    )
    .unwrap();
    let profile = RelayProfile {
        id: "relay-a".to_string(),
        relay_mode: RelayMode::PureApi,
        config_contents: r#"model = "qwen3-coder"
model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://relay.example/v1"
"#
        .to_string(),
        auth_contents: r#"{"OPENAI_API_KEY":"sk-new"}"#.to_string(),
        ..RelayProfile::default()
    };

    apply_relay_profile_to_home_with_switch_rules(temp.path(), &profile, "").unwrap();

    let auth = std::fs::read_to_string(temp.path().join("auth.json")).unwrap();
    let auth: serde_json::Value = serde_json::from_str(&auth).unwrap();
    assert_eq!(auth["OPENAI_API_KEY"], "sk-new");
    assert!(auth.get("auth_mode").is_none());
    assert!(auth.get("tokens").is_none());
    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    assert!(config.contains(r#"experimental_bearer_token = "sk-new""#));
    assert!(config.contains("requires_openai_auth = true"));
    assert!(config.contains(r#"model_provider = "custom""#));
    assert!(config.contains("[model_providers.custom]"));
}

#[test]
fn apply_relay_profile_to_home_with_switch_rules_repairs_incomplete_provider_config() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("config.toml"),
        r#"model = "live-model"
model_provider = "live_provider"

[model_providers.live_provider]
base_url = "https://live.example/v1"
experimental_bearer_token = "sk-live"
"#,
    )
    .unwrap();
    let profile = RelayProfile {
        id: "relay-a".to_string(),
        model: "qwen3-coder".to_string(),
        base_url: "https://relay.example/v1".to_string(),
        api_key: "sk-new".to_string(),
        relay_mode: RelayMode::PureApi,
        config_contents: r#"[model_providers.custom]
experimental_bearer_token = "sk-new"
"#
        .to_string(),
        auth_contents: r#"{"OPENAI_API_KEY":"sk-new"}"#.to_string(),
        ..RelayProfile::default()
    };

    apply_relay_profile_to_home_with_switch_rules(temp.path(), &profile, "").unwrap();

    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    assert!(config.contains(r#"model = "qwen3-coder""#));
    assert!(config.contains(r#"model_provider = "custom""#));
    assert!(config.contains("[model_providers.custom]"));
    assert!(config.contains(r#"name = "默认中转""#));
    assert!(config.contains(r#"wire_api = "responses""#));
    assert!(!config.contains("requires_openai_auth"));
    assert!(config.contains(r#"base_url = "https://relay.example/v1""#));
    assert!(config.contains(r#"experimental_bearer_token = "sk-new""#));
    assert!(!config.contains("live_provider"));
    assert!(!config.contains("https://live.example/v1"));
}

#[test]
fn apply_relay_profile_to_home_with_switch_rules_uses_config_contents_as_source() {
    let temp = tempfile::tempdir().unwrap();
    let profile = RelayProfile {
        id: "relay-a".to_string(),
        relay_mode: RelayMode::PureApi,
        config_contents: r#"model_provider = "max_ai"
model = "gpt-5.4"
disable_response_storage = true

[model_providers.max_ai]
name = "max_ai"
base_url = "https://max2.jojocode.com/v1"
wire_api = "responses"
requires_openai_auth = true
"#
        .to_string(),
        auth_contents: r#"{"OPENAI_API_KEY":"sk-new"}"#.to_string(),
        ..RelayProfile::default()
    };

    apply_relay_profile_to_home_with_switch_rules(temp.path(), &profile, "").unwrap();

    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    assert!(config.contains(r#"model = "gpt-5.4""#));
    assert!(config.contains("disable_response_storage = true"));
    assert!(config.contains(r#"model_provider = "max_ai""#));
    assert!(config.contains("[model_providers.max_ai]"));
    assert!(config.contains(r#"name = "默认中转""#));
    assert!(config.contains(r#"base_url = "https://max2.jojocode.com/v1""#));
    assert!(config.contains("requires_openai_auth = true"));
    assert!(config.contains(r#"experimental_bearer_token = "sk-new""#));
    assert!(!config.contains("[model_providers.custom]"));
}

#[test]
fn apply_relay_profile_to_home_with_switch_rules_preserves_unmanaged_live_context_entries() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("config.toml"),
        r#"model = "old"

[mcp_servers.manual]
command = "manual-command"

[plugins.manual]
enabled = true

[marketplaces.role-specific-plugins]
source_type = "local"
source = 'C:\Users\me\.codex\.tmp\marketplaces\role-specific-plugins'
"#,
    )
    .unwrap();
    let profile = RelayProfile {
        id: "relay-a".to_string(),
        relay_mode: RelayMode::PureApi,
        config_contents: r#"model = "gpt-5.5"
model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://relay.example/v1"
"#
        .to_string(),
        auth_contents: r#"{"OPENAI_API_KEY":"sk-new"}"#.to_string(),
        ..RelayProfile::default()
    };
    let common = r#"[mcp_servers.managed]
command = "managed-command"
"#;

    apply_relay_profile_to_home_with_switch_rules(temp.path(), &profile, common).unwrap();

    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    assert!(config.contains("[mcp_servers.manual]"));
    assert!(config.contains(r#"command = "manual-command""#));
    assert!(config.contains("[plugins.manual]"));
    assert!(config.contains("[mcp_servers.managed]"));
    assert!(config.contains(r#"command = "managed-command""#));
    assert!(config.contains("[marketplaces.role-specific-plugins]"));
    assert!(config.contains(r#"source_type = "local""#));
    assert!(config.contains("role-specific-plugins"));
}

/// 回归：切换供应商不得清空 live config 里的 MCP。
///
/// 旧版每个供应商带一份 `contextSelection`，从 cc-switch 导入的供应商会带着
/// 「空选择 + 已初始化」落库，于是切换时把 `[mcp_servers.*]` 整张表过滤成空表，
/// codex 直接读不到任何 MCP。现在条目启停只看条目自身的 `enabled`。
#[test]
fn apply_relay_profile_to_home_with_switch_rules_keeps_managed_and_manual_context_entries() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("config.toml"),
        r#"model = "old"

[mcp_servers.manual]
command = "manual-command"

[mcp_servers.managed]
command = "old-managed"
"#,
    )
    .unwrap();
    let profile = RelayProfile {
        id: "relay-a".to_string(),
        relay_mode: RelayMode::PureApi,
        config_contents: r#"model = "gpt-5.5"
model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://relay.example/v1"
"#
        .to_string(),
        auth_contents: r#"{"OPENAI_API_KEY":"sk-new"}"#.to_string(),
        ..RelayProfile::default()
    };
    let common = r#"[mcp_servers.managed]
command = "managed-command"

[mcp_servers.turned_off]
command = "off"
enabled = false
"#;

    apply_relay_profile_to_home_with_switch_rules(temp.path(), &profile, common).unwrap();

    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    // live 里手工加的条目不归我们管，必须原样留着
    assert!(config.contains("[mcp_servers.manual]"));
    assert!(config.contains("manual-command"));
    // 通用配置里启用的条目要覆盖 live 里的旧值
    assert!(config.contains("[mcp_servers.managed]"));
    assert!(config.contains("managed-command"));
    assert!(!config.contains("old-managed"));
    // 只有显式关掉的条目才不写入
    assert!(!config.contains("[mcp_servers.turned_off]"));
}

/// #3923：删除要连供应商自己存的配置一起清，否则切回那家供应商又会带回来；没有这一条的配置一个字节都不动。
#[test]
fn delete_context_entry_from_settings_also_cleans_provider_configs() {
    let untouched = "model = \"gpt-5\"   # 注释\n\n[mcp_servers.keep]\ncommand = \"keep\"\n";
    let mut settings = BackendSettings {
        relay_context_config_contents: "[mcp_servers.gone]\ncommand = \"npx\"\n".into(),
        relay_profiles: [
            "model = \"gpt-5\"\n\n[mcp_servers.gone]\ncommand = \"npx\"\n\n[mcp_servers.gone.env]\nA = \"1\"\n\n[mcp_servers.keep]\ncommand = \"keep\"\n",
            "mcp_servers = { gone = { command = \"npx\" }, keep = { command = \"keep\" } }\n",
            untouched,
            "not = = toml",
        ]
        .map(|config| RelayProfile { config_contents: config.into(), ..Default::default() })
        .to_vec(),
        ..Default::default()
    };
    delete_context_entry_from_settings(&mut settings, "mcp", "gone").unwrap();
    assert!(!settings.relay_context_config_contents.contains("gone"));
    for profile in &settings.relay_profiles[..2] {
        assert!(!profile.config_contents.contains("gone"), "{}", profile.config_contents);
        assert!(profile.config_contents.contains("keep"));
    }
    assert_eq!(settings.relay_profiles[2].config_contents, untouched);
    assert_eq!(settings.relay_profiles[3].config_contents, "not = = toml");
}

#[test]
fn sync_live_config_context_entries_preserves_unmanaged_live_entries() {
    let live = r#"model = "gpt-5"

[mcp_servers.manual]
command = "manual"

[mcp_servers.managed]
command = "old"
"#;
    let context = r#"[mcp_servers.managed]
command = "new"

[mcp_servers.disabled]
enabled = false
command = "disabled"
"#;

    let updated = sync_live_config_context_entries(live, context).unwrap();

    assert!(updated.contains("[mcp_servers.manual]"));
    assert!(updated.contains(r#"command = "manual""#));
    assert!(updated.contains("[mcp_servers.managed]"));
    assert!(updated.contains(r#"command = "new""#));
    assert!(!updated.contains("[mcp_servers.disabled]"));
}

#[test]
fn sync_live_config_context_entries_removes_disabled_managed_entries_from_live() {
    let live = r#"model = "gpt-5"

[mcp_servers.manual]
command = "manual"

[mcp_servers.managed]
command = "old"
"#;
    let context = r#"[mcp_servers.managed]
enabled = false
command = "old"
"#;

    let updated = sync_live_config_context_entries(live, context).unwrap();

    assert!(updated.contains("[mcp_servers.manual]"));
    assert!(!updated.contains("[mcp_servers.managed]"));
}

#[test]
fn disabling_one_managed_plugin_keeps_every_other_live_plugin() {
    // #675：在管理器里停用一个插件，其余插件（含 Codex 自己装的、未被托管的）必须原样保留。
    let live = r#"model = "gpt-5"

[plugins."github@openai-curated"]
enabled = true

[plugins."figma@openai-curated"]
enabled = true

[plugins."notion@codex-plus-market"]
enabled = true
"#;
    let context = r#"[plugins."notion@codex-plus-market"]
enabled = false

[plugins."figma@openai-curated"]
enabled = true
"#;

    let updated = sync_live_config_context_entries(live, context).unwrap();

    assert!(updated.contains(r#"[plugins."github@openai-curated"]"#), "{updated}");
    assert!(updated.contains(r#"[plugins."figma@openai-curated"]"#), "{updated}");
    // 停用的插件留在 live 里写成 `enabled = false`，不是整条删掉（#3115）。
    let doc = updated.parse::<toml_edit::DocumentMut>().unwrap();
    assert_eq!(
        doc["plugins"]["notion@codex-plus-market"]["enabled"].as_bool(),
        Some(false),
        "{updated}"
    );
}

/// #3115：在「插件配置」里停用内置插件（列表行的 Codex 标签、或编辑成 `enabled = false`）。
/// Codex 把 config.toml 里没有条目的插件当成「未安装」，内置插件随后会被当作启用装回，
/// 所以停用必须在 live 里落成 `enabled = false`；再启用时改回 true。
#[test]
fn disabling_a_live_bundled_plugin_writes_enabled_false_instead_of_removing_it() {
    let live = r#"model = "gpt-5"

[plugins."chrome@openai-bundled"]
enabled = true

[plugins."browser@openai-bundled"]
enabled = true
"#;
    let disabled = r#"[plugins."chrome@openai-bundled"]
enabled = false
"#;

    let updated = sync_live_config_context_entries(live, disabled).unwrap();
    let doc = updated.parse::<toml_edit::DocumentMut>().unwrap();
    assert_eq!(doc["plugins"]["chrome@openai-bundled"]["enabled"].as_bool(), Some(false), "{updated}");
    assert_eq!(doc["plugins"]["browser@openai-bundled"]["enabled"].as_bool(), Some(true), "{updated}");
    assert_eq!(updated.matches(r#"[plugins."chrome@openai-bundled"]"#).count(), 1, "{updated}");

    let enabled = r#"[plugins."chrome@openai-bundled"]
enabled = true
"#;
    let updated = sync_live_config_context_entries(&updated, enabled).unwrap();
    let doc = updated.parse::<toml_edit::DocumentMut>().unwrap();
    assert_eq!(doc["plugins"]["chrome@openai-bundled"]["enabled"].as_bool(), Some(true), "{updated}");
}

/// 切换供应商的 apply 流程同样要把停用的托管插件写成 `enabled = false`，
/// 不能被 live 里旧的 `enabled = true` 补回，也不能整条删掉（#3115）。
#[test]
fn relay_apply_writes_disabled_managed_plugin_as_enabled_false() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("config.toml"),
        r#"model = "gpt-5"

[plugins."chrome@openai-bundled"]
enabled = true
"#,
    )
    .unwrap();
    let mut profile = pure_api_profile_named("中转", r#"model = "qwen3-coder""#);
    profile.use_common_config = true;

    apply_relay_profile_with_preservation(
        temp.path(),
        &profile,
        "[plugins.\"chrome@openai-bundled\"]\nenabled = false\n",
        57321,
        false,
    )
    .unwrap();
    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    let doc = config.parse::<toml_edit::DocumentMut>().unwrap();
    assert_eq!(doc["plugins"]["chrome@openai-bundled"]["enabled"].as_bool(), Some(false), "{config}");
}

#[test]
fn sync_live_config_context_entries_keeps_live_when_managed_mcp_entry_lacks_transport() {
    // #2887：前端把 [mcp_servers.<id>.env] 压平后，managed 里只剩 env 键、
    // 没有 command/url；此时 live 里的完整条目不能被覆盖或删除。
    let live = r#"model = "gpt-5"

[mcp_servers.vivado]
command = "python"
args = ["-m", "vivado_mcp"]

[mcp_servers.vivado.env]
VIVADO_PATH = "/opt/vivado"

[mcp_servers.other]
command = "other"
"#;
    // managed 侧同 id 条目残缺（只有 env 子表的内容被压平进来）。
    let context = r#"[mcp_servers.vivado]
VIVADO_PATH = "/opt/vivado"
"#;

    let updated = sync_live_config_context_entries(live, context).unwrap();

    assert!(updated.contains("[mcp_servers.vivado]"), "{updated}");
    assert!(updated.contains(r#"command = "python""#), "{updated}");
    assert!(updated.contains("[mcp_servers.vivado.env]"), "{updated}");
    assert!(updated.contains(r#"VIVADO_PATH = "/opt/vivado""#), "{updated}");
    assert!(updated.contains("[mcp_servers.other]"), "{updated}");
}

#[test]
fn upsert_context_entry_rejects_mcp_body_without_transport() {
    // #2887：残缺 mcp 条目写进 common config 会让 Codex 拒载整份 config.toml。
    let error = upsert_context_entry_in_common_config(
        "",
        "mcp",
        "vivado",
        r#"VIVADO_PATH = "/opt/vivado""#,
    )
    .unwrap_err();

    assert!(error.to_string().contains("command"), "{error}");
}

#[test]
fn upsert_context_entry_keeps_env_subtable_in_mcp_body() {
    let updated = upsert_context_entry_in_common_config(
        "",
        "mcp",
        "vivado",
        r#"command = "python"
args = ["-m", "vivado_mcp"]

[env]
VIVADO_PATH = "/opt/vivado"
"#,
    )
    .unwrap();

    assert!(updated.contains("[mcp_servers.vivado]"), "{updated}");
    assert!(updated.contains(r#"command = "python""#), "{updated}");
    assert!(updated.contains("[mcp_servers.vivado.env]"), "{updated}");
    assert!(updated.contains(r#"VIVADO_PATH = "/opt/vivado""#), "{updated}");
}

#[test]
fn apply_relay_profile_to_home_with_switch_rules_writes_provider_even_when_auth_has_no_api_key() {
    let temp = tempfile::tempdir().unwrap();
    let profile = RelayProfile {
        id: "relay-empty-auth".to_string(),
        relay_mode: RelayMode::PureApi,
        config_contents: r#"model = "gpt-5.5"
model_provider = "custom"

[model_providers]

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "http://192.168.188.245:3001/v1"
"#
        .to_string(),
        auth_contents: "{}".to_string(),
        ..RelayProfile::default()
    };

    apply_relay_profile_to_home_with_switch_rules(temp.path(), &profile, "").unwrap();

    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    assert!(config.contains(r#"model = "gpt-5.5""#));
    assert!(config.contains(r#"model_provider = "custom""#));
    assert!(config.contains("[model_providers.custom]"));
    assert!(config.contains(r#"base_url = "http://192.168.188.245:3001/v1""#));
    assert!(config.contains("requires_openai_auth = true"));
}

#[test]
fn apply_relay_profile_to_home_with_switch_rules_switches_auth_even_when_provider_token_exists() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("auth.json"),
        r#"{"auth_mode":"chatgpt","tokens":{"access_token":"official"}}"#,
    )
    .unwrap();
    let profile = RelayProfile {
        id: "relay-provider-token".to_string(),
        relay_mode: RelayMode::PureApi,
        config_contents: r#"model = "gpt-5.5"
model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "http://192.168.188.245:3001/v1"
experimental_bearer_token = "sk-provider-token"
"#
        .to_string(),
        auth_contents: "{}".to_string(),
        ..RelayProfile::default()
    };

    apply_relay_profile_to_home_with_switch_rules(temp.path(), &profile, "").unwrap();

    let auth = std::fs::read_to_string(temp.path().join("auth.json")).unwrap();
    let auth: serde_json::Value = serde_json::from_str(&auth).unwrap();
    assert!(auth.as_object().is_some_and(|object| object.is_empty()));

    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    assert!(config.contains(r#"experimental_bearer_token = "sk-provider-token""#));
    assert!(config.contains("requires_openai_auth = true"));
}

#[test]
fn apply_official_mix_profile_clears_live_auth_api_key_and_keeps_login() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("auth.json"),
        r#"{"OPENAI_API_KEY":"sk-pure-api","auth_mode":"chatgpt","tokens":{"access_token":"official"}}"#,
    )
    .unwrap();
    let profile = RelayProfile {
        id: "official-mix".to_string(),
        relay_mode: RelayMode::Official,
        official_mix_api_key: true,
        hide_official_usage_alert: false,
        config_contents: r#"model = "gpt-5"
model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://relay.example/v1"
experimental_bearer_token = "sk-official-mix"
"#
        .to_string(),
        auth_contents: r#"{"auth_mode":"chatgpt","tokens":{"access_token":"official"}}"#
            .to_string(),
        ..RelayProfile::default()
    };

    apply_relay_profile_to_home_with_switch_rules(temp.path(), &profile, "").unwrap();

    let auth = std::fs::read_to_string(temp.path().join("auth.json")).unwrap();
    let auth: serde_json::Value = serde_json::from_str(&auth).unwrap();
    assert!(auth.get("OPENAI_API_KEY").is_none());
    assert_eq!(auth["auth_mode"], "chatgpt");
    assert_eq!(auth["tokens"]["access_token"], "official");

    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    assert!(config.contains(r#"experimental_bearer_token = "sk-official-mix""#));
    assert!(config.contains("requires_openai_auth = true"));
    assert!(config.contains(r#"openai_base_url = "http://127.0.0.1:57321/v1""#));
}

/// 造一份 ChatGPT 登录：`subject` + `account` 决定是哪个账号，`generation` 是第几代 token。
fn chatgpt_login(subject: &str, account: &str, generation: &str, last_refresh: &str) -> String {
    let claims = serde_json::json!({
        "iss": "https://auth.openai.com",
        "sub": subject,
        "https://api.openai.com/auth": { "chatgpt_account_id": account },
    });
    let id_token = format!(
        "{}.{}.sig-{generation}",
        base64_url_no_pad(r#"{"alg":"none"}"#),
        base64_url_no_pad(&claims.to_string())
    );
    serde_json::json!({
        "auth_mode": "chatgpt",
        "last_refresh": last_refresh,
        "tokens": {
            "id_token": id_token,
            "access_token": format!("access-{generation}"),
            "refresh_token": format!("refresh-{generation}"),
            "account_id": account,
        }
    })
    .to_string()
}

#[test]
fn official_login_refresh_compares_instants_and_keeps_live_on_ambiguous_dates() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("auth.json");
    for (live, saved, expected) in [
        ("2026-10-02T04:00:00Z", "2026-10-02T10:00:00+08:00", "live"),
        ("2026-10-02T04:00:00.9Z", "2026-10-02T04:00:00Z", "live"),
        ("2026-10-02T04:00:00Z", "2026-10-02T12:00:00.0+08:00", "live"),
        ("2026-10-02T04:00:00Z", "invalid", "live"),
        ("", "2026-10-02T04:00:00Z", "live"),
        ("2026-10-02T04:00:00Z", "2026-10-02T03:00:00-02:00", "saved"),
        ("2026-10-02T04:00:00Z", "2026-10-02T04:00:00.01Z", "saved"),
    ] {
        std::fs::write(&path, chatgpt_login("user", "workspace", "live", live)).unwrap();
        let snapshot = chatgpt_login("user", "workspace", "saved", saved);
        clear_relay_config_to_home_with_auth(temp.path(), Some(&snapshot)).unwrap();
        let actual: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(actual["tokens"]["refresh_token"], format!("refresh-{expected}"));
    }
}

#[test]
fn clearing_injection_and_legacy_official_profiles_keep_the_newer_login() {
    let temp = tempfile::tempdir().unwrap();
    let auth_path = temp.path().join("auth.json");
    let live = chatgpt_login("user", "workspace", "new", "2026-10-02T00:00:00Z");
    let saved = chatgpt_login("user", "workspace", "old", "2026-10-01T00:00:00Z");
    std::fs::write(&auth_path, live).unwrap();
    clear_relay_config_to_home_with_auth(temp.path(), Some(&saved)).unwrap();
    let read = || serde_json::from_slice::<serde_json::Value>(&std::fs::read(&auth_path).unwrap()).unwrap();
    assert_eq!(read()["tokens"]["refresh_token"], "refresh-new");
    let profile = RelayProfile {
        relay_mode: RelayMode::Official,
        official_mix_api_key: false,
        auth_contents: saved,
        ..RelayProfile::default()
    };
    apply_relay_profile_to_home_with_switch_rules(temp.path(), &profile, "").unwrap();
    assert_eq!(read()["tokens"]["refresh_token"], "refresh-new");
    let other = chatgpt_login("user", "other", "other", "2026-10-01T00:00:00Z");
    clear_relay_config_to_home_with_auth(temp.path(), Some(&other)).unwrap();
    assert_eq!(read()["tokens"]["account_id"], "other");
}

/// 回归（#3129）：几个供应商各存着同一账号的旧登录快照。切过去时不能把快照里已经轮换掉的
/// refresh token 写回 live，否则 Codex 重开就要求重新登录。
#[test]
fn switching_to_official_profile_keeps_newer_live_login_of_the_same_account() {
    let profile_with = |auth_contents: String| RelayProfile {
        id: "official-mix".to_string(),
        relay_mode: RelayMode::Official,
        official_mix_api_key: true,
        hide_official_usage_alert: false,
        config_contents: r#"model = "gpt-5"
model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://relay.example/v1"
experimental_bearer_token = "sk-official-mix"
"#
        .to_string(),
        auth_contents,
        ..RelayProfile::default()
    };
    let refresh_token_after = |live: Option<String>, snapshot: String| {
        let temp = tempfile::tempdir().unwrap();
        if let Some(live) = live {
            std::fs::write(temp.path().join("auth.json"), live).unwrap();
        }
        apply_relay_profile_to_home_with_switch_rules(temp.path(), &profile_with(snapshot), "").unwrap();
        let auth: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(temp.path().join("auth.json")).unwrap()).unwrap();
        assert!(auth.get("OPENAI_API_KEY").is_none(), "{auth}");
        auth["tokens"]["refresh_token"].as_str().unwrap().to_string()
    };
    let stale_snapshot = || chatgpt_login("user-a", "acct-a", "old", "2026-10-26T08:00:00Z");

    // 同一个账号：live 里是 Codex 刷新过的新一代，保留它。
    let mut live: serde_json::Value =
        serde_json::from_str(&chatgpt_login("user-a", "acct-a", "new", "2026-11-17T03:00:00Z")).unwrap();
    live["OPENAI_API_KEY"] = serde_json::json!("sk-left-over");
    assert_eq!(refresh_token_after(Some(live.to_string()), stale_snapshot()), "refresh-new");

    // 同一个账号，但快照的刷新时间更晚（用户刚换上的）：用快照。
    assert_eq!(
        refresh_token_after(
            Some(chatgpt_login("user-a", "acct-a", "new", "2026-10-01T00:00:00Z")),
            stale_snapshot()
        ),
        "refresh-old"
    );

    // live 是另一个账号、同一用户的另一个工作区、或没有登录：以快照为准，和以前一样。
    for live in [
        Some(chatgpt_login("user-b", "acct-b", "new", "2026-11-17T03:00:00Z")),
        Some(chatgpt_login("user-a", "acct-team", "new", "2026-11-17T03:00:00Z")),
        Some(r#"{"OPENAI_API_KEY":"sk-pure-api"}"#.to_string()),
        None,
    ] {
        assert_eq!(refresh_token_after(live, stale_snapshot()), "refresh-old");
    }
}

#[test]
fn uninstall_cleanup_restores_config_pointing_to_local_proxy() {
    // issue #406：卸载后本地代理已不存在，残留的 127.0.0.1:57321 让官方 Codex 一直 502。
    let temp = tempfile::tempdir().unwrap();
    let original = r#"model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "http://127.0.0.1:57321/v1"
experimental_bearer_token = "sk-test-redacted"

[features]
js_repl = false
"#;
    std::fs::write(temp.path().join("config.toml"), original).unwrap();

    assert!(clear_managed_proxy_config_for_uninstall(temp.path()).unwrap());

    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    assert!(!config.contains("127.0.0.1"), "{config}");
    assert!(!config.contains("model_provider"), "{config}");
    assert!(!config.contains("sk-test-redacted"), "{config}");
    assert!(config.contains("js_repl = false"), "{config}");
    // 清理前必须留一份原始备份，用户可以找回。
    let backups: Vec<_> = std::fs::read_dir(temp.path().join("backups"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(backups.len(), 1);
    assert_eq!(
        std::fs::read_to_string(backups[0].join("config.toml")).unwrap(),
        original
    );
    // 再次执行不应重复改动。
    assert!(!clear_managed_proxy_config_for_uninstall(temp.path()).unwrap());
}

#[test]
fn uninstall_cleanup_keeps_config_with_remote_relay_untouched() {
    let temp = tempfile::tempdir().unwrap();
    let original = r#"model_provider = "custom"

[model_providers.custom]
name = "deepseek"
base_url = "https://api.deepseek.com"
wire_api = "responses"
requires_openai_auth = true
"#;
    std::fs::write(temp.path().join("config.toml"), original).unwrap();

    assert!(!clear_managed_proxy_config_for_uninstall(temp.path()).unwrap());

    assert_eq!(
        std::fs::read_to_string(temp.path().join("config.toml")).unwrap(),
        original
    );
    assert!(!temp.path().join("backups").exists());
}

#[test]
fn uninstall_cleanup_without_config_is_noop() {
    let temp = tempfile::tempdir().unwrap();
    assert!(!clear_managed_proxy_config_for_uninstall(temp.path()).unwrap());
    assert!(!temp.path().join("config.toml").exists());
}

#[test]
fn clear_relay_config_preserves_unrelated_custom_loopback_overrides() {
    for url in [
        "http://127.0.0.1:15721/v1",
        "http://127.0.0.1:15721/gw/codex/v1",
        "http://[::1]:15721/custom",
        "https://localhost:15721/custom/backend-api",
    ] {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("config.toml");
        std::fs::write(
            &path,
            format!("openai_base_url = '{url}'\nchatgpt_base_url = '{url}'\n"),
        )
        .unwrap();
        clear_relay_config_to_home(home.path()).unwrap();
        let config: toml::Value = std::fs::read_to_string(path).unwrap().parse().unwrap();
        assert_eq!(config.get("openai_base_url").and_then(toml::Value::as_str), Some(url));
        assert_eq!(config.get("chatgpt_base_url").and_then(toml::Value::as_str), Some(url));
    }
}

#[test]
fn clear_relay_config_removes_only_managed_openai_base_url() {
    let managed = tempfile::tempdir().unwrap();
    std::fs::write(
        managed.path().join("config.toml"),
        r#"openai_base_url = "http://127.0.0.1:57321/v1"
model_provider = "custom"

[model_providers.custom]
base_url = "https://relay.example/v1"
"#,
    )
    .unwrap();
    clear_relay_config_to_home(managed.path()).unwrap();
    let config = std::fs::read_to_string(managed.path().join("config.toml")).unwrap();
    assert!(!config.contains("openai_base_url"));

    let custom = tempfile::tempdir().unwrap();
    std::fs::write(
        custom.path().join("config.toml"),
        r#"openai_base_url = "https://user-openai.example/v1"
model_provider = "custom"

[model_providers.custom]
base_url = "https://relay.example/v1"
"#,
    )
    .unwrap();
    clear_relay_config_to_home(custom.path()).unwrap();
    let config = std::fs::read_to_string(custom.path().join("config.toml")).unwrap();
    assert!(config.contains(r#"openai_base_url = "https://user-openai.example/v1""#));

    let foreign_loopback = tempfile::tempdir().unwrap();
    std::fs::write(
        foreign_loopback.path().join("config.toml"),
        r#"openai_base_url = "http://127.0.0.1:3425/backend-api/codex"
chatgpt_base_url = "https://localhost:57322/backend-api/"
model_provider = "custom"

[model_providers.custom]
base_url = "http://127.0.0.1:3425/v1"

[model_providers.codex_plus_managed]
name = "OpenAI"
wire_api = "responses"
requires_openai_auth = true
base_url = "http://127.0.0.1:3425/backend-api/codex"
"#,
    )
    .unwrap();
    clear_relay_config_to_home(foreign_loopback.path()).unwrap();
    let config = std::fs::read_to_string(foreign_loopback.path().join("config.toml")).unwrap();
    assert!(!config.contains("openai_base_url"), "{config}");
    assert!(!config.contains("chatgpt_base_url"), "{config}");
    assert!(!config.contains("127.0.0.1:3425"), "{config}");
}

#[test]
fn apply_official_mix_profile_keeps_config_token_when_api_key_field_is_empty() {
    let temp = tempfile::tempdir().unwrap();
    let profile = RelayProfile {
        id: "official-mix".to_string(),
        relay_mode: RelayMode::Official,
        official_mix_api_key: true,
        hide_official_usage_alert: false,
        config_contents: r#"model = "gpt-5"
model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://relay.example/v1"
experimental_bearer_token = "sk-from-config"
"#
        .to_string(),
        auth_contents: String::new(),
        api_key: String::new(),
        ..RelayProfile::default()
    };

    apply_relay_profile_to_home_with_switch_rules(temp.path(), &profile, "").unwrap();

    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    assert!(config.contains(r#"experimental_bearer_token = "sk-from-config""#));
    let auth = std::fs::read_to_string(temp.path().join("auth.json")).unwrap();
    assert!(auth.trim().is_empty());
}

#[test]
fn strip_common_config_with_duplicate_context_tables_preserves_provider_config() {
    let config = r#"model = "gpt-5.5"
model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "http://192.168.188.245:3001/v1"
"#;
    let common = r#"model_reasoning_effort = "high"

[mcp_servers]

[plugins."documents@openai-primary-runtime"]
enabled = true

[mcp_servers]

[mcp_servers.ida-pro-mcp]
command = "python"
"#;

    let stripped = strip_common_config_from_config(config, common).unwrap();

    assert!(stripped.contains(r#"model = "gpt-5.5""#));
    assert!(stripped.contains(r#"model_provider = "custom""#));
    assert!(stripped.contains("[model_providers.custom]"));
    assert!(stripped.contains(r#"base_url = "http://192.168.188.245:3001/v1""#));
}

#[test]
fn apply_relay_profile_to_home_with_switch_rules_survives_official_roundtrip() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("config.toml"),
        r#"model = "gpt-5"
model_provider = "custom"

[model_providers.custom]
name = "custom"
base_url = "https://old.example/v1"
wire_api = "responses"
requires_openai_auth = true
experimental_bearer_token = "sk-old"
"#,
    )
    .unwrap();
    std::fs::write(
        temp.path().join("auth.json"),
        r#"{"OPENAI_API_KEY":"sk-old","tokens":{"access_token":"official"}}"#,
    )
    .unwrap();

    clear_relay_config_to_home(temp.path()).unwrap();
    let mut official = RelayProfile {
        relay_mode: RelayMode::Official,
        use_common_config: true,
        ..RelayProfile::default()
    };
    let mut common = String::new();
    backfill_relay_profile_from_home_with_common(temp.path(), &mut official, &mut common).unwrap();

    let mut relay = RelayProfile {
        id: "relay-a".to_string(),
        model: "gpt-5.4".to_string(),
        base_url: "https://max2.jojocode.com/v1".to_string(),
        api_key: "sk-new".to_string(),
        relay_mode: RelayMode::PureApi,
        config_contents: r#"[model_providers.custom]
experimental_bearer_token = "sk-new"
"#
        .to_string(),
        auth_contents: r#"{"OPENAI_API_KEY":"sk-new"}"#.to_string(),
        ..RelayProfile::default()
    };
    normalize_relay_profile_for_storage(&mut relay).unwrap();
    apply_relay_profile_to_home_with_switch_rules(temp.path(), &relay, "").unwrap();

    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    assert!(config.contains(r#"model = "gpt-5.4""#));
    assert!(config.contains(r#"model_provider = "custom""#));
    assert!(config.contains("[model_providers.custom]"));
    assert!(config.contains(r#"name = "默认中转""#));
    assert!(config.contains(r#"base_url = "https://max2.jojocode.com/v1""#));
    assert!(config.contains(r#"wire_api = "responses""#));
    assert!(!config.contains("requires_openai_auth"));
    assert!(config.contains(r#"experimental_bearer_token = "sk-new""#));
}

#[test]
fn backfill_relay_profile_from_official_config_without_model_providers_does_not_panic() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("config.toml"),
        r#"model = "gpt-5"

[features]
goals = true
"#,
    )
    .unwrap();
    std::fs::write(
        temp.path().join("auth.json"),
        r#"{"auth_mode":"chatgpt","tokens":{"access_token":"official"}}"#,
    )
    .unwrap();
    let mut profile = RelayProfile::default();
    let mut common = String::new();

    backfill_relay_profile_from_home_with_common(temp.path(), &mut profile, &mut common).unwrap();

    assert!(profile.config_contents.contains(r#"model = "gpt-5""#));
    assert!(!profile.auth_contents.is_empty());
}

fn base64_url_no_pad(value: &str) -> String {
    use base64::Engine;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(value.as_bytes())
}

#[test]
fn apply_relay_profile_generates_model_catalog_for_suffixed_models() {
    let temp = tempfile::tempdir().unwrap();
    let profile = RelayProfile {
        id: "relay-a".to_string(),
        name: "Relay A".to_string(),
        model: "deepseek-v4-pro".to_string(),
        relay_mode: RelayMode::PureApi,
        config_contents: r#"model = "deepseek-v4-pro"
model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://relay.example/v1"
experimental_bearer_token = "sk-new"
"#
        .to_string(),
        auth_contents: r#"{"OPENAI_API_KEY":"sk-new"}"#.to_string(),
        model_insert_mode: Default::default(),
        model_list: "deepseek-v4-pro[1M]\nclaude-sonnet-4[200K]".to_string(),
        context_window: "272000".to_string(),
        auto_compact_limit: String::new(),
        ..RelayProfile::default()
    };

    apply_relay_profile_files_to_home_with_context(temp.path(), &profile, "").unwrap();

    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    assert_managed_catalog_pointer(temp.path(), &config, "relay-a.json");
    let catalog_path = temp.path().join("model-catalogs").join("relay-a.json");
    assert!(catalog_path.exists());
    let catalog = std::fs::read_to_string(&catalog_path).unwrap();
    assert!(catalog.contains(r#""slug": "deepseek-v4-pro""#));
    assert!(catalog.contains(r#""context_window": 1000000"#));
    assert!(catalog.contains(r#""slug": "claude-sonnet-4""#));
    assert!(catalog.contains(r#""context_window": 200000"#));
    // 后缀不得进入 catalog 或 config
    assert!(!catalog.contains("[1M]"));
    assert!(!config.contains("[1M]"));
}

#[test]
fn apply_relay_profile_generates_catalog_for_custom_responses_with_model_routes() {
    // #2137：自定义 Responses provider 带 model_routes 时必须生成 catalog，
    // 否则路由目标拿不到模型元数据，模型选择器只显示「自定义」。
    // 同时守护反向契约：无 model_routes 的平铺 model_list 仍不落盘（见下一条测试）。
    let temp = tempfile::tempdir().unwrap();
    let profile = RelayProfile {
        id: "relay-routes".to_string(),
        name: "Relay Routes".to_string(),
        model: "gpt-5.6-sol".to_string(),
        relay_mode: RelayMode::PureApi,
        config_contents: r#"model = "gpt-5.6-sol"
model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://relay.example/v1"
experimental_bearer_token = "sk-new"
"#
        .to_string(),
        auth_contents: r#"{"OPENAI_API_KEY":"sk-new"}"#.to_string(),
        model_insert_mode: Default::default(),
        model_list: "gpt-5.6-sol".to_string(),
        model_routes: vec![RelayModelRoute {
            model: "gpt-5.6-sol".to_string(),
            target_relay_id: "target".to_string(),
            target_model: String::new(),
        }],
        ..RelayProfile::default()
    };

    apply_relay_profile_files_to_home_with_context(temp.path(), &profile, "").unwrap();

    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    assert_managed_catalog_pointer(temp.path(), &config, "relay-routes.json");
    let catalog = std::fs::read_to_string(
        temp.path().join("model-catalogs").join("relay-routes.json"),
    )
    .unwrap();
    assert!(catalog.contains(r#""slug": "gpt-5.6-sol""#), "{catalog}");
}

#[test]
fn apply_relay_profile_no_catalog_for_custom_responses_without_model_routes() {
    // 与上一条配对：没有 model_routes 时保持「平铺 model_list 不落盘」的既有契约。
    let temp = tempfile::tempdir().unwrap();
    let profile = RelayProfile {
        id: "relay-flat".to_string(),
        name: "Relay Flat".to_string(),
        model: "qwen3-coder".to_string(),
        relay_mode: RelayMode::PureApi,
        config_contents: r#"model = "qwen3-coder"
model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://relay.example/v1"
experimental_bearer_token = "sk-new"
"#
        .to_string(),
        auth_contents: r#"{"OPENAI_API_KEY":"sk-new"}"#.to_string(),
        model_insert_mode: Default::default(),
        model_list: "qwen3-coder".to_string(),
        ..RelayProfile::default()
    };

    apply_relay_profile_files_to_home_with_context(temp.path(), &profile, "").unwrap();

    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    assert!(
        !config.contains("model_catalog_json"),
        "flat model_list without routes must not write a catalog: {config}"
    );
    assert!(!temp.path().join("model-catalogs").exists());
}

#[test]
fn apply_relay_profile_refreshes_existing_managed_catalog_when_models_change() {
    // #2081：供应商渠道的模型列表变化后，已存在的托管 catalog 必须重建，
    // 否则 Codex 重启后仍显示旧模型列表。
    let temp = tempfile::tempdir().unwrap();
    let mut profile = RelayProfile {
        id: "relay-a".to_string(),
        name: "Relay A".to_string(),
        model: "qwen3-coder".to_string(),
        relay_mode: RelayMode::PureApi,
        config_contents: r#"model = "qwen3-coder"
model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://relay.example/v1"
experimental_bearer_token = "sk-new"
"#
        .to_string(),
        auth_contents: r#"{"OPENAI_API_KEY":"sk-new"}"#.to_string(),
        model_insert_mode: Default::default(),
        model_list: "qwen3-coder".to_string(),
        context_window: "200000".to_string(),
        ..RelayProfile::default()
    };
    apply_relay_profile_files_to_home_with_context(temp.path(), &profile, "").unwrap();
    let catalog_path = temp.path().join("model-catalogs").join("relay-a.json");
    let before = std::fs::read_to_string(&catalog_path).unwrap();
    assert!(before.contains(r#""slug": "qwen3-coder""#), "{before}");
    assert!(!before.contains(r#""slug": "kimi-k3""#));

    // 用户更新了渠道模型列表（不再带窗口设置，只有平铺列表）。
    profile.model_list = "qwen3-coder\nkimi-k3".to_string();
    profile.context_window = String::new();
    apply_relay_profile_files_to_home_with_context(temp.path(), &profile, "").unwrap();

    let after = active_managed_catalog(temp.path(), "relay-a");
    assert!(after["models"].as_array().unwrap().iter().any(|model| model["slug"] == "kimi-k3"));
    assert_eq!(std::fs::read_to_string(&catalog_path).unwrap(), before);
}

#[test]
fn apply_relay_profile_writes_catalog_for_context_window_without_suffix() {
    let temp = tempfile::tempdir().unwrap();
    let profile = RelayProfile {
        id: "relay-a".to_string(),
        name: "Relay A".to_string(),
        model: "qwen3-coder".to_string(),
        relay_mode: RelayMode::PureApi,
        config_contents: r#"model = "qwen3-coder"
model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://relay.example/v1"
experimental_bearer_token = "sk-new"
"#
        .to_string(),
        auth_contents: r#"{"OPENAI_API_KEY":"sk-new"}"#.to_string(),
        model_insert_mode: Default::default(),
        model_list: "deepseek-coder\nqwen3-coder".to_string(),
        context_window: "200000".to_string(),
        auto_compact_limit: "160000".to_string(),
        ..RelayProfile::default()
    };

    apply_relay_profile_files_to_home_with_context(temp.path(), &profile, "").unwrap();

    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    assert!(config.contains("model_catalog_json"));
    assert!(config.contains("model_context_window = 200000"));
    let catalog = std::fs::read_to_string(
        temp.path().join("model-catalogs").join("relay-a.json"),
    )
    .unwrap();
    assert!(catalog.contains(r#""context_window": 200000"#), "{catalog}");
}

#[test]
fn apply_relay_profile_generates_compatible_gpt56_catalog_without_suffix() {
    let temp = tempfile::tempdir().unwrap();
    let profile = RelayProfile {
        id: "relay-gpt56".to_string(),
        model: "gpt-5.6-sol".to_string(),
        relay_mode: RelayMode::PureApi,
        config_contents: r#"model = "gpt-5.6-sol"
model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://relay.example/v1"
experimental_bearer_token = "sk-new"
"#
        .to_string(),
        auth_contents: r#"{"OPENAI_API_KEY":"sk-new"}"#.to_string(),
        model_list: "gpt-5.6-sol\ngpt-5.6-terra\ngpt-5.6-luna".to_string(),
        ..RelayProfile::default()
    };

    apply_relay_profile_files_to_home_with_context(temp.path(), &profile, "").unwrap();

    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    assert_managed_catalog_pointer(temp.path(), &config, "relay-gpt56.json");
    let catalog: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(temp.path().join("model-catalogs").join("relay-gpt56.json"))
            .unwrap(),
    )
    .unwrap();
    let sol = catalog["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|model| model["slug"] == "gpt-5.6-sol")
        .unwrap();
    assert_eq!(sol["context_window"], 272_000);
    assert!(sol["max_context_window"].is_null());
    assert_eq!(sol["default_reasoning_level"], "low");
    assert_eq!(sol["service_tiers"][0]["id"], "priority");
    assert_eq!(sol["supports_search_tool"], true);
    assert_eq!(sol["use_responses_lite"], false);
    assert_eq!(sol["multi_agent_version"], "v2");
}

#[test]
fn apply_relay_profile_preserves_live_multi_agent_features() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("config.toml"),
        "model = \"old\"\n[features]\nmulti_agent_v2 = true\nmemories = true\n",
    )
    .unwrap();
    let profile = RelayProfile {
        id: "relay-features".to_string(),
        model: "gpt-5.6-sol".to_string(),
        config_contents: "model = \"gpt-5.6-sol\"\n".to_string(),
        model_list: "gpt-5.6-sol".to_string(),
        ..RelayProfile::default()
    };

    apply_relay_profile_files_to_home_with_context(temp.path(), &profile, "").unwrap();

    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    let parsed: toml::Value = toml::from_str(&config).unwrap();
    assert_eq!(parsed["features"]["multi_agent_v2"].as_bool(), Some(true));
    assert_eq!(parsed["features"]["memories"].as_bool(), Some(true));
}

/// #2683：供应商显式 v1 压过 Lite 场景的自动 v2 与内置模板默认，
/// 且同步把 [features] multi_agent_v2 压为 false（闸门开启会单向覆盖 v1）。
#[test]
fn provider_multi_agent_v1_overrides_auto_v2_and_gates_features() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("config.toml"),
        "model = \"old\"\n[features]\nmulti_agent_v2 = true\n",
    )
    .unwrap();
    let profile = RelayProfile {
        id: "relay-ma-v1".to_string(),
        model: "deepseek-v4-flash".to_string(),
        relay_mode: RelayMode::PureApi,
        multi_agent: "v1".to_string(),
        config_contents: r#"model = "deepseek-v4-flash"
model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
base_url = "https://relay.example/v1"
"#
        .to_string(),
        model_list: "deepseek-v4-flash\ngpt-5.6-sol".to_string(),
        ..RelayProfile::default()
    };

    apply_relay_profile_files_to_home_with_context(temp.path(), &profile, "").unwrap();

    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    let parsed: toml::Value = toml::from_str(&config).unwrap();
    assert_eq!(parsed["features"]["multi_agent_v2"].as_bool(), Some(false));
    let catalog: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(temp.path().join("model-catalogs").join("relay-ma-v1.json"))
            .unwrap(),
    )
    .unwrap();
    for model in catalog["models"].as_array().unwrap() {
        assert_eq!(
            model["multi_agent_version"], "v1",
            "供应商级 v1 应覆盖所有模型（含内置模板为 v2 的 gpt-5.6-sol）：{}",
            model["slug"]
        );
    }
}

/// #2683：供应商显式 v2 为无内置声明的自定义模型统一写 v2；Auto 保持现有行为
/// （自定义 Responses 目录在 Lite 能力显式时自动写 v2）。
#[test]
fn provider_multi_agent_v2_and_auto_write_expected_versions() {
    let base_contents = r#"model = "vendor-model"
model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
base_url = "https://relay.example/v1"
"#
    .to_string();

    let v2 = RelayProfile {
        id: "relay-ma-v2".to_string(),
        model: "vendor-model".to_string(),
        relay_mode: RelayMode::PureApi,
        multi_agent: "v2".to_string(),
        config_contents: base_contents.clone(),
        model_list: "vendor-model".to_string(),
        ..RelayProfile::default()
    };
    let temp = tempfile::tempdir().unwrap();
    apply_relay_profile_files_to_home_with_context(temp.path(), &v2, "").unwrap();
    let catalog: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(temp.path().join("model-catalogs").join("relay-ma-v2.json"))
            .unwrap(),
    )
    .unwrap();
    assert_eq!(catalog["models"][0]["multi_agent_version"], "v2");

    let auto = RelayProfile {
        id: "relay-ma-auto".to_string(),
        multi_agent: String::new(),
        ..v2
    };
    let temp = tempfile::tempdir().unwrap();
    apply_relay_profile_files_to_home_with_context(temp.path(), &auto, "").unwrap();
    // Auto 对最小形态保持既有「无后缀不落盘」契约：单模型无任何覆盖时不生成
    // catalog（与显式 v1/v2 强制落盘形成对照），指针也不写。
    assert!(
        !temp.path().join("model-catalogs").join("relay-ma-auto.json").exists(),
        "Auto 不应改变最小形态的落盘契约"
    );
    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    assert!(model_catalog_pointer(&config).is_none());
}

/// #2683：每模型 modelMetadata 的 multi_agent_version 优先于供应商级选择。
#[test]
fn per_model_metadata_multi_agent_beats_provider_default() {
    let temp = tempfile::tempdir().unwrap();
    let profile = RelayProfile {
        id: "relay-ma-mix".to_string(),
        model: "deepseek-v4-flash".to_string(),
        relay_mode: RelayMode::PureApi,
        multi_agent: "v1".to_string(),
        config_contents: r#"model = "deepseek-v4-flash"
model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
base_url = "https://relay.example/v1"
"#
        .to_string(),
        model_list: "deepseek-v4-flash\nvendor-model".to_string(),
        model_metadata: r#"{"vendor-model": {"multi_agent_version": "v2"}}"#.to_string(),
        ..RelayProfile::default()
    };

    apply_relay_profile_files_to_home_with_context(temp.path(), &profile, "").unwrap();

    let catalog: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(temp.path().join("model-catalogs").join("relay-ma-mix.json"))
            .unwrap(),
    )
    .unwrap();
    let models = catalog["models"].as_array().unwrap();
    let vendor = models.iter().find(|m| m["slug"] == "vendor-model").unwrap();
    let deepseek = models
        .iter()
        .find(|m| m["slug"] == "deepseek-v4-flash")
        .unwrap();
    assert_eq!(vendor["multi_agent_version"], "v2", "模型级声明优先");
    assert_eq!(deepseek["multi_agent_version"], "v1", "未声明的落回供应商级");
}

/// #2683：内联表形态的 features（`features = { multi_agent_v2 = true }`）同样要被
/// v1 选择压下——as_table_mut 不认内联表，曾经静默跳过写入。
#[test]
fn provider_multi_agent_v1_gates_inline_features_table() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("config.toml"),
        "model = \"old\"\nfeatures = { multi_agent_v2 = true }\n",
    )
    .unwrap();
    let profile = RelayProfile {
        id: "relay-ma-inline".to_string(),
        model: "deepseek-v4-flash".to_string(),
        relay_mode: RelayMode::PureApi,
        multi_agent: "v1".to_string(),
        config_contents: r#"model = "deepseek-v4-flash"
model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
base_url = "https://relay.example/v1"
"#
        .to_string(),
        model_list: "deepseek-v4-flash".to_string(),
        ..RelayProfile::default()
    };

    apply_relay_profile_files_to_home_with_context(temp.path(), &profile, "").unwrap();

    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    let parsed: toml::Value = toml::from_str(&config).unwrap();
    assert_eq!(
        parsed["features"]["multi_agent_v2"].as_bool(),
        Some(false),
        "内联表形态的闸门也要被压下"
    );
}

/// #2683：用户手写外部 model_catalog_json 指针时，目录内容不动，但 v1 的闸门
/// 联动仍要生效——否则外部目录里的 v1 声明同样会被全局闸门单向覆盖。
#[test]
fn provider_multi_agent_v1_gates_external_catalog_pointer() {
    let temp = tempfile::tempdir().unwrap();
    // 外部目录必须放在 model-catalogs/ 之外：该目录下的指针一律视为 Codex++
    // 托管并接管，走不到「外部指针原样保留」分支。
    std::fs::write(
        temp.path().join("vendor-external.json"),
        r#"{"models":[{"slug":"deepseek-v4-flash","multi_agent_version":"v1"}]}"#,
    )
    .unwrap();
    std::fs::write(
        temp.path().join("config.toml"),
        format!(
            "model = \"old\"\nmodel_catalog_json = {}\n[features]\nmulti_agent_v2 = true\n",
            toml_path_literal(&temp.path().join("vendor-external.json"))
        ),
    )
    .unwrap();
    // Chat 协议：standard_responses 为 false，走「外部指针原样保留」分支。
    let profile = RelayProfile {
        id: "relay-ma-ext".to_string(),
        model: "deepseek-v4-flash".to_string(),
        relay_mode: RelayMode::PureApi,
        protocol: RelayProtocol::ChatCompletions,
        multi_agent: "v1".to_string(),
        config_contents: r#"model = "deepseek-v4-flash"
model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "chat"
base_url = "https://relay.example/v1"
"#
        .to_string(),
        model_list: "deepseek-v4-flash".to_string(),
        ..RelayProfile::default()
    };

    apply_relay_profile_files_to_home_with_context(temp.path(), &profile, "").unwrap();

    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    let parsed: toml::Value = toml::from_str(&config).unwrap();
    // 外部指针原样保留……
    assert_eq!(
        model_catalog_pointer(&config).as_deref(),
        Some(temp.path().join("vendor-external.json").to_str().unwrap())
    );
    // ……但闸门被压下。
    assert_eq!(parsed["features"]["multi_agent_v2"].as_bool(), Some(false));
    // 外部目录文件本身不被改写。
    let catalog =
        std::fs::read_to_string(temp.path().join("vendor-external.json")).unwrap();
    let catalog: serde_json::Value = serde_json::from_str(&catalog).unwrap();
    assert_eq!(catalog["models"][0]["multi_agent_version"], "v1");
}

/// #2714 review：live 里用 `[features.multi_agent_v2]` 子表写法时，压闸只写
/// `enabled = false`，表里其他设置原样带进新配置，不能整表替换成标量 false。
#[test]
fn provider_multi_agent_v1_gate_sub_table_keeps_other_keys() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("config.toml"),
        "model = \"old\"\n[features]\n[features.multi_agent_v2]\nenabled = true\nmax_sub_agents = 8\n",
    )
    .unwrap();
    let profile = RelayProfile {
        id: "relay-ma-sub".to_string(),
        model: "deepseek-v4-flash".to_string(),
        relay_mode: RelayMode::PureApi,
        multi_agent: "v1".to_string(),
        config_contents: r#"model = "deepseek-v4-flash"
model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
base_url = "https://relay.example/v1"
"#
        .to_string(),
        model_list: "deepseek-v4-flash".to_string(),
        ..RelayProfile::default()
    };

    apply_relay_profile_files_to_home_with_context(temp.path(), &profile, "").unwrap();

    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    let parsed: toml::Value = toml::from_str(&config).unwrap();
    let gate = &parsed["features"]["multi_agent_v2"];
    assert!(
        gate.is_table(),
        "子表写法要保留原形态，不能替换成标量 false：{gate:?}"
    );
    assert_eq!(gate["enabled"].as_bool(), Some(false));
    assert_eq!(gate["max_sub_agents"].as_integer(), Some(8));
    // 子表压闸后的语义与启用判定一致：显式 enabled=false 视为关闭。
    assert!(!codex_plus_core::aggregate_catalog::multi_agent_v2_enabled(&config));
}

/// #2714 review：显式 v1 压下的闸门只在当前供应商生效期间维持，切走时还原用户
/// 原来的开启状态——features 补回不能把压下的 false 一直带给后面的供应商。
#[test]
fn provider_multi_agent_v1_gate_restores_scalar_when_switching_away() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("config.toml"),
        "model = \"old\"\n[features]\nmulti_agent_v2 = true\nmemories = true\n",
    )
    .unwrap();
    let base_contents = r#"model = "deepseek-v4-flash"
model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
base_url = "https://relay.example/v1"
"#
    .to_string();
    let v1 = RelayProfile {
        id: "relay-ma-a".to_string(),
        model: "deepseek-v4-flash".to_string(),
        relay_mode: RelayMode::PureApi,
        multi_agent: "v1".to_string(),
        config_contents: base_contents.clone(),
        model_list: "deepseek-v4-flash".to_string(),
        ..RelayProfile::default()
    };

    apply_relay_profile_files_to_home_with_context(temp.path(), &v1, "").unwrap();
    let gated = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    let gated: toml::Value = toml::from_str(&gated).unwrap();
    assert_eq!(gated["features"]["multi_agent_v2"].as_bool(), Some(false));
    assert!(
        temp.path().join("model-catalogs").join("multi-agent-gate.json").exists(),
        "压闸期间应有原值存档"
    );

    // 切到一家没有显式选择的供应商：闸门还原用户原来的 true，存档清掉。
    let plain = RelayProfile {
        id: "relay-ma-b".to_string(),
        model: "vendor-model".to_string(),
        relay_mode: RelayMode::PureApi,
        config_contents: base_contents.replace("deepseek-v4-flash", "vendor-model"),
        model_list: String::new(),
        ..RelayProfile::default()
    };
    apply_relay_profile_files_to_home_with_context(temp.path(), &plain, "").unwrap();

    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    let parsed: toml::Value = toml::from_str(&config).unwrap();
    assert_eq!(
        parsed["features"]["multi_agent_v2"].as_bool(),
        Some(true),
        "切走时要把闸门还原成用户原来的开启状态"
    );
    assert_eq!(parsed["features"]["memories"].as_bool(), Some(true));
    assert!(
        !temp.path().join("model-catalogs").join("multi-agent-gate.json").exists(),
        "还原后存档应清掉"
    );
}

/// #2714 review：用户原本没开 multi_agent_v2 时，切走后这个键应整个消失，
/// 而不是留下压闸写入的 false。
#[test]
fn provider_multi_agent_v1_gate_removes_key_when_original_absent() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("config.toml"),
        "model = \"old\"\n[features]\nmemories = true\n",
    )
    .unwrap();
    let v1 = RelayProfile {
        id: "relay-ma-absent".to_string(),
        model: "deepseek-v4-flash".to_string(),
        relay_mode: RelayMode::PureApi,
        multi_agent: "v1".to_string(),
        config_contents: r#"model = "deepseek-v4-flash"
model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
base_url = "https://relay.example/v1"
"#
        .to_string(),
        model_list: "deepseek-v4-flash".to_string(),
        ..RelayProfile::default()
    };
    apply_relay_profile_files_to_home_with_context(temp.path(), &v1, "").unwrap();
    let gated = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    let gated: toml::Value = toml::from_str(&gated).unwrap();
    assert_eq!(gated["features"]["multi_agent_v2"].as_bool(), Some(false));

    let plain = RelayProfile {
        id: "relay-ma-plain".to_string(),
        model: "vendor-model".to_string(),
        relay_mode: RelayMode::PureApi,
        config_contents: r#"model = "vendor-model"
model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
base_url = "https://relay.example/v1"
"#
        .to_string(),
        model_list: String::new(),
        ..RelayProfile::default()
    };
    apply_relay_profile_files_to_home_with_context(temp.path(), &plain, "").unwrap();

    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    let parsed: toml::Value = toml::from_str(&config).unwrap();
    assert!(
        parsed["features"].get("multi_agent_v2").is_none(),
        "原值本就不存在时，切走后应整个拿掉压闸写入的键：{config}"
    );
    assert_eq!(parsed["features"]["memories"].as_bool(), Some(true));
}

/// #2714 review：子表写法的原值在切走时整表还原，表里除 enabled 之外的键不丢。
#[test]
fn provider_multi_agent_v1_gate_restores_sub_table_when_switching_away() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("config.toml"),
        "model = \"old\"\n[features]\n[features.multi_agent_v2]\nenabled = true\nmax_sub_agents = 8\n",
    )
    .unwrap();
    let base_contents = r#"model = "deepseek-v4-flash"
model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
base_url = "https://relay.example/v1"
"#
    .to_string();
    let v1 = RelayProfile {
        id: "relay-ma-sub-a".to_string(),
        model: "deepseek-v4-flash".to_string(),
        relay_mode: RelayMode::PureApi,
        multi_agent: "v1".to_string(),
        config_contents: base_contents.clone(),
        model_list: "deepseek-v4-flash".to_string(),
        ..RelayProfile::default()
    };
    apply_relay_profile_files_to_home_with_context(temp.path(), &v1, "").unwrap();

    let plain = RelayProfile {
        id: "relay-ma-sub-b".to_string(),
        model: "vendor-model".to_string(),
        relay_mode: RelayMode::PureApi,
        config_contents: base_contents.replace("deepseek-v4-flash", "vendor-model"),
        model_list: String::new(),
        ..RelayProfile::default()
    };
    apply_relay_profile_files_to_home_with_context(temp.path(), &plain, "").unwrap();

    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    let parsed: toml::Value = toml::from_str(&config).unwrap();
    let gate = &parsed["features"]["multi_agent_v2"];
    assert!(gate.is_table(), "切走后应还原成原来的子表形态：{gate:?}");
    assert_eq!(gate["enabled"].as_bool(), Some(true));
    assert_eq!(gate["max_sub_agents"].as_integer(), Some(8));
}

/// #2714 review：闸门生效期间用户手动改过这个键的，切走时尊重用户的改动，
/// 不按存档回写（live 与压下形态不一致即视为手动改过）。
#[test]
fn provider_multi_agent_v1_gate_respects_manual_edit_while_gated() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("config.toml"),
        "model = \"old\"\n[features]\nmemories = true\n",
    )
    .unwrap();
    let base_contents = r#"model = "deepseek-v4-flash"
model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
base_url = "https://relay.example/v1"
"#
    .to_string();
    let v1 = RelayProfile {
        id: "relay-ma-edit-a".to_string(),
        model: "deepseek-v4-flash".to_string(),
        relay_mode: RelayMode::PureApi,
        multi_agent: "v1".to_string(),
        config_contents: base_contents.clone(),
        model_list: "deepseek-v4-flash".to_string(),
        ..RelayProfile::default()
    };
    apply_relay_profile_files_to_home_with_context(temp.path(), &v1, "").unwrap();

    // 模拟用户在闸门生效期间手动开启。
    let mut live = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    live = live.replace("multi_agent_v2 = false", "multi_agent_v2 = true");
    std::fs::write(temp.path().join("config.toml"), live).unwrap();

    let plain = RelayProfile {
        id: "relay-ma-edit-b".to_string(),
        model: "vendor-model".to_string(),
        relay_mode: RelayMode::PureApi,
        config_contents: base_contents.replace("deepseek-v4-flash", "vendor-model"),
        model_list: String::new(),
        ..RelayProfile::default()
    };
    apply_relay_profile_files_to_home_with_context(temp.path(), &plain, "").unwrap();

    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    let parsed: toml::Value = toml::from_str(&config).unwrap();
    assert_eq!(
        parsed["features"]["multi_agent_v2"].as_bool(),
        Some(true),
        "手动改过的值要保留，不能按存档回写或删键"
    );
    assert!(
        !temp.path().join("model-catalogs").join("multi-agent-gate.json").exists(),
        "存档这次也一并清掉"
    );
}

#[test]
fn apply_relay_profile_generates_astra_catalog_without_suffix() {
    let temp = tempfile::tempdir().unwrap();
    let profile = RelayProfile {
        id: "relay-astra".to_string(),
        model: "gpt-6-astra".to_string(),
        relay_mode: RelayMode::PureApi,
        config_contents: r#"model = "gpt-6-astra"
model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
base_url = "https://relay.example/v1"
"#
        .to_string(),
        auth_contents: r#"{"OPENAI_API_KEY":"sk-test"}"#.to_string(),
        ..RelayProfile::default()
    };

    apply_relay_profile_files_to_home_with_context(temp.path(), &profile, "").unwrap();

    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    assert_managed_catalog_pointer(temp.path(), &config, "relay-astra.json");
    let catalog: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(temp.path().join("model-catalogs/relay-astra.json")).unwrap(),
    )
    .unwrap();
    let astra = &catalog["models"][0];
    assert_eq!(astra["slug"], "gpt-6-astra");
    assert_eq!(astra["context_window"], 272_000);
    assert!(astra["max_context_window"].is_null());
    assert_eq!(astra["use_responses_lite"], false);
    assert_eq!(astra["additional_speed_tiers"], serde_json::json!(["fast"]));
    assert_eq!(astra["service_tiers"][0]["id"], "priority");
    let efforts: Vec<_> = astra["supported_reasoning_levels"]
        .as_array()
        .unwrap()
        .iter()
        .map(|level| level["effort"].as_str().unwrap())
        .collect();
    assert_eq!(
        efforts,
        vec!["low", "medium", "high", "xhigh", "max", "ultra"]
    );
}

#[test]
fn apply_relay_profile_generates_gpt61_sol_catalog_without_window_override() {
    let temp = tempfile::tempdir().unwrap();
    let profile = RelayProfile {
        id: "relay-gpt61".to_string(),
        model: "gpt-6.1-sol".to_string(),
        relay_mode: RelayMode::PureApi,
        config_contents: r#"model = "gpt-6.1-sol"
model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
base_url = "https://relay.example/v1"
"#
        .to_string(),
        auth_contents: r#"{"OPENAI_API_KEY":"sk-test"}"#.to_string(),
        ..RelayProfile::default()
    };

    apply_relay_profile_files_to_home_with_context(temp.path(), &profile, "").unwrap();

    let read_model = || {
        let catalog = active_managed_catalog(temp.path(), "relay-gpt61");
        assert_eq!(catalog["models"].as_array().unwrap().len(), 1);
        catalog["models"][0].clone()
    };
    let model = read_model();
    assert_eq!(model["slug"], "gpt-6.1-sol");
    assert_eq!(model["display_name"], "GPT-6.1-Sol");
    assert_eq!(model["default_reasoning_level"], "medium");
    assert_eq!(model["context_window"], 272_000);
    assert!(model["max_context_window"].is_null());
    assert_eq!(model["use_responses_lite"], false);
    assert_eq!(model["multi_agent_version"], "v2");
    assert_eq!(model["additional_speed_tiers"], serde_json::json!(["fast"]));
    assert_eq!(model["service_tiers"][0]["id"], "priority");
    assert_eq!(
        model["supported_reasoning_levels"]
            .as_array()
            .unwrap()
            .iter()
            .map(|level| level["effort"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["low", "medium", "high", "xhigh", "max", "ultra"]
    );

    let mut overridden = profile.clone();
    overridden.model_windows = serde_json::json!({"gpt-6.1-sol": "200K"}).to_string();
    apply_relay_profile_files_to_home_with_context(temp.path(), &overridden, "").unwrap();
    let model = read_model();
    assert_eq!(model["context_window"], 200_000);
    assert!(model["max_context_window"].is_null());

    apply_relay_profile_files_to_home_with_context(temp.path(), &profile, "").unwrap();
    assert_eq!(read_model()["context_window"], 272_000);
}

#[test]
fn managed_fast_catalog_honors_either_provider_opt_out_after_reapply() {
    let _lock = crate::common::global_state_lock();
    let home = tempfile::tempdir().unwrap();
    let mut profile = RelayProfile {
        id: "relay-fast".into(),
        model: "gpt-5.5".into(),
        model_list: "gpt-5.5[1M]".into(),
        relay_mode: RelayMode::PureApi,
        config_contents: r#"model = "gpt-5.5"
model_provider = "custom"
[model_providers.custom]
name = "Fixture"
base_url = "https://relay.example.test/v1"
wire_api = "responses"
requires_openai_auth = true
"#.into(),
        auth_contents: r#"{"OPENAI_API_KEY":"fixture-only"}"#.into(),
        ..RelayProfile::default()
    };
    for (metadata, expected) in [
        ("{}", true),
        (r#"{"gpt-5.5":{"service_tiers":[]}}"#, false),
        (r#"{"gpt-5.5":{"additional_speed_tiers":[]}}"#, false),
        (r#"{"gpt-5.5":{"codex_plus_fast_support":"unsupported"}}"#, false),
        ("{}", true),
    ] {
        profile.model_metadata = metadata.into();
        apply_relay_profile_files_to_home_with_context(home.path(), &profile, "").unwrap();
        let catalog = active_managed_catalog(home.path(), "relay-fast");
        let model = &catalog["models"][0];
        assert_eq!(model["service_tiers"][0]["id"] == "priority", expected, "{metadata}");
        assert_eq!(model["additional_speed_tiers"][0] == "fast", expected, "{metadata}");
        assert_eq!(model["context_window"], 1_000_000);
    }
}

#[test]
fn apply_relay_profile_generates_gpt6_sol_luna_catalog_without_suffix() {
    let temp = tempfile::tempdir().unwrap();
    let profile = RelayProfile {
        id: "relay-gpt6".to_string(),
        model: "gpt-6-sol".to_string(),
        model_list: "gpt-6-sol\ngpt-6-luna".to_string(),
        relay_mode: RelayMode::PureApi,
        config_contents: r#"model = "gpt-6-sol"
model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
base_url = "https://relay.example/v1"
"#
        .to_string(),
        auth_contents: r#"{"OPENAI_API_KEY":"sk-test"}"#.to_string(),
        ..RelayProfile::default()
    };

    apply_relay_profile_files_to_home_with_context(temp.path(), &profile, "").unwrap();

    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    assert_managed_catalog_pointer(temp.path(), &config, "relay-gpt6.json");
    let catalog: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(temp.path().join("model-catalogs/relay-gpt6.json")).unwrap(),
    )
    .unwrap();
    for model in catalog["models"].as_array().unwrap() {
        let mut expected_efforts = vec!["none", "low", "medium", "high", "xhigh", "max"];
        if model["slug"] == "gpt-6-sol" {
            expected_efforts.push("ultra");
        }
        assert_eq!(model["context_window"], 272_000);
        assert!(model["max_context_window"].is_null());
        assert_eq!(model["use_responses_lite"], false);
        assert_eq!(model["multi_agent_version"], "v2");
        assert_eq!(model["additional_speed_tiers"], serde_json::json!(["fast"]));
        assert_eq!(model["service_tiers"][0]["id"], "priority");
        assert_eq!(
            model["supported_reasoning_levels"]
                .as_array()
                .unwrap()
                .iter()
                .map(|level| level["effort"].as_str().unwrap())
                .collect::<Vec<_>>(),
            expected_efforts
        );
    }
    assert_eq!(catalog["models"][0]["slug"], "gpt-6-sol");
    assert_eq!(catalog["models"][1]["slug"], "gpt-6-luna");
}

#[test]
fn apply_deepseek_responses_official_mix_writes_official_tool_compatibility() {
    let temp = tempfile::tempdir().unwrap();
    let profile = RelayProfile {
        id: "deepseek-responses".to_string(),
        name: "DeepSeek".to_string(),
        model: "deepseek-v4-flash".to_string(),
        base_url: "https://api.deepseek.com/".to_string(),
        upstream_base_url: "https://api.deepseek.com/".to_string(),
        protocol: RelayProtocol::Responses,
        relay_mode: RelayMode::Official,
        official_mix_api_key: true,
        api_key: "sk-deepseek".to_string(),
        config_contents: r#"model = "deepseek-v4-flash"
model_provider = "deepseek"
experimental_use_unified_exec_tool = true

[features]
goals = true
unified_exec = true
code_mode_only = true

[features.code_mode]
enabled = true
direct_only_tool_namespaces = ["mcp__node_repl"]

[model_providers.deepseek]
name = "deepseek"
base_url = "https://api.deepseek.com/"
wire_api = "responses"
requires_openai_auth = true
experimental_bearer_token = "sk-deepseek"
"#
        .to_string(),
        model_list: "deepseek-v4-flash\ndeepseek-v4-pro".to_string(),
        ..RelayProfile::default()
    };

    apply_relay_profile_files_to_home_with_context(temp.path(), &profile, "").unwrap();

    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    let parsed: toml::Value = toml::from_str(&config).unwrap();
    assert_eq!(
        parsed["experimental_use_unified_exec_tool"].as_bool(),
        Some(true)
    );
    assert_eq!(parsed["features"]["unified_exec"].as_bool(), Some(true));
    assert_eq!(parsed["features"]["code_mode_only"].as_bool(), Some(false));
    assert_eq!(
        parsed["features"]["code_mode"]["enabled"].as_bool(),
        Some(false)
    );
    assert_eq!(
        parsed["features"]["code_mode"]["direct_only_tool_namespaces"][0].as_str(),
        Some("mcp__node_repl")
    );
    assert_eq!(parsed["features"]["goals"].as_bool(), Some(true));
    assert_managed_catalog_pointer(temp.path(), &config, "deepseek-responses.json");

    let catalog: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(
            temp.path()
                .join("model-catalogs")
                .join("deepseek-responses.json"),
        )
        .unwrap(),
    )
    .unwrap();
    let model = &catalog["models"][0];
    assert_eq!(model["slug"], "deepseek-v4-flash");
    assert_eq!(model["shell_type"], "unified_exec");
    assert_eq!(model["apply_patch_tool_type"], "freeform");
    assert!(model["tool_mode"].is_null());
    assert_eq!(model["use_responses_lite"], false);
    assert_eq!(model["context_window"], 1_048_576);
    assert_eq!(model["effective_context_window_percent"], 95);
    assert_eq!(model["default_reasoning_level"], "high");
    assert_eq!(model["supports_search_tool"], false);
    assert_eq!(model["additional_speed_tiers"], serde_json::json!([]));
    assert_eq!(model["service_tiers"], serde_json::json!([]));
    let pro = catalog["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|model| model["slug"] == "deepseek-v4-pro")
        .unwrap();
    assert_eq!(pro["supported_in_api"], true);
}

#[test]
fn deepseek_responses_compatibility_preserves_inline_feature_tables() {
    let profile = RelayProfile {
        base_url: "https://api.deepseek.com/".to_string(),
        upstream_base_url: "https://api.deepseek.com/".to_string(),
        protocol: RelayProtocol::Responses,
        ..RelayProfile::default()
    };
    let config = r#"features = { unified_exec = true, goals = true, code_mode = { enabled = true, direct_only_tool_namespaces = ["mcp__node_repl"] } }
"#;

    let prepared =
        codex_plus_core::relay_config::apply_deepseek_responses_compatibility(&profile, config)
            .unwrap();
    let parsed: toml::Value = toml::from_str(&prepared).unwrap();
    assert_eq!(parsed["features"]["unified_exec"].as_bool(), Some(true));
    assert_eq!(parsed["features"]["goals"].as_bool(), Some(true));
    assert_eq!(parsed["features"]["code_mode_only"].as_bool(), Some(false));
    assert_eq!(
        parsed["features"]["code_mode"]["enabled"].as_bool(),
        Some(false)
    );
    assert_eq!(
        parsed["features"]["code_mode"]["direct_only_tool_namespaces"][0].as_str(),
        Some("mcp__node_repl")
    );
}

#[test]
fn deepseek_responses_save_uses_configured_endpoint_over_profile_url() {
    let official_profile = RelayProfile {
        base_url: "https://api.deepseek.com/".to_string(),
        upstream_base_url: "https://api.deepseek.com/".to_string(),
        protocol: RelayProtocol::Responses,
        ..RelayProfile::default()
    };
    let third_party_config = r#"model_provider = "custom"

[model_providers.custom]
wire_api = "responses"
base_url = "https://relay.example/v1"
"#;
    let unchanged = codex_plus_core::relay_config::apply_deepseek_responses_compatibility(
        &official_profile,
        third_party_config,
    )
    .unwrap();
    assert_eq!(unchanged, third_party_config);

    let third_party_profile = RelayProfile {
        base_url: "https://relay.example/v1".to_string(),
        upstream_base_url: "https://relay.example/v1".to_string(),
        protocol: RelayProtocol::ChatCompletions,
        ..RelayProfile::default()
    };
    let official_config = r#"model_provider = "deepseek"

[model_providers.deepseek]
wire_api = "responses"
base_url = "https://api.deepseek.com/v1"
"#;
    let prepared = codex_plus_core::relay_config::apply_deepseek_responses_compatibility(
        &third_party_profile,
        official_config,
    )
    .unwrap();
    let parsed: toml::Value = toml::from_str(&prepared).unwrap();
    assert_eq!(parsed["features"]["code_mode_only"].as_bool(), Some(false));
    assert_eq!(
        parsed["features"]["code_mode"]["enabled"].as_bool(),
        Some(false)
    );
}

#[test]
fn model_catalog_uses_configured_endpoint_over_stale_profile_url() {
    let temp = tempfile::tempdir().unwrap();
    let profile = RelayProfile {
        id: "stale-deepseek-profile".to_string(),
        model: "deepseek-v4-flash".to_string(),
        base_url: "https://api.deepseek.com/".to_string(),
        upstream_base_url: "https://api.deepseek.com/".to_string(),
        protocol: RelayProtocol::Responses,
        relay_mode: RelayMode::PureApi,
        config_contents: r#"model = "deepseek-v4-flash[1M]"
model_provider = "custom"

[features]
code_mode_only = true

[features.code_mode]
enabled = true

[model_providers.custom]
name = "custom"
base_url = "https://relay.example/v1"
wire_api = "responses"
requires_openai_auth = true
"#
        .to_string(),
        model_list: "deepseek-v4-flash[1M]".to_string(),
        ..RelayProfile::default()
    };

    apply_relay_profile_files_to_home_with_context(temp.path(), &profile, "").unwrap();

    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    let parsed: toml::Value = toml::from_str(&config).unwrap();
    assert_eq!(parsed["features"]["code_mode_only"].as_bool(), Some(true));
    assert_eq!(
        parsed["features"]["code_mode"]["enabled"].as_bool(),
        Some(true)
    );

    let catalog: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(
            temp.path()
                .join("model-catalogs")
                .join("stale-deepseek-profile.json"),
        )
        .unwrap(),
    )
    .unwrap();
    let model = &catalog["models"][0];
    assert_eq!(model["slug"], "deepseek-v4-flash");
    assert_eq!(model["context_window"], 1_000_000);
    assert_eq!(model["effective_context_window_percent"], 100);
}

#[test]
fn official_deepseek_responses_preserves_explicit_model_catalog() {
    let temp = tempfile::tempdir().unwrap();
    let custom_catalog = temp.path().join("custom-catalog.json");
    std::fs::write(
        &custom_catalog,
        serde_json::json!({"models": [{"slug": "custom-model"}]}).to_string(),
    )
    .unwrap();
    let profile = RelayProfile {
        id: "deepseek-explicit-catalog".to_string(),
        model: "deepseek-v4-flash".to_string(),
        base_url: "https://api.deepseek.com/".to_string(),
        upstream_base_url: "https://api.deepseek.com/".to_string(),
        protocol: RelayProtocol::Responses,
        relay_mode: RelayMode::Official,
        config_contents: format!(
            "model = \"deepseek-v4-flash\"\nmodel_catalog_json = \"{}\"\n",
            custom_catalog.to_string_lossy().replace('\\', "/")
        ),
        model_list: "deepseek-v4-flash".to_string(),
        ..RelayProfile::default()
    };

    apply_relay_profile_files_to_home_with_context(temp.path(), &profile, "").unwrap();
    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    assert!(config.contains("model_catalog_json"));
    assert!(config.contains("custom-catalog.json"));
    assert!(
        !temp
            .path()
            .join("model-catalogs")
            .join("deepseek-explicit-catalog.json")
            .exists()
    );
}

#[test]
fn official_deepseek_responses_replaces_cc_switch_catalog() {
    let temp = tempfile::tempdir().unwrap();
    let profile = RelayProfile {
        id: "deepseek-cc-switch".to_string(),
        model: "deepseek-v4-flash".to_string(),
        base_url: "https://api.deepseek.com/".to_string(),
        upstream_base_url: "https://api.deepseek.com/".to_string(),
        protocol: RelayProtocol::Responses,
        relay_mode: RelayMode::Official,
        config_contents: r#"model = "deepseek-v4-flash"
model_catalog_json = "cc-switch-model-catalog.json"
model_provider = "deepseek"

[model_providers.deepseek]
name = "deepseek"
base_url = "https://api.deepseek.com/"
wire_api = "responses"
"#
        .to_string(),
        model_list: "deepseek-v4-flash".to_string(),
        ..RelayProfile::default()
    };

    apply_relay_profile_files_to_home_with_context(temp.path(), &profile, "").unwrap();

    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    assert_managed_catalog_pointer(temp.path(), &config, "deepseek-cc-switch.json");
    assert!(!config.contains("cc-switch-model-catalog.json"));
    assert!(
        temp.path()
            .join("model-catalogs/deepseek-cc-switch.json")
            .exists()
    );
}

#[test]
fn apply_third_party_deepseek_responses_preserves_code_mode_and_catalog_tool_mode() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("relay-catalog.json"),
        serde_json::json!({
            "models": [{
                "slug": "relay-deepseek",
                "display_name": "Relay DeepSeek",
                "base_instructions": "",
                "supports_parallel_tool_calls": false,
                "context_window": 262_144,
                "tool_mode": "code_mode_only",
                "use_responses_lite": true,
                "service_tiers": [{"id": "relay-fast"}]
            }]
        })
        .to_string(),
    )
    .unwrap();
    let profile = RelayProfile {
        id: "deepseek-relay-catalog".to_string(),
        model: "relay-deepseek".to_string(),
        base_url: "https://relay.example/v1".to_string(),
        upstream_base_url: "https://relay.example/v1".to_string(),
        protocol: RelayProtocol::Responses,
        config_contents: r#"model = "relay-deepseek"
model_provider = "custom"
model_catalog_json = "relay-catalog.json"

[features]
unified_exec = true
code_mode_only = true

[features.code_mode]
enabled = true

[model_providers.custom]
name = "custom"
base_url = "https://relay.example/v1"
wire_api = "responses"
requires_openai_auth = true
"#
        .to_string(),
        model_list: "relay-deepseek".to_string(),
        ..RelayProfile::default()
    };

    apply_relay_profile_files_to_home_with_context(temp.path(), &profile, "").unwrap();

    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    let parsed: toml::Value = toml::from_str(&config).unwrap();
    assert_eq!(parsed["features"]["unified_exec"].as_bool(), Some(true));
    assert_eq!(parsed["features"]["code_mode_only"].as_bool(), Some(true));
    assert_eq!(
        parsed["features"]["code_mode"]["enabled"].as_bool(),
        Some(true)
    );
    assert_managed_catalog_pointer(temp.path(), &config, "deepseek-relay-catalog.json");
    let catalog: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(
            temp.path()
                .join("model-catalogs")
                .join("deepseek-relay-catalog.json"),
        )
        .unwrap(),
    )
    .unwrap();
    let model = &catalog["models"][0];
    assert_eq!(model["display_name"], "Relay DeepSeek");
    assert_eq!(model["context_window"], 262_144);
    assert_eq!(model["service_tiers"][0]["id"], "relay-fast");
    assert_eq!(model["tool_mode"], "code_mode_only");
    assert_eq!(model["use_responses_lite"], false);
}

#[test]
fn apply_non_deepseek_responses_profile_preserves_unified_exec() {
    let temp = tempfile::tempdir().unwrap();
    let profile = RelayProfile {
        id: "agentrouter".to_string(),
        model: "gpt-5.6-sol".to_string(),
        base_url: "https://agentrouter.org/v1".to_string(),
        upstream_base_url: "https://agentrouter.org/v1".to_string(),
        protocol: RelayProtocol::Responses,
        config_contents: r#"model = "gpt-5.6-sol"
model_provider = "agentrouter"

[features]
unified_exec = true
code_mode_only = true

[features.code_mode]
enabled = true
direct_only_tool_namespaces = ["mcp__node_repl"]

[model_providers.agentrouter]
name = "agentrouter"
base_url = "https://agentrouter.org/v1"
wire_api = "responses"
requires_openai_auth = true
"#
        .to_string(),
        ..RelayProfile::default()
    };

    apply_relay_profile_files_to_home_with_context(temp.path(), &profile, "").unwrap();
    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    let parsed: toml::Value = toml::from_str(&config).unwrap();
    assert_eq!(parsed["features"]["unified_exec"].as_bool(), Some(true));
    assert_eq!(parsed["features"]["code_mode_only"].as_bool(), Some(true));
    assert_eq!(
        parsed["features"]["code_mode"]["enabled"].as_bool(),
        Some(true)
    );
}

#[test]
fn apply_deepseek_chat_completions_profile_preserves_unified_exec() {
    let temp = tempfile::tempdir().unwrap();
    let profile = RelayProfile {
        id: "deepseek-chat".to_string(),
        model: "deepseek-chat".to_string(),
        base_url: "https://api.deepseek.com/".to_string(),
        upstream_base_url: "https://api.deepseek.com/".to_string(),
        protocol: RelayProtocol::ChatCompletions,
        config_contents: r#"model = "deepseek-chat"

[features]
unified_exec = true
code_mode_only = true

[features.code_mode]
enabled = true
direct_only_tool_namespaces = ["mcp__node_repl"]
"#
        .to_string(),
        ..RelayProfile::default()
    };

    apply_relay_profile_files_to_home_with_context(temp.path(), &profile, "").unwrap();
    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    let parsed: toml::Value = toml::from_str(&config).unwrap();
    assert_eq!(parsed["features"]["unified_exec"].as_bool(), Some(true));
    assert_eq!(parsed["features"]["code_mode_only"].as_bool(), Some(true));
    assert_eq!(
        parsed["features"]["code_mode"]["enabled"].as_bool(),
        Some(true)
    );
}

#[test]
fn apply_custom_chat_profile_preserves_generated_catalog_lite_behavior() {
    let temp = tempfile::tempdir().unwrap();
    let profile = RelayProfile {
        id: "relay-gpt56-chat".to_string(),
        model: "gpt-5.6-sol".to_string(),
        relay_mode: RelayMode::PureApi,
        // 恒写 wire_api="responses" 后，生成 config 不再携带真实上游协议；
        // catalog 的 Lite 判定改由 profile.protocol 驱动，故此处必须显式声明 Chat。
        protocol: RelayProtocol::ChatCompletions,
        config_contents: r#"model = "gpt-5.6-sol"
model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "chat"
requires_openai_auth = true
base_url = "https://relay.example/v1"
experimental_bearer_token = "sk-new"
"#
        .to_string(),
        auth_contents: r#"{"OPENAI_API_KEY":"sk-new"}"#.to_string(),
        model_list: "gpt-5.6-sol".to_string(),
        ..RelayProfile::default()
    };

    apply_relay_profile_files_to_home_with_context(temp.path(), &profile, "").unwrap();

    let catalog: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(
            temp.path()
                .join("model-catalogs")
                .join("relay-gpt56-chat.json"),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(catalog["models"][0]["use_responses_lite"], false);
    // Chat 上游经本地代理转译后同样走标准 Responses，Lite 标记按上游能力统一关闭；
    // 旧行为（保留模板 true）会让 codex 对 chat 上游尝试内部 Lite 线格式。
}

#[test]
fn apply_relay_profile_copies_external_lite_catalog_for_standard_responses() {
    let temp = tempfile::tempdir().unwrap();
    let external_dir = temp.path().join("external");
    std::fs::create_dir_all(&external_dir).unwrap();
    let external_catalog = external_dir.join("gpt56.json");
    std::fs::write(
        &external_catalog,
        r#"{
  "models": [
    {
      "slug": "gpt-5.6-sol",
      "context_window": 272000,
      "max_context_window": 272000,
      "base_instructions": "",
      "supports_parallel_tool_calls": true,
      "supports_search_tool": true,
      "web_search_tool_type": "text_and_image",
      "use_responses_lite": true
    }
  ]
}"#,
    )
    .unwrap();
    let external_absolute = external_catalog.to_string_lossy();
    let profile = RelayProfile {
        id: "relay-gpt56-external".to_string(),
        model: "gpt-5.6-sol".to_string(),
        relay_mode: RelayMode::PureApi,
        config_contents: format!(
            r#"model = "gpt-5.6-sol"
model_catalog_json = '{external_absolute}'
model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://relay.example/v1"
experimental_bearer_token = "sk-new"
"#
        ),
        auth_contents: r#"{"OPENAI_API_KEY":"sk-new"}"#.to_string(),
        model_list: "gpt-5.6-sol".to_string(),
        context_window: "1000000".to_string(),
        auto_compact_limit: "900000".to_string(),
        ..RelayProfile::default()
    };

    apply_relay_profile_files_to_home_with_context(temp.path(), &profile, "").unwrap();

    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    assert_managed_catalog_pointer(temp.path(), &config, "relay-gpt56-external.json");
    let copied: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(
            temp.path()
                .join("model-catalogs")
                .join("relay-gpt56-external.json"),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(copied["models"][0]["supports_search_tool"], true);
    assert_eq!(
        copied["models"][0]["web_search_tool_type"],
        "text_and_image"
    );
    assert_eq!(copied["models"][0]["use_responses_lite"], false);
    assert_eq!(copied["models"][0]["context_window"], 1_000_000);
    assert_eq!(copied["models"][0]["max_context_window"], 1_000_000);

    let config_value: toml::Value = toml::from_str(&config).unwrap();
    assert_eq!(
        config_value["model_context_window"].as_integer(),
        Some(1_000_000)
    );
    assert_eq!(
        config_value["model_auto_compact_token_limit"].as_integer(),
        Some(900_000)
    );

    let original: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(external_catalog).unwrap()).unwrap();
    assert_eq!(original["models"][0]["use_responses_lite"], true);
}

#[test]
fn apply_relay_profile_degrades_external_catalog_with_model_override() {
    // issue #2203：外部 model_catalog_json 与每模型覆盖冲突时，过去直接 bail
    // ——代价是用户**完全切不了供应商**，远比「特性降级」严重。
    // 现改为：保留外部指针 + 写顶层兜底键 + 正常完成切换。
    let temp = tempfile::tempdir().unwrap();
    let previous_config = "model = \"previous\"\n";
    let previous_auth = r#"{"OPENAI_API_KEY":"old"}"#;
    std::fs::write(temp.path().join("config.toml"), previous_config).unwrap();
    std::fs::write(temp.path().join("auth.json"), previous_auth).unwrap();
    let catalog_path = temp.path().join("model-catalogs").join("relay-a.json");
    std::fs::create_dir_all(catalog_path.parent().unwrap()).unwrap();
    let previous_catalog = br#"{"models":[{"slug":"previous"}]}"#;
    std::fs::write(&catalog_path, previous_catalog).unwrap();
    // 外部 catalog 必须真实存在：指向不存在文件的指针会按 #2123 被丢弃，
    // 那样走的就是「坏指针降级」而不是本用例要验证的 #2203 冲突降级。
    let user_catalog = temp.path().join("user-external-catalog.json");
    std::fs::write(&user_catalog, previous_catalog).unwrap();
    let profile = RelayProfile {
        id: "relay-a".to_string(),
        name: "Relay A".to_string(),
        model: "deepseek-v4-pro".to_string(),
        relay_mode: RelayMode::PureApi,
        config_contents: format!(
            r#"model = "deepseek-v4-pro"
model_catalog_json = {}
model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://relay.example/v1"
experimental_bearer_token = "sk-new"
"#,
            toml_path_literal(&user_catalog)
        ),
        auth_contents: r#"{"OPENAI_API_KEY":"sk-new"}"#.to_string(),
        model_insert_mode: Default::default(),
        model_list: "deepseek-v4-pro[1M]".to_string(),
        ..RelayProfile::default()
    };

    apply_relay_profile_files_to_home_with_context(temp.path(), &profile, "")
        .expect("外部 catalog 与每模型窗口冲突时应降级完成切换，而不是拒绝");

    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    // 用户手写的外部指针必须原样保留，不被本 profile 的托管 catalog 覆盖。
    assert_eq!(
        model_catalog_pointer(&config).as_deref(),
        Some(user_catalog.to_string_lossy().as_ref()),
        "外部 catalog 指针应保留：{config}"
    );
    // 降级路径不得顺手改写用户的外部 catalog 文件。
    assert_eq!(std::fs::read(&catalog_path).unwrap(), previous_catalog);
    assert_eq!(std::fs::read(&user_catalog).unwrap(), previous_catalog);
}

#[test]
fn apply_relay_profile_strips_model_suffix_and_generates_catalog() {
    let temp = tempfile::tempdir().unwrap();
    let profile = RelayProfile {
        id: "relay-ark".to_string(),
        name: "火山引擎 Ark".to_string(),
        model: "deepseek-v4-flash[1M]".to_string(),
        relay_mode: RelayMode::PureApi,
        config_contents: r#"model = "deepseek-v4-flash[1M]"
model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://ark.cn-beijing.volces.com/api/coding/v3"
experimental_bearer_token = "sk-ark"
"#
        .to_string(),
        auth_contents: r#"{"OPENAI_API_KEY":"sk-ark"}"#.to_string(),
        model_insert_mode: Default::default(),
        model_list: "glm-5.2[1M]\ndeepseek-v4-flash[1M]\nkimi-k2.6[262K]".to_string(),
        context_window: String::new(),
        auto_compact_limit: String::new(),
        ..RelayProfile::default()
    };

    apply_relay_profile_to_home_with_switch_rules(temp.path(), &profile, "").unwrap();

    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    // 后缀不得进入 config.toml 的 model 字段，否则 codex 无法匹配 catalog
    assert!(!config.contains("[1M]"));
    assert!(config.contains(r#"model = "deepseek-v4-flash""#));
    assert_managed_catalog_pointer(temp.path(), &config, "relay-ark.json");

    let catalog_path = temp.path().join("model-catalogs").join("relay-ark.json");
    assert!(catalog_path.exists());
    let catalog = std::fs::read_to_string(&catalog_path).unwrap();
    assert!(catalog.contains(r#""slug": "deepseek-v4-flash""#));
    assert!(catalog.contains(r#""context_window": 1000000"#));
    assert!(catalog.contains(r#""slug": "glm-5.2""#));
    assert!(catalog.contains(r#""context_window": 262000"#));
    assert!(!catalog.contains("[1M]"));
}

#[test]
fn apply_relay_profile_strips_suffix_from_config_contents_model() {
    let temp = tempfile::tempdir().unwrap();
    let profile = RelayProfile {
        id: "relay-ark".to_string(),
        name: "火山引擎 Ark".to_string(),
        // 用户可能在「配置模型」留空，只在 config_contents / 模型列表写后缀
        model: String::new(),
        relay_mode: RelayMode::PureApi,
        config_contents: r#"model = "glm-5.2[1M]"
model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://ark.cn-beijing.volces.com/api/coding/v3"
experimental_bearer_token = "sk-ark"
"#
        .to_string(),
        auth_contents: r#"{"OPENAI_API_KEY":"sk-ark"}"#.to_string(),
        model_insert_mode: Default::default(),
        model_list: "glm-5.2[1M]\ndeepseek-v4-flash[1M]".to_string(),
        context_window: String::new(),
        auto_compact_limit: String::new(),
        ..RelayProfile::default()
    };

    apply_relay_profile_to_home_with_switch_rules(temp.path(), &profile, "").unwrap();

    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    assert!(!config.contains("[1M]"));
    assert!(config.contains(r#"model = "glm-5.2""#));
    assert_managed_catalog_pointer(temp.path(), &config, "relay-ark.json");

    let catalog =
        std::fs::read_to_string(temp.path().join("model-catalogs").join("relay-ark.json")).unwrap();
    assert!(catalog.contains(r#""slug": "glm-5.2""#));
    assert!(catalog.contains(r#""context_window": 1000000"#));
    assert!(catalog.contains(r#""slug": "deepseek-v4-flash""#));
    assert!(!catalog.contains("[1M]"));
}

#[test]
fn apply_relay_profile_regenerates_existing_self_generated_catalog() {
    let temp = tempfile::tempdir().unwrap();
    let profile = RelayProfile {
        id: "relay-a".to_string(),
        name: "Relay A".to_string(),
        model: "deepseek-v4-pro".to_string(),
        relay_mode: RelayMode::PureApi,
        config_contents: r#"model = "deepseek-v4-pro"
model_provider = "custom"
model_catalog_json = "model-catalogs/relay-a.json"

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://relay.example/v1"
experimental_bearer_token = "sk-new"
"#
        .to_string(),
        auth_contents: r#"{"OPENAI_API_KEY":"sk-new"}"#.to_string(),
        model_insert_mode: Default::default(),
        // 旧 catalog 是 200K，现在改成 1M，应被重新生成
        model_list: "deepseek-v4-pro[1M]".to_string(),
        ..RelayProfile::default()
    };

    // 先写入一个旧的、窗口错误的 catalog
    std::fs::create_dir_all(temp.path().join("model-catalogs")).unwrap();
    std::fs::write(
        temp.path().join("model-catalogs").join("relay-a.json"),
        r#"{"models":[{"slug":"deepseek-v4-pro","context_window":200000}]}"#,
    )
    .unwrap();

    apply_relay_profile_to_home_with_switch_rules(temp.path(), &profile, "").unwrap();

    let catalog =
        std::fs::read_to_string(temp.path().join("model-catalogs").join("relay-a.json")).unwrap();
    assert!(catalog.contains(r#""context_window": 1000000"#));
    assert!(!catalog.contains(r#""context_window": 200000"#));
}

#[test]
fn apply_relay_profile_replaces_catalog_generated_for_another_profile() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(temp.path().join("model-catalogs")).unwrap();
    std::fs::write(
        temp.path().join("model-catalogs/relay-a6.json"),
        r#"{"models":[{"slug":"gpt-5.6-sol"},{"slug":"gpt-5.6-terra"},{"slug":"gpt-5.6-luna"},{"slug":"gpt-image-2"}]}"#,
    )
    .unwrap();

    let profile = RelayProfile {
        id: "relay-fusheng".to_string(),
        name: "Fusheng".to_string(),
        model: "gpt-5.6-sol".to_string(),
        relay_mode: RelayMode::PureApi,
        config_contents: r#"model = "gpt-5.6-sol"
model_provider = "custom"
model_catalog_json = "model-catalogs/relay-a6.json"

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://relay.example/v1"
experimental_bearer_token = "sk-new"
"#
        .to_string(),
        auth_contents: r#"{"OPENAI_API_KEY":"sk-new"}"#.to_string(),
        model_list: "gpt-5.6-sol\ngpt-5.6-terra\ngpt-6-astra".to_string(),
        ..RelayProfile::default()
    };

    apply_relay_profile_to_home_with_switch_rules(temp.path(), &profile, "").unwrap();

    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    assert_managed_catalog_pointer(temp.path(), &config, "relay-fusheng.json");

    let catalog =
        std::fs::read_to_string(temp.path().join("model-catalogs/relay-fusheng.json")).unwrap();
    assert!(catalog.contains(r#""slug": "gpt-5.6-sol""#));
    assert!(catalog.contains(r#""slug": "gpt-5.6-terra""#));
    assert!(catalog.contains(r#""slug": "gpt-6-astra""#));
    assert!(!catalog.contains("gpt-5.6-luna"));
    assert!(!catalog.contains("gpt-image-2"));
}

#[test]
fn apply_relay_profile_uses_first_model_list_entry_when_model_empty() {
    let temp = tempfile::tempdir().unwrap();
    let profile = RelayProfile {
        id: "relay-a".to_string(),
        name: "Relay A".to_string(),
        model: String::new(),
        relay_mode: RelayMode::PureApi,
        config_contents: r#"model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://relay.example/v1"
experimental_bearer_token = "sk-new"
"#
        .to_string(),
        auth_contents: r#"{"OPENAI_API_KEY":"sk-new"}"#.to_string(),
        model_insert_mode: Default::default(),
        model_list: "deepseek/deepseek-v4-flash[1M]\nqwen/qwen3-coder".to_string(),
        ..RelayProfile::default()
    };

    apply_relay_profile_to_home_with_switch_rules(temp.path(), &profile, "").unwrap();

    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    // model 为空时，应取 model_list 第一条的 slug（剥离后缀）写入 config.toml
    assert!(config.contains(r#"model = "deepseek/deepseek-v4-flash""#));
    assert!(!config.contains("[1M]"));
    assert_managed_catalog_pointer(temp.path(), &config, "relay-a.json");
}

#[test]
fn relay_profile_default_has_empty_model_windows() {
    let profile = RelayProfile::default();
    assert_eq!(profile.model_windows, "");
}

fn sanitize(value: &str) -> String {
    value
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect()
}

#[test]
fn apply_model_catalog_uses_model_windows_map() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join(".codex");
    std::fs::create_dir_all(&home).unwrap();
    let profile = RelayProfile {
        id: "relay-windows".to_string(),
        name: "Relay Windows".to_string(),
        relay_mode: RelayMode::PureApi,
        config_contents: r#"model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://relay.example/v1"
experimental_bearer_token = "sk-new"
"#
        .to_string(),
        auth_contents: r#"{"OPENAI_API_KEY":"sk-new"}"#.to_string(),
        model_list: "deepseek-v4-flash\ndeepseek-v4-pro".to_string(),
        model_windows: r#"{"deepseek-v4-flash":"1M"}"#.to_string(),
        context_window: "200000".to_string(),
        ..RelayProfile::default()
    };

    apply_relay_profile_to_home_with_switch_rules(&home, &profile, "").unwrap();

    let catalog_path = home
        .join("model-catalogs")
        .join(format!("{}.json", sanitize(&profile.id)));
    let catalog: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(catalog_path).unwrap()).unwrap();
    let models = catalog["models"].as_array().unwrap();
    let flash = models
        .iter()
        .find(|m| m["slug"].as_str().unwrap() == "deepseek-v4-flash")
        .unwrap();
    let pro = models
        .iter()
        .find(|m| m["slug"].as_str().unwrap() == "deepseek-v4-pro")
        .unwrap();
    assert_eq!(flash["context_window"].as_u64().unwrap(), 1_000_000);
    assert_eq!(pro["context_window"].as_u64().unwrap(), 200_000);
}

#[test]
fn normalize_migrates_model_list_suffixes_to_model_windows() {
    let mut profile = RelayProfile {
        id: "relay-migrate".to_string(),
        name: "Migrate".to_string(),
        relay_mode: RelayMode::PureApi,
        config_contents: r#"model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://relay.example/v1"
experimental_bearer_token = "sk-new"
"#
        .to_string(),
        auth_contents: r#"{"OPENAI_API_KEY":"sk-new"}"#.to_string(),
        model_list: "deepseek-v4-flash[1M]\ndeepseek-v4-pro".to_string(),
        model_windows: String::new(),
        ..RelayProfile::default()
    };

    normalize_relay_profile_for_storage(&mut profile).unwrap();

    assert_eq!(profile.model_list, "deepseek-v4-flash\ndeepseek-v4-pro");
    let windows: serde_json::Map<String, serde_json::Value> =
        serde_json::from_str(&profile.model_windows).unwrap();
    assert_eq!(
        windows.get("deepseek-v4-flash").unwrap().as_str().unwrap(),
        "1000000"
    );
    assert!(!windows.contains_key("deepseek-v4-pro"));
}

#[test]
fn apply_model_auto_compact_generates_explicit_threshold_without_changing_fallback_behavior() {
    let temp = tempfile::tempdir().unwrap();
    let profile = RelayProfile {
        id: "relay-auto-only".to_string(),
        relay_mode: RelayMode::PureApi,
        config_contents: r#"model = "qwen3-coder"
model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://relay.example/v1"
experimental_bearer_token = "sk-new"
"#
        .to_string(),
        auth_contents: r#"{"OPENAI_API_KEY":"sk-new"}"#.to_string(),
        model: "qwen3-coder".to_string(),
        model_list: "qwen3-coder".to_string(),
        model_auto_compact: r#"{"qwen3-coder":"80%"}"#.to_string(),
        context_window: "200000".to_string(),
        ..RelayProfile::default()
    };

    apply_relay_profile_files_to_home_with_context(temp.path(), &profile, "").unwrap();
    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    assert_managed_catalog_pointer(temp.path(), &config, "relay-auto-only.json");
    let catalog: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(temp.path().join("model-catalogs/relay-auto-only.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(catalog["models"][0]["context_window"], 200_000);
    assert_eq!(catalog["models"][0]["auto_compact_token_limit"], 160_000);
}

#[test]
fn apply_model_auto_compact_rejects_invalid_percent_before_writing_files() {
    let temp = tempfile::tempdir().unwrap();
    let original_config = "model = \"qwen3-coder\"\n";
    let original_auth = r#"{"OPENAI_API_KEY":"old"}"#;
    std::fs::write(temp.path().join("config.toml"), original_config).unwrap();
    std::fs::write(temp.path().join("auth.json"), original_auth).unwrap();
    let profile = RelayProfile {
        id: "relay-invalid-auto".to_string(),
        relay_mode: RelayMode::PureApi,
        model: "qwen3-coder".to_string(),
        model_list: "qwen3-coder".to_string(),
        model_auto_compact: r#"{"qwen3-coder":"101%"}"#.to_string(),
        config_contents: "model = \"qwen3-coder\"\n".to_string(),
        auth_contents: r#"{"OPENAI_API_KEY":"new"}"#.to_string(),
        ..RelayProfile::default()
    };

    let error = apply_relay_profile_files_to_home_with_context(temp.path(), &profile, "")
        .expect_err("非法自动压缩比例应在写文件前失败");
    assert!(error.to_string().contains("model_auto_compact"));
    assert_eq!(
        std::fs::read_to_string(temp.path().join("config.toml")).unwrap(),
        original_config
    );
    assert_eq!(
        std::fs::read_to_string(temp.path().join("auth.json")).unwrap(),
        original_auth
    );
    assert!(!temp.path().join("model-catalogs").exists());
}

#[test]
fn apply_model_auto_compact_degrades_external_catalog_without_partial_update() {
    // 同 issue #2203：每模型自动压缩与外部 catalog 冲突时降级而非拒绝。
    let temp = tempfile::tempdir().unwrap();
    let previous_config = "model = \"previous\"\n";
    let previous_auth = r#"{"OPENAI_API_KEY":"old"}"#;
    std::fs::write(temp.path().join("config.toml"), previous_config).unwrap();
    std::fs::write(temp.path().join("auth.json"), previous_auth).unwrap();
    let catalog_path = temp
        .path()
        .join("model-catalogs")
        .join("relay-external-auto.json");
    std::fs::create_dir_all(catalog_path.parent().unwrap()).unwrap();
    let previous_catalog = br#"{"models":[{"slug":"previous"}]}"#;
    std::fs::write(&catalog_path, previous_catalog).unwrap();
    // 外部 catalog 必须真实存在（#2123）：否则走的是「坏指针丢弃」而不是本用例
    // 要验证的 #2203 冲突降级。
    let user_catalog = temp.path().join("external-catalog.json");
    std::fs::write(&user_catalog, previous_catalog).unwrap();
    let profile = RelayProfile {
        id: "relay-external-auto".to_string(),
        relay_mode: RelayMode::PureApi,
        model: "qwen3-coder".to_string(),
        model_list: "qwen3-coder".to_string(),
        model_auto_compact: r#"{"qwen3-coder":"80%"}"#.to_string(),
        config_contents: r#"model = "qwen3-coder"
model_catalog_json = "external-catalog.json"
model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://relay.example/v1"
experimental_bearer_token = "sk-new"
"#
        .to_string(),
        auth_contents: r#"{"OPENAI_API_KEY":"sk-new"}"#.to_string(),
        ..RelayProfile::default()
    };

    apply_relay_profile_files_to_home_with_context(temp.path(), &profile, "")
        .expect("外部 catalog 与每模型自动压缩冲突时应降级完成切换，而不是拒绝");

    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    assert!(
        config.contains("external-catalog.json"),
        "外部 catalog 指针应保留：{config}"
    );
    // 降级路径不得顺手改写用户的外部 catalog 文件。
    assert_eq!(std::fs::read(&user_catalog).unwrap(), previous_catalog);
    assert_eq!(std::fs::read(&catalog_path).unwrap(), previous_catalog);
}

/// 上一用例的对照：相对路径的外部 catalog 真实不存在时，指针会按 #2123 丢弃
/// （codex 读不到就拒载整份 config.toml），本 profile 的托管 catalog 照常生成。
#[test]
fn apply_relay_profile_drops_missing_relative_external_catalog_pointer() {
    let temp = tempfile::tempdir().unwrap();
    assert!(!temp.path().join("external-catalog.json").exists());
    let profile = RelayProfile {
        id: "relay-external-missing".to_string(),
        relay_mode: RelayMode::PureApi,
        model: "qwen3-coder".to_string(),
        model_list: "qwen3-coder[1M]".to_string(),
        config_contents: r#"model = "qwen3-coder"
model_catalog_json = "external-catalog.json"
model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://relay.example/v1"
experimental_bearer_token = "sk-new"
"#
        .to_string(),
        auth_contents: r#"{"OPENAI_API_KEY":"sk-new"}"#.to_string(),
        ..RelayProfile::default()
    };

    apply_relay_profile_files_to_home_with_context(temp.path(), &profile, "")
        .expect("坏指针应降级，而不是拒绝切换");

    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    assert_managed_catalog_pointer(temp.path(), &config, "relay-external-missing.json");
}

#[test]
fn apply_model_metadata_overrides_catalog_and_protects_managed_fields() {
    let temp = tempfile::tempdir().unwrap();
    let profile = RelayProfile {
        id: "relay-metadata".to_string(),
        relay_mode: RelayMode::PureApi,
        model: "model-a".to_string(),
        model_list: "model-a".to_string(),
        context_window: "200000".to_string(),
        model_windows: serde_json::json!({"model-a": "1M"}).to_string(),
        model_auto_compact: serde_json::json!({"model-a": "70%"}).to_string(),
        model_metadata: serde_json::json!({
            "model-a": {
                "display_name": "Imported model",
                "description": "Imported description",
                "context_window": 1,
                "max_context_window": 999_999,
                "auto_compact_token_limit": 3,
                "effective_context_window_percent": 4,
                "priority": 5,
                "visibility": "hidden",
                "supported_in_api": false,
                "use_responses_lite": true,
                "supports_search_tool": true,
                "vendor_extension": {"source": "models.json"}
            }
        })
        .to_string(),
        config_contents: r#"model = "model-a"
model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://relay.example/v1"
experimental_bearer_token = "sk-new"
"#
        .to_string(),
        auth_contents: r#"{"OPENAI_API_KEY":"sk-new"}"#.to_string(),
        ..RelayProfile::default()
    };

    apply_relay_profile_files_to_home_with_context(temp.path(), &profile, "").unwrap();
    let catalog: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(
            temp.path()
                .join("model-catalogs")
                .join("relay-metadata.json"),
        )
        .unwrap(),
    )
    .unwrap();
    let model = &catalog["models"][0];

    assert_eq!(model["slug"], "model-a");
    assert_eq!(model["display_name"], "Imported model");
    assert_eq!(model["description"], "Imported description");
    assert_eq!(model["supports_search_tool"], true);
    assert_eq!(model["vendor_extension"]["source"], "models.json");
    assert_eq!(model["context_window"], 1_000_000);
    assert!(model["max_context_window"].is_null());
    assert_eq!(model["auto_compact_token_limit"], 700_000);
    assert_eq!(model["effective_context_window_percent"], 4);
    assert_eq!(model["priority"], 5);
    assert_eq!(model["visibility"], "hidden");
    assert_eq!(model["supported_in_api"], false);
    assert_eq!(model["use_responses_lite"], true);
}

/// #2123：profile 的 configContents 里残留 `%userprofile%\.codex\codex-models.json`
/// 这种旧指针。codex 核心不展开变量，文件在任何机器上都不存在，加载时以
/// `os error 3` 拒绝**整份** config.toml —— 用户看到的是"无法加载 config.toml，
/// 因此此对话串无法继续"，和真正的故障点毫无关系，极难自诊。
#[test]
fn apply_relay_profile_drops_catalog_pointer_with_unexpanded_variable() {
    let temp = tempfile::tempdir().unwrap();
    let profile = RelayProfile {
        id: "relay-a".to_string(),
        relay_mode: RelayMode::PureApi,
        config_contents: r#"model = "gpt-5"
model_provider = "custom"
model_catalog_json = '%userprofile%\.codex\codex-models.json'

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://relay.example/v1"
experimental_bearer_token = "sk-new"
"#
        .to_string(),
        auth_contents: r#"{"OPENAI_API_KEY":"sk-new"}"#.to_string(),
        ..RelayProfile::default()
    };

    apply_relay_profile_files_to_home_with_context(temp.path(), &profile, "").unwrap();

    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    assert!(
        !config.contains("model_catalog_json"),
        "未展开变量的 catalog 指针必须被去掉，否则整份配置加载失败：{config}"
    );
    // 去掉指针不能连带破坏其余内容
    config
        .parse::<toml::Table>()
        .expect("写出的 config.toml 必须是合法 TOML");
    assert!(config.contains("model_provider = \"custom\""));
}

/// 收窄的边界：**只**认未展开变量这一种。普通的相对/绝对路径即使当前读不到，
/// 也仍然按既有语义保留（用户在挂载盘、或自己删了 catalog 但想留着手改）。
#[test]
fn apply_relay_profile_drops_plain_catalog_pointer_when_file_missing() {
    // 边界变化：494b12a8 只拦「带未展开变量的指针」，把「普通路径恰好不存在」
    // 留给上层；#2123 要求的正是后者——两种形态对 codex 的后果完全一样（读不到
    // 就拒载整份 config.toml），而且这份指针从来就没生效过。
    let temp = tempfile::tempdir().unwrap();
    let profile = RelayProfile {
        id: "relay-a".to_string(),
        relay_mode: RelayMode::PureApi,
        config_contents: r#"model = "gpt-5"
model_provider = "custom"
model_catalog_json = "/mnt/external/catalog.json"

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://relay.example/v1"
experimental_bearer_token = "sk-new"
"#
        .to_string(),
        auth_contents: r#"{"OPENAI_API_KEY":"sk-new"}"#.to_string(),
        ..RelayProfile::default()
    };

    apply_relay_profile_files_to_home_with_context(temp.path(), &profile, "").unwrap();

    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    assert!(
        !config.contains("/mnt/external/catalog.json"),
        "指向不存在文件的指针必须丢弃，否则 codex 拒载整份配置：{config}"
    );
}

// ---- responses_lite 分流（ChatGPT 后端专属线格式）----

/// 场景锚点：Lite 判定 = 官方登录态 && 有效 base_url 主机为 chatgpt.com。
/// 中转 / 公开 API / 解析失败一律标准 Responses（安全默认）。
fn lite_test_profile(id: &str, relay_mode: RelayMode, base_url: &str) -> RelayProfile {
    RelayProfile {
        id: id.to_string(),
        model: "gpt-5.6-sol".to_string(),
        relay_mode,
        config_contents: format!(
            r#"model = "gpt-5.6-sol"
model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "{base_url}"
"#
        ),
        auth_contents: r#"{"OPENAI_API_KEY":"sk-test"}"#.to_string(),
        model_list: "gpt-5.6-sol".to_string(),
        ..RelayProfile::default()
    }
}

fn generated_catalog_model(home: &tempfile::TempDir, id: &str) -> serde_json::Value {
    let catalog: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(
            home.path()
                .join("model-catalogs")
                .join(format!("{id}.json")),
        )
        .unwrap(),
    )
    .unwrap();
    catalog["models"][0].clone()
}

#[test]
fn lite_disabled_for_relay_base_url() {
    let temp = tempfile::tempdir().unwrap();
    let profile = lite_test_profile("relay-lite-relay", RelayMode::PureApi, "https://relay.example/v1");
    apply_relay_profile_files_to_home_with_context(temp.path(), &profile, "").unwrap();
    // 中转上游：官方目录的 lite=true 必须翻转为 false
    assert_eq!(
        generated_catalog_model(&temp, "relay-lite-relay")["use_responses_lite"],
        false
    );
}

#[test]
fn lite_disabled_for_official_api_key_base_url() {
    let temp = tempfile::tempdir().unwrap();
    // 公开 API（api.openai.com）不暴露内部 Lite 通道，API-key 登录同样关闭
    let profile = lite_test_profile(
        "relay-lite-api",
        RelayMode::PureApi,
        "https://api.openai.com/v1",
    );
    apply_relay_profile_files_to_home_with_context(temp.path(), &profile, "").unwrap();
    assert_eq!(
        generated_catalog_model(&temp, "relay-lite-api")["use_responses_lite"],
        false
    );
}

#[test]
fn lite_preserved_for_official_login_chatgpt_backend() {
    let temp = tempfile::tempdir().unwrap();
    // 官方登录 + ChatGPT 后端：唯一保留模板 Lite 原值的组合
    let profile = lite_test_profile(
        "relay-lite-oauth",
        RelayMode::Official,
        "https://chatgpt.com/backend-api/codex",
    );
    apply_relay_profile_files_to_home_with_context(temp.path(), &profile, "").unwrap();
    assert_eq!(
        generated_catalog_model(&temp, "relay-lite-oauth")["use_responses_lite"],
        true
    );
}

#[test]
fn lite_disabled_for_official_mode_with_relay_url() {
    let temp = tempfile::tempdir().unwrap();
    // 官方登录态但 base_url 指向中转：域名不匹配，仍然关闭
    let profile = lite_test_profile(
        "relay-lite-mixed",
        RelayMode::Official,
        "https://relay.example/v1",
    );
    apply_relay_profile_files_to_home_with_context(temp.path(), &profile, "").unwrap();
    assert_eq!(
        generated_catalog_model(&temp, "relay-lite-mixed")["use_responses_lite"],
        false
    );
}

#[test]
fn lite_disabled_when_provider_id_looks_official_but_url_is_relay() {
    let temp = tempfile::tempdir().unwrap();
    // provider id 无法区分（旧逻辑按 id 判断会误放行），base_url 才是权威
    let profile = RelayProfile {
        id: "relay-lite-imperson".to_string(),
        model: "gpt-5.6-sol".to_string(),
        relay_mode: RelayMode::PureApi,
        config_contents: r#"model = "gpt-5.6-sol"
model_provider = "openai"

[model_providers.openai]
name = "openai"
wire_api = "responses"
base_url = "https://relay.example/v1"
"#
        .to_string(),
        auth_contents: r#"{"OPENAI_API_KEY":"sk-test"}"#.to_string(),
        model_list: "gpt-5.6-sol".to_string(),
        ..RelayProfile::default()
    };
    apply_relay_profile_files_to_home_with_context(temp.path(), &profile, "").unwrap();
    assert_eq!(
        generated_catalog_model(&temp, "relay-lite-imperson")["use_responses_lite"],
        false
    );
}

// 官方登录真实形态：会话身份 model_provider = "openai"（保留 id），base_url
// 实际写在传输表 [model_providers.custom]。effective_provider_base_url 必须
// 按传输表定位，否则读不到 chatgpt.com，Lite 被误关（PR 原实现漏掉该形态）。
#[test]
fn lite_preserved_for_official_login_with_openai_session_identity() {
    let temp = tempfile::tempdir().unwrap();
    let profile = RelayProfile {
        id: "relay-lite-oauth-session".to_string(),
        model: "gpt-5.6-sol".to_string(),
        relay_mode: RelayMode::Official,
        protocol: RelayProtocol::Responses,
        config_contents: r#"model = "gpt-5.6-sol"
model_provider = "openai"

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://chatgpt.com/backend-api/codex"
"#
        .to_string(),
        auth_contents: r#"{}"#.to_string(),
        model_list: "gpt-5.6-sol".to_string(),
        ..RelayProfile::default()
    };
    apply_relay_profile_files_to_home_with_context(temp.path(), &profile, "").unwrap();
    assert_eq!(
        generated_catalog_model(&temp, "relay-lite-oauth-session")["use_responses_lite"],
        true
    );
}

/// 供应商 slug 已由内置元数据链命中时，粘贴导入的 metadata 仍应覆盖展示类
/// 字段（display_name 等），而窗口字段继续由生成器管辖（issue #2191）。
#[test]
fn pasted_metadata_overrides_embedded_vendor_metadata() {
    let temp = tempfile::tempdir().unwrap();
    let profile = RelayProfile {
        id: "relay-a".to_string(),
        model: "kimi-k3".to_string(),
        relay_mode: RelayMode::PureApi,
        protocol: RelayProtocol::Responses,
        config_contents: r#"model = "kimi-k3"
model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://relay.example.test/v1"
"#
        .to_string(),
        auth_contents: r#"{"OPENAI_API_KEY":"sk-test-redacted"}"#.to_string(),
        model_list: "kimi-k3".to_string(),
        model_metadata: r#"{"kimi-k3":{"display_name":"我的K3","priority":3}}"#.to_string(),
        ..RelayProfile::default()
    };

    apply_relay_profile_to_home_with_switch_rules(temp.path(), &profile, "").unwrap();

    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    assert_managed_catalog_pointer(temp.path(), &config, "relay-a.json");
    let catalog: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(temp.path().join("model-catalogs/relay-a.json")).unwrap(),
    )
    .unwrap();
    let model = &catalog["models"][0];
    assert_eq!(model["slug"], "kimi-k3");
    // 粘贴导入的展示字段覆盖内置供应商元数据
    assert_eq!(model["display_name"], "我的K3");
    assert_eq!(model["priority"], 3);
    // 窗口仍按生成器管辖：未显式配置时取供应商元数据的 1M（而非粘贴残留值）
    assert_eq!(model["context_window"], 1_048_576);
    assert!(model["max_context_window"].is_null());
}

/// Kimi 官方 Responses 接口不认 `tool_search` 工具（整单 400）：即使没配窗口也要落
/// catalog，并把 `supports_search_tool` 关掉；管理器保存的整份元数据带着 true 也不能重新打开。
#[test]
fn apply_kimi_official_responses_disables_search_tool_in_catalog() {
    let temp = tempfile::tempdir().unwrap();
    let mut profile = RelayProfile {
        id: "kimi-responses".to_string(),
        name: "Kimi".to_string(),
        model: "kimi-k3".to_string(),
        upstream_base_url: "https://api.moonshot.cn/v1".to_string(),
        protocol: RelayProtocol::Responses,
        relay_mode: RelayMode::PureApi,
        config_contents: r#"model = "kimi-k3"
model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = false
base_url = "https://api.moonshot.cn/v1"
"#
        .to_string(),
        model_list: "kimi-k3\nkimi-k2.6".to_string(),
        ..RelayProfile::default()
    };

    apply_relay_profile_files_to_home_with_context(temp.path(), &profile, "").unwrap();
    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    assert_managed_catalog_pointer(temp.path(), &config, "kimi-responses.json");
    let catalog_path = temp.path().join("model-catalogs").join("kimi-responses.json");
    let catalog: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&catalog_path).unwrap()).unwrap();
    let models = catalog["models"].as_array().unwrap();
    assert_eq!(models.len(), 2);
    for model in models {
        assert_eq!(model["supports_search_tool"], false, "{}", model["slug"]);
    }

    profile.model_metadata = r#"{"kimi-k3":{"supports_search_tool":true}}"#.to_string();
    apply_relay_profile_files_to_home_with_context(temp.path(), &profile, "").unwrap();
    let catalog: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&catalog_path).unwrap()).unwrap();
    let k3 = catalog["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|model| model["slug"] == "kimi-k3")
        .unwrap();
    assert_eq!(k3["supports_search_tool"], false);
}

/// #2868：非 Kimi 的 Responses 中转手动开 `disableToolSearch` 后同样落 catalog 并关掉
/// `supports_search_tool`；关闭时不变。
#[test]
fn apply_disable_tool_search_disables_search_tool_in_catalog() {
    let temp = tempfile::tempdir().unwrap();
    let profile = RelayProfile {
        id: "agent-space".to_string(),
        name: "AgentSpace".to_string(),
        model: "gpt-5.5".to_string(),
        upstream_base_url: "https://api.agent.space/v1".to_string(),
        protocol: RelayProtocol::Responses,
        relay_mode: RelayMode::PureApi,
        disable_tool_search: true,
        config_contents: r#"model = "gpt-5.5"
model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = false
base_url = "https://api.agent.space/v1"
"#
        .to_string(),
        model_list: "gpt-5.5".to_string(),
        ..RelayProfile::default()
    };

    apply_relay_profile_files_to_home_with_context(temp.path(), &profile, "").unwrap();
    let catalog_path = temp.path().join("model-catalogs").join("agent-space.json");
    let catalog: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&catalog_path).unwrap()).unwrap();
    for model in catalog["models"].as_array().unwrap() {
        assert_eq!(model["supports_search_tool"], false, "{}", model["slug"]);
    }

    // 关掉开关后不再关 supports_search_tool。
    let off = RelayProfile {
        disable_tool_search: false,
        ..profile
    };
    apply_relay_profile_files_to_home_with_context(temp.path(), &off, "").unwrap();
    let catalog = active_managed_catalog(temp.path(), "agent-space");
    for model in catalog["models"].as_array().unwrap() {
        assert_eq!(model["supports_search_tool"], true, "{}", model["slug"]);
    }
}

/// #3878：Responses 供应商开启 `strip_responses_image_detail` 后，生成受管目录时应把
/// `supports_image_detail_original` 置为 false（即使内置元数据或已保存覆写为 true），
/// 避免 Codex 继续按原图细节发 `detail: "original"`；关闭开关后恢复。
#[test]
fn apply_strip_responses_image_detail_disables_image_detail_original_in_catalog() {
    let temp = tempfile::tempdir().unwrap();
    let profile = RelayProfile {
        id: "opengateway-direct".to_string(),
        name: "OpenGateway".to_string(),
        model: "kimi-k2.5".to_string(),
        upstream_base_url: "https://apis.opengateway.ai/v1".to_string(),
        protocol: RelayProtocol::Responses,
        relay_mode: RelayMode::PureApi,
        strip_responses_image_detail: true,
        model_metadata: serde_json::json!({
            "kimi-k2.5": { "supports_image_detail_original": true }
        })
        .to_string(),
        config_contents: r#"model = "kimi-k2.5"
model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = false
base_url = "https://apis.opengateway.ai/v1"
"#
        .to_string(),
        model_list: "kimi-k2.5".to_string(),
        ..RelayProfile::default()
    };

    apply_relay_profile_files_to_home_with_context(temp.path(), &profile, "").unwrap();
    let catalog_path = temp
        .path()
        .join("model-catalogs")
        .join("opengateway-direct.json");
    let catalog: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&catalog_path).unwrap()).unwrap();
    for model in catalog["models"].as_array().unwrap() {
        assert_eq!(
            model["supports_image_detail_original"], false,
            "开启 strip_responses_image_detail 后应关闭 supports_image_detail_original: {model}"
        );
    }

    // 关闭开关后恢复模板与用户覆写的 true。
    let off = RelayProfile {
        strip_responses_image_detail: false,
        ..profile
    };
    apply_relay_profile_files_to_home_with_context(temp.path(), &off, "").unwrap();
    let catalog = active_managed_catalog(temp.path(), "opengateway-direct");
    for model in catalog["models"].as_array().unwrap() {
        assert_eq!(model["supports_image_detail_original"], true, "{model}");
    }
}

/// 其他 Responses 上游不受影响：没有窗口/元数据时仍保持「不落 catalog」。
#[test]
fn apply_other_responses_upstream_keeps_catalog_unmanaged() {
    let temp = tempfile::tempdir().unwrap();
    let profile = RelayProfile {
        id: "plain-responses".to_string(),
        model: "custom-model".to_string(),
        upstream_base_url: "https://responses.example.test/v1".to_string(),
        protocol: RelayProtocol::Responses,
        relay_mode: RelayMode::PureApi,
        config_contents: r#"model = "custom-model"
model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
base_url = "https://responses.example.test/v1"
"#
        .to_string(),
        ..RelayProfile::default()
    };

    apply_relay_profile_files_to_home_with_context(temp.path(), &profile, "").unwrap();
    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    assert!(!config.contains("model_catalog_json"), "{config}");
}

#[test]
fn official_mix_profile_keeps_user_feature_flags_in_live_config() {
    // #1010：混入模式下 Codex 直连中转 base_url，Codex++ 不经手请求、剥不掉生图工具
    // （#228 起可打开「移除托管生图工具」改走本地代理）；用户在供应商配置里写的
    // `[features] image_generation = false` 切换供应商时仍必须原样落到 live config.toml。
    let temp = tempfile::tempdir().unwrap();
    let mut profile = RelayProfile {
        id: "mix".to_string(),
        relay_mode: RelayMode::Official,
        official_mix_api_key: true,
        protocol: RelayProtocol::Responses,
        base_url: "https://relay.example.test/v1".to_string(),
        upstream_base_url: "https://relay.example.test/v1".to_string(),
        api_key: "sk-test-redacted".to_string(),
        config_contents: r#"model = "gpt-5.6-sol"
model_provider = "custom"

[features]
image_generation = false

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://relay.example.test/v1"
experimental_bearer_token = "sk-test-redacted"
"#
        .to_string(),
        ..RelayProfile::default()
    };
    normalize_relay_profile_for_storage(&mut profile).unwrap();

    apply_relay_profile_files_to_home_with_context(temp.path(), &profile, "").unwrap();

    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    let doc = config.parse::<toml_edit::DocumentMut>().unwrap();
    assert_eq!(
        doc["features"]["image_generation"].as_bool(),
        Some(false),
        "{config}"
    );
}

#[test]
fn non_utf8_live_config_keeps_non_provider_settings_and_backs_up_once() {
    // #585 回归：GBK 字节的 live config.toml 不能按「空配置」处理，否则切换供应商
    // 会悄悄删掉 MCP、沙箱、features 等非供应商设置；同一份原始内容只备份一次。
    let temp = tempfile::tempdir().unwrap();
    let live = b"# \xd6\xd0\xce\xc4 comment\nmodel = \"old\"\n\n[mcp_servers.mine]\ncommand = \"node\"\n\n[windows]\nsandbox = \"elevated\"\n\n[features]\nmemories = true\n".to_vec();
    std::fs::write(temp.path().join("config.toml"), &live).unwrap();
    let profile = RelayProfile {
        id: "relay-a".to_string(),
        name: "Relay A".to_string(),
        model: "qwen3-coder".to_string(),
        relay_mode: RelayMode::PureApi,
        config_contents: "model = \"qwen3-coder\"\nmodel_provider = \"custom\"\n\n[model_providers.custom]\nname = \"custom\"\nwire_api = \"responses\"\nrequires_openai_auth = true\nbase_url = \"https://relay.example/v1\"\nexperimental_bearer_token = \"sk-new\"\n".to_string(),
        auth_contents: r#"{"OPENAI_API_KEY":"sk-new"}"#.to_string(),
        ..RelayProfile::default()
    };

    apply_relay_profile_files_to_home_with_context(temp.path(), &profile, "").unwrap();
    apply_relay_profile_files_to_home_with_context(temp.path(), &profile, "").unwrap();

    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    assert!(config.contains("[mcp_servers.mine]"), "{config}");
    assert!(config.contains("sandbox = \"elevated\""), "{config}");
    assert!(config.contains("memories = true"), "{config}");
    assert!(config.contains("base_url = \"https://relay.example/v1\""), "{config}");
    let backups: Vec<_> = std::fs::read_dir(temp.path())
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name().to_string_lossy().contains(".invalid-utf8-"))
        .collect();
    assert_eq!(backups.len(), 1, "同一份原始内容只备份一次");
    assert_eq!(std::fs::read(backups[0].path()).unwrap(), live, "备份必须是原始字节");
}

#[test]
fn official_profile_window_without_model_list_keeps_builtin_models() {
    // #2590 的修复不能波及官方登录：模型列表留空时不生成只剩 0~1 个模型的 catalog，
    // 否则 Codex 内置的官方模型列表被替换，选择器变空；窗口改写顶层键。
    // 带内置元数据的模型（如 gpt-5.5）在 v1.10.0 起就会落 catalog，不属于这里的回归。
    for model in ["", "custom-official-model"] {
        let temp = tempfile::tempdir().unwrap();
        let profile = RelayProfile {
            id: "official".to_string(),
            name: "OpenAI Official".to_string(),
            model: model.to_string(),
            relay_mode: RelayMode::Official,
            context_window: "1000000".to_string(),
            ..RelayProfile::default()
        };
        apply_relay_profile_files_to_home_with_context(temp.path(), &profile, "").unwrap();
        let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap_or_default();
        assert!(!config.contains("model_catalog_json"), "model={model:?}\n{config}");
        assert!(config.contains("model_context_window = 1000000"), "model={model:?}\n{config}");
    }
}

#[test]
fn unparsable_live_config_does_not_block_switching_provider() {
    // #2478/#2500：live config.toml 被改坏（这里表头缺右括号）时，切换供应商照常写出新配置。
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("config.toml"), "model = \"old\"\n[mcp_servers.a\ncommand = \"x\"\n").unwrap();
    let profile = RelayProfile {
        id: "relay-a".to_string(),
        name: "Relay A".to_string(),
        model: "qwen3-coder".to_string(),
        relay_mode: RelayMode::PureApi,
        config_contents: "model = \"qwen3-coder\"\nmodel_provider = \"custom\"\n\n[model_providers.custom]\nname = \"custom\"\nwire_api = \"responses\"\nrequires_openai_auth = true\nbase_url = \"https://relay.example/v1\"\nexperimental_bearer_token = \"sk-new\"\n".to_string(),
        auth_contents: r#"{"OPENAI_API_KEY":"sk-new"}"#.to_string(),
        ..RelayProfile::default()
    };
    apply_relay_profile_files_to_home_with_context(temp.path(), &profile, "").unwrap();
    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    assert!(config.contains("base_url = \"https://relay.example/v1\""), "{config}");
    assert!(config.parse::<toml_edit::DocumentMut>().is_ok(), "写出的配置必须可解析：{config}");
}

fn responses_profile_with_model(model: &str) -> RelayProfile {
    RelayProfile {
        id: "custom".to_string(),
        relay_mode: RelayMode::PureApi,
        protocol: RelayProtocol::Responses,
        config_contents: format!(
            r#"model = "{model}"
model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://responses.example.test/v1"
"#
        ),
        auth_contents: r#"{"OPENAI_API_KEY":"sk-test-redacted"}"#.to_string(),
        ..RelayProfile::default()
    }
}

#[test]
fn responses_image_modes_control_both_the_helper_and_the_written_endpoint() {
    for (modes, proxy) in [
        ("", false),
        ("{}", false),
        ("malformed", false),
        (r#"{"fixture":"send-as-is"}"#, false),
        (r#"{" ":"strip"}"#, false),
        (r#"{"fixture":"strip"}"#, true),
        (r#"{"another-model":"vlm","unknown":123}"#, true),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let mut profile = responses_profile_with_model("fixture");
        profile.model_vlm = modes.into();
        profile.vlm_model = "vision".into();
        profile.vlm_api_key = "fixture".into();
        profile.vlm_base_url = "https://vision.example.test/v1".into();
        normalize_relay_profile_for_storage(&mut profile).unwrap();
        let settings = BackendSettings {
            relay_profiles_enabled: true,
            active_relay_id: profile.id.clone(),
            relay_profiles: vec![profile.clone()],
            ..Default::default()
        };
        assert_eq!(
            settings.active_relay_transport_uses_protocol_proxy(),
            proxy,
            "{modes}"
        );
        apply_relay_profile_to_home_with_switch_rules_and_proxy_port(
            temp.path(),
            &profile,
            "",
            61234,
        )
        .unwrap();
        let written = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
        let config = written.parse::<toml_edit::DocumentMut>().unwrap();
        let upstream = "https://responses.example.test/v1";
        let expected = if proxy {
            "http://127.0.0.1:61234/v1"
        } else {
            upstream
        };
        assert_eq!(
            config["model_providers"]["custom"]["base_url"].as_str(),
            Some(expected),
            "{modes}"
        );
        assert_eq!(
            codex_plus_core::relay_config::relay_profile_base_url(&profile),
            upstream
        );
    }
}

#[test]
fn managed_provider_repair_failure_after_apply_does_not_report_switch_failure() {
    let _state = crate::common::global_state_lock();
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let log_path = home.join("codex-plus.log");
    codex_plus_core::diagnostic_log::set_diagnostic_log_path_for_tests(Some(log_path.clone()));
    let db = rusqlite::Connection::open(home.join("state_5.sqlite")).unwrap();
    db.execute_batch(
        "CREATE TABLE threads (model_provider TEXT); \
         INSERT INTO threads VALUES ('codex_plus_managed');",
    )
    .unwrap();
    drop(db);
    std::fs::write(home.join("backups"), "blocks only the post-write backup").unwrap();

    let applied = apply_relay_profile_to_home_with_switch_rules_and_proxy_port(
        home,
        &responses_profile_with_model("gpt-5.4"),
        "",
        57321,
    );
    codex_plus_core::diagnostic_log::set_diagnostic_log_path_for_tests(None);

    let config = std::fs::read_to_string(home.join("config.toml")).unwrap();
    assert_eq!(
        config
            .parse::<toml_edit::DocumentMut>()
            .unwrap()["model"]
            .as_str(),
        Some("gpt-5.4"),
    );
    assert!(applied.is_ok(), "the profile has already been written: {applied:?}");
    assert!(
        std::fs::read_to_string(log_path)
            .unwrap()
            .contains("relay_config.managed_session_provider_repair_failed")
    );
}

/// issue #2081：切换默认模型时只记录待迁移项，不碰 sqlite；
/// 下次启动前（opt-in）才把仍停在旧默认的会话迁到新默认，手选模型保持不变。
#[test]
fn switching_default_model_defers_thread_model_migration_until_launch() {
    use codex_plus_core::codex_sqlite::apply_pending_thread_model_migration;

    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let db_path = home.join("state_5.sqlite");
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    conn.execute(
        "CREATE TABLE threads (id TEXT PRIMARY KEY, model TEXT, updated_at INTEGER)",
        [],
    )
    .unwrap();
    for (id, model) in [("old", "gpt-5.4"), ("picked", "claude-opus-5")] {
        conn.execute(
            "INSERT INTO threads (id, model, updated_at) VALUES (?1, ?2, 1000)",
            [id, model],
        )
        .unwrap();
    }
    drop(conn);
    let model_of = |id: &str| -> String {
        rusqlite::Connection::open(&db_path)
            .unwrap()
            .query_row("SELECT model FROM threads WHERE id = ?1", [id], |row| row.get(0))
            .unwrap()
    };

    apply_relay_profile_to_home_with_switch_rules(home, &responses_profile_with_model("gpt-5.4"), "")
        .unwrap();
    apply_relay_profile_to_home_with_switch_rules(home, &responses_profile_with_model("glm-5.2"), "")
        .unwrap();

    // 切换本身不写 sqlite
    assert_eq!(model_of("old"), "gpt-5.4");

    assert_eq!(apply_pending_thread_model_migration(home, true).unwrap(), 1);
    assert_eq!(model_of("old"), "glm-5.2");
    assert_eq!(model_of("picked"), "claude-opus-5");
    // 记录已消费，重复启动不再迁移
    assert_eq!(apply_pending_thread_model_migration(home, true).unwrap(), 0);
}

/// 开关关闭时启动只丢弃记录，之后再打开也不会翻出旧切换。
#[test]
fn disabled_thread_model_migration_discards_pending_record() {
    use codex_plus_core::codex_sqlite::apply_pending_thread_model_migration;

    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let db_path = home.join("state_5.sqlite");
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    conn.execute(
        "CREATE TABLE threads (id TEXT PRIMARY KEY, model TEXT, updated_at INTEGER)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO threads (id, model, updated_at) VALUES ('old', 'gpt-5.4', 1000)",
        [],
    )
    .unwrap();
    drop(conn);

    apply_relay_profile_to_home_with_switch_rules(home, &responses_profile_with_model("gpt-5.4"), "")
        .unwrap();
    apply_relay_profile_to_home_with_switch_rules(home, &responses_profile_with_model("glm-5.2"), "")
        .unwrap();

    assert_eq!(apply_pending_thread_model_migration(home, false).unwrap(), 0);
    assert_eq!(apply_pending_thread_model_migration(home, true).unwrap(), 0);
    let model: String = rusqlite::Connection::open(&db_path)
        .unwrap()
        .query_row("SELECT model FROM threads WHERE id = 'old'", [], |row| row.get(0))
        .unwrap();
    assert_eq!(model, "gpt-5.4");
}

/// issue #1021：codex-auto-review 的改写发生在本地协议代理里，只填了「自动审批模型」
/// 的 Responses 供应商也必须改走本地代理；留空时保持上游直连，不改变现有行为。
#[test]
fn auto_review_model_routes_responses_profile_through_local_proxy() {
    let temp = tempfile::tempdir().unwrap();
    let mut profile = responses_profile_with_model("gpt-5.6-sol");

    apply_relay_profile_to_home_with_switch_rules_and_proxy_port(temp.path(), &profile, "", 57321)
        .unwrap();
    let direct = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    assert!(direct.contains("https://responses.example.test/v1"));
    assert!(!direct.contains("127.0.0.1:57321"));

    profile.auto_review_model = "deepseek-v4-flash".to_string();
    apply_relay_profile_to_home_with_switch_rules_and_proxy_port(temp.path(), &profile, "", 57321)
        .unwrap();
    let proxied = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    assert!(proxied.contains("127.0.0.1:57321"), "{proxied}");
}

/// issue #228：托管生图工具的剥离发生在本地协议代理里，打开「移除托管生图工具」的
/// Responses 供应商必须改走本地代理；关闭时保持上游直连。
#[test]
fn pure_api_image_generation_writes_actor_header_and_routes_through_local_proxy() {
    let temp = tempfile::tempdir().unwrap();
    let mut profile = responses_profile_with_model("gpt-5.6-sol");

    profile.pure_api_image_generation = true;
    apply_relay_profile_to_home_with_switch_rules_and_proxy_port(temp.path(), &profile, "", 57321)
        .unwrap();
    let enabled = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    let doc: toml::Value = toml::from_str(&enabled).unwrap();
    let provider = &doc["model_providers"]["custom"];
    assert_eq!(
        provider["base_url"].as_str(),
        Some("http://127.0.0.1:57321/v1"),
        "{enabled}"
    );
    assert_eq!(
        provider["requires_openai_auth"].as_bool(),
        Some(false),
        "{enabled}"
    );
    assert_eq!(
        provider["http_headers"]["x-openai-actor-authorization"].as_str(),
        Some("codex-plus-pure-api-image-generation"),
        "{enabled}"
    );

    profile.pure_api_image_generation = false;
    apply_relay_profile_to_home_with_switch_rules_and_proxy_port(temp.path(), &profile, "", 57321)
        .unwrap();
    let disabled = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    assert!(
        !disabled.contains("x-openai-actor-authorization"),
        "{disabled}"
    );
    assert!(
        disabled.contains("https://responses.example.test/v1"),
        "{disabled}"
    );
}

#[test]
fn strip_image_generation_tool_routes_responses_profile_through_local_proxy() {
    let temp = tempfile::tempdir().unwrap();
    let mut profile = responses_profile_with_model("gpt-5.6-sol");

    apply_relay_profile_to_home_with_switch_rules_and_proxy_port(temp.path(), &profile, "", 57321)
        .unwrap();
    let direct = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    assert!(direct.contains("https://responses.example.test/v1"));
    assert!(!direct.contains("127.0.0.1:57321"));

    profile.strip_image_generation_tool = true;
    apply_relay_profile_to_home_with_switch_rules_and_proxy_port(temp.path(), &profile, "", 57321)
        .unwrap();
    let proxied = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    assert!(proxied.contains("127.0.0.1:57321"), "{proxied}");
}

/// issue #2021：`[memories]` 是用户在 Codex 里配置的本机设置，切换供应商时要从 live 补回。
#[test]
fn switching_relay_profile_preserves_live_memories_table() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("config.toml"),
        r#"model = "gpt-5.4"

[memories]
extract_model = "gpt-5.4-mini"
consolidation_model = "gpt-5.4"
"#,
    )
    .unwrap();

    apply_relay_profile_to_home_with_switch_rules(temp.path(), &responses_profile_with_model("glm-5.2"), "")
        .unwrap();

    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    let doc = config.parse::<toml_edit::DocumentMut>().unwrap();
    assert_eq!(doc["memories"]["extract_model"].as_str(), Some("gpt-5.4-mini"));
    assert_eq!(doc["memories"]["consolidation_model"].as_str(), Some("gpt-5.4"));
    assert_eq!(doc["model"].as_str(), Some("glm-5.2"));
}

/// issue #3539：聚合配置记忆成员时写入托管 `[memories]`，清空或切走时只清托管项并保留用户自有键。
#[test]
fn aggregate_memory_member_syncs_and_cleans_managed_memories_without_touching_user_keys() {
    let _state = crate::common::IsolatedTestState::new();
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("codex-home");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(
        home.join("config.toml"),
        "model = \"gpt-5.4\"\n\n[memories]\nuse_memories = true\nextract_model = \"gpt-5.4-mini\"\n",
    )
    .unwrap();

    let member = RelayProfile {
        id: "mem-member".to_string(),
        name: "MemMember".to_string(),
        model: "deepseek-chat".to_string(),
        base_url: "https://api.example.com/v1".to_string(),
        api_key: "sk-mem".to_string(),
        relay_mode: RelayMode::PureApi,
        ..RelayProfile::default()
    };
    let aggregate_profile = RelayProfile {
        id: "agg-mem".to_string(),
        name: "AggMem".to_string(),
        model: "gpt-5.4".to_string(),
        relay_mode: RelayMode::Aggregate,
        ..RelayProfile::default()
    };
    let settings = codex_plus_core::settings::BackendSettings {
        relay_profiles_enabled: true,
        active_relay_id: aggregate_profile.id.clone(),
        active_aggregate_relay_id: aggregate_profile.id.clone(),
        relay_profiles: vec![member.clone(), aggregate_profile.clone()],
        aggregate_relay_profiles: vec![codex_plus_core::settings::AggregateRelayProfile {
            id: aggregate_profile.id.clone(),
            name: aggregate_profile.name.clone(),
            model_aggregation_enabled: false,
            members: vec![codex_plus_core::settings::AggregateRelayMember {
                relay_id: member.id.clone(),
                weight: 1,
            }],
            memory_relay_id: member.id.clone(),
            memory_extract_model: "deepseek-chat".to_string(),
            memory_consolidation_model: "deepseek-reasoner".to_string(),
            title_relay_id: String::new(),
            title_model: String::new(),
            ..Default::default()
        }],
        ..Default::default()
    };
    let store = codex_plus_core::settings::SettingsStore::default();
    store.save(&settings).unwrap();

    apply_relay_profile_to_home_with_switch_rules(&home, &aggregate_profile, "").unwrap();
    let doc = std::fs::read_to_string(home.join("config.toml"))
        .unwrap()
        .parse::<toml_edit::DocumentMut>()
        .unwrap();
    assert_eq!(
        doc["memories"]["extract_model"].as_str(),
        Some(codex_plus_core::aggregate_catalog::CODEX_MEMORY_EXTRACT_MODEL)
    );
    assert_eq!(
        doc["memories"]["consolidation_model"].as_str(),
        Some(codex_plus_core::aggregate_catalog::CODEX_MEMORY_CONSOLIDATION_MODEL)
    );
    assert_eq!(doc["memories"]["use_memories"].as_bool(), Some(true));

    // 清空记忆成员并重新应用：托管键被清理，用户自有键 `use_memories` 保留。
    let mut settings = store.load().unwrap();
    settings.aggregate_relay_profiles[0].memory_relay_id.clear();
    store.save(&settings).unwrap();
    apply_relay_profile_to_home_with_switch_rules(&home, &aggregate_profile, "").unwrap();
    let doc = std::fs::read_to_string(home.join("config.toml"))
        .unwrap()
        .parse::<toml_edit::DocumentMut>()
        .unwrap();
    assert!(doc["memories"].get("extract_model").is_none());
    assert!(doc["memories"].get("consolidation_model").is_none());
    assert_eq!(doc["memories"]["use_memories"].as_bool(), Some(true));

    // 再次开启记忆成员后切回直连供应商：托管键同样被清理，不污染直连配置。
    let mut settings = store.load().unwrap();
    settings.aggregate_relay_profiles[0].memory_relay_id = member.id.clone();
    store.save(&settings).unwrap();
    apply_relay_profile_to_home_with_switch_rules(&home, &aggregate_profile, "").unwrap();
    apply_relay_profile_to_home_with_switch_rules(&home, &member, "").unwrap();
    let doc = std::fs::read_to_string(home.join("config.toml"))
        .unwrap()
        .parse::<toml_edit::DocumentMut>()
        .unwrap();
    assert!(doc["memories"].get("extract_model").is_none());
    assert!(doc["memories"].get("consolidation_model").is_none());
    assert_eq!(doc["memories"]["use_memories"].as_bool(), Some(true));
}

#[test]
fn provider_test_uses_the_profile_default_model() {
    // 旧配置里残留的测试模型不再生效：测的就是供应商实际使用的默认模型。
    let profile = RelayProfile {
        model: "deepseek-v4-pro".into(),
        test_model: "legacy-test-model".into(),
        model_list: "glm-5.3[200K]".into(),
        ..RelayProfile::default()
    };
    assert_eq!(relay_profile_test_model(&profile), "deepseek-v4-pro");

    // 没配默认模型时取模型列表第一项（去掉窗口后缀）。
    let profile = RelayProfile {
        model_list: "\nglm-5.3[200K]\nkimi-k3".into(),
        ..RelayProfile::default()
    };
    assert_eq!(relay_profile_test_model(&profile), "glm-5.3");

    // 都没有时才用内置兜底。
    assert_eq!(
        relay_profile_test_model(&RelayProfile::default()),
        codex_plus_core::settings::default_relay_test_model()
    );
}

// ---- #2583：Codex 托管的 MCP 条目与 notify 以 live 为准 ----

/// 首次导入「系统默认」时存下的快照：node_repl / cua_repl / notify 指向 Codex 旧版本目录，
/// 另带一条用户自己加的 MCP 条目。
const ISSUE_2583_SNAPSHOT: &str = r#"model_provider = "custom"
model = "gpt-5"
notify = ['C:\Users\u\AppData\Local\OpenAI\Codex\runtimes\cua_node\78fb63cda1a9e2b2\bin\codex-computer-use.exe', 'turn-ended']

[model_providers.custom]
name = "custom"
wire_api = "responses"
base_url = "https://relay.example.com/v1"

[mcp_servers.node_repl]
command = 'C:\Users\u\AppData\Local\OpenAI\Codex\runtimes\cua_node\78fb63cda1a9e2b2\bin\node_repl.exe'
args = []

[mcp_servers.node_repl.env]
NODE_REPL_NODE_PATH = 'C:\Users\u\AppData\Local\OpenAI\Codex\runtimes\cua_node\78fb63cda1a9e2b2\bin\node.exe'
CODEX_CLI_PATH = 'C:\Users\u\AppData\Local\OpenAI\Codex\bin\896a0166b774037a\codex.exe'

[mcp_servers.cua_repl]
command = 'C:\Program Files\WindowsApps\OpenAI.Codex_26.1007.2314.0_x64__2p2nqsd0c76g0\app\ChatGPT.exe'

[mcp_servers.my_tool]
command = "snapshot-tool"
args = ["--from-snapshot"]
"#;

/// Codex 自动更新后 live config.toml：托管条目已换到新目录，用户条目被改成了别的值。
const ISSUE_2583_LIVE: &str = r#"model_provider = "custom"
model = "gpt-5"
notify = ['C:\Users\u\AppData\Local\OpenAI\Codex\runtimes\cua_node\1fb7137c46617d50\bin\codex-computer-use.exe', 'turn-ended']

[model_providers.custom]
name = "custom"
wire_api = "responses"
base_url = "https://relay.example.com/v1"

[mcp_servers.node_repl]
command = 'C:\Users\u\AppData\Local\OpenAI\Codex\runtimes\cua_node\1fb7137c46617d50\bin\node_repl.exe'
args = []
startup_timeout_sec = 120

[mcp_servers.node_repl.env]
NODE_REPL_NODE_PATH = 'C:\Users\u\AppData\Local\OpenAI\Codex\runtimes\cua_node\1fb7137c46617d50\bin\node.exe'
CODEX_CLI_PATH = 'C:\Users\u\AppData\Local\OpenAI\Codex\bin\2993767bd1dfb009\codex.exe'

[mcp_servers.cua_repl]
command = 'C:\Program Files\WindowsApps\OpenAI.Codex_26.1013.3656.0_x64__2p2nqsd0c76g0\app\ChatGPT.exe'

[mcp_servers.my_tool]
command = "live-tool"
"#;

/// 把夹具里的 `C:\` 换成临时目录下的真实根，让路径在各平台上都是宿主绝对路径。
///
/// 写盘时会去掉 command 已不存在的 node_repl / cua_repl（#2583 后续），夹具路径必须
/// 能按需真实存在；在 Unix 上 `\` 只是文件名字符，整段落在根目录下的单个文件名里。
fn issue_2583_paths(home: &std::path::Path, text: &str) -> String {
    let root = home.join("fs");
    text.replace(r"C:\", &format!("{}\\", root.display()))
}

/// 按宿主语义创建一个文件（Windows 上 `\` 是分隔符，Unix 上是文件名的一部分）。
fn issue_2583_touch(path: &str) {
    let path = std::path::Path::new(path);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, b"").unwrap();
}

fn issue_2583_seed_home(live: &str) -> tempfile::TempDir {
    let temp = tempfile::tempdir().unwrap();
    let live = issue_2583_paths(temp.path(), live);
    // live 里的托管条目是 Codex 当前安装写入的，程序真实存在。
    let live_value: toml::Value = live.parse().unwrap();
    if let Some(servers) = live_value.get("mcp_servers").and_then(toml::Value::as_table) {
        for id in ["node_repl", "cua_repl"] {
            if let Some(command) = servers
                .get(id)
                .and_then(|entry| entry.get("command"))
                .and_then(toml::Value::as_str)
            {
                if std::path::Path::new(command).is_absolute() {
                    issue_2583_touch(command);
                }
            }
        }
    }
    std::fs::write(temp.path().join("config.toml"), live).unwrap();
    std::fs::write(
        temp.path().join("auth.json"),
        r#"{"OPENAI_API_KEY":"sk-test"}"#,
    )
    .unwrap();
    temp
}

fn issue_2583_profile(mode: RelayMode, snapshot: &str) -> RelayProfile {
    RelayProfile {
        id: "relay-2583".to_string(),
        name: "系统默认".to_string(),
        relay_mode: mode,
        use_common_config: false,
        base_url: "https://relay.example.com/v1".to_string(),
        api_key: "sk-test".to_string(),
        config_contents: snapshot.to_string(),
        auth_contents: r#"{"OPENAI_API_KEY":"sk-test"}"#.to_string(),
        ..RelayProfile::default()
    }
}

fn issue_2583_assert_live_paths_win(
    home: &std::path::Path,
    config: &str,
    live_mcp_entry_wins: bool,
) {
    let p = |text: &str| issue_2583_paths(home, text);
    let value: toml::Value = config.parse().unwrap();
    let servers = &value["mcp_servers"];
    let node_repl = &servers["node_repl"];
    assert_eq!(
        node_repl["command"].as_str(),
        Some(p(r"C:\Users\u\AppData\Local\OpenAI\Codex\runtimes\cua_node\1fb7137c46617d50\bin\node_repl.exe").as_str()),
        "node_repl 应取 live 的新路径：\n{config}"
    );
    assert_eq!(
        node_repl["env"]["NODE_REPL_NODE_PATH"].as_str(),
        Some(p(r"C:\Users\u\AppData\Local\OpenAI\Codex\runtimes\cua_node\1fb7137c46617d50\bin\node.exe").as_str())
    );
    assert_eq!(
        node_repl["env"]["CODEX_CLI_PATH"].as_str(),
        Some(p(r"C:\Users\u\AppData\Local\OpenAI\Codex\bin\2993767bd1dfb009\codex.exe").as_str())
    );
    assert_eq!(node_repl["startup_timeout_sec"].as_integer(), Some(120));
    assert_eq!(
        servers["cua_repl"]["command"].as_str(),
        Some(p(r"C:\Program Files\WindowsApps\OpenAI.Codex_26.1013.3656.0_x64__2p2nqsd0c76g0\app\ChatGPT.exe").as_str())
    );
    assert!(!config.contains("78fb63cda1a9e2b2"), "旧哈希目录不应写回：\n{config}");
    assert!(!config.contains("896a0166b774037a"), "旧 CLI 目录不应写回：\n{config}");
    assert!(!config.contains("26.1007.2314.0"), "旧版本目录不应写回：\n{config}");
    let notify: Vec<&str> = value["notify"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(toml::Value::as_str)
        .collect();
    let expected_notify =
        p(r"C:\Users\u\AppData\Local\OpenAI\Codex\runtimes\cua_node\1fb7137c46617d50\bin\codex-computer-use.exe");
    assert_eq!(notify, vec![expected_notify.as_str(), "turn-ended"]);
    // 用户自己的 MCP 条目：默认仍以快照为准，live 只补缺；
    // 打开「切换时保留」后（#3016）以 live 为准。
    if live_mcp_entry_wins {
        assert_eq!(servers["my_tool"]["command"].as_str(), Some("live-tool"));
        assert!(servers["my_tool"].get("args").is_none());
    } else {
        assert_eq!(servers["my_tool"]["command"].as_str(), Some("snapshot-tool"));
        assert_eq!(
            servers["my_tool"]["args"].as_array().unwrap()[0].as_str(),
            Some("--from-snapshot")
        );
    }
}

#[test]
fn apply_pure_api_profile_keeps_live_codex_managed_mcp_paths() {
    let temp = issue_2583_seed_home(ISSUE_2583_LIVE);
    let profile = issue_2583_profile(
        RelayMode::PureApi,
        &issue_2583_paths(temp.path(), ISSUE_2583_SNAPSHOT),
    );

    apply_relay_profile_to_home_with_switch_rules(temp.path(), &profile, "").unwrap();

    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    issue_2583_assert_live_paths_win(temp.path(), &config, false);
}

#[test]
fn apply_official_profile_keeps_live_codex_managed_mcp_paths() {
    let temp = issue_2583_seed_home(ISSUE_2583_LIVE);
    let mut profile = issue_2583_profile(
        RelayMode::Official,
        &issue_2583_paths(temp.path(), ISSUE_2583_SNAPSHOT),
    );
    profile.api_key.clear();
    profile.base_url.clear();

    apply_relay_profile_to_home_with_switch_rules(temp.path(), &profile, "").unwrap();

    let p = |text: &str| issue_2583_paths(temp.path(), text);
    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    let value: toml::Value = config.parse().unwrap();
    let servers = &value["mcp_servers"];
    assert_eq!(
        servers["node_repl"]["command"].as_str(),
        Some(p(r"C:\Users\u\AppData\Local\OpenAI\Codex\runtimes\cua_node\1fb7137c46617d50\bin\node_repl.exe").as_str()),
        "官方模式快照同样不能把旧路径写回：\n{config}"
    );
    assert_eq!(
        servers["cua_repl"]["command"].as_str(),
        Some(p(r"C:\Program Files\WindowsApps\OpenAI.Codex_26.1013.3656.0_x64__2p2nqsd0c76g0\app\ChatGPT.exe").as_str())
    );
    assert!(!config.contains("78fb63cda1a9e2b2"), "{config}");
    assert_eq!(servers["my_tool"]["command"].as_str(), Some("snapshot-tool"));
}

#[test]
fn launcher_preservation_path_keeps_live_codex_managed_mcp_paths() {
    // 启动器走 apply_relay_profile_with_preservation（保留非供应商设置打开时先补缺 notify）。
    let temp = issue_2583_seed_home(ISSUE_2583_LIVE);
    let profile = issue_2583_profile(
        RelayMode::PureApi,
        &issue_2583_paths(temp.path(), ISSUE_2583_SNAPSHOT),
    );

    codex_plus_core::relay_config::apply_relay_profile_with_preservation(
        temp.path(),
        &profile,
        "",
        codex_plus_core::protocol_proxy::protocol_proxy_port(),
        true,
    )
    .unwrap();

    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    issue_2583_assert_live_paths_win(temp.path(), &config, true);
}

#[test]
fn managed_mcp_from_common_config_also_yields_to_live() {
    // 通用配置里存着旧的 node_repl 副本时，同样以 live 为准。
    let temp = issue_2583_seed_home(ISSUE_2583_LIVE);
    let mut profile = issue_2583_profile(
        RelayMode::PureApi,
        "model_provider = \"custom\"\nmodel = \"gpt-5\"\n\n[model_providers.custom]\nname = \"custom\"\nwire_api = \"responses\"\nbase_url = \"https://relay.example.com/v1\"\n",
    );
    profile.use_common_config = true;
    let common = issue_2583_paths(
        temp.path(),
        r#"[mcp_servers.node_repl]
command = 'C:\Users\u\AppData\Local\OpenAI\Codex\runtimes\cua_node\78fb63cda1a9e2b2\bin\node_repl.exe'
args = []
"#,
    );

    apply_relay_profile_to_home_with_switch_rules(temp.path(), &profile, &common).unwrap();

    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    let value: toml::Value = config.parse().unwrap();
    assert_eq!(
        value["mcp_servers"]["node_repl"]["command"].as_str(),
        Some(
            issue_2583_paths(
                temp.path(),
                r"C:\Users\u\AppData\Local\OpenAI\Codex\runtimes\cua_node\1fb7137c46617d50\bin\node_repl.exe"
            )
            .as_str()
        ),
        "{config}"
    );
    assert!(!config.contains("78fb63cda1a9e2b2"), "{config}");
}

#[test]
fn user_notify_outside_codex_install_keeps_snapshot_priority() {
    // notify 不指向 Codex 安装目录时是用户自己的设置，维持「快照优先」的原有行为。
    let temp = issue_2583_seed_home(
        "model_provider = \"custom\"\nnotify = [\"live-notify\"]\n\n[model_providers.custom]\nname = \"custom\"\nwire_api = \"responses\"\nbase_url = \"https://relay.example.com/v1\"\n",
    );
    let profile = issue_2583_profile(
        RelayMode::PureApi,
        "model_provider = \"custom\"\nmodel = \"gpt-5\"\nnotify = [\"snapshot-notify\"]\n\n[model_providers.custom]\nname = \"custom\"\nwire_api = \"responses\"\nbase_url = \"https://relay.example.com/v1\"\n",
    );

    apply_relay_profile_to_home_with_switch_rules(temp.path(), &profile, "").unwrap();

    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    let value: toml::Value = config.parse().unwrap();
    assert_eq!(
        value["notify"].as_array().unwrap()[0].as_str(),
        Some("snapshot-notify"),
        "{config}"
    );
}

// ---- #2583 后续：指向已删除程序的 node_repl / cua_repl 写盘时去掉，让插件定义生效 ----

/// 在临时目录里模拟 Codex 运行时 / 插件缓存目录，返回宿主绝对路径。
fn stale_mcp_runtime_path(home: &std::path::Path, hash: &str, file: &str) -> std::path::PathBuf {
    home.join("fs")
        .join("OpenAI")
        .join("Codex")
        .join("runtimes")
        .join("cua_node")
        .join(hash)
        .join("bin")
        .join(file)
}

fn stale_mcp_touch(path: &std::path::Path) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, b"").unwrap();
}

const STALE_MCP_PROVIDER: &str = "model_provider = \"custom\"\nmodel = \"gpt-5\"\n\n[model_providers.custom]\nname = \"custom\"\nwire_api = \"responses\"\nbase_url = \"https://relay.example.com/v1\"\n";

#[test]
fn stale_codex_managed_mcp_with_missing_command_is_removed_with_env_subtable() {
    let temp = tempfile::tempdir().unwrap();
    let old_node = stale_mcp_runtime_path(temp.path(), "78fb63cda1a9e2b2", "node");
    let codex_notify = stale_mcp_runtime_path(temp.path(), "1fb7137c46617d50", "codex-computer-use");
    let user_missing = temp.path().join("fs").join("tools").join("missing-tool");
    let live = format!(
        r#"notify = [{notify}, "turn-ended"]
{STALE_MCP_PROVIDER}
[mcp_servers.cua_repl]
command = {old_node}
args = []

[mcp_servers.cua_repl.env]
CODEX_HOME = "stale-home"

[mcp_servers.my_tool]
command = {user_missing}
"#,
        notify = toml_path_literal(&codex_notify),
        old_node = toml_path_literal(&old_node),
        user_missing = toml_path_literal(&user_missing),
    );
    std::fs::write(temp.path().join("config.toml"), &live).unwrap();
    std::fs::write(temp.path().join("auth.json"), r#"{"OPENAI_API_KEY":"sk-test"}"#).unwrap();
    let profile = issue_2583_profile(RelayMode::PureApi, STALE_MCP_PROVIDER);

    apply_relay_profile_to_home_with_switch_rules(temp.path(), &profile, "").unwrap();

    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    assert!(!config.contains("cua_repl"), "指向已删除程序的 cua_repl 应整条移除：\n{config}");
    assert!(!config.contains("stale-home"), "env 子表应一并移除：\n{config}");
    assert!(!config.contains("78fb63cda1a9e2b2"), "{config}");
    // 用户自己的条目即便指向不存在的程序也不动。
    assert!(config.contains("[mcp_servers.my_tool]"), "{config}");
    assert!(config.contains("missing-tool"), "{config}");
    // notify 仍按原有规则跟随 live。
    let value: toml::Value = config.parse().unwrap();
    assert_eq!(
        value["notify"].as_array().unwrap()[0].as_str(),
        Some(codex_notify.display().to_string().as_str()),
        "{config}"
    );
}

#[test]
fn codex_managed_mcp_with_existing_command_is_kept() {
    let temp = tempfile::tempdir().unwrap();
    let node = stale_mcp_runtime_path(temp.path(), "5c41f77a7900391c", "node");
    let cua_repl_js = stale_mcp_runtime_path(temp.path(), "5c41f77a7900391c", "cua-repl.mjs");
    stale_mcp_touch(&node);
    stale_mcp_touch(&cua_repl_js);
    let live = format!(
        r#"{STALE_MCP_PROVIDER}
[mcp_servers.cua_repl]
command = {node}
args = [{js}]

[mcp_servers.cua_repl.env]
CODEX_HOME = "live-home"
"#,
        node = toml_path_literal(&node),
        js = toml_path_literal(&cua_repl_js),
    );
    std::fs::write(temp.path().join("config.toml"), &live).unwrap();
    std::fs::write(temp.path().join("auth.json"), r#"{"OPENAI_API_KEY":"sk-test"}"#).unwrap();
    let profile = issue_2583_profile(RelayMode::PureApi, STALE_MCP_PROVIDER);

    apply_relay_profile_to_home_with_switch_rules(temp.path(), &profile, "").unwrap();

    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    assert!(config.contains("[mcp_servers.cua_repl]"), "{config}");
    assert!(config.contains("live-home"), "{config}");
}

#[test]
fn codex_managed_mcp_with_missing_runtime_arg_is_removed() {
    // command 还在，但 args 里运行时目录下的脚本已随旧版本删除。
    let temp = tempfile::tempdir().unwrap();
    let node = stale_mcp_runtime_path(temp.path(), "5c41f77a7900391c", "node");
    stale_mcp_touch(&node);
    let old_js = stale_mcp_runtime_path(temp.path(), "78fb63cda1a9e2b2", "cua-repl.mjs");
    let live = format!(
        r#"{STALE_MCP_PROVIDER}
[mcp_servers.cua_repl]
command = {node}
args = ["--import", {js}]
"#,
        node = toml_path_literal(&node),
        js = toml_path_literal(&old_js),
    );
    std::fs::write(temp.path().join("config.toml"), &live).unwrap();
    std::fs::write(temp.path().join("auth.json"), r#"{"OPENAI_API_KEY":"sk-test"}"#).unwrap();
    let profile = issue_2583_profile(RelayMode::PureApi, STALE_MCP_PROVIDER);

    apply_relay_profile_to_home_with_switch_rules(temp.path(), &profile, "").unwrap();

    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    assert!(!config.contains("cua_repl"), "{config}");
}

#[test]
fn codex_managed_mcp_with_non_absolute_command_is_kept() {
    let temp = tempfile::tempdir().unwrap();
    let live = format!(
        "{STALE_MCP_PROVIDER}\n[mcp_servers.node_repl]\ncommand = \"npx\"\nargs = [\"-y\", \"node-repl\"]\n\n[mcp_servers.cua_repl]\ncommand = \"node\"\n"
    );
    std::fs::write(temp.path().join("config.toml"), &live).unwrap();
    std::fs::write(temp.path().join("auth.json"), r#"{"OPENAI_API_KEY":"sk-test"}"#).unwrap();
    let profile = issue_2583_profile(RelayMode::PureApi, STALE_MCP_PROVIDER);

    apply_relay_profile_to_home_with_switch_rules(temp.path(), &profile, "").unwrap();

    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    let value: toml::Value = config.parse().unwrap();
    assert_eq!(value["mcp_servers"]["node_repl"]["command"].as_str(), Some("npx"), "{config}");
    assert_eq!(value["mcp_servers"]["cua_repl"]["command"].as_str(), Some("node"), "{config}");
}

#[test]
fn stale_codex_managed_mcp_in_snapshot_is_not_written_back() {
    // 用户按临时办法手动删掉了 live 里的 cua_repl；快照里还留着旧条目，也不能再写回。
    let temp = tempfile::tempdir().unwrap();
    let old_node = stale_mcp_runtime_path(temp.path(), "78fb63cda1a9e2b2", "node");
    std::fs::write(temp.path().join("config.toml"), STALE_MCP_PROVIDER).unwrap();
    std::fs::write(temp.path().join("auth.json"), r#"{"OPENAI_API_KEY":"sk-test"}"#).unwrap();
    let snapshot = format!(
        "{STALE_MCP_PROVIDER}\n[mcp_servers.cua_repl]\ncommand = {old_node}\n\n[mcp_servers.cua_repl.env]\nCODEX_HOME = \"stale-home\"\n\n[mcp_servers.my_tool]\ncommand = \"snapshot-tool\"\n",
        old_node = toml_path_literal(&old_node),
    );
    let profile = issue_2583_profile(RelayMode::PureApi, &snapshot);

    apply_relay_profile_to_home_with_switch_rules(temp.path(), &profile, "").unwrap();

    let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    assert!(!config.contains("cua_repl"), "快照里的旧条目不应写回：\n{config}");
    assert!(!config.contains("stale-home"), "{config}");
    assert!(config.contains("snapshot-tool"), "{config}");
}

#[test]
fn stale_codex_managed_mcp_in_snapshot_is_dropped_when_live_is_empty() {
    // live config.toml 为空（首次写入）时同样不能把快照里的旧条目写出去。
    let temp = tempfile::tempdir().unwrap();
    let old_node = stale_mcp_runtime_path(temp.path(), "78fb63cda1a9e2b2", "node_repl");
    let snapshot = format!(
        "{STALE_MCP_PROVIDER}\n[mcp_servers.node_repl]\ncommand = {old_node}\nargs = []\n",
        old_node = toml_path_literal(&old_node),
    );
    let out = codex_plus_core::relay_config::preserve_live_app_settings_for_test(
        temp.path(),
        &snapshot,
    )
    .unwrap();
    assert!(!out.contains("node_repl"), "{out}");
}

/// 回归（#3016）：`[permissions.<名字>]` 权限档是用户自己维护的。切入的供应商模板里没有它、
/// 或只有一份旧副本时，档不能整条消失或丢键，否则根上的 `default_permissions` 指向不存在的档。
#[test]
fn live_permission_profiles_survive_a_template_without_them() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("config.toml"),
        r#"default_permissions = "work"

[permissions.work]
approval_policy = "on-request"
network_access = true

[permissions.work.filesystem]
writable_roots = ["/srv/work"]

[permissions.readonly]
approval_policy = "never"
"#,
    )
    .unwrap();
    // 模板（通用配置里的旧副本）只有 work 档的一个键，值和 live 不同；没有 readonly 档。
    let template = r#"model = "gpt-5"
default_permissions = "work"

[permissions.work]
network_access = false
"#;

    let out = codex_plus_core::relay_config::preserve_live_app_settings_for_test(temp.path(), template)
        .unwrap();
    let doc = out.parse::<toml_edit::DocumentMut>().unwrap();
    let work = &doc["permissions"]["work"];
    assert_eq!(
        work["network_access"].as_bool(),
        Some(true),
        "同名权限档里用户在 live 修改过的键应优先于模板旧副本：\n{out}"
    );
    assert_eq!(work["approval_policy"].as_str(), Some("on-request"), "缺的键从 live 补回：\n{out}");
    assert_eq!(
        work["filesystem"]["writable_roots"][0].as_str(),
        Some("/srv/work"),
        "缺的子表从 live 补回：\n{out}"
    );
    assert_eq!(
        doc["permissions"]["readonly"]["approval_policy"].as_str(),
        Some("never"),
        "模板里没有的档整条补回：\n{out}"
    );

    // 模板完全没有 permissions 时同样补回，且不多出一行空的 `[permissions]`。
    let out = codex_plus_core::relay_config::preserve_live_app_settings_for_test(
        temp.path(),
        "model = \"gpt-5\"\ndefault_permissions = \"work\"\n",
    )
    .unwrap();
    assert!(out.contains("[permissions.work]"), "{out}");
    assert!(out.contains("[permissions.readonly]"), "{out}");
    assert!(!out.lines().any(|line| line.trim() == "[permissions]"), "{out}");

    // live 没有权限档时不凭空加表。
    let empty = tempfile::tempdir().unwrap();
    std::fs::write(empty.path().join("config.toml"), "model = \"gpt-5\"\n").unwrap();
    let out = codex_plus_core::relay_config::preserve_live_app_settings_for_test(
        empty.path(),
        "model = \"gpt-5\"\n",
    )
    .unwrap();
    assert!(!out.contains("permissions"), "{out}");
}

#[test]
fn inline_skill_rules_survive_live_sync_profile_merge_and_backfill() {
    let tables = "[[skills.config]]\nname = 'manual'\nenabled = false\n";
    let manual = "[skills]\nconfig = [{ name = 'manual', enabled = false }]\n";
    let inline = "[skills]\nconfig = [{ name = 'managed', enabled = false }]\n";
    let nested = "skills = { config = [{ name = 'managed', enabled = false }] }\n";
    for (live, managed) in [(tables, inline), (inline, tables), (tables, nested), (nested, tables), (manual, inline), (nested, manual)] {
        let synced = sync_live_config_context_entries(live, managed).unwrap();
        let repeated = sync_live_config_context_entries(&synced, managed).unwrap();
        let merged = merge_common_config_into_config(live, managed).unwrap();
        for text in [&synced, &repeated, &merged] {
            let doc: toml::Value = text.parse().unwrap();
            let rules = doc["skills"]["config"].as_array().unwrap();
            assert_eq!(rules.len(), 2, "{text}");
            for name in ["manual", "managed"] {
                assert!(rules.iter().any(|rule| rule["name"].as_str() == Some(name)
                    && rule["enabled"].as_bool() == Some(false)), "{text}");
            }
        }
        let stripped = strip_common_config_from_config(&merged, managed).unwrap();
        let doc: toml::Value = stripped.parse().unwrap();
        let original: toml::Value = live.parse().unwrap();
        assert_eq!(doc["skills"]["config"], original["skills"]["config"]);
    }
}

#[test]
fn inline_skill_rules_keep_distinct_path_and_name_keys_and_unrecognized_entries() {
    let live = r#"[skills]
config = [
    { name = 'manual', enabled = false, extra = 'keep' },
    { path = 'manual', enabled = true },
    { path = 'manual', name = 'other', enabled = true },
    { other = 'keep' },
]
"#;
    let managed = "[[skills.config]]\npath = 'manual'\nenabled = false\n";
    let synced = sync_live_config_context_entries(live, managed).unwrap();
    let repeated = sync_live_config_context_entries(&synced, managed).unwrap();
    let doc: toml::Value = repeated.parse().unwrap();
    let rules = doc["skills"]["config"].as_array().unwrap();
    assert_eq!(rules.len(), 4, "{repeated}");
    assert!(rules.iter().any(|rule| rule.get("name").and_then(toml::Value::as_str) == Some("manual")
        && rule["enabled"].as_bool() == Some(false) && rule["extra"].as_str() == Some("keep")));
    assert!(rules.iter().any(|rule| rule.get("path").and_then(toml::Value::as_str) == Some("manual")
        && rule["enabled"].as_bool() == Some(false)));
    assert!(rules.iter().any(|rule| rule.get("name").and_then(toml::Value::as_str) == Some("other")
        && rule["path"].as_str() == Some("manual") && rule["enabled"].as_bool() == Some(true)));
    assert!(rules.iter().any(|rule| rule.get("other").and_then(toml::Value::as_str) == Some("keep")));
}

/// 回归（#3115）：`[[skills.config]]` 是按 path / name 列条的数组，切换渠道时
/// 不能把整段换成模板里的那几条。模板同 path 的条目覆盖，其余 live 条目保留。
#[test]
fn apply_relay_config_preserves_live_skills_config_entries() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("config.toml"),
        r#"[[skills.config]]
path = "/home/u/.codex/skills/alpha/SKILL.md"
enabled = false

[[skills.config]]
path = "/home/u/.codex/skills/beta/SKILL.md"
enabled = false

[[skills.config]]
path = "/home/u/.codex/skills/gamma/SKILL.md"
enabled = false
"#,
    )
    .unwrap();
    let common = r#"[[skills.config]]
path = "/home/u/.codex/skills/beta/SKILL.md"
enabled = true
"#;
    let profile = RelayProfile {
        id: "relay-a".to_string(),
        name: "Relay A".to_string(),
        model: "gpt-5".to_string(),
        relay_mode: RelayMode::PureApi,
        config_contents: r#"model = "gpt-5"
model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
base_url = "https://relay.example.test/v1"
"#
        .to_string(),
        auth_contents: r#"{"OPENAI_API_KEY":"sk-test"}"#.to_string(),
        use_common_config: true,
        ..RelayProfile::default()
    };
    apply_relay_profile_files_to_home_with_context(temp.path(), &profile, common).unwrap();
    let updated = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    let doc = updated.parse::<toml_edit::DocumentMut>().unwrap();
    let entries: Vec<(String, bool)> = doc["skills"]["config"]
        .as_array_of_tables()
        .unwrap()
        .iter()
        .map(|entry| {
            (
                entry["path"].as_str().unwrap().to_string(),
                entry["enabled"].as_bool().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        entries,
        vec![
            ("/home/u/.codex/skills/alpha/SKILL.md".to_string(), false),
            ("/home/u/.codex/skills/beta/SKILL.md".to_string(), true),
            ("/home/u/.codex/skills/gamma/SKILL.md".to_string(), false),
        ],
        "live 的自定义条目要保留，模板同 path 的条目覆盖：{updated}"
    );
}

#[test]
fn normalize_config_text_keeps_every_repeated_array_of_tables_entry() {
    // issue #3115：`[[skills.config]]` 一个条目一个块，逐块合并阶段必须按条目
    // 追加，不能用「后出现的块整棵覆盖数组」——否则切换供应商后用户写在
    // config.toml / 通用配置里的 N 条技能启停规则会塌缩成最后一条。
    let mut text = String::from("model = \"gpt-x\"\n\n");
    for index in 0..5 {
        text.push_str(&format!(
            "[[skills.config]]\npath = \"C:\\\\Users\\\\u\\\\.codex\\\\skills\\\\skill{index}\\\\SKILL.md\"\nenabled = false\n\n"
        ));
    }
    text.push_str("[[skills.config]]\npath = \"C:\\\\Users\\\\u\\\\.codex\\\\skills\\\\Chinesizing\\\\SKILL.md\"\nenabled = true\n");
    let normalized = codex_plus_core::relay_config::normalize_config_text(&text);
    assert_eq!(normalized.matches("[[skills.config]]").count(), 6);
    assert!(normalized.contains("Chinesizing"));
    assert!(normalized.contains("skill0"));
    assert!(normalized.contains("skill4"));
}

#[test]
fn normalize_config_text_still_merges_repeated_standard_tables_last_wins() {
    // 守住原有语义：标准表重复声明时仍按键合并、后值覆盖（与 merge_toml_item
    // 数组表追加分支互补，不改变标准表的既有行为）。
    let normalized = codex_plus_core::relay_config::normalize_config_text(
        "[mcp_servers.node_repl]\ncommand = \"old\"\n\n[mcp_servers.node_repl]\ncommand = \"new\"\nargs = [\"-y\"]\n",
    );
    let doc = normalized.parse::<toml_edit::DocumentMut>().unwrap();
    let server = &doc["mcp_servers"]["node_repl"];
    assert_eq!(
        server.get("command").and_then(|value| value.as_str()),
        Some("new")
    );
    assert_eq!(
        server
            .get("args")
            .and_then(|value| value.as_array())
            .map(|array| array.len()),
        Some(1)
    );
}

#[test]
fn strip_common_config_removes_its_array_of_tables_entries() {
    // 合并时 [[skills.config]] 按条目追加（#3125），剥离必须删掉同样的条目，
    // 供应商自己的条目留下。
    let common = "[[skills.config]]\npath = \"/skills/a/SKILL.md\"\nenabled = false\n";
    let profile = "model = \"gpt-x\"\n\n[[skills.config]]\npath = \"/skills/own/SKILL.md\"\nenabled = false\n";
    let merged = merge_common_config_into_config(profile, common).unwrap();
    assert_eq!(merged.matches("[[skills.config]]").count(), 2, "{merged}");

    // 之前切换累积下来的重复副本也一起清掉。
    let polluted = format!("{merged}\n{common}");
    for config in [merged.as_str(), polluted.as_str()] {
        let stripped = strip_common_config_from_config(config, common).unwrap();
        assert_eq!(
            stripped.matches("[[skills.config]]").count(),
            1,
            "{stripped}"
        );
        assert!(stripped.contains("/skills/own/SKILL.md"), "{stripped}");
        assert!(!stripped.contains("/skills/a/SKILL.md"), "{stripped}");
    }
}

#[test]
fn switching_providers_does_not_repeat_context_skill_config_entries() {
    // 切换供应商 = 回填上一个供应商（剥掉上下文配置）再重新应用。通用/上下文配置里的
    // [[skills.config]] 不能在快照里越积越多。
    let temp = tempfile::tempdir().unwrap();
    let mut profile = RelayProfile {
        id: "custom".to_string(),
        relay_mode: RelayMode::PureApi,
        protocol: RelayProtocol::Responses,
        use_common_config: true,
        config_contents: r#"model = "gpt-x"
model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://responses.example.test/v1"
"#
        .to_string(),
        auth_contents: r#"{"OPENAI_API_KEY":"sk-test-redacted"}"#.to_string(),
        ..RelayProfile::default()
    };
    let mut context =
        String::from("[[skills.config]]\npath = \"/skills/a/SKILL.md\"\nenabled = false\n");

    for _ in 0..3 {
        apply_relay_profile_to_home_with_switch_rules(temp.path(), &profile, &context).unwrap();
        let live = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
        assert_eq!(live.matches("[[skills.config]]").count(), 1, "{live}");
        backfill_relay_profile_from_home_with_common(temp.path(), &mut profile, &mut context)
            .unwrap();
        assert!(
            !profile.config_contents.contains("[[skills.config]]"),
            "{}",
            profile.config_contents
        );
    }
}

fn worktree_preference(repo: &str, preference: &str) -> String {
    format!(
        "[[desktop.worktree-repository-preferences]]\nhostId = \"local\"\ncommonDir = \"/tmp/{repo}/.git\"\nroot = \"/tmp/{repo}\"\npreference = \"{preference}\"\n\n"
    )
}

fn worktree_preferences(config: &str) -> Vec<(String, String)> {
    let doc = config.parse::<toml_edit::DocumentMut>().unwrap();
    doc["desktop"]["worktree-repository-preferences"]
        .as_array_of_tables()
        .unwrap()
        .iter()
        .map(|entry| {
            (
                entry["root"].as_str().unwrap().to_string(),
                entry["preference"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

/// 回归（#4028）：供应商快照与 live 里各有一份工作树偏好，每次应用都追加一遍，
/// 回填后再应用就翻倍，最终把 config.toml 撑到几 MB。
#[test]
fn repeated_apply_keeps_one_worktree_preference_per_repository() {
    let temp = tempfile::tempdir().unwrap();
    let live_path = temp.path().join("config.toml");
    let pair = |repo: &str, preference: &str| (format!("/tmp/{repo}"), preference.to_string());
    // live 已经被旧版本写重，且 a 仓库的选择比快照新；b 只在快照里有。
    std::fs::write(
        &live_path,
        format!("model = \"m\"\n\n{}", worktree_preference("a", "never").repeat(3)),
    )
    .unwrap();
    let mut template = format!(
        "model = \"m\"\n\n{}{}",
        worktree_preference("a", "always"),
        worktree_preference("b", "always")
    );
    for _ in 0..4 {
        let out = codex_plus_core::relay_config::preserve_live_app_settings_for_test(
            temp.path(),
            &template,
        )
        .unwrap();
        assert_eq!(worktree_preferences(&out), [pair("a", "never"), pair("b", "always")]);
        std::fs::write(&live_path, &out).unwrap();
        // 切换供应商时 live 会回填进快照。
        template = out;
    }
}

/// 旧版本已经写进供应商快照的重复条目，读取设置时收拢（#4028）。
#[test]
fn loading_settings_collapses_duplicated_worktree_preferences() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("settings.json");
    let config = format!(
        "model = \"m\"\n\n{}{}",
        worktree_preference("a", "always").repeat(5),
        worktree_preference("b", "always")
    );
    std::fs::write(
        &path,
        serde_json::json!({
            "activeRelayId": "one",
            "relayProfiles": [{ "id": "one", "name": "one", "configContents": config }]
        })
        .to_string(),
    )
    .unwrap();
    let settings = codex_plus_core::settings::SettingsStore::new(path).load().unwrap();
    assert_eq!(worktree_preferences(&settings.relay_profiles[0].config_contents).len(), 2);
}

#[test]
fn inline_table_merge_common_config_preserves_other_features_keys() {
    let profile = "features = { goals = false, shell_tool = true }\n";
    let common = "sandbox_mode = \"workspace-write\"\n";
    let merged = merge_common_config_into_config(profile, common).unwrap();
    let parsed: toml::Value = toml::from_str(&merged).unwrap();
    let features = parsed
        .get("features")
        .and_then(toml::Value::as_table)
        .expect("features table should exist");
    assert_eq!(
        features.get("goals").and_then(toml::Value::as_bool),
        Some(false)
    );
    assert_eq!(
        features.get("shell_tool").and_then(toml::Value::as_bool),
        Some(true),
        "merged config dropped sibling inline features key: {merged}"
    );
}

#[test]
fn inline_table_set_goals_preserves_siblings_and_clears_goals() {
    let temp = tempfile::tempdir().unwrap();
    let config_path = temp.path().join("config.toml");
    std::fs::write(&config_path, "features = { shell_tool = true }\n").unwrap();

    set_codex_goals_feature_in_home(temp.path(), true).unwrap();
    let enabled_text = std::fs::read_to_string(&config_path).unwrap();
    let enabled_doc: toml::Value = toml::from_str(&enabled_text).unwrap();
    let enabled_features = enabled_doc["features"].as_table().unwrap();
    assert_eq!(
        enabled_features.get("goals").and_then(toml::Value::as_bool),
        Some(true)
    );
    assert_eq!(
        enabled_features
            .get("shell_tool")
            .and_then(toml::Value::as_bool),
        Some(true),
        "enabling goals wiped inline sibling feature: {enabled_text}"
    );

    // 写回内联表后再关闭 goals，应移除 goals 并保留 shell_tool。
    std::fs::write(
        &config_path,
        "features = { goals = true, shell_tool = true }\n",
    )
    .unwrap();
    set_codex_goals_feature_in_home(temp.path(), false).unwrap();
    let disabled_text = std::fs::read_to_string(&config_path).unwrap();
    let disabled_doc: toml::Value = toml::from_str(&disabled_text).unwrap();
    let disabled_features = disabled_doc["features"].as_table().unwrap();
    assert!(
        disabled_features.get("goals").is_none(),
        "disabling goals left goals key in inline features: {disabled_text}"
    );
    assert_eq!(
        disabled_features
            .get("shell_tool")
            .and_then(toml::Value::as_bool),
        Some(true)
    );
}

#[test]
fn inline_table_clear_relay_config_removes_managed_provider_and_keeps_custom_one() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("config.toml"),
        r#"model = "gpt-5"
model_provider = "custom"
model_providers = { custom = { name = "custom", wire_api = "responses", base_url = "https://relay.example.test/v1", experimental_bearer_token = "sk-test-redacted" }, custom1 = { name = "custom1", wire_api = "responses", base_url = "https://keep.example.test/v1" } }
"#,
    )
    .unwrap();

    clear_relay_config_to_home(temp.path()).unwrap();
    let updated = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
    let parsed: toml::Value = toml::from_str(&updated).unwrap();
    let providers = parsed
        .get("model_providers")
        .and_then(toml::Value::as_table)
        .expect("custom1 provider should remain");
    assert!(
        providers.get("custom").is_none(),
        "managed inline provider was not removed: {updated}"
    );
    assert!(!updated.contains("https://relay.example.test/v1"));
    assert!(!updated.contains("sk-test-redacted"));
    assert_eq!(
        providers
            .get("custom1")
            .and_then(toml::Value::as_table)
            .and_then(|t| t.get("base_url"))
            .and_then(toml::Value::as_str),
        Some("https://keep.example.test/v1")
    );
}
