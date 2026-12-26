//! 「工作位置：WSL」配置同步（#3235）：路径换算、地址换算、config.toml 合并与文件同步。
//! 本机不是 Windows，探测 wsl.exe 的部分测不到；这里用两个临时目录分别当 Windows / WSL 两侧的 CODEX_HOME。

use std::path::{Path, PathBuf};

use codex_plus_core::settings::{BackendSettings, SettingsStore};
use codex_plus_core::wsl_sync::{
    WslCodexTarget, WslNetwork, map_hook_state_key, map_windows_path_to_wsl,
    merge_codex_config_for_wsl, parse_wsl_distro_list, parse_wsl_home_probe, replace_loopback_host,
    sync_codex_home_to_wsl, wsl_reachable_url, wsl_unc_path,
};
use serde_json::json;

const WIN_HOME: &str = r"C:\Users\me\.codex";
const LINUX_HOME: &str = "/home/me/.codex";

fn gateway_network() -> WslNetwork {
    WslNetwork {
        loopback_shared: false,
        gateway_host: Some("172.29.16.1".to_string()),
    }
}

#[test]
fn windows_paths_map_into_wsl() {
    // CODEX_HOME 内：换成 WSL home 下同一相对路径，并要求复制。
    assert_eq!(
        map_windows_path_to_wsl(r"C:\Users\me\.codex\model-catalogs\relay.json", WIN_HOME, LINUX_HOME),
        Some((
            "/home/me/.codex/model-catalogs/relay.json".to_string(),
            Some(PathBuf::from("model-catalogs").join("relay.json"))
        ))
    );
    // 大小写、斜杠方向和 \\?\ 前缀不影响识别。
    assert_eq!(
        map_windows_path_to_wsl(r"\\?\c:/users/ME/.codex/hooks.json", WIN_HOME, LINUX_HOME)
            .map(|(path, _)| path),
        Some("/home/me/.codex/hooks.json".to_string())
    );
    // 相对路径按 CODEX_HOME 相对。
    assert_eq!(
        map_windows_path_to_wsl("model-catalogs/a.json", WIN_HOME, LINUX_HOME),
        Some((
            "/home/me/.codex/model-catalogs/a.json".to_string(),
            Some(PathBuf::from("model-catalogs").join("a.json"))
        ))
    );
    // 其它盘符路径走 /mnt，不复制。
    assert_eq!(
        map_windows_path_to_wsl(r"D:\tools\catalog.json", WIN_HOME, LINUX_HOME),
        Some(("/mnt/d/tools/catalog.json".to_string(), None))
    );
    // 本来就在 WSL 里的 UNC 路径取发行版内路径。
    assert_eq!(
        map_windows_path_to_wsl(r"\\wsl.localhost\Ubuntu\opt\market", WIN_HOME, LINUX_HOME),
        Some(("/opt/market".to_string(), None))
    );
    assert_eq!(
        map_windows_path_to_wsl(r"\\wsl$\Ubuntu\opt\market", WIN_HOME, LINUX_HOME),
        Some(("/opt/market".to_string(), None))
    );
    // 别的主机的共享目录、路径穿越：换不了。
    assert_eq!(map_windows_path_to_wsl(r"\\nas\share\x.json", WIN_HOME, LINUX_HOME), None);
    assert_eq!(
        map_windows_path_to_wsl(r"C:\Users\me\.codex\..\secrets.json", WIN_HOME, LINUX_HOME),
        None
    );
    assert_eq!(map_windows_path_to_wsl("../outside.json", WIN_HOME, LINUX_HOME), None);
}

#[test]
fn unc_write_location_for_linux_path() {
    assert_eq!(
        wsl_unc_path("wsl.localhost", "Ubuntu-24.04", "/home/me/.codex"),
        r"\\wsl.localhost\Ubuntu-24.04\home\me\.codex"
    );
    assert_eq!(wsl_unc_path("wsl$", "Debian", "/root/.codex/"), r"\\wsl$\Debian\root\.codex");
}

#[test]
fn loopback_gateway_urls_switch_to_wsl_adapter() {
    assert_eq!(
        replace_loopback_host("http://127.0.0.1:57321/gw/codex/v1", "172.29.16.1").as_deref(),
        Some("http://172.29.16.1:57321/gw/codex/v1")
    );
    assert_eq!(
        replace_loopback_host("http://localhost/gw", "172.29.16.1").as_deref(),
        Some("http://172.29.16.1/gw")
    );
    assert_eq!(
        replace_loopback_host("http://[::1]:8080/gw/codex/v1", "172.29.16.1").as_deref(),
        Some("http://172.29.16.1:8080/gw/codex/v1")
    );
    assert_eq!(replace_loopback_host("https://api.example.com/v1", "172.29.16.1"), None);

    // 网关地址：有 WSL 监听就换。
    let (url, warning) = wsl_reachable_url("http://127.0.0.1:57321/gw/codex/v1", &gateway_network());
    assert_eq!(url, "http://172.29.16.1:57321/gw/codex/v1");
    assert!(warning.is_none());

    // mirrored 网络：两边共用回环，不换也不提示。
    let mirrored = WslNetwork { loopback_shared: true, gateway_host: None };
    let (url, warning) = wsl_reachable_url("http://127.0.0.1:57321/gw/codex/v1", &mirrored);
    assert_eq!(url, "http://127.0.0.1:57321/gw/codex/v1");
    assert!(warning.is_none());

    // WSL 监听还没就绪：保持原样并提示。
    let (url, warning) = wsl_reachable_url("http://127.0.0.1:57321/gw/codex/v1", &WslNetwork::default());
    assert_eq!(url, "http://127.0.0.1:57321/gw/codex/v1");
    assert!(warning.unwrap().contains("WSL 监听"));

    // 不是网关路径（WSL 监听不放行）：不换，提示改用 mirrored 或本地服务。
    let (url, warning) = wsl_reachable_url("http://127.0.0.1:18080/v1", &gateway_network());
    assert_eq!(url, "http://127.0.0.1:18080/v1");
    assert!(warning.unwrap().contains("mirrored"));

    // 远端地址不动。
    let (url, warning) = wsl_reachable_url("https://api.example.com/v1", &gateway_network());
    assert_eq!(url, "https://api.example.com/v1");
    assert!(warning.is_none());
}

#[test]
fn hook_state_keys_follow_the_hooks_file_into_wsl() {
    // 插件 hook 的 key 是相对写法，两边一样。
    let plugin = "plugin-a@personal:hooks/hooks.json:pre_tool_use:0:0";
    assert_eq!(map_hook_state_key(plugin, WIN_HOME, LINUX_HOME).as_deref(), Some(plugin));
    // 用户层 hooks.json 的绝对路径换成 WSL 里的。
    assert_eq!(
        map_hook_state_key(r"C:\Users\me\.codex\hooks.json:session_start:0:1", WIN_HOME, LINUX_HOME)
            .as_deref(),
        Some("/home/me/.codex/hooks.json:session_start:0:1")
    );
    // 项目层：Windows 盘符上的项目在 WSL 里是 /mnt/<盘符>。
    assert_eq!(
        map_hook_state_key(r"D:\work\app\.codex\hooks.json:stop:2:0", WIN_HOME, LINUX_HOME).as_deref(),
        Some("/mnt/d/work/app/.codex/hooks.json:stop:2:0")
    );
    // 换不了的路径不同步。
    assert_eq!(
        map_hook_state_key(r"\\nas\share\hooks.json:stop:0:0", WIN_HOME, LINUX_HOME),
        None
    );
}

#[test]
fn wsl_cli_output_parsing() {
    // wsl.exe -l -q 输出 UTF-16LE，带 BOM 与 CRLF。
    let text = "\u{feff}Ubuntu-24.04\r\ndocker-desktop\r\nDebian\r\n\r\n";
    let bytes: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
    assert_eq!(parse_wsl_distro_list(&bytes), vec!["Ubuntu-24.04", "Debian"]);
    // 新版设了 WSL_UTF8=1 时是 UTF-8。
    assert_eq!(parse_wsl_distro_list(b"Ubuntu\nUbuntu\n"), vec!["Ubuntu"]);
    assert!(parse_wsl_distro_list(b"").is_empty());

    assert_eq!(
        parse_wsl_home_probe("Ubuntu\n/home/me/.codex/\n"),
        Some(("Ubuntu".to_string(), "/home/me/.codex".to_string()))
    );
    assert_eq!(parse_wsl_home_probe("Ubuntu\n"), None);
    assert_eq!(parse_wsl_home_probe("Ubuntu\nrelative/path\n"), None);
}

const WINDOWS_CONFIG: &str = r#"model = "deepseek-v4-pro"
model_provider = "custom"
model_catalog_json = 'C:\Users\me\.codex\model-catalogs\relay.json'
model_context_window = 1000000

[desktop]
runCodexInWindowsSubsystemForLinux = true

[features]
codex_hooks = true

[model_providers.custom]
name = "Codex++ 本地服务"
base_url = "http://127.0.0.1:57321/gw/codex/v1"
wire_api = "responses"
experimental_bearer_token = "gw-token"

[mcp_servers.win_only]
command = 'C:\tools\server.exe'

[projects.'C:\work\app']
trust_level = "trusted"

[plugins."linear@codex-plus-plugin-market-034fff27c737"]
enabled = true

[plugins."notion@codex-plus-plugin-market-37aecfa83868"]
enabled = false

[plugins."browser@openai-bundled"]
enabled = true

[marketplaces.codex-plus-plugin-market-034fff27c737]
source_type = "local"
source = 'C:\Users\me\.codex\.tmp\codex-plus-plugin-market\markets\codex-plus-plugin-market-034fff27c737'

[marketplaces.codex-plus-plugin-market-37aecfa83868]
source_type = "local"
source = 'C:\Users\me\.codex\.tmp\codex-plus-plugin-market\markets\codex-plus-plugin-market-37aecfa83868'

[marketplaces.openai-bundled]
source_type = "local"
source = 'C:\Users\me\.codex\.tmp\bundled-marketplaces\openai-bundled'

[hooks.state."C:\\Users\\me\\.codex\\hooks.json:session_start:0:0"]
trusted_hash = "abc"

[hooks.state."plugin-a@personal:hooks/hooks.json:pre_tool_use:0:0"]
enabled = false
"#;

const WSL_CONFIG: &str = r#"model = "gpt-5"
model_reasoning_effort = "high"

[mcp_servers.linux_only]
command = "/usr/bin/server"

[model_providers.mine]
name = "WSL 自己的"
base_url = "https://example.com/v1"

[plugins."deep-research@openai-bundled"]
enabled = true

[hooks.state."/home/me/.codex/hooks.json:stop:0:0"]
trusted_hash = "linux"
"#;

#[test]
fn merge_carries_models_providers_plugins_and_hooks() {
    let plan =
        merge_codex_config_for_wsl(WINDOWS_CONFIG, WSL_CONFIG, WIN_HOME, LINUX_HOME, &gateway_network())
            .unwrap();
    let doc: toml::Value = toml::from_str(&plan.config).unwrap();

    // 模型与目录指针：目录换成 WSL 里的路径。
    assert_eq!(doc["model"].as_str(), Some("deepseek-v4-pro"));
    assert_eq!(doc["model_provider"].as_str(), Some("custom"));
    assert_eq!(doc["model_context_window"].as_integer(), Some(1_000_000));
    assert_eq!(
        doc["model_catalog_json"].as_str(),
        Some("/home/me/.codex/model-catalogs/relay.json")
    );
    // Windows 侧没写的镜像键从 WSL 侧删掉，保持两边一致。
    assert!(doc.get("model_reasoning_effort").is_none());

    // 供应商：网关地址换成 WSL 网卡地址，凭据一起带上；WSL 独有的供应商保留。
    let custom = &doc["model_providers"]["custom"];
    assert_eq!(custom["base_url"].as_str(), Some("http://172.29.16.1:57321/gw/codex/v1"));
    assert_eq!(custom["experimental_bearer_token"].as_str(), Some("gw-token"));
    assert_eq!(doc["model_providers"]["mine"]["base_url"].as_str(), Some("https://example.com/v1"));

    assert_eq!(doc["features"]["codex_hooks"].as_bool(), Some(true));

    // 插件：启用开关都同步，WSL 独有的保留。
    let plugins = &doc["plugins"];
    assert_eq!(plugins["linear@codex-plus-plugin-market-034fff27c737"]["enabled"].as_bool(), Some(true));
    assert_eq!(plugins["notion@codex-plus-plugin-market-37aecfa83868"]["enabled"].as_bool(), Some(false));
    assert_eq!(plugins["browser@openai-bundled"]["enabled"].as_bool(), Some(true));
    assert_eq!(plugins["deep-research@openai-bundled"]["enabled"].as_bool(), Some(true));

    // 市场：只带已启用的非系统插件用到的，本地目录换成 WSL 路径。
    let markets = doc["marketplaces"].as_table().unwrap();
    assert_eq!(markets.len(), 1);
    assert_eq!(
        markets["codex-plus-plugin-market-034fff27c737"]["source"].as_str(),
        Some("/home/me/.codex/.tmp/codex-plus-plugin-market/markets/codex-plus-plugin-market-034fff27c737")
    );

    // hooks 信任：用户层 key 换成 WSL 路径，插件 key 原样；WSL 原有记录保留。
    let states = doc["hooks"]["state"].as_table().unwrap();
    assert_eq!(states["/home/me/.codex/hooks.json:session_start:0:0"]["trusted_hash"].as_str(), Some("abc"));
    assert_eq!(states["plugin-a@personal:hooks/hooks.json:pre_tool_use:0:0"]["enabled"].as_bool(), Some(false));
    assert_eq!(states["/home/me/.codex/hooks.json:stop:0:0"]["trusted_hash"].as_str(), Some("linux"));

    // Windows 专属的设置不带过去，WSL 自己的保留。
    assert!(doc.get("desktop").is_none());
    assert!(doc.get("projects").is_none());
    assert!(doc["mcp_servers"].get("win_only").is_none());
    assert_eq!(doc["mcp_servers"]["linux_only"]["command"].as_str(), Some("/usr/bin/server"));

    // 要复制的：模型目录、启用的非系统插件包、它的本地市场目录。
    assert_eq!(
        plan.copy_paths,
        vec![
            PathBuf::from(".tmp/codex-plus-plugin-market/markets/codex-plus-plugin-market-034fff27c737"),
            PathBuf::from("model-catalogs/relay.json"),
            PathBuf::from("plugins/cache/codex-plus-plugin-market-034fff27c737/linear"),
        ]
    );
    assert!(plan.warnings.is_empty(), "{:?}", plan.warnings);
}

#[test]
fn merge_is_idempotent_and_drops_removed_catalog_pointer() {
    let network = gateway_network();
    let first = merge_codex_config_for_wsl(WINDOWS_CONFIG, WSL_CONFIG, WIN_HOME, LINUX_HOME, &network).unwrap();
    let second =
        merge_codex_config_for_wsl(WINDOWS_CONFIG, &first.config, WIN_HOME, LINUX_HOME, &network).unwrap();
    assert_eq!(first.config, second.config);

    // Windows 侧关掉模型目录后，WSL 侧之前同步过去的指针也要去掉。
    let without_catalog = WINDOWS_CONFIG.replace(
        "model_catalog_json = 'C:\\Users\\me\\.codex\\model-catalogs\\relay.json'\n",
        "",
    );
    assert!(!without_catalog.contains("model_catalog_json"));
    let third =
        merge_codex_config_for_wsl(&without_catalog, &first.config, WIN_HOME, LINUX_HOME, &network).unwrap();
    assert!(!third.config.contains("model_catalog_json"));
}

#[test]
fn merge_warns_when_wsl_cannot_reach_loopback() {
    let plan = merge_codex_config_for_wsl(WINDOWS_CONFIG, "", WIN_HOME, LINUX_HOME, &WslNetwork::default())
        .unwrap();
    let doc: toml::Value = toml::from_str(&plan.config).unwrap();
    assert_eq!(
        doc["model_providers"]["custom"]["base_url"].as_str(),
        Some("http://127.0.0.1:57321/gw/codex/v1")
    );
    assert_eq!(plan.warnings.len(), 1, "{:?}", plan.warnings);
}

#[test]
fn merge_rejects_invalid_toml_without_touching_anything() {
    assert!(merge_codex_config_for_wsl("model = ", "", WIN_HOME, LINUX_HOME, &gateway_network()).is_err());
    assert!(merge_codex_config_for_wsl(WINDOWS_CONFIG, "[broken", WIN_HOME, LINUX_HOME, &gateway_network()).is_err());
}

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// Windows 侧 home 的路径统一按 `/` 分隔写进配置：TOML 基本字符串里 `\` 是转义符，
/// 直接把 Windows 临时目录（`C:\Users\…`）内插进来会得到非法 TOML；产品侧
/// `map_windows_path_to_wsl` 本来就先做 `normalize_slashes`，两种写法等价。
fn windows_side_config(windows_home: &Path) -> String {
    let home = windows_home.to_string_lossy().replace('\\', "/");
    format!(
        r#"model = "deepseek-v4-pro"
model_provider = "custom"
model_catalog_json = "{home}/model-catalogs/relay.json"

[model_providers.custom]
base_url = "http://127.0.0.1:57321/gw/codex/v1"
experimental_bearer_token = "gw-token"

[plugins."linear@market-a"]
enabled = true

[plugins."browser@openai-bundled"]
enabled = true

[marketplaces.market-a]
source_type = "local"
source = "{home}/.tmp/markets/market-a"

[hooks.state."{home}/hooks.json:session_start:0:0"]
trusted_hash = "abc"
"#
    )
}

#[test]
fn missing_required_catalog_keeps_the_wsl_config_until_a_retry_can_copy_it() {
    let windows = tempfile::tempdir().unwrap();
    let wsl = tempfile::tempdir().unwrap();
    let windows_home = windows.path().join(".codex");
    let target = WslCodexTarget {
        distro: "Ubuntu".to_string(),
        linux_home: "/home/me/.codex".to_string(),
        write_root: wsl.path().join(".codex"),
    };
    let previous = "model_catalog_json = \"/home/me/.codex/old.json\"\n";
    let config = target.write_root.join("config.toml");
    write(&config, previous);
    write(&windows_home.join("config.toml"), &windows_side_config(&windows_home));
    assert!(sync_codex_home_to_wsl(&windows_home, &target, &gateway_network()).is_err());
    assert_eq!(std::fs::read_to_string(&config).unwrap(), previous);

    let catalog = "model-catalogs/relay.json";
    write(&windows_home.join(catalog), r#"{"models":[]}"#);
    sync_codex_home_to_wsl(&windows_home, &target, &gateway_network()).unwrap();
    let updated: toml::Value = toml::from_str(&std::fs::read_to_string(config).unwrap()).unwrap();
    assert_eq!(updated["model_catalog_json"].as_str(), Some("/home/me/.codex/model-catalogs/relay.json"));
    assert!(target.write_root.join(catalog).is_file());
}

#[test]
fn mounted_catalog_must_exist_in_the_selected_distro_before_publishing() {
    let windows = tempfile::tempdir().unwrap();
    let wsl = tempfile::tempdir().unwrap();
    let target = WslCodexTarget {
        distro: "Ubuntu".to_string(),
        linux_home: LINUX_HOME.to_string(),
        write_root: wsl.path().join("home/me/.codex"),
    };
    let config = target.write_root.join("config.toml");
    let previous = "model_catalog_json = 'old.json'\n";
    for (source, mounted) in [
        ("D:/models/test.json", "/mnt/d/models/test.json"),
        ("/home/me/.codex/native.json", "/home/me/.codex/native.json"),
    ] {
        write(&config, previous);
        write(&windows.path().join("config.toml"), &format!("model_catalog_json = '{source}'\n"));
        assert!(sync_codex_home_to_wsl(windows.path(), &target, &gateway_network()).is_err());
        assert_eq!(std::fs::read_to_string(&config).unwrap(), previous);
        write(&wsl.path().join(mounted.trim_start_matches('/')), r#"{"models":[]}"#);
        sync_codex_home_to_wsl(windows.path(), &target, &gateway_network()).unwrap();
        let updated: toml::Value = toml::from_str(&std::fs::read_to_string(&config).unwrap()).unwrap();
        assert_eq!(updated["model_catalog_json"].as_str(), Some(mounted));
    }
}

#[test]
fn unc_catalog_must_belong_to_the_selected_distribution_even_if_a_namesake_exists() {
    let windows = tempfile::tempdir().unwrap();
    let wsl = tempfile::tempdir().unwrap();
    let target = WslCodexTarget {
        distro: "Ubuntu".into(),
        linux_home: LINUX_HOME.into(),
        write_root: wsl.path().join("home/me/.codex"),
    };
    let config = target.write_root.join("config.toml");
    let previous = "model = 'old'\n";
    write(&config, previous);
    write(&wsl.path().join("opt/catalog.json"), r#"{"models":[]}"#);
    for prefix in [r"\\wsl.localhost", r"\\wsl$", r"\\?\UNC\wsl.localhost"] {
        let source = format!("model_catalog_json = '{prefix}\\Debian\\opt\\catalog.json'\n");
        write(&windows.path().join("config.toml"), &source);
        let error = sync_codex_home_to_wsl(windows.path(), &target, &gateway_network()).unwrap_err();
        assert!(error.to_string().contains("Debian"));
        assert_eq!(std::fs::read_to_string(&config).unwrap(), previous);
    }
    write(
        &windows.path().join("config.toml"),
        r"model_catalog_json = '\\wsl$\ubuntu\opt\catalog.json'",
    );
    sync_codex_home_to_wsl(windows.path(), &target, &gateway_network()).unwrap();
    let doc: toml::Value = toml::from_str(&std::fs::read_to_string(config).unwrap()).unwrap();
    assert_eq!(doc["model_catalog_json"].as_str(), Some("/opt/catalog.json"));
}

#[test]
fn hook_write_error_rolls_back_catalog_market_and_plugin_files_before_retry() {
    let windows = tempfile::tempdir().unwrap();
    let wsl = tempfile::tempdir().unwrap();
    let target = WslCodexTarget {
        distro: "Ubuntu".into(),
        linux_home: LINUX_HOME.into(),
        write_root: wsl.path().join(".codex"),
    };
    let catalog = "model-catalogs/relay.json";
    let plugin = "plugins/cache/market-a/linear/main.js";
    let market = ".tmp/markets/market-a/marketplace.json";
    let previous = "model = 'old'\nmodel_catalog_json = '/home/me/.codex/model-catalogs/relay.json'\n";
    write(&target.write_root.join("config.toml"), previous);
    write(&target.write_root.join(catalog), r#"{"models":["old"]}"#);
    write(&target.write_root.join(plugin), "v1");
    let hooks = target.write_root.join("hooks.json");
    std::fs::create_dir(&hooks).unwrap();
    write(
        &windows.path().join("config.toml"),
        &windows_side_config(windows.path()),
    );
    write(&windows.path().join(catalog), r#"{"models":["new"]}"#);
    write(&windows.path().join(plugin), "v2");
    write(&windows.path().join(market), "{}");
    write(&windows.path().join("hooks.json"), "{}");
    let sync = || sync_codex_home_to_wsl(windows.path(), &target, &gateway_network());
    assert!(sync().is_err());
    let read = |name: &str| std::fs::read_to_string(target.write_root.join(name)).unwrap();
    assert_eq!(read("config.toml"), previous);
    assert_eq!(read(catalog), r#"{"models":["old"]}"#);
    assert_eq!(read(plugin), "v1");
    assert!(!target.write_root.join(market).exists());
    std::fs::remove_dir(hooks).unwrap();
    assert!(sync().unwrap().config_changed);
    assert_eq!(read(catalog), r#"{"models":["new"]}"#);
    assert_eq!(read(plugin), "v2");
    assert_eq!(read(market), "{}");
    assert_eq!(read("hooks.json"), "{}");
    assert!(sync().unwrap().files_written.is_empty());
}

#[test]
fn sync_writes_wsl_home_and_is_idempotent() {
    let windows = tempfile::tempdir().unwrap();
    let wsl_root = tempfile::tempdir().unwrap();
    let windows_home = windows.path().join(".codex");
    let wsl_home = wsl_root.path().join("home/me/.codex");
    std::fs::create_dir_all(wsl_home.parent().unwrap()).unwrap();

    write(&windows_home.join("config.toml"), &windows_side_config(&windows_home));
    write(&windows_home.join("model-catalogs/relay.json"), r#"{"models":[]}"#);
    write(&windows_home.join("hooks.json"), r#"{"hooks":{}}"#);
    write(&windows_home.join("plugins/cache/market-a/linear/1.0.0/plugin.json"), "{}");
    write(&windows_home.join("plugins/cache/openai-bundled/browser/1/plugin.json"), "{}");
    write(&windows_home.join(".tmp/markets/market-a/marketplace.json"), "{}");
    // WSL 侧原有配置与 hooks：首次覆盖前要留备份。
    write(&wsl_home.join("config.toml"), "model = \"gpt-5\"\n\n[mcp_servers.linux_only]\ncommand = \"/usr/bin/x\"\n");
    write(&wsl_home.join("hooks.json"), r#"{"hooks":{"Stop":[]}}"#);

    let target = WslCodexTarget {
        distro: "Ubuntu".to_string(),
        linux_home: "/home/me/.codex".to_string(),
        write_root: wsl_home.clone(),
    };
    let report = sync_codex_home_to_wsl(&windows_home, &target, &gateway_network()).unwrap();
    assert!(report.config_changed);
    assert!(report.warnings.is_empty(), "{:?}", report.warnings);
    for expected in [
        "config.toml",
        "hooks.json",
        "model-catalogs/relay.json",
        "plugins/cache/market-a/linear/1.0.0/plugin.json",
        ".tmp/markets/market-a/marketplace.json",
    ] {
        assert!(report.files_written.iter().any(|file| file == expected), "缺 {expected}: {:?}", report.files_written);
    }
    // 系统市场的插件包不复制（WSL 侧 Codex 自带）。
    assert!(!wsl_home.join("plugins/cache/openai-bundled").exists());
    assert_eq!(std::fs::read_to_string(wsl_home.join("model-catalogs/relay.json")).unwrap(), r#"{"models":[]}"#);
    assert_eq!(std::fs::read_to_string(wsl_home.join("hooks.json")).unwrap(), r#"{"hooks":{}}"#);

    let config = std::fs::read_to_string(wsl_home.join("config.toml")).unwrap();
    let doc: toml::Value = toml::from_str(&config).unwrap();
    assert_eq!(doc["model_catalog_json"].as_str(), Some("/home/me/.codex/model-catalogs/relay.json"));
    assert_eq!(doc["model_providers"]["custom"]["base_url"].as_str(), Some("http://172.29.16.1:57321/gw/codex/v1"));
    assert_eq!(doc["marketplaces"]["market-a"]["source"].as_str(), Some("/home/me/.codex/.tmp/markets/market-a"));
    assert!(doc["hooks"]["state"].get("/home/me/.codex/hooks.json:session_start:0:0").is_some());
    assert_eq!(doc["mcp_servers"]["linux_only"]["command"].as_str(), Some("/usr/bin/x"));

    // 备份是同步前的原样。
    let config_backup = wsl_home.join("config.toml.codex-plus-before-wsl-sync");
    assert!(std::fs::read_to_string(&config_backup).unwrap().contains("gpt-5"));
    assert_eq!(
        std::fs::read_to_string(wsl_home.join("hooks.json.codex-plus-before-wsl-sync")).unwrap(),
        r#"{"hooks":{"Stop":[]}}"#
    );

    // 再同步一次：没有任何变化就什么都不写。
    let again = sync_codex_home_to_wsl(&windows_home, &target, &gateway_network()).unwrap();
    assert!(!again.config_changed);
    assert!(again.files_written.is_empty(), "{:?}", again.files_written);

    // Windows 侧改了配置：再同步只改配置，备份保持第一次的原样。
    let changed = windows_side_config(&windows_home).replace("deepseek-v4-pro", "kimi-k3");
    write(&windows_home.join("config.toml"), &changed);
    let third = sync_codex_home_to_wsl(&windows_home, &target, &gateway_network()).unwrap();
    assert_eq!(third.files_written, vec!["config.toml".to_string()]);
    assert!(std::fs::read_to_string(wsl_home.join("config.toml")).unwrap().contains("kimi-k3"));
    assert!(std::fs::read_to_string(&config_backup).unwrap().contains("gpt-5"));

    // Windows 侧文件一律不动。
    assert_eq!(std::fs::read_to_string(windows_home.join("config.toml")).unwrap(), changed);
}

#[test]
fn sync_refuses_unreachable_distro() {
    let windows = tempfile::tempdir().unwrap();
    write(&windows.path().join("config.toml"), "model = \"x\"\n");
    let target = WslCodexTarget {
        distro: "Ubuntu".to_string(),
        linux_home: "/home/me/.codex".to_string(),
        write_root: windows.path().join("missing/home/me/.codex"),
    };
    let error = sync_codex_home_to_wsl(windows.path(), &target, &gateway_network()).unwrap_err();
    assert!(error.to_string().contains("访问不到"));
    assert!(!windows.path().join("missing").exists());
}

#[test]
fn wsl_sync_setting_defaults_off_and_round_trips() {
    let settings = BackendSettings::default();
    assert!(!settings.codex_wsl_sync.enabled);
    assert!(settings.codex_wsl_sync.distro.is_empty());
    let parsed: BackendSettings = serde_json::from_str("{}").unwrap();
    assert!(!parsed.codex_wsl_sync.enabled);

    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("settings.json");
    std::fs::write(&path, "{}").unwrap();
    let store = SettingsStore::new(path.clone());
    let updated = store
        .update(json!({ "codexWslSync": { "enabled": true, "distro": " Ubuntu-24.04 " } }))
        .unwrap();
    assert!(updated.codex_wsl_sync.enabled);
    assert_eq!(updated.codex_wsl_sync.distro, "Ubuntu-24.04");

    // 只改开关时发行版保留；空串清回默认发行版。
    let updated = store.update(json!({ "codexWslSync": { "enabled": false } })).unwrap();
    assert!(!updated.codex_wsl_sync.enabled);
    assert_eq!(updated.codex_wsl_sync.distro, "Ubuntu-24.04");
    let updated = store.update(json!({ "codexWslSync": { "distro": "" } })).unwrap();
    assert!(updated.codex_wsl_sync.distro.is_empty());

    // 前端整份保存设置时不带这个键：已保存的值不受影响。
    store.update(json!({ "codexWslSync": { "enabled": true } })).unwrap();
    let updated = store.update(json!({ "codexGoalsEnabled": true })).unwrap();
    assert!(updated.codex_wsl_sync.enabled);
}
