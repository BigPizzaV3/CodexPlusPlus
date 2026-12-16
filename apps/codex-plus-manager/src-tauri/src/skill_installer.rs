use crate::commands::default_skills_manager;
use codex_plus_core::skills::{InstallerInfo, InstallerLink, InstallerRequest};

#[tauri::command]
pub async fn list_skill_installers() -> Result<Vec<InstallerLink>, String> {
    tauri::async_runtime::spawn_blocking(|| default_skills_manager()?.list_skill_installers())
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("{e:#}"))
}

#[tauri::command]
pub async fn inspect_skill_installer(id: String) -> Result<Option<InstallerInfo>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        default_skills_manager()?.inspect_skill_installer(&id)
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| format!("{e:#}"))
}

#[tauri::command]
pub async fn check_skill_installer(id: String, revision: Option<String>) -> Result<String, String> {
    let info = tauri::async_runtime::spawn_blocking(move || {
        default_skills_manager()?.skill_installer(&id, None)
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| format!("{e:#}"))?;
    info.latest(revision.as_deref())
        .await
        .map_err(|e| format!("{e:#}"))
}

#[tauri::command]
pub async fn apply_skill_installer(request: InstallerRequest) -> Result<InstallerInfo, String> {
    let manager = tauri::async_runtime::spawn_blocking(default_skills_manager)
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("{e:#}"))?;
    let result = manager
        .apply_skill_installer(request, codex_plus_core::settings::SettingsStore::default())
        .await
        .map_err(|e| format!("{e:#}"))?;
    crate::gateway_commands::notify_settings_changed();
    Ok(result)
}
