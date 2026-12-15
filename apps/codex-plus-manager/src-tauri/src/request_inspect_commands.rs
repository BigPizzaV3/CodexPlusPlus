//! 网关请求报文抓包与一键重放命令。
//!
//! 采用单入口 `action` 分发（与 `config_doctor_commands` 一致）：
//! - `status`：返回当前抓包开关与内存已采集条数；
//! - `setEnabled`：持久化开关到 `gateway.json` 并同步到内存原子标志；
//! - `listIds`：返回内存中已有报文快照的请求 ID 列表；
//! - `getCapture`：按请求 ID 读取四阶段报文快照；
//! - `clear`：清空内存环形缓冲区；
//! - `replay`：支持经本地网关端到端重放（`gateway`）或直连指定共享供应商对比（`direct`）。

use codex_plus_core::gateway::capture;
use codex_plus_core::gateway::store::GatewayStore;
use codex_plus_core::resident_helper::resident_helper_port;
use codex_plus_core::settings::SettingsStore;
use codex_plus_core::tools::ToolId;
use serde_json::{Value, json};

fn read_string(payload: &Value, key: &str) -> Option<String> {
    payload.get(key).and_then(Value::as_str).map(str::to_string)
}

fn read_non_empty_string(payload: &Value, key: &str) -> Option<String> {
    read_string(payload, key)
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

#[tauri::command]
pub async fn request_inspect_request(
    action: String,
    payload: Option<Value>,
) -> Result<Value, String> {
    let payload = payload.unwrap_or(Value::Null);
    match action.as_str() {
        "status" => Ok(json!({
            "status": "ok",
            "enabled": capture::is_enabled(),
            "count": capture::captured_ids().len(),
        })),
        "setEnabled" => {
            let enabled = payload
                .get("enabled")
                .and_then(Value::as_bool)
                .ok_or_else(|| "缺少 enabled 参数".to_string())?;
            tauri::async_runtime::spawn_blocking(move || {
                GatewayStore::default().update(|gw| {
                    gw.body_capture = enabled;
                    Ok(())
                })
            })
            .await
            .map_err(|error| format!("保存报文抓包开关异常：{error}"))?
            .map_err(|error| format!("保存报文抓包开关失败：{error:#}"))?;
            Ok(json!({
                "status": "ok",
                "enabled": enabled,
            }))
        }
        "listIds" => {
            let mut ids: Vec<String> = capture::captured_ids().into_iter().collect();
            ids.sort();
            Ok(json!({
                "status": "ok",
                "ids": ids,
            }))
        }
        "getCapture" => {
            let id = read_non_empty_string(&payload, "id")
                .ok_or_else(|| "缺少请求 ID 参数".to_string())?;
            Ok(json!({
                "status": "ok",
                "capture": capture::get_capture(&id),
            }))
        }
        "clear" => {
            capture::clear();
            Ok(json!({
                "status": "ok",
            }))
        }
        "replay" => {
            let id = read_non_empty_string(&payload, "id")
                .ok_or_else(|| "缺少请求 ID 参数".to_string())?;
            let capture = capture::get_capture(&id).ok_or_else(|| {
                "找不到这条请求的抓包报文（可能已被清理或超出缓存条数）".to_string()
            })?;
            let mode = read_non_empty_string(&payload, "mode")
                .unwrap_or_else(|| "gateway".to_string());
            let override_body = read_string(&payload, "overrideBody");

            let result = match mode.as_str() {
                "gateway" => {
                    let port = resident_helper_port()
                        .ok_or_else(|| "本地服务当前未运行，无法经网关重放".to_string())?;
                    let gateway =
                        tauri::async_runtime::spawn_blocking(|| GatewayStore::default().load())
                            .await
                            .map_err(|error| format!("读取网关配置异常：{error}"))?
                            .map_err(|error| format!("读取网关配置失败：{error:#}"))?;
                    let tool_id = ToolId::parse(&capture.agent);
                    let token = match gateway.active_binding(&tool_id) {
                        Some(binding) => binding.token.clone(),
                        None if capture.path.trim().starts_with("/gw/") => {
                            return Err(format!(
                                "未找到 {} 的已启用网关绑定，无法经网关重放",
                                tool_id.as_str()
                            ));
                        }
                        None => gateway
                            .binding(&tool_id)
                            .map(|binding| binding.token.clone())
                            .unwrap_or_default(),
                    };
                    let base_origin = format!("http://127.0.0.1:{port}");
                    capture::replay_via_gateway_url(
                        &base_origin,
                        &capture,
                        &token,
                        override_body.as_deref(),
                    )
                    .await
                    .map_err(|error| format!("{error:#}"))?
                }
                "direct" => {
                    let relay_id = read_non_empty_string(&payload, "relayId")
                        .or_else(|| {
                            let captured = capture.relay_id.trim();
                            (!captured.is_empty()).then(|| captured.to_string())
                        })
                        .ok_or_else(|| "请选择要直连对比的供应商".to_string())?;
                    let upstream_model =
                        read_non_empty_string(&payload, "upstreamModel").unwrap_or_default();
                    let (settings, gateway) = tauri::async_runtime::spawn_blocking(|| {
                        let settings = SettingsStore::default().load().unwrap_or_default();
                        let gateway = GatewayStore::default().load()?.with_extension_providers();
                        anyhow::Ok((settings, gateway))
                    })
                    .await
                    .map_err(|error| format!("读取配置异常：{error}"))?
                    .map_err(|error| format!("读取网关配置失败：{error:#}"))?;
                    capture::replay_direct_to_provider(
                        &settings,
                        &gateway,
                        &capture,
                        &relay_id,
                        &upstream_model,
                        override_body.as_deref(),
                    )
                    .await
                    .map_err(|error| format!("{error:#}"))?
                }
                other => return Err(format!("不支持的重放模式：{other}")),
            };

            Ok(json!({
                "status": "ok",
                "result": result,
            }))
        }
        other => Err(format!("未知的报文检查动作：{other}")),
    }
}
