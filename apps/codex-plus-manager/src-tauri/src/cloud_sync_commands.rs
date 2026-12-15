//! WebDAV / S3 端到端加密云同步命令。
//!
//! 统一通过单条 `cloud_sync_request` 按 `action` 分发，前端只认一条入口，
//! 密钥在返回给界面前打码，保存或临时测试时通过 `CloudSyncConfig::merge_from_ui` 保留已有密钥。

use codex_plus_core::cloud_sync::{self, CloudSyncConfig, CloudSyncScope};
use codex_plus_core::settings::SettingsStore;
use serde_json::{Value, json};

async fn load_config_blocking() -> Result<CloudSyncConfig, String> {
    tauri::async_runtime::spawn_blocking(cloud_sync::load_config)
        .await
        .map_err(|error| format!("读取云同步配置任务异常：{error}"))?
        .map_err(|error| format!("{error:#}"))
}

async fn save_config_blocking(config: CloudSyncConfig) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || cloud_sync::save_config(&config))
        .await
        .map_err(|error| format!("保存云同步配置任务异常：{error}"))?
        .map_err(|error| format!("{error:#}"))
}

fn parse_config_from_payload(payload: &Value) -> Result<CloudSyncConfig, String> {
    let raw = payload.get("config").unwrap_or(payload);
    serde_json::from_value(raw.clone()).map_err(|error| format!("云同步配置格式无效：{error}"))
}

fn parse_optional_config(payload: &Value) -> Result<Option<CloudSyncConfig>, String> {
    match payload.get("config") {
        None | Some(Value::Null) => Ok(None),
        Some(raw) => serde_json::from_value(raw.clone())
            .map(Some)
            .map_err(|error| format!("云同步配置格式无效：{error}")),
    }
}

fn parse_optional_scope(payload: &Value) -> Result<Option<CloudSyncScope>, String> {
    match payload.get("scope") {
        None | Some(Value::Null) => Ok(None),
        Some(raw) => serde_json::from_value(raw.clone())
            .map(Some)
            .map_err(|error| format!("同步范围格式无效：{error}")),
    }
}

fn read_passphrase(payload: &Value) -> Result<String, String> {
    let passphrase = payload
        .get("passphrase")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    if passphrase.is_empty() {
        return Err("请输入同步加密口令。".to_string());
    }
    Ok(passphrase)
}

async fn resolve_effective_config(payload: &Value) -> Result<CloudSyncConfig, String> {
    let mut existing = load_config_blocking().await?;
    existing.ensure_device_identity();
    if let Some(incoming) = parse_optional_config(payload)? {
        let mut merged = CloudSyncConfig::checked_merge_from_ui(&existing, incoming).map_err(|err| err.to_string())?;
        merged.ensure_device_identity();
        Ok(merged)
    } else {
        Ok(existing)
    }
}

fn config_payload(cfg: &CloudSyncConfig) -> Value {
    json!({
        "status": "ok",
        "config": cfg.masked_for_ui(),
        "hasWebdavPassword": cfg.has_webdav_password(),
        "hasS3Secret": cfg.has_s3_secret(),
    })
}

/// 拉取恢复后刷新与本地设置 / 网关相关的运行期状态。
fn refresh_after_restore() {
    crate::gateway_commands::notify_settings_changed();
    crate::gateway_commands::refresh_after_codex_profiles_changed();
    crate::lightweight::refresh_from_disk();
    if let Ok(settings) = SettingsStore::default().load() {
        codex_plus_launcher::sync_usage_history_capture();
        crate::auto_takeover::apply_enabled(settings.codex_app_auto_takeover);
        crate::claude_auto_takeover::apply_enabled(settings.claude_app_auto_takeover);
        codex_plus_core::launcher::set_http_body_limit_bytes(
            settings.helper_max_request_body_bytes(),
        );
    }
}

#[tauri::command]
pub async fn cloud_sync_request(app: tauri::AppHandle, action: String, payload: Option<Value>) -> Result<Value, String> {
    let payload = payload.unwrap_or(Value::Null);
    match action.as_str() {
        "load" => {
            let mut cfg = load_config_blocking().await?;
            cfg.ensure_device_identity();
            Ok(config_payload(&cfg))
        }
        "save" => {
            let existing = load_config_blocking().await?;
            let incoming = parse_config_from_payload(&payload)?;
            let mut merged = CloudSyncConfig::checked_merge_from_ui(&existing, incoming).map_err(|err| err.to_string())?;
            merged.ensure_device_identity();
            save_config_blocking(merged.clone()).await?;
            Ok(config_payload(&merged))
        }
        "test" => {
            let effective = resolve_effective_config(&payload).await?;
            let result = cloud_sync::test_connection(&effective)
                .await
                .map_err(|error| format!("{error:#}"))?;
            Ok(json!({
                "status": "ok",
                "result": result,
            }))
        }
        "listSkillResources" => {
            let resources = tauri::async_runtime::spawn_blocking(|| {
                let manager = crate::commands::default_skills_manager().map_err(|_| "读取本机 Skill 清单失败")?;
                let entries = manager.try_local_inventory().map_err(|_| "读取本机 Skill 清单失败")?;
                Ok::<_, &str>(cloud_sync::skill_candidates(&entries, &manager.list_repos()))
            }).await.map_err(|_| "读取本机 Skill 清单失败")??;
            Ok(json!({"resources": resources}))
        }
        "checkResource" | "previewResource" => {
            use codex_plus_core::resource_import_link as imports;
            use tauri::Emitter;
            let link = payload.get("link").and_then(Value::as_str).unwrap_or("");
            if action == "previewResource" {
                cloud_sync::stage_resource_preview_at(&imports::default_pending_resource_import_path(), link)
                    .map_err(|err| err.to_string())?;
                app.emit(crate::PENDING_IMPORT_CHANGED_EVENT, ()).map_err(|err| err.to_string())?;
                return Ok(json!({"status": "ok"}));
            }
            let resource = cloud_sync::checked_resource(link).map_err(|err| err.to_string())?;
            Ok(json!(resource))
        }
        "readResources" => {
            let passphrase = read_passphrase(&payload)?;
            let cfg = resolve_effective_config(&payload).await?;
            let digest = payload.get("previewSha256").and_then(Value::as_str)
                .ok_or_else(|| "请先预览云端快照。".to_string())?;
            let resources = cloud_sync::read_resources(&cfg, &passphrase, digest)
                .await.map_err(|err| format!("{err:#}"))?;
            Ok(json!({"resources": resources}))
        }
        "push" => {
            let passphrase = read_passphrase(&payload)?;
            let mut cfg = resolve_effective_config(&payload).await?;
            // 不能用后端刚载入的新摘要替过期面板确认覆盖。
            if let Some(digest) = cfg.last_remote_sha256.as_deref()
                && payload.get("replaceSha256").and_then(Value::as_str) != Some(digest)
            {
                return Err("本机同步记录已更新，请重新打开云同步面板并确认上传。".into());
            }
            let links: Vec<String> = serde_json::from_value(payload.get("resourceLinks").cloned().unwrap_or(json!([])))
                .map_err(|_| "资源链接列表无效".to_string())?;
            let result = cloud_sync::push(&mut cfg, &passphrase, &links)
                .await
                .map_err(|error| format!("{error:#}"))?;
            Ok(json!({
                "status": "ok",
                "result": result,
                "config": cfg.masked_for_ui(),
                "hasWebdavPassword": cfg.has_webdav_password(),
                "hasS3Secret": cfg.has_s3_secret(),
            }))
        }
        "previewPull" => {
            let passphrase = read_passphrase(&payload)?;
            let effective = resolve_effective_config(&payload).await?;
            let preview = cloud_sync::preview_pull(&effective, &passphrase)
                .await
                .map_err(|error| format!("{error:#}"))?;
            Ok(json!({
                "status": "ok",
                "preview": preview,
            }))
        }
        "pull" => {
            let passphrase = read_passphrase(&payload)?;
            let mut cfg = resolve_effective_config(&payload).await?;
            let scope = parse_optional_scope(&payload)?;
            let preview_sha256 = payload.get("previewSha256").and_then(Value::as_str)
                .ok_or_else(|| "恢复前请先预览云端快照。".to_string())?;
            let result = cloud_sync::pull(&mut cfg, &passphrase, scope.as_ref(), preview_sha256)
                .await
                .map_err(|error| format!("{error:#}"))?;
            let _ = tauri::async_runtime::spawn_blocking(refresh_after_restore).await;
            Ok(json!({
                "status": "ok",
                "result": result,
                "config": cfg.masked_for_ui(),
                "hasWebdavPassword": cfg.has_webdav_password(),
                "hasS3Secret": cfg.has_s3_secret(),
            }))
        }
        other => Err(format!("未知的云同步动作：{other}")),
    }
}
