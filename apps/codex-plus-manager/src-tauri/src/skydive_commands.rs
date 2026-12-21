//! 只有管理器主窗口可以绑定供应商、取本机令牌、发起无媒体测试。没有用户脚本入口。
use codex_plus_core::gateway::skydive::{self, Protocol, ProviderView, Status};
use tauri::WebviewWindow;

fn main_window(window: &WebviewWindow) -> Result<(), &'static str> {
    if window.label() != crate::MAIN_WINDOW_LABEL {
        return Err("main_window_required");
    }
    Ok(())
}

#[tauri::command]
pub async fn skydive_providers(window: WebviewWindow) -> Result<Vec<ProviderView>, &'static str> {
    main_window(&window)?;
    tauri::async_runtime::spawn_blocking(skydive::providers)
        .await.map_err(|_| "provider_unavailable")?
}

#[tauri::command]
pub fn skydive_status(window: WebviewWindow) -> Result<Option<Status>, &'static str> {
    main_window(&window)?;
    Ok(skydive::status())
}

#[tauri::command]
pub async fn skydive_enable(
    window: WebviewWindow,
    provider_id: String,
    protocol: Protocol,
) -> Result<Status, &'static str> {
    main_window(&window)?;
    tauri::async_runtime::spawn_blocking(move || skydive::enable(&provider_id, protocol))
        .await.map_err(|_| "helper_unavailable")?
}

#[tauri::command]
pub fn skydive_disable(window: WebviewWindow) -> Result<(), &'static str> {
    main_window(&window)?;
    skydive::disable();
    Ok(())
}

#[tauri::command]
pub fn skydive_local_token(window: WebviewWindow, generation: String) -> Result<String, &'static str> {
    main_window(&window)?;
    skydive::local_token(&generation)
}

#[tauri::command]
pub async fn skydive_probe(
    window: WebviewWindow,
    generation: String,
    sdp: String,
) -> Result<serde_json::Value, &'static str> {
    main_window(&window)?;
    skydive::probe(&generation, sdp).await
}

#[tauri::command]
pub fn skydive_hangup(window: WebviewWindow, generation: String, id: String) -> Result<(), &'static str> {
    main_window(&window)?;
    skydive::hangup(&generation, &id);
    Ok(())
}
