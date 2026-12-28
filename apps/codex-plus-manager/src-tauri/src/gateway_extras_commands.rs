//! 本地服务扩展控制命令：工具输出省 Token 压缩 + OpenTelemetry OTLP 导出。
//!
//! 单命令按 `action` 分发（与 `config_doctor_commands` / `dynamic_route_commands` 一致）：
//! - `"load"`：读取工具输出压缩与 OTLP 导出配置（敏感请求头脱敏）及 OTLP 运行状态；
//! - `"saveToolCompression"`：保存工具输出压缩配置到 `GatewayStore`；
//! - `"previewToolCompression"`：对样本文本执行白名单检查与压缩试跑；
//! - `"saveOtlp"`：合并前端提交的 OTLP 配置（保留脱敏占位符对应的已存凭据）并持久化；
//! - `"loadLanShare"` / `"saveLanShare"` / `"addLanDevice"` / `"removeLanDevice"`：局域网共享（#4011）；
//! - `"testOtlp"`：支持未保存草稿合并凭据后直发一条测试信号，返回连通性与耗时。

use std::time::Instant;

use codex_plus_core::gateway::otlp::{self, OtlpSettings, OtlpTestResult};
use codex_plus_core::gateway::store::GatewayStore;
use codex_plus_core::gateway::tool_compress::{self, ToolOutputCompressionSettings};
use serde_json::{Value, json};

/// 清洗并钳位待保存的工具输出压缩配置。
fn normalize_compression_settings(
    mut settings: ToolOutputCompressionSettings,
) -> ToolOutputCompressionSettings {
    settings.min_chars = settings.effective_min_chars();
    settings.head_lines = settings.effective_head_lines();
    settings.tail_lines = settings.effective_tail_lines();
    settings.allow_tools = settings
        .allow_tools
        .into_iter()
        .map(|tool| tool.trim().to_string())
        .filter(|tool| !tool.is_empty())
        .collect();
    settings
}

/// 从载荷中提取 `ToolOutputCompressionSettings`（兼容包装对象或直接传入配置对象）。
fn parse_compression_settings(payload: &Value) -> Result<ToolOutputCompressionSettings, String> {
    let source = match payload
        .get("toolOutputCompression")
        .or_else(|| payload.get("settings"))
    {
        Some(value) if !value.is_null() => value,
        _ => payload,
    };
    serde_json::from_value::<ToolOutputCompressionSettings>(source.clone())
        .map(normalize_compression_settings)
        .map_err(|error| format!("工具输出压缩配置格式无效：{error}"))
}

/// 从载荷中提取 `OtlpSettings`（兼容 `{ otlp: ... }` 或直接传入配置对象）。
fn parse_otlp_settings(payload: &Value) -> Result<OtlpSettings, String> {
    let source = match payload.get("otlp") {
        Some(value) if !value.is_null() => value,
        _ => payload,
    };
    serde_json::from_value::<OtlpSettings>(source.clone())
        .map_err(|error| format!("OTLP 导出配置格式无效：{error}"))
}

/// 提取 `testOtlp` 的可选草稿补丁；为空时返回 `Ok(None)`，表示直接测试已保存配置。
fn parse_optional_otlp_patch(payload: &Value) -> Result<Option<OtlpSettings>, String> {
    if payload.is_null() {
        return Ok(None);
    }
    if let Some(value) = payload.get("otlp") {
        if value.is_null() {
            return Ok(None);
        }
        return serde_json::from_value::<OtlpSettings>(value.clone())
            .map(Some)
            .map_err(|error| format!("OTLP 测试配置格式无效：{error}"));
    }
    if payload.as_object().is_some_and(|map| !map.is_empty()) {
        return serde_json::from_value::<OtlpSettings>(payload.clone())
            .map(Some)
            .map_err(|error| format!("OTLP 测试配置格式无效：{error}"));
    }
    Ok(None)
}

/// 对样本文本执行白名单校验与压缩预览计算（纯函数，无 IO）。
fn preview_tool_compression(
    text: &str,
    tool_name: Option<&str>,
    cfg: &ToolOutputCompressionSettings,
) -> Value {
    let normalized_tool = tool_name.map(str::trim).filter(|name| !name.is_empty());
    let skipped_by_whitelist = normalized_tool.is_some_and(|name| !cfg.tool_allowed(Some(name)));

    let (compressed_text, strategies) = tool_compress::compress_tool_text(text, cfg);
    let before_chars = text.chars().count();
    let after_chars = compressed_text.chars().count();
    let saved_chars = before_chars.saturating_sub(after_chars);
    let estimated_tokens_saved = if saved_chars > 0 {
        (saved_chars as u64).div_ceil(4)
    } else {
        0
    };

    json!({
        "status": "ok",
        "skippedByWhitelist": skipped_by_whitelist,
        "beforeChars": before_chars,
        "afterChars": after_chars,
        "savedChars": saved_chars,
        "estimatedTokensSaved": estimated_tokens_saved,
        "strategies": strategies,
        "compressedText": compressed_text,
    })
}

/// 局域网共享的读写。新设备的密钥只在添加这一次返回。
fn lan_share_request(action: &str, payload: &Value) -> anyhow::Result<Value> {
    use codex_plus_core::gateway::lan_share;
    let text = |key: &str| payload.get(key).and_then(Value::as_str).unwrap_or_default();
    let mut token = None;
    match action {
        "saveLanShare" => {
            let port = payload.get("port").and_then(Value::as_u64).and_then(|port| u16::try_from(port).ok());
            let port = port.ok_or_else(|| anyhow::anyhow!("端口要在 1024 到 65535 之间"))?;
            let providers = serde_json::from_value(payload.get("providers").cloned().unwrap_or_default())?;
            lan_share::save(payload.get("enabled").and_then(Value::as_bool) == Some(true), port, providers)?;
        }
        "addLanDevice" => token = Some(lan_share::add_device(text("name"))?),
        "removeLanDevice" => lan_share::remove_device(text("id"))?,
        _ => {}
    }
    Ok(json!({ "status": "ok", "lanShare": lan_share::status()?, "token": token }))
}

#[tauri::command]
pub async fn gateway_extras_request(
    action: String,
    payload: Option<Value>,
) -> Result<Value, String> {
    let payload = payload.unwrap_or(Value::Null);
    match action.as_str() {
        "load" => {
            let gw = tauri::async_runtime::spawn_blocking(|| GatewayStore::default().load())
                .await
                .map_err(|error| format!("读取本地服务扩展配置任务异常：{error}"))?
                .map_err(|error| format!("读取本地服务扩展配置失败：{error}"))?;
            Ok(json!({
                "status": "ok",
                "toolOutputCompression": gw.tool_output_compression,
                "defaultAllowTools": tool_compress::DEFAULT_ALLOW_TOOLS,
                "otlp": gw.otlp.masked_for_ui(),
                "otlpStatus": otlp::status(),
            }))
        }
        "saveToolCompression" => {
            let incoming = parse_compression_settings(&payload)?;
            let saved = tauri::async_runtime::spawn_blocking(move || {
                GatewayStore::default().update(|gw| {
                    gw.tool_output_compression = incoming.clone();
                    Ok(())
                })
            })
            .await
            .map_err(|error| format!("保存工具输出压缩配置任务异常：{error}"))?
            .map_err(|error| format!("保存工具输出压缩配置失败：{error}"))?
            .0;
            Ok(json!({
                "status": "ok",
                "toolOutputCompression": saved.tool_output_compression,
            }))
        }
        "previewToolCompression" => {
            let text = payload
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let tool_name = payload
                .get("toolName")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_string);
            let cfg = match payload.get("settings") {
                Some(value) if !value.is_null() => {
                    serde_json::from_value::<ToolOutputCompressionSettings>(value.clone())
                        .map(normalize_compression_settings)
                        .map_err(|error| format!("预览压缩配置格式无效：{error}"))?
                }
                _ => tauri::async_runtime::spawn_blocking(|| GatewayStore::default().load())
                    .await
                    .map_err(|error| format!("读取工具输出压缩配置任务异常：{error}"))?
                    .map_err(|error| format!("读取工具输出压缩配置失败：{error}"))?
                    .tool_output_compression,
            };
            let result = tauri::async_runtime::spawn_blocking(move || {
                preview_tool_compression(&text, tool_name.as_deref(), &cfg)
            })
            .await
            .map_err(|error| format!("工具输出压缩预览任务异常：{error}"))?;
            Ok(result)
        }
        "saveOtlp" => {
            let incoming = parse_otlp_settings(&payload)?;
            let saved = tauri::async_runtime::spawn_blocking(move || {
                GatewayStore::default().update(|gw| {
                    let merged = OtlpSettings::checked_merge_from_ui(&gw.otlp, incoming)?;
                    if merged.enabled && !merged.endpoint.is_empty() {
                        let _ = otlp::traces_url(&merged.endpoint)?;
                    }
                    gw.otlp = merged.clone();
                    Ok(merged)
                })
            })
            .await
            .map_err(|error| format!("保存 OTLP 配置任务异常：{error}"))?
            .map_err(|error| format!("保存 OTLP 配置失败：{error}"))?
            .1;
            Ok(json!({
                "status": "ok",
                "otlp": saved.masked_for_ui(),
                "otlpStatus": otlp::status(),
            }))
        }
        "testOtlp" => {
            let patch = parse_optional_otlp_patch(&payload)?;
            let existing = tauri::async_runtime::spawn_blocking(|| GatewayStore::default().load())
                .await
                .map_err(|error| format!("读取 OTLP 配置任务异常：{error}"))?
                .map_err(|error| format!("读取 OTLP 配置失败：{error}"))?
                .otlp;
            let effective = match patch {
                Some(incoming) => OtlpSettings::checked_merge_from_ui(&existing, incoming)
                    .map_err(|error| error.to_string())?,
                None => existing,
            };
            let started = Instant::now();
            let result = match otlp::test_connection(&effective).await {
                Ok(ok_result) => ok_result,
                Err(error) => OtlpTestResult {
                    ok: false,
                    latency_ms: started.elapsed().as_millis() as u64,
                    traces_sent: false,
                    metrics_sent: false,
                    message: format!("{error:#}"),
                },
            };
            Ok(json!({
                "status": "ok",
                "result": result,
                "otlpStatus": otlp::status(),
            }))
        }
        "loadLanShare" | "saveLanShare" | "addLanDevice" | "removeLanDevice" => {
            tauri::async_runtime::spawn_blocking(move || lan_share_request(&action, &payload))
                .await
                .map_err(|error| format!("局域网共享任务异常：{error}"))?
                .map_err(|error| format!("{error:#}"))
        }
        other => Err(format!("未知的本地服务扩展动作：{other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_compression_clamps_bounds_and_trims_tools() {
        let raw = ToolOutputCompressionSettings {
            enabled: true,
            min_chars: 10,
            head_lines: 1,
            tail_lines: 999,
            allow_tools: vec![" bash ".to_string(), "".to_string(), "  rg\t".to_string()],
            ..ToolOutputCompressionSettings::default()
        };
        let normalized = normalize_compression_settings(raw);
        assert_eq!(normalized.min_chars, 500);
        assert_eq!(normalized.head_lines, 5);
        assert_eq!(normalized.tail_lines, 300);
        assert_eq!(normalized.allow_tools, vec!["bash", "rg"]);
    }

    #[test]
    fn preview_reports_whitelist_skip_and_compression_stats() {
        let cfg = ToolOutputCompressionSettings {
            enabled: true,
            min_chars: 500,
            head_lines: 5,
            tail_lines: 5,
            ..ToolOutputCompressionSettings::default()
        };
        let sample: String = (0..120)
            .map(|idx| format!("\x1b[32mtest case_{idx} ... ok\x1b[0m\n"))
            .collect();

        let allowed = preview_tool_compression(&sample, Some("bash"), &cfg);
        assert_eq!(allowed["status"], "ok");
        assert_eq!(allowed["skippedByWhitelist"], false);
        assert!(allowed["savedChars"].as_u64().unwrap_or(0) > 0);
        assert!(allowed["estimatedTokensSaved"].as_u64().unwrap_or(0) > 0);

        let blocked = preview_tool_compression(&sample, Some("read_file"), &cfg);
        assert_eq!(blocked["skippedByWhitelist"], true);
        assert!(blocked["savedChars"].as_u64().unwrap_or(0) > 0);
    }

    #[test]
    fn rejects_retargeted_otlp_mask_for_save_and_test() {
        const CHILD: &str = "CODEX_PLUS_TEST_OTLP_SETTINGS_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let temp = tempfile::tempdir().unwrap();
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "gateway_extras_commands::tests::rejects_retargeted_otlp_mask_for_save_and_test",
                ])
                .env(CHILD, "1")
                .env("CODEX_PLUS_STATE_DIR", temp.path())
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }
        let receiver = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        receiver.set_nonblocking(true).unwrap();
        let endpoint = format!("http://{}/original", receiver.local_addr().unwrap());
        let call = |action: &str, draft: &Value| {
            tauri::async_runtime::block_on(gateway_extras_request(
                action.into(), Some(json!({ "otlp": draft })),
            ))
        };
        let saved = call("saveOtlp", &json!({
            "enabled": true, "endpoint": endpoint, "timeoutMs": 1000,
            "headers": [{ "key": "Authorization", "value": "synthetic" }],
        })).unwrap();
        let mut draft = saved["otlp"].clone();
        assert_eq!(draft["headers"][0]["value"], otlp::HEADER_SECRET_MASK);
        draft["endpoint"] = json!(format!("http://{}/other", receiver.local_addr().unwrap()));
        for action in ["testOtlp", "saveOtlp"] {
            assert!(call(action, &draft).unwrap_err().contains("重新填写"));
        }
        assert_eq!(receiver.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
        let stored = GatewayStore::default().load().unwrap().otlp;
        assert_eq!(stored.endpoint, endpoint);
        assert_eq!(stored.headers[0].value, "synthetic");
    }

    #[test]
    fn optional_otlp_patch_handles_empty_and_wrapped_payloads() {
        assert!(parse_optional_otlp_patch(&Value::Null).unwrap().is_none());
        assert!(parse_optional_otlp_patch(&json!({})).unwrap().is_none());
        assert!(
            parse_optional_otlp_patch(&json!({ "otlp": null }))
                .unwrap()
                .is_none()
        );
        let parsed = parse_optional_otlp_patch(&json!({
            "otlp": {
                "enabled": true,
                "endpoint": "http://127.0.0.1:4318",
                "serviceName": "my-gw"
            }
        }))
        .unwrap()
        .expect("should parse wrapped otlp patch");
        assert_eq!(parsed.endpoint, "http://127.0.0.1:4318");
        assert_eq!(parsed.service_name, "my-gw");
    }
}
