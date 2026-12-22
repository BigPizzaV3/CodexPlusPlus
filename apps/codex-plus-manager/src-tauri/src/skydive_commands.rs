//! 只有管理器主窗口可以打开官方应用、绑定供应商、取本机令牌、管理桥接或发起测试。
use codex_plus_core::gateway::skydive::{
    self, BridgeDiagnostics, BridgeStatus, Protocol, ProviderView, Status, official,
};
use tauri::WebviewWindow;

fn main_window(window: &WebviewWindow) -> Result<(), &'static str> {
    if window.label() != crate::MAIN_WINDOW_LABEL {
        return Err("main_window_required");
    }
    Ok(())
}

#[tauri::command]
pub async fn skydive_official_status(window: WebviewWindow) -> Result<official::Status, &'static str> {
    main_window(&window)?;
    tauri::async_runtime::spawn_blocking(|| official::inspect_or_open(None))
        .await.map_err(|_| "official_check_failed")?
}

#[tauri::command]
pub async fn skydive_official_open(
    window: WebviewWindow,
    target: official::Target,
    generation: Option<String>,
) -> Result<official::Status, &'static str> {
    main_window(&window)?;
    if let (official::Target::Launch, Some(id)) = (target, generation.as_deref()) {
        // 先优雅释放透明路由租约并等待 Watchdog 确认清理完毕，避免新拉起的官方应用撞上残余路由。
        skydive::bridge_disable_if_generation(id).await;
    }
    tauri::async_runtime::spawn_blocking(move || match (target, generation) {
        (official::Target::Launch, Some(id)) => skydive::switch_to_official(&id),
        (official::Target::Settings, Some(_)) => Err("official_open_failed"),
        (_, None) => official::inspect_or_open(Some(target)),
    })
        .await.map_err(|_| "official_open_failed")?
}

#[tauri::command]
pub async fn skydive_official_restart(
    window: WebviewWindow,
) -> Result<official::Status, &'static str> {
    main_window(&window)?;
    skydive::restart_official().await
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
pub async fn skydive_disable(window: WebviewWindow, generation: String) -> Result<(), &'static str> {
    main_window(&window)?;
    // 先异步优雅释放透明路由租约并等待 Watchdog 确认清理，再撤销本机信令绑定。
    skydive::bridge_disable_if_generation(&generation).await;
    skydive::disable_generation(&generation)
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

#[tauri::command]
pub async fn skydive_bridge_status(window: WebviewWindow) -> Result<BridgeStatus, &'static str> {
    main_window(&window)?;
    tauri::async_runtime::spawn_blocking(skydive::bridge_status)
        .await
        .map_err(|_| "bridge_status_failed")
}

#[tauri::command]
pub async fn skydive_bridge_diagnose(
    window: WebviewWindow,
) -> Result<BridgeDiagnostics, &'static str> {
    main_window(&window)?;
    tauri::async_runtime::spawn_blocking(skydive::bridge_diagnose)
        .await
        .map_err(|_| "bridge_status_failed")
}

#[tauri::command]
pub async fn skydive_bridge_trust_ca(window: WebviewWindow) -> Result<BridgeStatus, &'static str> {
    main_window(&window)?;
    tauri::async_runtime::spawn_blocking(skydive::bridge_trust_ca)
        .await
        .map_err(|_| "cert_trust_failed")?
}

#[tauri::command]
pub async fn skydive_bridge_untrust_ca(window: WebviewWindow) -> Result<BridgeStatus, &'static str> {
    main_window(&window)?;
    skydive::bridge_untrust_ca().await
}

#[tauri::command]
pub async fn skydive_bridge_install_route(window: WebviewWindow) -> Result<BridgeStatus, &'static str> {
    main_window(&window)?;
    skydive::bridge_install_route().await
}

#[tauri::command]
pub async fn skydive_bridge_uninstall_route(window: WebviewWindow) -> Result<BridgeStatus, &'static str> {
    main_window(&window)?;
    skydive::bridge_uninstall_route().await
}

#[tauri::command]
pub async fn skydive_bridge_enable(
    window: WebviewWindow,
    generation: String,
) -> Result<BridgeStatus, &'static str> {
    main_window(&window)?;
    skydive::bridge_enable(&generation).await
}

#[tauri::command]
pub async fn skydive_bridge_disable(window: WebviewWindow) -> Result<BridgeStatus, &'static str> {
    main_window(&window)?;
    skydive::bridge_disable().await;
    tauri::async_runtime::spawn_blocking(skydive::bridge_status)
        .await
        .map_err(|_| "bridge_status_failed")
}
