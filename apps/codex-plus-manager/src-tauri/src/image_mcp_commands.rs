//! 「MCP」页里 Codex++ 自带的生图工具（issue #3564）：给出要写进各 Agent 的 MCP 条目，以及本地服务的就绪情况。
//!
//! 按 Agent 启停复用 MCP 页的通用写入（Claude / Grok 走各自的文件），默认不写，用户手动打开（opt-in）。
//! 这里不直接改任何 Agent 的配置；条目里只有启动命令、状态目录和 Agent 身份，没有 token。

use std::collections::BTreeMap;

use anyhow::Context;
use codex_plus_core::gateway::store::GatewayStore;
use codex_plus_core::image_mcp;
use codex_plus_core::tools::ToolId;
use serde_json::{Value, json};

/// 生图 MCP 能写进的 Agent：Codex 自带生图，不需要。
const AGENTS: [ToolId; 2] = [ToolId::Claude, ToolId::Grok];

#[tauri::command]
pub async fn image_mcp_request(bodies: Option<BTreeMap<String, String>>) -> Result<Value, String> {
    status(bodies.unwrap_or_default()).map_err(|error| format!("{error:#}"))
}

fn status(bodies: BTreeMap<String, String>) -> anyhow::Result<Value> {
    let state_dir = codex_plus_core::paths::default_app_state_dir();
    let executable = std::env::current_exe().context("无法定位 Codex++ 程序")?;
    let mut entries = serde_json::Map::new();
    for agent in &AGENTS {
        entries.insert(
            agent.as_str().to_string(),
            Value::String(image_mcp::mcp_toml_body(&executable, &state_dir, agent)?),
        );
    }
    // 各 Agent 里已有的条目若不再指向当前程序（应用挪了位置），界面提示更新。
    let stale: Vec<&String> = bodies
        .iter()
        .filter(|(agent, body)| {
            let agent = ToolId::parse(agent);
            AGENTS.contains(&agent) && !image_mcp::entry_is_current(body, &executable, &state_dir, &agent)
        })
        .map(|(agent, _)| agent)
        .collect();
    let gateway = GatewayStore::default().load().unwrap_or_default();
    let ready = gateway.bindings.values().any(|binding| binding.enabled && !binding.token.trim().is_empty());
    let mut models: Vec<String> = Vec::new();
    for option in codex_plus_core::gateway::images::options(&gateway.with_extension_providers()) {
        if !models.contains(&option.model) {
            models.push(option.model);
        }
    }
    Ok(json!({
        "serverId": image_mcp::SERVER_ID,
        "tomlBodies": entries,
        "staleAgents": stale,
        "gatewayReady": ready,
        "imageModels": models,
        "outputDir": image_mcp::default_output_dir().to_string_lossy(),
    }))
}
