//! 「配置体检」命令：本地规则永远可用，AI 深度体检只在用户显式开启后才跑。
//!
//! 一个命令按 `action` 分发，和 `dsh_plugin_commands` / `extension_creator_commands` 一致：
//! 前端只认一条入口，新增动作不用再改 invoke_handler。

use codex_plus_core::config_doctor::{
    self, DoctorSettings, current_source, detect_local_source, report, run_ai_for, run_rules,
    skipped_report,
};
use codex_plus_core::settings::SettingsStore;
use serde_json::{Value, json};

fn status_payload(
    settings: &DoctorSettings,
    revision: &str,
    backend: &codex_plus_core::settings::BackendSettings,
    home: &std::path::Path,
    local: config_doctor::LocalSource,
) -> Value {
    json!({
        "status": "ok",
        "message": "",
        "revision": revision,
        "settings": settings.view(),
        "presets": config_doctor::presets(),
        // 「复用当前供应商」与「本机模型」的可用性：前端据此决定默认选项与提示。
        "sources": { "current": current_source(backend, home), "local": local },
    })
}

fn read_string(payload: &Value, key: &str) -> Option<String> {
    payload.get(key).and_then(Value::as_str).map(str::to_string)
}

/// 自定义 Key 只属于原地址。先清除旧值，再接受用户为新地址明确输入的值。
fn apply_patch(current: &mut DoctorSettings, payload: &Value) {
    if let Some(enabled) = payload.get("enabled").and_then(Value::as_bool) {
        current.enabled = enabled;
    }
    if let Some(base_url) = read_string(payload, "baseUrl") {
        if current.base_url.trim().trim_end_matches('/') != base_url.trim().trim_end_matches('/') {
            current.api_key.clear();
        }
        current.base_url = base_url.trim().to_string();
    }
    if let Some(model) = read_string(payload, "model") {
        current.model = model.trim().to_string();
    }
    if let Some(preset_id) = read_string(payload, "presetId") {
        current.preset_id = preset_id.trim().to_string();
    }
    if let Some(source) = read_string(payload, "source") {
        current.source = source.trim().to_string();
    }
    // 空串表示「清掉 Key」；打码值（含 ***）回传时不覆盖，防止把显示用的掩码写回磁盘。
    if let Some(api_key) = read_string(payload, "apiKey")
        && !api_key.contains("***")
    {
        current.api_key = api_key.trim().to_string();
    }
}

fn read_current(path: &std::path::Path, payload: &Value) -> Result<(DoctorSettings, String), String> {
    let (settings, revision) = config_doctor::load_settings_with_revision(path)
        .map_err(|error| error.to_string())?;
    if payload.get("expectedRevision").and_then(Value::as_str) != Some(revision.as_str()) {
        return Err("AI 体检配置已更新，请重新加载。".into());
    }
    Ok((settings, revision))
}

#[tauri::command]
pub async fn config_doctor_request(action: String, payload: Option<Value>) -> Result<Value, String> {
    let payload = payload.unwrap_or(Value::Null);
    match action.as_str() {
        "status" => {
            let (settings, revision) = config_doctor::load_settings_with_revision(&config_doctor::settings_path())
                .map_err(|error| error.to_string())?;
            // 读设置是同步 IO；本机模型探测是网络请求，两边并行做。
            let backend = tauri::async_runtime::spawn_blocking(|| SettingsStore::default().load())
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or_default();
            let home = codex_plus_core::codex_home::default_codex_home_dir();
            let local = detect_local_source().await;
            Ok(status_payload(&settings, &revision, &backend, &home, local))
        }
        "save" => {
            let path = config_doctor::settings_path();
            let (settings, revision) = tauri::async_runtime::spawn_blocking(move || {
                let (mut settings, revision) = read_current(&path, &payload)?;
                apply_patch(&mut settings, &payload);
                let saved = config_doctor::save_settings_if_current(&path, &settings, &revision)
                    .map_err(|error| error.to_string())?;
                Ok::<_, String>((settings, saved))
            }).await.map_err(|error| error.to_string())??;
            let backend = SettingsStore::default().load().unwrap_or_default();
            let home = codex_plus_core::codex_home::default_codex_home_dir();
            let local = detect_local_source().await;
            Ok(status_payload(&settings, &revision, &backend, &home, local))
        }
        "run" => {
            let use_ai = payload.get("useAi").and_then(Value::as_bool).unwrap_or(false);
            // 读设置 + 跑规则是同步 IO/CPU，扔到 blocking 池，别占住异步 worker。
            let (settings, home, findings) = tauri::async_runtime::spawn_blocking(move || {
                let store = SettingsStore::default();
                let settings = store.load()?;
                let home = codex_plus_core::codex_home::default_codex_home_dir();
                let findings = run_rules(&settings, &home);
                anyhow::Ok((settings, home, findings))
            })
            .await
            .map_err(|error| format!("体检任务异常：{error}"))?
            .map_err(|error| format!("读取设置失败：{error}"))?;

            let ai_settings = if use_ai {
                read_current(&config_doctor::settings_path(), &payload)?.0
            } else {
                config_doctor::load_settings(&config_doctor::settings_path())
            };
            let snapshot = config_doctor::build_snapshot(&settings, &home, &findings);
            let ai = if use_ai {
                run_ai_for(&ai_settings, &snapshot).await
            } else if ai_settings.enabled {
                skipped_report(&ai_settings, "这次只跑了本地规则")
            } else {
                skipped_report(&ai_settings, "AI 体检没开启，只跑了本地规则")
            };
            serde_json::to_value(report(findings, ai)).map_err(|error| error.to_string())
        }
        other => Err(format!("未知的体检动作：{other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn doctor_keys_only_follow_the_saved_endpoint() {
        let mut settings = DoctorSettings {
            base_url: "https://first.test/v1".into(),
            api_key: "fixture-first".into(),
            ..Default::default()
        };
        apply_patch(&mut settings, &json!({"baseUrl": "https://first.test/v1/", "enabled": true}));
        assert_eq!(settings.api_key, "fixture-first");
        apply_patch(&mut settings, &json!({"baseUrl": "https://second.test/v1", "apiKey": "fixt***st"}));
        assert!(settings.api_key.is_empty());
        apply_patch(&mut settings, &json!({"baseUrl": "https://third.test/v1", "apiKey": "fixture-third"}));
        assert_eq!(settings.api_key, "fixture-third");
        apply_patch(&mut settings, &json!({"apiKey": ""}));
        assert!(settings.api_key.is_empty());
        settings.api_key = "fixture-third".into();
        apply_patch(&mut settings, &json!({"baseUrl": "https://third.test/V1"}));
        assert!(settings.api_key.is_empty());
    }

    #[test]
    fn doctor_rejects_unreadable_or_changed_snapshots_and_accepts_a_bom() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join(config_doctor::CONFIG_FILE);
        let (_, initial) = config_doctor::load_settings_with_revision(&path).unwrap();
        let json = json!({"model": "sample", "baseUrl": "http://fixture", "apiKey": "fixture"});
        std::fs::write(&path, format!("\u{feff}{json}")).unwrap();
        assert!(read_current(&path, &json!({"expectedRevision": initial})).is_err());
        let (mut settings, version) = config_doctor::load_settings_with_revision(&path).unwrap();
        apply_patch(&mut settings, &json!({"enabled": true}));
        let saved = config_doctor::save_settings_if_current(&path, &settings, &version).unwrap();
        let (loaded, _) = read_current(&path, &json!({"expectedRevision": saved})).unwrap();
        assert!(loaded.enabled);
        assert_eq!(loaded.api_key, "fixture");
        assert_eq!(loaded.model, "sample");
        assert_eq!(loaded.base_url, "http://fixture");
        assert!(config_doctor::save_settings_if_current(&path, &DoctorSettings::default(), &version).is_err());
        assert_eq!(config_doctor::load_settings(&path), loaded);
        for invalid in [r#"{"presetId":null,"apiKey":"private-marker"}"#, "[]", "{", ""] {
            std::fs::write(&path, invalid).unwrap();
            assert!(config_doctor::load_settings_with_revision(&path).is_err());
            assert!(config_doctor::save_settings(&path, &settings).is_err());
            assert_eq!(std::fs::read_to_string(&path).unwrap(), invalid);
        }
    }
}
