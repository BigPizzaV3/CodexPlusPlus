//! 共享的 Agent 路径清单及 MCP 命令。Codex 一列仍走公共配置。

use serde::Serialize;

use codex_plus_core::agent_mcp::{self, AgentMcpConfig, McpAgent};
use codex_plus_core::management_agents::{self, AgentPaths, ManagementAgent};

use crate::commands::{CommandResult, failed, ok};

#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentMcpPayload {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub config: Option<AgentMcpConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backup_path: Option<String>,
}

fn detected_agents(agents: Vec<ManagementAgent>) -> Vec<ManagementAgent> {
    management_agents::with_detection(
        agents,
        &crate::gateway_commands::cached_installed_generic_agents(),
    )
}

#[tauri::command]
pub async fn list_management_agents() -> Result<Vec<ManagementAgent>, String> {
    tauri::async_runtime::spawn_blocking(|| management_agents::list().map(detected_agents))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|error| format!("{error:#}"))
}

#[tauri::command]
pub async fn save_management_agent_paths(
    window: tauri::WebviewWindow,
    paths: Vec<AgentPaths>,
) -> Result<Vec<ManagementAgent>, String> {
    if window.label() != crate::MAIN_WINDOW_LABEL {
        return Err("请从管理器主窗口操作。".into());
    }
    tauri::async_runtime::spawn_blocking(move || {
        management_agents::save(paths).map(detected_agents)
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|error| format!("{error:#}"))
}

/// 读一个 Agent 的用户级 MCP 服务器，统一成 Codex 规范的 TOML 表体。
#[tauri::command]
pub async fn load_agent_mcp(agent: String) -> Result<CommandResult<AgentMcpPayload>, String> {
    let result = tauri::async_runtime::spawn_blocking(move || {
        McpAgent::resolve(&agent).and_then(|(agent, path, name)| {
            agent_mcp::load_at(agent, &path).map(|config| (name, config))
        })
    })
    .await
    .map_err(|e| e.to_string())?;
    Ok(match result {
        Ok((name, config)) => ok(
            &format!("已读取 {name} 的 MCP 配置。"),
            AgentMcpPayload {
                config: Some(config),
                backup_path: None,
            },
        ),
        Err(error) => failed(
            &format!("读取 MCP 配置失败：{error:#}"),
            AgentMcpPayload::default(),
        ),
    })
}

/// 写入或移除一条 MCP 服务器。单独切换启停时由后端直接修改该 Agent 的原生条目。
#[tauri::command]
pub async fn save_agent_mcp(
    window: tauri::WebviewWindow,
    agent: String,
    id: String,
    toml_body: Option<String>,
    config_path: String,
    enabled: Option<bool>,
    toggle_only: Option<bool>,
    create_only: Option<bool>,
) -> Result<CommandResult<AgentMcpPayload>, String> {
    if window.label() != crate::MAIN_WINDOW_LABEL {
        return Err("请从管理器主窗口操作。".into());
    }
    let writing = toml_body.is_some();
    let server = id.clone();
    let result = tauri::async_runtime::spawn_blocking(move || {
        let _paths = management_agents::lock_paths()?;
        let (agent, path, name) = McpAgent::resolve(&agent)?;
        anyhow::ensure!(
            path == std::path::Path::new(&config_path),
            "配置位置已更改，请刷新后重试。"
        );
        let write = || {
            if toggle_only == Some(true) {
                let enabled = enabled.ok_or_else(|| anyhow::anyhow!("缺少 MCP 启停状态"))?;
                return agent_mcp::set_enabled_at(agent, &path, &id, enabled);
            }
            let mut change = agent_mcp::McpUpdate::read_at(agent, &path)?;
            if let Some(mut body) = toml_body {
                if let Some(enabled) = enabled {
                    body = codex_plus_core::mcp_config::set_mcp_body_enabled(&body, enabled)?;
                }
                change.set_from_editor(&id, &body, create_only == Some(true))?;
            } else {
                change.set(&id, None)?;
            }
            change.commit()
        };
        let outcome = write();
        let config = agent_mcp::load_at(agent, &path);
        match outcome {
            Ok(backup) => Ok::<_, anyhow::Error>((name, Ok(backup), Some(config?))),
            Err(error) => Ok((name, Err(error), config.ok())),
        }
    })
    .await
    .map_err(|e| e.to_string())?;
    Ok(match result {
        Ok((name, Ok(backup), config)) => {
            let message = if toggle_only == Some(true) && enabled == Some(false) {
                format!("已在 {name} 停用 {server}。")
            } else if writing || toggle_only == Some(true) {
                format!("已把 {server} 写入 {name}。")
            } else {
                format!("已从 {name} 移除 {server}。")
            };
            ok(
                &message,
                AgentMcpPayload {
                    config,
                    backup_path: backup.map(|path| path.to_string_lossy().into_owned()),
                },
            )
        }
        Ok((_, Err(error), config)) => failed(
            &format!("保存 MCP 配置失败：{error:#}"),
            AgentMcpPayload {
                config,
                backup_path: None,
            },
        ),
        Err(error) => failed(
            &format!("保存 MCP 配置失败：{error:#}"),
            AgentMcpPayload::default(),
        ),
    })
}
