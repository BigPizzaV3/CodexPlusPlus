//! 全局系统提示词预设管理（Feature 5）Tauri 命令。
//!
//! 统一走单命令 `prompt_presets_request(action, payload)` 分发，与 `config_doctor_commands` 一致：
//! - `"load"`：读取所有预设与全部目标 Agent 的全局提示词文件状态；
//! - `"upsert"`：新建或更新预设（仅写 `prompt-presets.json`，绝不触碰任何 Agent 文件）；
//! - `"delete"`：删除预设并清理激活映射（仅写 `prompt-presets.json`，绝不触碰任何 Agent 文件）；
//! - `"apply"`：将指定预设写入目标 Agent 的托管区块，或传空清除托管区块（改写前自动备份）；
//! - `"importFromAgent"`：将目标 Agent 现有用户正文导入为新预设（不修改原文件）；
//! - `"buildShareLink"`：生成 `codexplusplus://v1/import/prompt?...` 一键导入链接。

use codex_plus_core::prompt_presets::{
    self, PromptPreset, PromptPresetInput, PromptPresetsPayload, PromptTargetAgent,
};
use codex_plus_core::resource_import_link;
use serde_json::{Value, json};

fn read_trimmed_string(payload: &Value, key: &str) -> Option<String> {
    payload
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn parse_target_agent(payload: &Value) -> Result<PromptTargetAgent, String> {
    let raw = read_trimmed_string(payload, "agent")
        .ok_or_else(|| "缺少目标 Agent 标识（agent）".to_string())?;
    PromptTargetAgent::from_id(&raw).ok_or_else(|| format!("不支持的目标 Agent：{raw}"))
}

fn read_string_list(payload: &Value, key: &str) -> Vec<String> {
    payload
        .get(key)
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn load_state() -> Result<PromptPresetsPayload, String> {
    prompt_presets::load_payload().map_err(|error| error.to_string())
}

fn expected_preset(payload: &Value, id: Option<&str>) -> Result<Option<PromptPreset>, String> {
    let Some(id) = id else { return Ok(None) };
    let expected = payload.get("expectedPreset")
        .and_then(|value| serde_json::from_value::<PromptPreset>(value.clone()).ok())
        .filter(|item| item.id == id)
        .ok_or_else(|| "请重新加载提示词预设后再操作".to_owned())?;
    Ok(Some(expected))
}

fn dispatch_prompt_presets_action(action: &str, payload: Value) -> Result<Value, String> {
    match action {
        "load" => {
            let state = load_state()?;
            Ok(json!({
                "status": "ok",
                "presets": state.presets,
                "agents": state.agents,
            }))
        }
        "upsert" => {
            let expected = expected_preset(&payload, read_trimmed_string(&payload, "id").as_deref())?;
            let input: PromptPresetInput = serde_json::from_value(payload)
                .map_err(|error| format!("系统提示词预设参数无效：{error}"))?;
            // 仅读写 prompt-presets.json，不触碰任何 Agent 文件。
            let preset = prompt_presets::upsert_preset_if_current_at(
                &prompt_presets::default_prompt_presets_path(), input, expected.as_ref(),
            ).map_err(|error| error.to_string())?;
            let state = load_state()?;
            Ok(json!({
                "status": "ok",
                "preset": preset,
                "presets": state.presets,
                "agents": state.agents,
            }))
        }
        "delete" => {
            let id = read_trimmed_string(&payload, "id")
                .ok_or_else(|| "缺少要删除的预设 ID（id）".to_string())?;
            // 仅读写 prompt-presets.json，不触碰任何 Agent 文件。
            let expected = expected_preset(&payload, Some(&id))?;
            let deleted = prompt_presets::delete_preset_if_current_at(
                &prompt_presets::default_prompt_presets_path(), &id, expected.as_ref(),
            ).map_err(|error| error.to_string())?;
            let state = load_state()?;
            Ok(json!({
                "status": "ok",
                "deleted": deleted,
                "presets": state.presets,
                "agents": state.agents,
            }))
        }
        "apply" => {
            let target = parse_target_agent(&payload)?;
            let preset_id = read_trimmed_string(&payload, "presetId");
            let expected = expected_preset(&payload, preset_id.as_deref())?;
            let agent_status = prompt_presets::apply_preset_if_current_at(
                target, &target.resolve_path(), &prompt_presets::default_prompt_presets_path(),
                preset_id.as_deref(), expected.as_ref(),
            ).map_err(|error| error.to_string())?;
            let state = load_state()?;
            Ok(json!({
                "status": "ok",
                "agentStatus": agent_status,
                "presets": state.presets,
                "agents": state.agents,
            }))
        }
        "importFromAgent" => {
            let target = parse_target_agent(&payload)?;
            let name = read_trimmed_string(&payload, "name");
            let preset = prompt_presets::import_agent_prompt_as_preset(target, name.as_deref())
                .map_err(|error| error.to_string())?;
            let state = load_state()?;
            Ok(json!({
                "status": "ok",
                "preset": preset,
                "presets": state.presets,
                "agents": state.agents,
            }))
        }
        "buildShareLink" => {
            let id = read_trimmed_string(&payload, "id")
                .ok_or_else(|| "缺少要生成分享链接的预设 ID（id）".to_string())?;
            let agents = read_string_list(&payload, "agents");
            let expected = expected_preset(&payload, Some(&id))?;
            let store = prompt_presets::load_store().map_err(|error| error.to_string())?;
            let preset = store
                .presets
                .into_iter()
                .find(|item| item.id == id)
                .ok_or_else(|| format!("未找到系统提示词预设：{id}"))?;
            if expected.as_ref() != Some(&preset) {
                return Err("预设已更改，请核对最新内容后再分享".into());
            }
            if preset.content.trim().is_empty() {
                return Err(format!("预设「{}」内容为空，无法生成一键导入链接", preset.name));
            }
            let url = resource_import_link::build_prompt_import_url(
                &preset.name,
                &preset.description,
                &preset.content,
                &preset.tags,
                &agents,
            );
            Ok(json!({
                "status": "ok",
                "url": url,
            }))
        }
        other => Err(format!("未知的系统提示词操作：{other}")),
    }
}

#[tauri::command]
pub async fn prompt_presets_request(
    action: String,
    payload: Option<Value>,
) -> Result<Value, String> {
    let payload = payload.unwrap_or(Value::Null);
    tauri::async_runtime::spawn_blocking(move || dispatch_prompt_presets_action(&action, payload))
        .await
        .map_err(|error| format!("系统提示词任务异常：{error}"))?
}
