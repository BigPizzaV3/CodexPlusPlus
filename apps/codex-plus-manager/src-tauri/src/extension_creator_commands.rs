//! 「对话造拓展」的管理器入口：把拓展创作 MCP 接入 Codex，以及 MCP 进程本身。
//!
//! 接入流程与协作 MCP 共用 [`crate::agent_collaboration_commands::connect_codex`]：
//! 先写 Codex++ 托管上下文（切换供应商时不会丢），再原子写 Codex live 配置，失败只回滚本条。
//! 不造拓展时可以取消接入（条目置为 `enabled = false`），Codex 新对话就不再带上这组工具的说明。

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use codex_plus_core::managed_mcp;
use codex_plus_core::extension_creator::{self, ExtensionCreator};
use codex_plus_core::settings::SettingsStore;
use serde_json::{Value, json};

fn sync_executable(
    settings: &SettingsStore,
    home: &Path,
    executable: &Path,
    state_dir: &Path,
) -> anyhow::Result<bool> {
    let spec = &extension_creator::SPEC;
    if !managed_mcp::can_repoint(spec, home, executable, state_dir)? {
        return Ok(false);
    }
    let mut live_changed = false;
    crate::agent_collaboration_commands::commit_managed_change(
        spec,
        settings,
        "更新路径",
        |contents| managed_mcp::repoint_context(spec, contents, executable, state_dir),
        || {
            live_changed = managed_mcp::repoint_live(spec, home, executable, state_dir)?.changed;
            Ok(())
        },
    )?;
    Ok(live_changed)
}

pub(crate) fn sync_on_startup() -> anyhow::Result<()> {
    if !sync_executable(
        &SettingsStore::default(),
        &codex_plus_core::codex_home::default_codex_home_dir(),
        &std::env::current_exe()?,
        &codex_plus_core::paths::default_app_state_dir(),
    )? {
        return Ok(());
    }
    // 冷启动直接读取新路径。已有 Codex 只刷新当前实例，不探测其他实例或默认端口。
    let port = codex_plus_core::status::StatusStore::default().load_latest()?
        .filter(|status| status.status == "running")
        .and_then(|status| status.debug_port);
    if let Some(port) = port {
        tauri::async_runtime::spawn(async move {
            let report = codex_plus_core::agent_collaboration::native_refresh::refresh_extension_creator(port).await;
            let _ = codex_plus_core::diagnostic_log::append_diagnostic_log(
                "extension_creator.runtime_refresh",
                json!({ "port": port, "report": report }),
            );
        });
    }
    Ok(())
}

#[tauri::command]
pub async fn extension_creator_request(action: String) -> Result<Value, String> {
    tauri::async_runtime::spawn_blocking(move || -> anyhow::Result<Value> {
        let executable = std::env::current_exe().context("无法定位拓展创作 MCP 程序")?;
        let home = codex_plus_core::codex_home::default_codex_home_dir();
        let state_dir = codex_plus_core::paths::default_app_state_dir();
        let settings = SettingsStore::default();
        match action.as_str() {
            "status" => {}
            "connect" => crate::agent_collaboration_commands::connect_codex(
                &extension_creator::SPEC,
                &settings,
                &home,
                &executable,
                &state_dir,
            )?,
            "disconnect" => crate::agent_collaboration_commands::disconnect_codex(
                &extension_creator::SPEC,
                &settings,
                &home,
                &executable,
                &state_dir,
            )?,
            _ => bail!("不支持的拓展创作操作"),
        }
        Ok(registration_view(&settings, &home, &executable, &state_dir))
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| format!("{e:#}"))
}

fn registration_view(settings: &SettingsStore, home: &Path, executable: &Path, state_dir: &Path) -> Value {
    let extensions_directory = crate::commands::default_user_script_manager()
        .user_dir()
        .to_string_lossy()
        .into_owned();
    match managed_mcp::status(&extension_creator::SPEC, home, executable, state_dir) {
        Ok(registration) => json!({
            "status": if registration.registered { "connected" } else if registration.status == "conflict" { "conflict" } else if registration.disabled || disabled_in_managed_context(settings) { "disconnected" } else { "not_connected" },
            "message": registration.message,
            "configPath": registration.config_path,
            "extensionsDirectory": extensions_directory,
        }),
        Err(error) => json!({
            "status": "not_connected",
            "message": error.to_string(),
            "extensionsDirectory": extensions_directory,
        }),
    }
}

/// 切换供应商后停用条目会被移出 live 配置，「已取消接入」以托管上下文为准。
fn disabled_in_managed_context(settings: &SettingsStore) -> bool {
    settings
        .load()
        .is_ok_and(|settings| managed_mcp::disabled_in_context(&extension_creator::SPEC, &settings.relay_context_config_contents))
}

fn state_dir_from_args(args: &[OsString]) -> anyhow::Result<PathBuf> {
    match args {
        [] => Ok(codex_plus_core::paths::default_app_state_dir()),
        [flag, directory] if flag == "--state-dir" => {
            let directory = PathBuf::from(directory);
            if !directory.is_absolute() {
                bail!("--state-dir 必须是绝对目录");
            }
            Ok(directory)
        }
        _ => bail!("拓展创作 MCP 仅接受可选的 --state-dir <绝对目录>"),
    }
}

/// Codex 页面的调试端口：MCP 进程由 Codex 拉起，不继承管理器的环境变量，所以按接入时固化的
/// 状态目录读实例记录，再补常规安装的记录与默认端口。实际操作前仍会核对页面身份。
pub(crate) fn debug_ports(state_dir: &Path) -> Vec<u16> {
    let mut ports = Vec::new();
    let mut push = |port: Option<u16>| {
        if let Some(port) = port.filter(|port| *port > 0) {
            if !ports.contains(&port) {
                ports.push(port);
            }
        }
    };
    let latest = |path: PathBuf| {
        codex_plus_core::status::StatusStore::new(path)
            .load_latest()
            .ok()
            .flatten()
            .and_then(|status| status.debug_port)
    };
    push(latest(state_dir.join("latest-status.json")));
    if let Some(base) = codex_plus_core::user_dirs::BaseDirs::new() {
        push(latest(base.home_dir().join(".codex-session-delete/latest-status.json")));
    }
    push(Some(9229));
    ports
}

pub fn run_mcp(args: &[OsString]) -> anyhow::Result<()> {
    let state_dir = state_dir_from_args(args)?;
    let ports = debug_ports(&state_dir);
    // 拓展工具调用后台服务时，经这些端口上的 Codex 页面桥接转给托管后台的进程。
    codex_plus_core::extension_backend::set_remote_bridge_ports(ports.clone());
    let creator = ExtensionCreator {
        manager: crate::commands::default_user_script_manager(),
        debug_ports: ports,
    };
    tauri::async_runtime::block_on(extension_creator::serve(creator))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_moves_enabled_creator_without_reconnecting_or_rewriting_current_config() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let state = home.join("state");
        let exe = std::env::current_exe().unwrap();
        let settings = SettingsStore::new(home.join("settings.json"));
        let config = home.join("config.toml");
        let spec = &extension_creator::SPEC;
        let old = home.join("removed build.exe");
        let stale = format!(
            "[mcp_servers.other]\ncommand = 'unrelated'\n[mcp_servers.{}]\ncommand = '{}' # keep\nargs = ['{}', '--state-dir', '{}']\nstartup_timeout_sec = 35\n",
            spec.server_id, old.display(), spec.flag, state.display(),
        );
        let seed = || settings.update(json!({"relayContextConfigContents": stale})).unwrap();
        seed();
        std::fs::write(&config, &stale).unwrap();
        let sync = || sync_executable(&settings, home, &exe, &state).unwrap();
        assert!(sync());
        let live = std::fs::read_to_string(&config).unwrap();
        assert!(live.contains("# keep"));
        let check = |contents: &str| {
            let doc: toml_edit::DocumentMut = contents.parse().unwrap();
            let server = &doc["mcp_servers"][spec.server_id];
            assert_eq!(server["command"].as_str(), exe.to_str());
            assert_eq!(server["startup_timeout_sec"].as_integer(), Some(35));
            assert_eq!(doc["mcp_servers"]["other"]["command"].as_str(), Some("unrelated"));
        };
        check(&live);
        check(&settings.load().unwrap().relay_context_config_contents);
        seed();
        assert!(!sync());
        check(&settings.load().unwrap().relay_context_config_contents);
        assert!(!sync());
        assert_eq!(std::fs::read_to_string(&config).unwrap(), live);
        let backups = std::fs::read_dir(home.join(spec.backup_dir)).unwrap().collect::<Result<Vec<_>, _>>().unwrap();
        assert_eq!(backups.len(), 1);
        assert_eq!(std::fs::read_to_string(backups[0].path()).unwrap(), stale);
    }

    #[test]
    fn startup_never_opts_in_or_takes_over_another_instance() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let state = home.join("state");
        let exe = std::env::current_exe().unwrap();
        let settings = SettingsStore::new(home.join("settings.json"));
        let config = home.join("config.toml");
        let spec = &extension_creator::SPEC;
        let stale = format!(
            "[mcp_servers.{}]\ncommand = '{}'\nargs = ['{}', '--state-dir', '{}']\n",
            spec.server_id, home.join("old.exe").display(), spec.flag, state.display(),
        );
        let sync = || sync_executable(&settings, home, &exe, &state);
        assert!(!sync().unwrap());
        assert!(!config.exists());
        for skipped in [
            String::new(),
            format!("{stale}enabled = false\n"),
            format!("{stale}url = 'https://example.invalid'\n"),
            stale.replace(spec.flag, "--other"),
            stale.replace("--state-dir", "--custom"),
            stale.replace(&state.display().to_string(), "another-instance"),
        ] {
            std::fs::write(&config, &skipped).unwrap();
            assert!(!sync().unwrap());
            assert_eq!(std::fs::read_to_string(&config).unwrap(), skipped);
        }
        std::fs::write(&config, &stale).unwrap();
        settings.update(json!({"relayContextConfigContents":format!("{stale}enabled = false\n")})).unwrap();
        assert!(sync().is_err());
        assert_eq!(std::fs::read_to_string(&config).unwrap(), stale);
        settings.update(json!({"relayContextConfigContents":""})).unwrap();
        assert!(sync().unwrap());
        assert!(settings.load().unwrap().relay_context_config_contents.is_empty());
        managed_mcp::disable(spec, home, &exe, &state).unwrap();
        assert!(managed_mcp::repoint_live(spec, home, &exe, &state).is_err());
        assert!(managed_mcp::status(spec, home, &exe, &state).unwrap().disabled);
    }

    #[test]
    fn mcp_mode_rejects_unknown_or_relative_arguments() {
        for args in [vec!["--state-dir"], vec!["--state-dir", "relative"], vec!["--write", "x"]] {
            let args = args.into_iter().map(OsString::from).collect::<Vec<_>>();
            assert!(state_dir_from_args(&args).is_err());
        }
        let dir = tempfile::tempdir().unwrap();
        let args = [OsString::from("--state-dir"), dir.path().as_os_str().to_owned()];
        assert_eq!(state_dir_from_args(&args).unwrap(), dir.path());
    }

    #[test]
    fn extension_creator_coexists_with_collaboration_in_managed_context() {
        let dir = tempfile::tempdir().unwrap();
        let executable = std::env::current_exe().unwrap();
        let state_dir = dir.path().join("state");
        let with_collaboration = codex_plus_core::agent_collaboration::integration::upsert_managed_context(
            "[mcp_servers.other]\ncommand = 'x'\n",
            &executable,
            &state_dir,
        )
        .unwrap();
        let both = managed_mcp::upsert_managed_context(
            &extension_creator::SPEC,
            &with_collaboration,
            &executable,
            &state_dir,
        )
        .unwrap();
        let document: toml_edit::DocumentMut = both.parse().unwrap();
        let servers = &document["mcp_servers"];
        assert_eq!(servers["other"]["command"].as_str(), Some("x"));
        assert_eq!(
            servers["codex_plus_collaboration"]["args"][0].as_str(),
            Some("--codex-plus-agent-mcp")
        );
        assert_eq!(
            servers[extension_creator::SERVER_ID]["args"][0].as_str(),
            Some(extension_creator::MCP_FLAG)
        );
        assert_eq!(servers[extension_creator::SERVER_ID]["enabled"].as_bool(), Some(true));
        // 改名前接入的旧条目（归本工具所有）在重新接入时被替换；别人的同名旧条目不动。
        let legacy = format!(
            "[mcp_servers.{id}]\ncommand = 'x'\nargs = ['{flag}', '--state-dir', '/s']\n",
            id = extension_creator::LEGACY_SERVER_ID,
            flag = extension_creator::LEGACY_MCP_FLAG,
        );
        let migrated = managed_mcp::upsert_managed_context(&extension_creator::SPEC, &legacy, &executable, &state_dir).unwrap();
        let migrated: toml_edit::DocumentMut = migrated.parse().unwrap();
        assert!(migrated["mcp_servers"].get(extension_creator::LEGACY_SERVER_ID).is_none());
        assert!(migrated["mcp_servers"].get(extension_creator::SERVER_ID).is_some());
        let foreign_legacy = format!("[mcp_servers.{}]\ncommand = 'other'\nargs = ['--x']\n", extension_creator::LEGACY_SERVER_ID);
        let kept = managed_mcp::upsert_managed_context(&extension_creator::SPEC, &foreign_legacy, &executable, &state_dir).unwrap();
        assert!(kept.contains("command = 'other'"));
        // 同名条目被别的程序占用时不接管。
        let foreign = format!("[mcp_servers.{}]\ncommand = 'other'\nargs = ['--x']\n", extension_creator::SERVER_ID);
        assert!(
            managed_mcp::upsert_managed_context(&extension_creator::SPEC, &foreign, &executable, &state_dir)
                .is_err()
        );
    }

    #[test]
    fn disconnect_disables_entry_in_managed_and_live_configuration() {
        use crate::agent_collaboration_commands::{connect_codex, disconnect_codex};
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("codex-home");
        std::fs::create_dir(&home).unwrap();
        let executable = std::env::current_exe().unwrap();
        let state_dir = dir.path().join("state");
        let settings = SettingsStore::new(dir.path().join("settings.json"));
        let enabled = |contents: &str| -> Option<bool> {
            let document: toml_edit::DocumentMut = contents.parse().unwrap();
            document["mcp_servers"][extension_creator::SERVER_ID]["enabled"].as_bool()
        };
        let live = || std::fs::read_to_string(home.join("config.toml")).unwrap();

        connect_codex(&extension_creator::SPEC, &settings, &home, &executable, &state_dir).unwrap();
        assert_eq!(registration_view(&settings, &home, &executable, &state_dir)["status"], "connected");

        disconnect_codex(&extension_creator::SPEC, &settings, &home, &executable, &state_dir).unwrap();
        assert_eq!(registration_view(&settings, &home, &executable, &state_dir)["status"], "disconnected");
        assert_eq!(enabled(&settings.load().unwrap().relay_context_config_contents), Some(false));
        assert_eq!(enabled(&live()), Some(false));
        // 切换供应商的 apply 流程会把停用条目移出 live；仍应显示「已取消接入」。
        std::fs::write(home.join("config.toml"), "model = 'x'\n").unwrap();
        assert_eq!(registration_view(&settings, &home, &executable, &state_dir)["status"], "disconnected");

        connect_codex(&extension_creator::SPEC, &settings, &home, &executable, &state_dir).unwrap();
        assert_eq!(registration_view(&settings, &home, &executable, &state_dir)["status"], "connected");
        assert_eq!(enabled(&settings.load().unwrap().relay_context_config_contents), Some(true));
        assert_eq!(enabled(&live()), Some(true));
    }
}
