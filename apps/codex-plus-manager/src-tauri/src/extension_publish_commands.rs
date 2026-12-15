//! 管理器和 Codex 侧栏共用「发布到 GitHub」的检查与发布；
//! 「我发布的」：列出、下架、重新上架、删除仓库。鉴权全部交给本机 gh。

use anyhow::Context;
use codex_plus_core::extension_discovery::CommunityStore;
use codex_plus_core::extension_publish::{self, PublishOptions, Publisher};
use codex_plus_core::user_scripts::default_user_scripts_config_dir;
use serde_json::{Value, json};
use tauri::Emitter as _;

/// 发布进度事件：每一步开始、结束各发一次，载荷是 `StepEvent`。
const PUBLISH_PROGRESS_EVENT: &str = "extension-publish-progress";

#[tauri::command]
pub async fn extension_publish_request(app: tauri::AppHandle, action: String, payload: Option<Value>) -> Result<Value, String> {
    let payload = payload.unwrap_or(Value::Null);
    // gh / git 都是阻塞的外部命令，放到阻塞线程里跑。
    let result = tauri::async_runtime::spawn_blocking(move || handle(Some(&app), &action, &payload))
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| format!("{error:#}"))?;
    // 仅写操作返回 ok；版本、来源或上架状态变化不需要重启正在工作的拓展。
    if result["ok"] == true {
        tauri::async_runtime::spawn(async {
            match crate::commands::user_script_debug_ports().await {
                Ok(ports) => for port in ports {
                    if let Err(error) = codex_plus_core::user_scripts::notify_live_publication(port).await {
                        eprintln!("通知 Codex 刷新拓展发布信息失败：{error:#}");
                    }
                },
                Err(error) => eprintln!("读取 Codex 运行实例失败：{error:#}"),
            }
        });
    }
    Ok(result)
}

/// Codex 拓展页使用既有内部桥接（`/extension-market/published`，payload 为 `{ action, payload }`）。
pub(crate) async fn bridge_request(request: Value) -> anyhow::Result<Value> {
    tauri::async_runtime::spawn_blocking(move || {
        let action = request["action"].as_str().context("缺少操作")?;
        let result = handle(None, action, &request["payload"])?;
        if result["ok"] == true {
            codex_plus_core::user_scripts::notify_user_scripts_changed(true);
        }
        Ok(result)
    })
    .await?
}

/// 「我发布的」：按仓库操作，不需要拓展 id。只能动当前 gh 账号名下的仓库（core 里校验）。
/// 不是这几个操作时返回 `None`。
fn published(action: &str, payload: &Value) -> anyhow::Result<Option<Value>> {
    let config_dir = default_user_scripts_config_dir();
    match action {
        "mine" => Publisher::new(&config_dir)?
            .list_published(&crate::commands::default_user_script_manager())
            .map(Some),
        "unlist" | "relist" | "deleteRepo" => {
            let repo = payload.get("repo").and_then(Value::as_str).filter(|repo| !repo.is_empty()).context("缺少仓库")?;
            let publisher = Publisher::new(&config_dir)?;
            match action {
                "unlist" => publisher.unlist(repo)?,
                "relist" => publisher.relist(repo)?,
                _ => publisher.delete_repo(repo)?,
            }
            // 下架 / 删除后社区栏立刻不再显示，不等 10 分钟的列表缓存。
            if action != "relist" {
                let _ = CommunityStore::new(&config_dir).forget_repo(repo);
            }
            Ok(Some(json!({ "ok": true })))
        }
        _ => Ok(None),
    }
}

fn handle(app: Option<&tauri::AppHandle>, action: &str, payload: &Value) -> anyhow::Result<Value> {
    if let Some(result) = published(action, payload)? {
        return Ok(result);
    }
    let manager = crate::commands::default_user_script_manager();
    let config_dir = default_user_scripts_config_dir();
    let id = payload.get("id").and_then(Value::as_str).filter(|id| !id.is_empty()).context("缺少拓展 id")?;
    match action {
        "check" => check(&manager, &config_dir, id),
        "publish" => {
            payload.get("publishedRepo").context("缺少预检仓库，请重新检查后发布")?;
            let options: PublishOptions = serde_json::from_value(payload.clone()).context("发布参数无效")?;
            let publisher = Publisher::new(&config_dir)?;
            let result = match app {
                Some(app) => publisher.publish_with_progress(&manager, id, &options, &|event| {
                    if let Err(error) = app.emit(PUBLISH_PROGRESS_EVENT, event) {
                        eprintln!("发布进度事件发送失败：{error}");
                    }
                }),
                None => publisher.publish(&manager, id, &options),
            };
            Ok(result)
        }
        other => anyhow::bail!("未知操作 {other}"),
    }
}

/// 检查结果加上 gh 状态：没装或没登录时给出指引，界面据此禁用发布按钮。
fn check(manager: &codex_plus_core::user_scripts::UserScriptManager, config_dir: &std::path::Path, id: &str) -> anyhow::Result<Value> {
    let mut report = extension_publish::check_draft(manager, config_dir, id)?;
    let gh = match Publisher::new(config_dir).and_then(|publisher| publisher.account()) {
        Ok(account) => {
            report = report.for_account(&account);
            json!({ "ready": true, "account": account })
        }
        Err(error) => json!({
            "ready": false, "message": error.to_string(),
            "detail": error.source().map(|source| source.to_string()),
        }),
    };
    let mut value = serde_json::to_value(report)?;
    value["gh"] = gh;
    Ok(value)
}
