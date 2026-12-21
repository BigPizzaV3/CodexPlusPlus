//! #3869：只读检测和打开官方桌面端分开，不直接启动 Skydive 辅助进程。
#[cfg(any(target_os = "macos", windows, test))]
use std::path::{Path, PathBuf};

#[derive(Debug, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub enum SkydiveStatus {
    Ready,
    AlternateAvailable,
    Unverified,
    Requested,
    MissingDesktop,
    UpdateApp,
    UnsupportedOs,
    OpenFailed,
}

#[cfg(any(target_os = "macos", windows, test))]
const SKYDIVE_LINK: &str = "codex://skydive";

#[cfg(any(target_os = "macos", windows, test))]
#[derive(Debug, PartialEq)]
struct Installation {
    root: PathBuf,
    status: SkydiveStatus,
}

#[cfg(any(target_os = "macos", windows, test))]
fn companion_present(app: &Path, mac: bool) -> Option<bool> {
    let paths: &[&str] = if mac {
        &["Contents/Resources/Skydive.app/Contents/MacOS/Skydive"]
    } else {
        &["resources/skydive/Skydive.exe", "app/resources/skydive/Skydive.exe"]
    };
    let mut unreadable = false;
    for relative in paths {
        match app.join(relative).metadata() {
            Ok(entry) if entry.is_file() => return Some(true),
            // WindowsApps 禁止读取时不能报“已安装”，仍可让用户尝试已注册的官方协议。
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => unreadable = true,
            _ => {}
        }
    }
    (!unreadable).then_some(false)
}

#[cfg(any(target_os = "macos", windows, test))]
fn choose_installation(
    preferred: Option<PathBuf>,
    alternatives: impl IntoIterator<Item = PathBuf>,
    mac: bool,
    major: Option<u32>,
    probe: impl Fn(&Path, bool) -> Option<bool>,
) -> Result<Installation, SkydiveStatus> {
    if mac && major.is_some_and(|version| version < 26) {
        return Err(SkydiveStatus::UnsupportedOs);
    }

    let mut found = false;
    let mut unverified = None;
    let mut checked = Vec::new();
    for root in preferred.iter().cloned().chain(alternatives) {
        if checked.contains(&root) {
            continue;
        }
        checked.push(root.clone());
        found = true;
        match probe(&root, mac) {
            Some(true) => {
                let alternate = preferred.as_ref().is_some_and(|path| path != &root);
                let status = if alternate {
                    SkydiveStatus::AlternateAvailable
                } else {
                    SkydiveStatus::Ready
                };
                return Ok(Installation { root, status });
            }
            None if preferred.as_ref() == Some(&root) => unverified = Some(root),
            _ => {}
        }
    }
    if let Some(root) = unverified {
        Ok(Installation { root, status: SkydiveStatus::Unverified })
    } else if found {
        Err(SkydiveStatus::UpdateApp)
    } else {
        Err(SkydiveStatus::MissingDesktop)
    }
}

#[cfg(any(target_os = "macos", windows))]
fn inspect_desktop() -> Result<Installation, SkydiveStatus> {
    use codex_plus_core::app_paths;
    let settings = codex_plus_core::settings::SettingsStore::default().load().ok();
    let preferred = app_paths::resolve_codex_app_dir_with_saved(
        None,
        settings.as_ref().map(|s| s.codex_app_path.as_str()),
    );
    // Codex.app、ChatGPT Classic 和 ChatGPT.app 可以同时存在。不能因为保存的
    // 路径还有效但缺少组件，就漏掉另一个安装位置，也不应改动正常启动时的偏好。
    let mut others = Vec::new();
    #[cfg(target_os = "macos")]
    let major = {
        for root in app_paths::macos_default_search_roots() {
            for name in ["ChatGPT.app", "OpenAI/ChatGPT.app", "Codex.app"] {
                if let Some(app) = app_paths::normalize_codex_app_path(&root.join(name)) {
                    others.push(app);
                }
            }
        }
        std::process::Command::new("/usr/bin/sw_vers")
            .arg("-productVersion")
            .output()
            .ok()
            .filter(|out| out.status.success())
            .and_then(|out| String::from_utf8(out.stdout).ok())
            .and_then(|s| s.trim().split('.').next()?.parse().ok())
    };
    #[cfg(windows)]
    let major = {
        others.extend(app_paths::find_latest_codex_app_dir_default());
        others.extend(app_paths::find_standalone_codex_app_dir());
        if let Some(root) = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).filter(|p| p.is_absolute()) {
            for name in [r"OpenAI\ChatGPT\bin", r"OpenAI\ChatGPT", r"Programs\OpenAI\ChatGPT"] {
                others.extend(app_paths::normalize_codex_app_path(&root.join(name)));
            }
        }
        None
    };
    choose_installation(preferred, others, cfg!(target_os = "macos"), major, companion_present)
}

#[cfg(target_os = "macos")]
async fn open_native(installation: Installation) -> Result<(), SkydiveStatus> {
    tauri::async_runtime::spawn_blocking(move || {
        std::process::Command::new("/usr/bin/open")
            .arg("-a")
            .arg(installation.root)
            .arg(SKYDIVE_LINK)
            .status()
            .ok()
            .filter(|status| status.success())
            .map(|_| ())
            .ok_or(SkydiveStatus::OpenFailed)
    }).await.unwrap_or(Err(SkydiveStatus::OpenFailed))
}

#[cfg(windows)]
async fn open_native(installation: Installation) -> Result<(), SkydiveStatus> {
    use codex_plus_core::app_paths;
    use std::os::windows::process::CommandExt;
    if installation.status == SkydiveStatus::Unverified {
        return codex_plus_core::windows_open_url(SKYDIVE_LINK)
            .map_err(|_| SkydiveStatus::OpenFailed);
    }
    // 选择已验证的安装，不让全局 codex:// 关联把请求送回旧版。激活超时不重发。
    if let Some(id) = app_paths::packaged_app_user_model_id(&installation.root) {
        return codex_plus_core::launcher::activate_packaged_app(&id, SKYDIVE_LINK)
            .await.map(|_| ()).map_err(|_| SkydiveStatus::OpenFailed);
    }
    let exe = app_paths::build_codex_executable(&installation.root);
    if !exe.is_absolute() || !exe.is_file() {
        return Err(SkydiveStatus::OpenFailed);
    }
    let mut child = std::process::Command::new(exe)
        .creation_flags(codex_plus_core::windows_create_no_window())
        .arg(SKYDIVE_LINK)
        .spawn()
        .map_err(|_| SkydiveStatus::OpenFailed)?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

#[cfg(any(target_os = "macos", windows, test))]
fn requires_confirmation(status: &SkydiveStatus, allow_alternate: bool) -> bool {
    // 探测和打开之间桌面端可能刚好更新。只打开用户刚刚选择的那种安装。
    (*status == SkydiveStatus::AlternateAvailable) != allow_alternate
}

// 两个入口只供管理器主窗口使用。检查不启动应用，打开不接受 URL、路径和账号。
#[tauri::command]
pub async fn check_chatgpt_skydive(window: tauri::WebviewWindow) -> SkydiveStatus {
    if window.label() != crate::MAIN_WINDOW_LABEL {
        return SkydiveStatus::OpenFailed;
    }
    #[cfg(any(target_os = "macos", windows))]
    {
        match tauri::async_runtime::spawn_blocking(inspect_desktop).await {
            Ok(Ok(installation)) => installation.status,
            Ok(Err(reason)) => reason,
            Err(_) => SkydiveStatus::OpenFailed,
        }
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    { SkydiveStatus::UnsupportedOs }
}

#[tauri::command]
pub async fn open_chatgpt_skydive(
    window: tauri::WebviewWindow,
    allow_alternate: Option<bool>,
) -> SkydiveStatus {
    if window.label() != crate::MAIN_WINDOW_LABEL {
        return SkydiveStatus::OpenFailed;
    }
    #[cfg(any(target_os = "macos", windows))]
    {
        let installation = match tauri::async_runtime::spawn_blocking(inspect_desktop).await {
            Ok(Ok(installation)) => installation,
            Ok(Err(reason)) => return reason,
            Err(_) => return SkydiveStatus::OpenFailed,
        };
        let allow_alternate = allow_alternate.unwrap_or(false);
        if requires_confirmation(&installation.status, allow_alternate) {
            return installation.status;
        }
        match open_native(installation).await {
            Ok(()) => SkydiveStatus::Requested,
            Err(reason) => reason,
        }
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let _ = allow_alternate;
        SkydiveStatus::UnsupportedOs
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_and_companion_must_both_exist_and_os_must_be_supported() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path();
        let inspect = |major| choose_installation(Some(app.into()), [], true, major, companion_present);
        assert_eq!(SKYDIVE_LINK, "codex://skydive");
        assert_eq!(choose_installation(None, [], true, Some(26), companion_present),
            Err(SkydiveStatus::MissingDesktop));
        assert_eq!(inspect(Some(26)), Err(SkydiveStatus::UpdateApp));
        let helper = app.join("Contents/Resources/Skydive.app/Contents/MacOS/Skydive");
        std::fs::create_dir_all(helper.parent().unwrap()).unwrap();
        std::fs::write(&helper, "").unwrap();
        assert_eq!(inspect(Some(25)), Err(SkydiveStatus::UnsupportedOs));
        assert_eq!(inspect(Some(26)).unwrap().status, SkydiveStatus::Ready);
        assert_eq!(companion_present(app, false), Some(false));
    }

    #[test]
    fn checks_both_windows_layouts_without_launching_anything() {
        for prefix in ["", "app/"] {
            let dir = tempfile::tempdir().unwrap();
            let helper = dir.path().join(prefix).join("resources/skydive/Skydive.exe");
            std::fs::create_dir_all(helper.parent().unwrap()).unwrap();
            std::fs::write(&helper, "").unwrap();
            assert_eq!(companion_present(dir.path(), false), Some(true));
        }
    }

    #[test]
    fn a_second_install_requires_consent_and_never_replaces_a_working_preference() {
        let preferred = PathBuf::from("classic");
        let other = PathBuf::from("current");
        for mac in [true, false] {
            let probe = |root: &Path, _: bool| Some(root == other);
            let alternate = choose_installation(
                Some(preferred.clone()), [preferred.clone(), other.clone()], mac, Some(26), probe,
            ).unwrap();
            assert_eq!(alternate.root, other);
            assert_eq!(alternate.status, SkydiveStatus::AlternateAvailable);
            assert!(requires_confirmation(&alternate.status, false));
            assert!(!requires_confirmation(&alternate.status, true));
            let ready = choose_installation(
                Some(preferred.clone()), [other.clone()], mac, Some(26), |_, _| Some(true),
            ).unwrap();
            assert_eq!(ready.root, preferred);
            assert_eq!(ready.status, SkydiveStatus::Ready);
            assert!(!requires_confirmation(&ready.status, false));
            assert!(requires_confirmation(&ready.status, true));
        }
    }

    #[test]
    fn a_protected_store_directory_is_not_proof_of_a_working_companion() {
        let selected = choose_installation(
            Some("store".into()), [], false, None, |_, _| None,
        ).unwrap();
        assert_eq!(selected.status, SkydiveStatus::Unverified);
        let available = choose_installation(
            Some("store".into()), ["standalone".into()], false, None,
            |root, _| (root == Path::new("standalone")).then_some(true),
        ).unwrap();
        assert_eq!(available.status, SkydiveStatus::AlternateAvailable);
    }
}
