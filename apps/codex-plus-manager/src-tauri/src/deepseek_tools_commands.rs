//! 「MCP 与 Skills」里的 DeepSeek 工具：保存 Key 与开放的能力，给出要写进各 Agent 的 MCP 条目。
//!
//! 按 Agent 启停复用 MCP 页的通用写入（Codex 走公共配置，Claude / Grok 走各自的文件），
//! 这里不直接改任何 Agent 的配置。Key 只存在状态目录的私有文件里，返回给界面的只有末四位。

use std::collections::BTreeMap;

use anyhow::{Context, bail};
use codex_plus_core::deepseek_tools;
use serde_json::{Value, json};

#[tauri::command]
pub async fn deepseek_tools_request(
    action: String,
    api_key: Option<String>,
    search: Option<bool>,
    fetch: Option<bool>,
    bodies: Option<BTreeMap<String, String>>,
) -> Result<Value, String> {
    run(action, api_key, search, fetch, bodies.unwrap_or_default())
        .await
        .map_err(|error| format!("{error:#}"))
}

async fn run(
    action: String,
    api_key: Option<String>,
    search: Option<bool>,
    fetch: Option<bool>,
    bodies: BTreeMap<String, String>,
) -> anyhow::Result<Value> {
    let state_dir = codex_plus_core::paths::default_app_state_dir();
    let executable = std::env::current_exe().context("无法定位 Codex++ 程序")?;
    let mut verified = Value::Null;
    match action.as_str() {
        "status" => {}
        "save" => {
            deepseek_tools::update_config(&state_dir, api_key.as_deref(), search, fetch)?;
        }
        // 测试 Key：传了新 Key 就测新的（不保存），否则测已保存的。计费一次搜索。
        "verify" => {
            let key = match api_key.as_deref().map(str::trim).filter(|key| !key.is_empty()) {
                Some(key) => key.to_string(),
                None => deepseek_tools::load_config(&state_dir)?.api_key,
            };
            if key.trim().is_empty() {
                bail!("还没有填写 DeepSeek Key");
            }
            let count = deepseek_tools::verify_key(&key).await?;
            verified = json!({ "results": count });
        }
        _ => bail!("不支持的 DeepSeek 工具操作"),
    }
    let config = deepseek_tools::load_config(&state_dir)?;
    // 各 Agent 里已有的条目若不再指向当前程序（应用挪了位置），界面提示更新。
    let stale: Vec<&String> = bodies
        .iter()
        .filter(|(_, body)| !deepseek_tools::entry_is_current(body, &executable, &state_dir))
        .map(|(agent, _)| agent)
        .collect();
    Ok(json!({
        "config": config.view(),
        "serverId": deepseek_tools::SERVER_ID,
        "tomlBody": deepseek_tools::mcp_toml_body(&executable, &state_dir)?,
        "staleAgents": stale,
        "verified": verified,
    }))
}
