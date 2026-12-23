//! 「MCP」页里 Codex++ 自带的生图工具（issue #3564）：给出要写进各 Agent 的 MCP 条目，以及本地服务的就绪情况。
//!
//! 按 Agent 启停复用 MCP 页的通用写入（Claude / Grok 走各自的文件），默认不写，用户手动打开（opt-in）。
//! 这里不直接改任何 Agent 的配置；条目里只有启动命令、状态目录和 Agent 身份，没有 token。

use std::collections::BTreeMap;

use anyhow::Context;
use codex_plus_core::gateway::images::ImageGenerationConfig;
use codex_plus_core::gateway::store::GatewayStore;
use codex_plus_core::image_mcp;
use codex_plus_core::tools::ToolId;
use serde_json::{Value, json};

/// 生图 MCP 能写进的 Agent：Codex 自带生图，不需要写 MCP 条目（但可以在生图设置里一起指定模型）。
const AGENTS: [ToolId; 2] = [ToolId::Claude, ToolId::Grok];
/// 生图设置面板里统一管理的 Agent 列表（含 Codex 原生生图与 MCP 接入的 Claude / Grok）。
const MODEL_AGENTS: [ToolId; 3] = [ToolId::Codex, ToolId::Claude, ToolId::Grok];

#[tauri::command]
pub async fn image_mcp_request(
    action: Option<String>,
    bodies: Option<BTreeMap<String, String>>,
    config: Option<ImageGenerationConfig>,
    agent_models: Option<BTreeMap<String, String>>,
    codex_enabled: Option<bool>,
    inline_urls: Option<bool>,
) -> Result<Value, String> {
    let bodies = bodies.unwrap_or_default();
    match action.as_deref().unwrap_or("status") {
        "save" => save(bodies, config, agent_models, codex_enabled, inline_urls).map_err(|error| format!("{error:#}")),
        _ => status(bodies).map_err(|error| format!("{error:#}")),
    }
}

fn save(
    bodies: BTreeMap<String, String>,
    config: Option<ImageGenerationConfig>,
    agent_models: Option<BTreeMap<String, String>>,
    codex_enabled: Option<bool>,
    inline_urls: Option<bool>,
) -> anyhow::Result<Value> {
    let store = GatewayStore::default();
    let codex_image_changed = codex_enabled.is_some()
        || agent_models
            .as_ref()
            .is_some_and(|models| models.contains_key(ToolId::Codex.as_str()));
    let mut codex_bound = false;
    store.update(|gateway| {
        if let Some(enabled) = codex_enabled {
            gateway.codex_image_disabled = !enabled;
            // 迁移旧版由模型下拉写入的关闭值。
            if enabled && gateway.image_model_for(&ToolId::Codex).eq_ignore_ascii_case("off") {
                gateway.image_models.remove("codex");
            }
        }
        if let Some(inline) = inline_urls {
            gateway.image_keep_urls.retain(|id| id != "codex");
            if !inline { gateway.image_keep_urls.push("codex".into()); }
        }
        if let Some(next_config) = config.clone() {
            gateway.image_config = next_config.normalized();
        }
        if let Some(models) = &agent_models {
            for agent in &MODEL_AGENTS {
                if let Some(raw) = models.get(agent.as_str()) {
                    let trimmed = raw.trim();
                    if trimmed.is_empty() {
                        gateway.image_models.remove(agent.as_str());
                    } else {
                        gateway
                            .image_models
                            .insert(agent.as_str().to_string(), trimmed.to_string());
                    }
                }
            }
        }
        codex_bound = gateway
            .binding(&ToolId::Codex)
            .is_some_and(|binding| binding.enabled);
        Ok(())
    })?;
    if codex_image_changed && codex_bound {
        // 与旧版 `save_gateway_image_model` 对齐：修改 Codex 生图启停或模型后立即同步
        // `~/.codex/config.toml` 的 `x-openai-actor-authorization` 占位头，避免会话内 `image_gen` 工具消失。
        codex_plus_core::gateway::apply::refresh_enabled_coalesced_wait(
            &crate::gateway_commands::context(),
        )
        .context("生图设置已保存，但应用 Codex 配置失败")?;
    }
    status(bodies)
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
    let with_ext = gateway.with_extension_providers();
    let options = codex_plus_core::gateway::images::options(&with_ext);
    let mut models: Vec<String> = Vec::new();
    for option in &options {
        if !models.contains(&option.model) {
            models.push(option.model.clone());
        }
    }
    let mut agent_models = serde_json::Map::new();
    for agent in &MODEL_AGENTS {
        agent_models.insert(
            agent.as_str().to_string(),
            Value::String(with_ext.image_models.get(agent.as_str()).cloned().unwrap_or_default()),
        );
    }
    let auto_choice = codex_plus_core::gateway::images::auto_choice(&with_ext)
        .map(|choice| format!("{} / {}", choice.provider_name, choice.model))
        .unwrap_or_default();
    Ok(json!({
        "serverId": image_mcp::SERVER_ID,
        "tomlBodies": entries,
        "staleAgents": stale,
        "gatewayReady": ready,
        "imageModels": models,
        "outputDir": image_mcp::configured_output_dir(&with_ext).to_string_lossy(),
        "defaultOutputDir": image_mcp::default_output_dir().to_string_lossy(),
        "config": with_ext.image_config,
        "imageOptions": options,
        "agentModels": agent_models,
        "codexEnabled": !with_ext.image_model_for(&ToolId::Codex).eq_ignore_ascii_case("off"),
        "inlineUrls": with_ext.inline_image_urls_for(&ToolId::Codex),
        "autoChoice": auto_choice,
    }))
}
