//! 「工作位置：WSL」配置同步（#3235）的管理器命令。和 `config_doctor_request` 一样一条入口按 `action` 分发：
//! - `status`：开关、发行版、已安装的发行版、上次同步结果；
//! - `save`：改开关 / 发行版（`{ enabled?, distro? }`），开着时立即同步一次；
//! - `run`：立即同步。
//!
//! 同步本身在 `codex_plus_core::wsl_sync`；wsl.exe 调用和跨文件系统写入都是阻塞 IO，放到阻塞线程里做。

use codex_plus_core::settings::SettingsStore;
use codex_plus_core::wsl_sync;
use serde_json::{Value, json};

fn status_with(distros: Vec<String>, sync: Option<Result<wsl_sync::WslSyncReport, String>>) -> Value {
    let mut status = wsl_sync::status_view();
    status["distros"] = json!(distros);
    if let Some(result) = sync {
        status["sync"] = match result {
            Ok(report) => json!({ "ok": true, "report": report }),
            Err(error) => json!({ "ok": false, "error": error }),
        };
    }
    status
}

fn run_sync() -> Result<wsl_sync::WslSyncReport, String> {
    let home = codex_plus_core::codex_home::default_codex_home_dir();
    wsl_sync::sync_now(&home).map_err(|error| format!("{error:#}"))
}

fn blocking<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> impl std::future::Future<Output = Result<T, String>> {
    let task = tauri::async_runtime::spawn_blocking(work);
    async move { task.await.map_err(|error| error.to_string()) }
}

#[tauri::command]
pub async fn codex_wsl_sync_request(action: String, payload: Option<Value>) -> Result<Value, String> {
    let payload = payload.unwrap_or(Value::Null);
    match action.as_str() {
        "status" => blocking(|| status_with(wsl_sync::list_wsl_distros(), None)).await,
        "save" => {
            let mut patch = serde_json::Map::new();
            if let Some(enabled) = payload.get("enabled").and_then(Value::as_bool) {
                patch.insert("enabled".to_string(), Value::Bool(enabled));
            }
            if let Some(distro) = payload.get("distro").and_then(Value::as_str) {
                patch.insert("distro".to_string(), Value::String(distro.trim().to_string()));
            }
            blocking(move || {
                let settings = SettingsStore::default()
                    .update(json!({ "codexWslSync": Value::Object(patch) }))
                    .map_err(|error| error.to_string())?;
                wsl_sync::reset_runtime_cache();
                let sync = settings.codex_wsl_sync.enabled.then(run_sync);
                Ok::<_, String>(status_with(wsl_sync::list_wsl_distros(), sync))
            })
            .await?
        }
        "run" => blocking(|| status_with(wsl_sync::list_wsl_distros(), Some(run_sync()))).await,
        other => Err(format!("未知操作：{other}")),
    }
}
