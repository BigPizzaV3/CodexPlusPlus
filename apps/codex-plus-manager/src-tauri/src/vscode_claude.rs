//! #3839：内置 Claude 从原生 SDK 的环境枚举模型。普通窗口会沿用已运行的
//! VS Code 进程环境，因此只在用户确认后打开有独立数据、扩展、Claude 配置的窗口。
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use codex_plus_core::gateway::{
    apply, route, server,
    store::{GatewaySettings, GatewayStore},
};
use codex_plus_core::tools::ToolId;

#[derive(Debug, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub enum LaunchStatus {
    Requested,
    MissingEditor,
    NotConnected,
    StaleModel,
    StartFailed,
}

fn editor_path(insiders: bool) -> Option<PathBuf> {
    let mut candidates = Vec::<PathBuf>::new();
    #[cfg(target_os = "macos")]
    {
        let app = if insiders { "Visual Studio Code - Insiders.app" } else { "Visual Studio Code.app" };
        let mut roots = vec![PathBuf::from("/Applications")];
        if let Some(dirs) = codex_plus_core::user_dirs::BaseDirs::new() {
            roots.push(dirs.home_dir().join("Applications"));
        }
        for root in roots {
            candidates.push(root.join(app).join("Contents/MacOS/Electron"));
        }
    }
    #[cfg(windows)]
    {
        let relative = if insiders {
            r"Microsoft VS Code Insiders\Code - Insiders.exe"
        } else {
            r"Microsoft VS Code\Code.exe"
        };
        for var in ["ProgramFiles", "LOCALAPPDATA", "ProgramFiles(x86)"] {
            if let Some(root) = std::env::var_os(var).map(PathBuf::from).filter(|p| p.is_absolute()) {
                let base = if var == "LOCALAPPDATA" { root.join("Programs") } else { root };
                candidates.push(base.join(relative));
            }
        }
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let name = if insiders { "code-insiders" } else { "code" };
        candidates.push(Path::new("/usr/share").join(name).join(name));
        for root in ["/usr/bin", "/snap/bin"] {
            candidates.push(Path::new(root).join(name));
        }
    }
    candidates.into_iter().find(|p| p.is_absolute() && p.is_file())
}

fn local_token<'a>(
    gateway: &'a GatewaySettings,
    tool: &ToolId,
    model: &str,
) -> Result<&'a str, LaunchStatus> {
    if !matches!(tool.as_str(), "vscode" | "vscode-insiders") {
        return Err(LaunchStatus::NotConnected);
    }
    let binding = gateway.active_binding(tool).ok_or(LaunchStatus::NotConnected)?;
    if binding.token.trim().is_empty() || binding.token.chars().any(char::is_control) {
        return Err(LaunchStatus::NotConnected);
    }
    if model.trim().is_empty() || model.chars().any(char::is_control)
        || !server::exposed_models(gateway, tool).iter().any(|id| id == model)
    {
        return Err(LaunchStatus::StaleModel);
    }
    Ok(&binding.token)
}

fn conflicting_env(key: &str) -> bool {
    let name = key.to_ascii_uppercase();
    name == "CLAUDECODE" || name == "NODE_OPTIONS" || name == "NODE_PATH"
        || ["ANTHROPIC_", "CLAUDE_", "CODEX_", "OPENAI_", "VSCODE_", "ELECTRON_"]
            .iter().any(|prefix| name.starts_with(prefix))
        || ["_API_KEY", "_TOKEN", "_SECRET", "_PASSWORD"].iter().any(|suffix| name.ends_with(suffix))
}

fn editor_command(
    exe: &Path,
    root: &Path,
    tool: &ToolId,
    port: u16,
    token: &str,
    model: &str,
    gateway: &GatewaySettings,
) -> Command {
    let mut cmd = Command::new(exe);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(codex_plus_core::windows_create_no_window());
    }
    for (key, _) in std::env::vars_os() {
        if conflicting_env(&key.to_string_lossy()) {
            cmd.env_remove(key);
        }
    }
    // VS Code 会规范化部分 Claude ID（点号版本、日期等）。与 SDK 发现列表共用不变的
    // 传输名，界面继续显示用户选择的模型名，原始名称由网关在本机还原。
    let sdk_model = server::vscode_claude_model(model);
    let scoped = gateway.for_agent(tool);
    let display_name = route::model_display_name(&scoped, model);
    cmd.current_dir(root)
        .args(["--new-window", "--user-data-dir"])
        .arg(root.join("user-data"))
        .arg("--extensions-dir")
        .arg(root.join("extensions"))
        .env("CLAUDE_CONFIG_DIR", root.join("claude"))
        .env("ANTHROPIC_BASE_URL", apply::gateway_base_url(port, tool))
        .env("ANTHROPIC_AUTH_TOKEN", token)
        .env("CLAUDE_CODE_ENABLE_GATEWAY_MODEL_DISCOVERY", "1")
        .env("ANTHROPIC_CUSTOM_HEADERS", format!("{}: 1", server::VSCODE_CLAUDE_HEADER))
        .env("ANTHROPIC_CUSTOM_MODEL_OPTION", &sdk_model)
        .env("ANTHROPIC_CUSTOM_MODEL_OPTION_NAME", display_name)
        .env("ANTHROPIC_MODEL", &sdk_model)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    for family in ["HAIKU", "SONNET", "OPUS"] {
        let key = format!("ANTHROPIC_DEFAULT_{family}_MODEL");
        cmd.env(&key, &sdk_model).env(format!("{key}_NAME"), display_name);
    }
    cmd
}

fn launch(agent: String, model: String) -> Result<(), LaunchStatus> {
    let tool = ToolId::Unknown(agent);
    let gateway = GatewayStore::default()
        .load()
        .map_err(|_| LaunchStatus::NotConnected)?
        .with_extension_providers();
    let token = local_token(&gateway, &tool, &model)?;
    let editor = editor_path(tool.as_str() == "vscode-insiders").ok_or(LaunchStatus::MissingEditor)?;
    let port = codex_plus_core::resident_helper::resident_helper_port()
        .or_else(crate::commands::sync_resident_helper)
        .filter(|p| *p != 0)
        .ok_or(LaunchStatus::NotConnected)?;
    let root = codex_plus_core::paths::default_app_state_dir()
        .join("vscode-claude").join(tool.as_str());
    std::fs::create_dir_all(root.join("claude")).map_err(|_| LaunchStatus::StartFailed)?;
    // 只传本机绑定令牌，不从前端接受路径、网址、参数或凭据。绝不记录子进程环境。
    let mut child = editor_command(&editor, &root, &tool, port, token, &model, &gateway)
        .spawn().map_err(|_| LaunchStatus::StartFailed)?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

#[tauri::command]
pub async fn launch_vscode_claude(
    window: tauri::WebviewWindow,
    agent: String,
    model: String,
) -> LaunchStatus {
    if window.label() != crate::MAIN_WINDOW_LABEL {
        return LaunchStatus::StartFailed;
    }
    match tauri::async_runtime::spawn_blocking(move || launch(agent, model)).await {
        Ok(Ok(())) => LaunchStatus::Requested,
        Ok(Err(status)) => status,
        Err(_) => LaunchStatus::StartFailed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use codex_plus_core::gateway::store::AgentBinding;

    #[test]
    fn only_a_live_vscode_binding_and_current_model_can_be_used() {
        let mut gateway = GatewaySettings::default();
        for id in ["vscode", "vscode-insiders", "claude", "../../elsewhere"] {
            let tool = ToolId::Unknown(id.to_string());
            let binding = AgentBinding {
                enabled: true,
                token: format!("local-{id}"),
                model: "demo-model".into(),
                ..Default::default()
            };
            gateway.bindings.insert(id.to_string(), binding);
            if !id.starts_with("vscode") {
                assert_eq!(local_token(&gateway, &tool, "demo-model"), Err(LaunchStatus::NotConnected));
                continue;
            }
            assert_eq!(local_token(&gateway, &tool, "demo-model").unwrap(), format!("local-{id}"));
            for bad in ["", "demo-model\n", "removed-model"] {
                assert_eq!(local_token(&gateway, &tool, bad), Err(LaunchStatus::StaleModel));
            }
            gateway.bindings.get_mut(id).unwrap().token.clear();
            assert_eq!(local_token(&gateway, &tool, "demo-model"), Err(LaunchStatus::NotConnected));
            gateway.bindings.get_mut(id).unwrap().token = "restored".into();
            gateway.bindings.get_mut(id).unwrap().enabled = false;
            assert_eq!(local_token(&gateway, &tool, "demo-model"), Err(LaunchStatus::NotConnected));
        }
    }

    #[test]
    fn isolated_launch_only_supplies_local_credentials_in_the_child_environment() {
        for key in ["ANTHROPIC_API_KEY", "Claude_Code_OAuth_Token", "VSCODE_IPC_HOOK_CLI",
            "VSCODE_PORTABLE", "ELECTRON_RUN_AS_NODE", "NODE_OPTIONS", "OPENAI_API_KEY", "CODEX_HOME"] {
            assert!(conflicting_env(key));
        }
        assert!(!conflicting_env("PATH"));
        let tool = ToolId::Unknown("vscode-insiders".into());
        let root = Path::new("private profile");
        let gateway: GatewaySettings = serde_json::from_value(serde_json::json!({
            "groups": [{ "id": "chat", "name": "共享组", "members": [] }],
            "agentGroups": {
                "vscode-insiders": [{ "id": "chat", "name": "日常编码", "members": [] }]
            }
        })).unwrap();
        let cmd = editor_command(
            Path::new("code"), root, &tool, 4567, "local-only", "group/chat", &gateway,
        );
        let args: Vec<_> = cmd.get_args().collect();
        assert_eq!(args.len(), 5);
        assert_eq!(args[2], root.join("user-data"));
        assert_eq!(args[4], root.join("extensions"));
        assert!(args.iter().all(|a| !a.to_string_lossy().contains("local-only")));
        let env = |name: &str| cmd.get_envs().find(|(k, _)| *k == name).and_then(|(_, v)| v);
        assert_eq!(env("ANTHROPIC_BASE_URL").unwrap(), "http://127.0.0.1:4567/gw/vscode-insiders");
        assert_eq!(env("CLAUDE_CONFIG_DIR").unwrap(), root.join("claude"));
        assert_eq!(env("ANTHROPIC_AUTH_TOKEN").unwrap(), "local-only");
        assert_eq!(env("ANTHROPIC_API_KEY"), None);
        assert_eq!(env("ANTHROPIC_CUSTOM_HEADERS").unwrap(), "x-codex-plus-vscode-claude: 1");
        assert_eq!(env("ANTHROPIC_CUSTOM_MODEL_OPTION_NAME").unwrap(), "日常编码");
        let model = env("ANTHROPIC_MODEL").unwrap().to_str().unwrap();
        assert!(model.starts_with("claude-cpx-vscode-"));
        assert_eq!(model, server::vscode_claude_model("group/chat"));
        for key in [
            "ANTHROPIC_CUSTOM_MODEL_OPTION",
            "ANTHROPIC_DEFAULT_HAIKU_MODEL",
            "ANTHROPIC_DEFAULT_SONNET_MODEL",
            "ANTHROPIC_DEFAULT_OPUS_MODEL",
        ] {
            assert_eq!(env(key).unwrap(), model);
            assert_eq!(env(&format!("{key}_NAME")).unwrap(), "日常编码");
        }
        assert_eq!(env("CLAUDE_CODE_ENABLE_GATEWAY_MODEL_DISCOVERY").unwrap(), "1");
    }
}
