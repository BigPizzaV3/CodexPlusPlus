//! #3869：Skydive 由 ChatGPT 桌面端管理，不能当作网关模型或单独启动其辅助进程。
#[cfg(any(target_os = "macos", windows, test))]
use std::path::Path;

#[derive(Debug, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub enum SkydiveStatus {
    Requested,
    UpdateApp,
    UnsupportedOs,
    OpenFailed,
}

#[cfg(any(target_os = "macos", windows, test))]
const SKYDIVE_LINK: &str = "codex://skydive";

#[cfg(any(target_os = "macos", windows, test))]
fn check_installation(app: Option<&Path>, mac: bool, major: Option<u32>) -> Result<(), SkydiveStatus> {
    if mac && major.is_some_and(|version| version < 26) {
        return Err(SkydiveStatus::UnsupportedOs);
    }
    let app = app.ok_or(SkydiveStatus::UpdateApp)?;
    let paths: &[&str] = if mac {
        &["Contents/Resources/Skydive.app/Contents/MacOS/Skydive"]
    } else {
        &["resources/skydive/Skydive.exe", "app/resources/skydive/Skydive.exe"]
    };
    for relative in paths {
        match app.join(relative).metadata() {
            Ok(entry) if entry.is_file() => return Ok(()),
            // Store 的 WindowsApps 可能不可枚举，让已注册的协议处理程序判断。
            Err(error) if !mac && error.kind() == std::io::ErrorKind::PermissionDenied => return Ok(()),
            _ => {}
        }
    }
    Err(SkydiveStatus::UpdateApp)
}

#[cfg(target_os = "macos")]
fn open_native() -> Result<(), SkydiveStatus> {
    use std::process::Command;
    let app = desktop_dir();
    let major = Command::new("/usr/bin/sw_vers").arg("-productVersion").output().ok()
        .filter(|out| out.status.success())
        .and_then(|out| String::from_utf8(out.stdout).ok())
        .and_then(|s| s.trim().split('.').next()?.parse().ok());
    check_installation(app.as_deref(), true, major)?;
    // 明确交给同一个应用，避免装有多个版本时由 Launch Services 选到旧版。
    let app = app.ok_or(SkydiveStatus::UpdateApp)?;
    Command::new("/usr/bin/open").arg("-a").arg(app).arg(SKYDIVE_LINK)
        .status().ok().filter(|status| status.success())
        .map(|_| ()).ok_or(SkydiveStatus::OpenFailed)
}

#[cfg(windows)]
fn open_native() -> Result<(), SkydiveStatus> {
    check_installation(desktop_dir().as_deref(), false, None)?;
    codex_plus_core::windows_open_url(SKYDIVE_LINK).map_err(|_| SkydiveStatus::OpenFailed)
}

#[cfg(any(target_os = "macos", windows))]
fn desktop_dir() -> Option<std::path::PathBuf> {
    let settings = codex_plus_core::settings::SettingsStore::default().load().ok();
    codex_plus_core::app_paths::resolve_codex_app_dir_with_saved(
        None, settings.as_ref().map(|s| s.codex_app_path.as_str()),
    )
}

// 仅供管理器按钮调用，固定深链，不接受前端的 URL、命令行、权限或应用路径。
#[tauri::command]
pub async fn open_chatgpt_skydive(window: tauri::WebviewWindow) -> SkydiveStatus {
    if window.label() != crate::MAIN_WINDOW_LABEL {
        return SkydiveStatus::OpenFailed;
    }
    #[cfg(any(target_os = "macos", windows))]
    {
        match tauri::async_runtime::spawn_blocking(open_native).await {
            Ok(Ok(())) => SkydiveStatus::Requested,
            Ok(Err(reason)) => reason,
            Err(_) => SkydiveStatus::OpenFailed,
        }
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    { SkydiveStatus::UnsupportedOs }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requires_desktop_with_companion_and_supported_os() {
        let dir = tempfile::tempdir().unwrap();
        let app = Some(dir.path());
        assert_eq!(SKYDIVE_LINK, "codex://skydive");
        assert_eq!(check_installation(None, true, Some(26)), Err(SkydiveStatus::UpdateApp));
        assert_eq!(check_installation(app, true, Some(27)), Err(SkydiveStatus::UpdateApp));
        let helper = dir.path().join("Contents/Resources/Skydive.app/Contents/MacOS/Skydive");
        std::fs::create_dir_all(helper.parent().unwrap()).unwrap();
        std::fs::write(&helper, "").unwrap();
        assert_eq!(check_installation(app, true, Some(25)), Err(SkydiveStatus::UnsupportedOs));
        assert_eq!(check_installation(app, true, Some(26)), Ok(()));
        assert_eq!(check_installation(app, false, None), Err(SkydiveStatus::UpdateApp));
    }

    #[test]
    fn detects_windows_install_and_store_layout_without_launching_anything() {
        for prefix in ["", "app/"] {
            let dir = tempfile::tempdir().unwrap();
            let helper = dir.path().join(prefix).join("resources/skydive/Skydive.exe");
            std::fs::create_dir_all(helper.parent().unwrap()).unwrap();
            std::fs::write(&helper, "").unwrap();
            assert_eq!(check_installation(Some(dir.path()), false, None), Ok(()));
        }
    }
}
