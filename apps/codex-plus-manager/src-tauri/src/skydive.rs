//! #3869：只读检测和打开官方桌面端分开，不直接启动 Skydive 辅助进程。
#[cfg(any(target_os = "macos", windows, test))]
use std::path::{Path, PathBuf};

#[derive(Debug, PartialEq, Eq, Clone, Copy, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub enum SkydiveStatus {
    Ready,
    AlternateAvailable,
    Unverified,
    Requested,
    #[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
    RequestedViaShell,
    MissingDesktop,
    UpdateApp,
    UnsupportedOs,
    #[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
    ElevatedProcess,
    OpenFailed,
}

#[cfg(any(target_os = "macos", windows, test))]
const SKYDIVE_LINK: &str = "codex://skydive";

#[cfg(any(windows, test))]
const ELEVATED_MSIX_ACTIVATION_HINT: &str = "已检测到 Store 版 ChatGPT / Skydive，但 Codex++ 当前以管理员（提权）身份运行，Windows 不允许提权进程直接激活 Microsoft Store / MSIX 打包应用，且未能通过普通权限桌面外壳委托拉起。请先直接从开始菜单打开 ChatGPT 使用 Skydive，或右键 Codex++「属性 → 兼容性」取消勾选「以管理员身份运行此程序」后重新启动 Codex++。";

#[cfg(any(target_os = "macos", windows, test))]
#[derive(Debug, PartialEq, Eq)]
struct Installation {
    root: PathBuf,
    status: SkydiveStatus,
    /// 仅当状态为 Unverified 且确认属于已注册的 ChatGPT 桌面端 MSIX 包时填充，
    /// 供用户明确确认 `allow_unverified: true` 后按精确 AUMID 激活。
    unverified_aumid: Option<String>,
}

#[cfg(any(windows, test))]
#[derive(Debug, PartialEq, Eq)]
enum WindowsOpenTarget {
    PackagedAumid(String),
    /// 提权状态下不可直接调用 `IApplicationActivationManager`（Windows 会阻止），
    /// 改向普通权限桌面外壳（`explorer.exe`）委托激活 `shell:AppsFolder\<AUMID>`；
    /// 若桌面外壳自身亦处于提权态或委托失败，仍保留准确的 `ElevatedProcess` 诊断。
    ElevatedPackagedAumid(String),
    StandaloneExecutable(PathBuf),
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
            // WindowsApps 拒绝读取时保留未知状态，提示用户从桌面端核对。
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => unreadable = true,
            _ => {}
        }
    }
    (!unreadable).then_some(false)
}

#[cfg(any(target_os = "macos", windows, test))]
fn is_chatgpt_desktop_aumid(aumid: &str) -> bool {
    // Windows 商店里现在带 Skydive 的宿主是 OpenAI.Codex；OpenAI.ChatGPT-Desktop 多为 Classic，保留旧包兼容。
    const PREFIXES: [&str; 2] = ["OpenAI.Codex_", "OpenAI.ChatGPT-Desktop_"];
    let Some((family, app_id)) = aumid.split_once('!') else {
        return false;
    };
    !app_id.is_empty()
        && PREFIXES.iter().any(|prefix| {
            family.len() > prefix.len()
                && family.get(..prefix.len()).is_some_and(|head| head.eq_ignore_ascii_case(prefix))
        })
}

#[cfg(any(windows, test))]
fn is_elevated_activation_error(error: &str, is_elevated: bool) -> bool {
    if is_elevated {
        return true;
    }
    let lower = error.to_ascii_lowercase();
    // 通用的 0x80070005 / Access is denied / 拒绝访问在非提权进程中也可能是普通 ACL 拒绝，
    // 仅在 is_elevated == true（上方已返回）时归类为 ElevatedProcess，避免误报。
    lower.contains("0x800702e4")
        || lower.contains("elevat")
        || lower.contains("administrator")
        || error.contains("需要提升")
}

#[cfg(any(windows, test))]
fn classify_activation_error(error: &str, is_elevated: bool) -> SkydiveStatus {
    if is_elevated_activation_error(error, is_elevated) {
        SkydiveStatus::ElevatedProcess
    } else {
        SkydiveStatus::OpenFailed
    }
}

#[cfg(any(target_os = "macos", windows, test))]
fn map_unverified_open_error(reason: SkydiveStatus, allow_unverified: bool) -> SkydiveStatus {
    // 用户已明确确认 allow_unverified，但无已验证的 ChatGPT Desktop AUMID 可激活时，
    // 返回 OpenFailed 而不是继续静默循环返回 Unverified。
    if allow_unverified && reason == SkydiveStatus::Unverified {
        SkydiveStatus::OpenFailed
    } else {
        reason
    }
}

#[cfg(any(target_os = "macos", windows, test))]
fn choose_installation(
    preferred: Option<PathBuf>,
    alternatives: impl IntoIterator<Item = PathBuf>,
    mac: bool,
    major: Option<u32>,
    probe: impl Fn(&Path, bool) -> Option<bool>,
    resolve_unverified_aumid: impl Fn(&Path) -> Option<String>,
) -> Result<Installation, SkydiveStatus> {
    if mac && major.is_some_and(|version| version < 26) {
        return Err(SkydiveStatus::UnsupportedOs);
    }

    let mut found = false;
    let mut unreadable_roots = Vec::new();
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
                return Ok(Installation {
                    root,
                    status,
                    unverified_aumid: None,
                });
            }
            None => unreadable_roots.push(root),
            Some(false) => {}
        }
    }
    if !unreadable_roots.is_empty() {
        // WindowsApps ACL 导致目录不可读时，若存在已验证注册的 ChatGPT 桌面端 MSIX 包，
        // 仍返回 Unverified（不自动打开），仅保留该精确 AUMID 供用户显式确认 allow_unverified 后激活。
        for root in unreadable_roots {
            if let Some(aumid) =
                resolve_unverified_aumid(&root).filter(|id| is_chatgpt_desktop_aumid(id))
            {
                return Ok(Installation {
                    root,
                    status: SkydiveStatus::Unverified,
                    unverified_aumid: Some(aumid),
                });
            }
        }
        // 读不到目录不代表没有组件，也不能把 URL 交给可能指向另一个版本的系统关联。
        Err(SkydiveStatus::Unverified)
    } else if found {
        Err(SkydiveStatus::UpdateApp)
    } else {
        Err(SkydiveStatus::MissingDesktop)
    }
}

#[cfg(any(windows, test))]
fn resolve_windows_open_target(
    installation: &Installation,
    packaged_aumid: impl FnOnce(&Path) -> Option<String>,
    standalone_executable: impl FnOnce(&Path) -> PathBuf,
    is_elevated: bool,
) -> Result<WindowsOpenTarget, SkydiveStatus> {
    if installation.status == SkydiveStatus::Unverified {
        let Some(aumid) = installation
            .unverified_aumid
            .as_deref()
            .filter(|id| is_chatgpt_desktop_aumid(id))
        else {
            // Unverified 仅允许激活已验证注册的 ChatGPT 桌面端 AUMID，绝不回退到路径或全局协议。
            return Err(SkydiveStatus::OpenFailed);
        };
        return Ok(if is_elevated {
            WindowsOpenTarget::ElevatedPackagedAumid(aumid.to_string())
        } else {
            WindowsOpenTarget::PackagedAumid(aumid.to_string())
        });
    }
    // 选择已验证的安装，不让全局 codex:// 关联把请求送回旧版。
    if let Some(id) = packaged_aumid(&installation.root) {
        return Ok(if is_elevated {
            WindowsOpenTarget::ElevatedPackagedAumid(id)
        } else {
            WindowsOpenTarget::PackagedAumid(id)
        });
    }
    let exe = standalone_executable(&installation.root);
    if !exe.is_absolute() || !exe.is_file() {
        return Err(SkydiveStatus::OpenFailed);
    }
    Ok(WindowsOpenTarget::StandaloneExecutable(exe))
}

/// 执行已选定的 Windows 打开目标（注入激活器便于跨平台单测提权委托与降级诊断）。
#[cfg(any(windows, test))]
async fn open_windows_target_with<FD, DD, FS, DS, FE>(
    target: WindowsOpenTarget,
    is_elevated_now: impl Fn() -> bool,
    activate_direct: FD,
    activate_via_desktop_shell: FS,
    spawn_standalone: FE,
) -> Result<SkydiveStatus, SkydiveStatus>
where
    FD: FnOnce(String) -> DD,
    DD: std::future::Future<Output = Result<(), String>>,
    FS: FnOnce(String) -> DS,
    DS: std::future::Future<Output = Result<(), String>>,
    FE: FnOnce(PathBuf) -> Result<(), SkydiveStatus>,
{
    match target {
        WindowsOpenTarget::PackagedAumid(id) => {
            // 激活超时不重发，也绝不回退到全局 codex:// 关联或按路径直接启动。
            activate_direct(id)
                .await
                .map(|()| SkydiveStatus::Requested)
                .map_err(|message| {
                    let status = classify_activation_error(&message, is_elevated_now());
                    if status == SkydiveStatus::ElevatedProcess {
                        let _ = codex_plus_core::diagnostic_log::append_diagnostic_log(
                            "skydive_elevated_blocked",
                            serde_json::json!({
                                "hint": ELEVATED_MSIX_ACTIVATION_HINT,
                                "error": message,
                            }),
                        );
                    } else {
                        let _ = codex_plus_core::diagnostic_log::append_diagnostic_log(
                            "skydive_open_failed",
                            serde_json::json!({ "error": message }),
                        );
                    }
                    status
                })
        }
        WindowsOpenTarget::ElevatedPackagedAumid(id) => {
            // 提权状态下绝不回退到全局 codex:// 关联或按路径直接启动；
            // 仅向已核验为普通权限的桌面外壳委托打开精确的 `shell:AppsFolder\<AUMID>`。
            match activate_via_desktop_shell(id.clone()).await {
                Ok(()) => {
                    let _ = codex_plus_core::diagnostic_log::append_diagnostic_log(
                        "skydive_elevated_shell_delegated",
                        serde_json::json!({ "aumid": id }),
                    );
                    Ok(SkydiveStatus::RequestedViaShell)
                }
                Err(message) => {
                    let _ = codex_plus_core::diagnostic_log::append_diagnostic_log(
                        "skydive_elevated_blocked",
                        serde_json::json!({
                            "hint": ELEVATED_MSIX_ACTIVATION_HINT,
                            "error": message,
                        }),
                    );
                    Err(SkydiveStatus::ElevatedProcess)
                }
            }
        }
        WindowsOpenTarget::StandaloneExecutable(exe) => {
            spawn_standalone(exe)?;
            Ok(SkydiveStatus::Requested)
        }
    }
}

#[cfg(any(target_os = "macos", test))]
fn macos_alternate_candidates(search_roots: &[PathBuf]) -> Vec<PathBuf> {
    use codex_plus_core::app_paths;

    let mut apps = Vec::new();
    for root in search_roots {
        for candidate in [
            root.join("ChatGPT.app"),
            root.join("OpenAI").join("ChatGPT.app"),
        ] {
            if candidate.is_dir()
                && let Some(app) = app_paths::normalize_codex_app_path(&candidate)
                && !apps.contains(&app)
            {
                apps.push(app);
            }
        }
    }
    for app in app_paths::find_macos_codex_apps(search_roots) {
        if !apps.contains(&app) {
            apps.push(app);
        }
    }
    apps
}

#[cfg(any(target_os = "macos", windows))]
fn resolve_unverified_chatgpt_aumid(root: &Path) -> Option<String> {
    codex_plus_core::app_paths::verified_registered_packaged_aumid(root)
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
        others.extend(macos_alternate_candidates(&app_paths::macos_default_search_roots()));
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
        others.extend(app_paths::windows_codex_app_dirs());
        others.extend(app_paths::find_standalone_codex_app_dir());
        others.extend(app_paths::windows_standalone_chatgpt_app_dirs());
        None
    };
    choose_installation(
        preferred,
        others,
        cfg!(target_os = "macos"),
        major,
        companion_present,
        resolve_unverified_chatgpt_aumid,
    )
}

#[cfg(target_os = "macos")]
async fn open_native(installation: Installation) -> Result<SkydiveStatus, SkydiveStatus> {
    if installation.status == SkydiveStatus::Unverified {
        return Err(SkydiveStatus::OpenFailed);
    }
    tauri::async_runtime::spawn_blocking(move || {
        std::process::Command::new("/usr/bin/open")
            .arg("-a")
            .arg(installation.root)
            .arg(SKYDIVE_LINK)
            .status()
            .ok()
            .filter(|status| status.success())
            .map(|_| SkydiveStatus::Requested)
            .ok_or(SkydiveStatus::OpenFailed)
    }).await.unwrap_or(Err(SkydiveStatus::OpenFailed))
}

#[cfg(windows)]
async fn open_native(installation: Installation) -> Result<SkydiveStatus, SkydiveStatus> {
    use codex_plus_core::app_paths;
    use std::os::windows::process::CommandExt;

    let is_elevated = codex_plus_core::windows_current_process_is_elevated();
    let target = resolve_windows_open_target(
        &installation,
        app_paths::packaged_app_user_model_id,
        app_paths::build_codex_executable,
        is_elevated,
    )?;

    open_windows_target_with(
        target,
        codex_plus_core::windows_current_process_is_elevated,
        |id| async move {
            codex_plus_core::launcher::activate_packaged_app(&id, SKYDIVE_LINK)
                .await
                .map(|_| ())
                .map_err(|error| error.to_string())
        },
        |id| async move {
            codex_plus_core::launcher::activate_packaged_app_via_desktop_shell(&id)
                .await
                .map_err(|error| error.to_string())
        },
        |exe| {
            let mut child = std::process::Command::new(exe)
                .creation_flags(codex_plus_core::windows_create_no_window())
                .arg(SKYDIVE_LINK)
                .spawn()
                .map_err(|_| SkydiveStatus::OpenFailed)?;
            std::thread::spawn(move || {
                let _ = child.wait();
            });
            Ok(())
        },
    )
    .await
}

#[cfg(any(target_os = "macos", windows, test))]
fn requires_confirmation(
    status: &SkydiveStatus,
    allow_alternate: bool,
    allow_unverified: bool,
) -> bool {
    // 探测和打开之间桌面端可能刚好更新。只打开用户刚刚选择的那种安装。
    match status {
        SkydiveStatus::Ready => allow_alternate,
        SkydiveStatus::AlternateAvailable => !allow_alternate,
        SkydiveStatus::Unverified => !allow_unverified,
        _ => true,
    }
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
    allow_unverified: Option<bool>,
) -> SkydiveStatus {
    if window.label() != crate::MAIN_WINDOW_LABEL {
        return SkydiveStatus::OpenFailed;
    }
    #[cfg(any(target_os = "macos", windows))]
    {
        let allow_alternate = allow_alternate.unwrap_or(false);
        let allow_unverified = allow_unverified.unwrap_or(false);
        let installation = match tauri::async_runtime::spawn_blocking(inspect_desktop).await {
            Ok(Ok(installation)) => installation,
            Ok(Err(reason)) => return map_unverified_open_error(reason, allow_unverified),
            Err(_) => return SkydiveStatus::OpenFailed,
        };
        if requires_confirmation(&installation.status, allow_alternate, allow_unverified) {
            return installation.status;
        }
        match open_native(installation).await {
            Ok(status) => status,
            Err(reason) => map_unverified_open_error(reason, allow_unverified),
        }
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let _ = (allow_alternate, allow_unverified);
        SkydiveStatus::UnsupportedOs
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn no_aumid(_: &Path) -> Option<String> {
        None
    }

    #[test]
    fn desktop_and_companion_must_both_exist_and_os_must_be_supported() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path();
        let inspect = |major| {
            choose_installation(
                Some(app.into()),
                [],
                true,
                major,
                companion_present,
                no_aumid,
            )
        };
        assert_eq!(SKYDIVE_LINK, "codex://skydive");
        assert_eq!(
            choose_installation(None, [], true, Some(26), companion_present, no_aumid),
            Err(SkydiveStatus::MissingDesktop)
        );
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
                Some(preferred.clone()),
                [preferred.clone(), other.clone()],
                mac,
                Some(26),
                probe,
                no_aumid,
            )
            .unwrap();
            assert_eq!(alternate.root, other);
            assert_eq!(alternate.status, SkydiveStatus::AlternateAvailable);
            assert!(requires_confirmation(&alternate.status, false, false));
            assert!(!requires_confirmation(&alternate.status, true, false));
            assert!(requires_confirmation(&alternate.status, false, true));
            let ready = choose_installation(
                Some(preferred.clone()),
                [other.clone()],
                mac,
                Some(26),
                |_, _| Some(true),
                no_aumid,
            )
            .unwrap();
            assert_eq!(ready.root, preferred);
            assert_eq!(ready.status, SkydiveStatus::Ready);
            assert!(!requires_confirmation(&ready.status, false, false));
            assert!(requires_confirmation(&ready.status, true, false));
        }
    }

    #[test]
    fn a_protected_store_directory_is_not_proof_of_a_working_companion() {
        for preferred in [Some("store".into()), Some("classic".into()), None] {
            let selected = choose_installation(
                preferred,
                ["store".into()],
                false,
                None,
                |root, _| (root == Path::new("classic")).then_some(false),
                no_aumid,
            );
            assert_eq!(selected, Err(SkydiveStatus::Unverified));
        }
        let available = choose_installation(
            Some("store".into()),
            ["standalone".into()],
            false,
            None,
            |root, _| (root == Path::new("standalone")).then_some(true),
            no_aumid,
        )
        .unwrap();
        assert_eq!(available.status, SkydiveStatus::AlternateAvailable);
    }

    #[test]
    fn unverified_registered_chatgpt_msix_requires_consent_and_activates_exact_aumid() {
        let store_pkg = PathBuf::from(
            r"C:\Program Files\WindowsApps\OpenAI.Codex_26.1215.1.0_x64__2p2nqsd0c76g0\app",
        );
        let beta_pkg = PathBuf::from(
            r"C:\Program Files\WindowsApps\OpenAI.CodexBeta_1.0.0.0_x64__2p2nqsd0c76g0\app",
        );
        let expected_aumid = "OpenAI.Codex_2p2nqsd0c76g0!App";

        let selected = choose_installation(
            Some(store_pkg.clone()),
            [beta_pkg.clone()],
            false,
            None,
            |_, _| None,
            |root| {
                if root == store_pkg {
                    Some(expected_aumid.to_string())
                } else {
                    Some("OpenAI.CodexBeta_2p2nqsd0c76g0!App".to_string())
                }
            },
        )
        .unwrap();

        assert_eq!(selected.status, SkydiveStatus::Unverified);
        assert_eq!(selected.root, store_pkg);
        assert_eq!(selected.unverified_aumid.as_deref(), Some(expected_aumid));

        assert!(is_chatgpt_desktop_aumid("OpenAI.ChatGPT-Desktop_2p2nqsd0c76g0!App"), "旧包名仍兼容");
        for bad in ["OpenAI.Codex_!App", "OpenAI.Codex_abc!", "OpenAI.Codex_abc", "Other.Codex_abc!App"] {
            assert!(!is_chatgpt_desktop_aumid(bad), "{bad}");
        }

        // 未传 allow_unverified: true 时绝不自动打开。
        assert!(requires_confirmation(&selected.status, false, false));
        assert!(requires_confirmation(&selected.status, true, false));
        // 明确传入 allow_unverified: true 时才放行。
        assert!(!requires_confirmation(&selected.status, false, true));

        // 放行后必须选中该已注册包的精确 AUMID，绝不触碰独立可执行文件或全局协议。
        let target = resolve_windows_open_target(
            &selected,
            |_| panic!("unverified path must use verified unverified_aumid directly"),
            |_| panic!("unverified path must never fall back to executable launch"),
            false,
        )
        .unwrap();
        assert_eq!(
            target,
            WindowsOpenTarget::PackagedAumid(expected_aumid.to_string())
        );

        // 提权（管理员）状态下走普通权限桌面外壳委托激活（ElevatedPackagedAumid），
        // 绝不直接调用提权 ActivateApplication 或回退到可执行文件路径。
        let elevated = resolve_windows_open_target(
            &selected,
            |_| panic!("unverified path must use verified unverified_aumid directly"),
            |_| panic!("unverified path must never fall back to executable launch"),
            true,
        )
        .unwrap();
        assert_eq!(
            elevated,
            WindowsOpenTarget::ElevatedPackagedAumid(expected_aumid.to_string())
        );

        let ready_store = Installation {
            root: store_pkg.clone(),
            status: SkydiveStatus::Ready,
            unverified_aumid: None,
        };
        assert_eq!(
            resolve_windows_open_target(
                &ready_store,
                |_| Some(expected_aumid.to_string()),
                |_| panic!("packaged install must never fall back to standalone executable"),
                true,
            )
            .unwrap(),
            WindowsOpenTarget::ElevatedPackagedAumid(expected_aumid.to_string())
        );

        assert!(ELEVATED_MSIX_ACTIVATION_HINT.contains("管理员"));
        assert!(ELEVATED_MSIX_ACTIVATION_HINT.contains("已检测到 Store 版 ChatGPT / Skydive"));
        // 仅在提权状态下才将 0x80070005 / Access is denied / 拒绝访问归类为 ElevatedProcess；
        // 非提权进程的 0x80070005 应返回 OpenFailed，避免误报需要降权。
        assert_eq!(
            classify_activation_error("0x80070005 Access is denied", true),
            SkydiveStatus::ElevatedProcess
        );
        assert_eq!(
            classify_activation_error("拒绝访问", true),
            SkydiveStatus::ElevatedProcess
        );
        assert_eq!(
            classify_activation_error("generic failure", true),
            SkydiveStatus::ElevatedProcess
        );
        assert_eq!(
            classify_activation_error("0x80070005 Access is denied", false),
            SkydiveStatus::OpenFailed
        );
        assert_eq!(
            classify_activation_error("Access is denied", false),
            SkydiveStatus::OpenFailed
        );
        assert_eq!(
            classify_activation_error("拒绝访问", false),
            SkydiveStatus::OpenFailed
        );
        assert_eq!(
            classify_activation_error("0x800702E4", false),
            SkydiveStatus::ElevatedProcess
        );
        assert_eq!(
            classify_activation_error("ERROR_ELEVATION_REQUIRED", false),
            SkydiveStatus::ElevatedProcess
        );
        assert_eq!(
            classify_activation_error("0x80073CF1 package not found", false),
            SkydiveStatus::OpenFailed
        );

        // 不是正式版 ChatGPT 桌面端的未核实包（如 OpenAI.CodexBeta）不能借 allow_unverified 打开；
        // 显式 allow_unverified = true 且没有可用 unverified_aumid 时应返回 OpenFailed 而非静默循环 Unverified。
        let beta_only = choose_installation(
            Some(beta_pkg.clone()),
            [],
            false,
            None,
            |_, _| None,
            |_| Some("OpenAI.CodexBeta_2p2nqsd0c76g0!App".to_string()),
        );
        assert_eq!(beta_only, Err(SkydiveStatus::Unverified));
        assert_eq!(
            map_unverified_open_error(SkydiveStatus::Unverified, false),
            SkydiveStatus::Unverified
        );
        assert_eq!(
            map_unverified_open_error(SkydiveStatus::Unverified, true),
            SkydiveStatus::OpenFailed
        );
        assert_eq!(
            map_unverified_open_error(SkydiveStatus::MissingDesktop, true),
            SkydiveStatus::MissingDesktop
        );
        let unverified_without_aumid = Installation {
            root: beta_pkg,
            status: SkydiveStatus::Unverified,
            unverified_aumid: None,
        };
        assert_eq!(
            resolve_windows_open_target(
                &unverified_without_aumid,
                |_| None,
                |_| PathBuf::new(),
                false,
            ),
            Err(SkydiveStatus::OpenFailed)
        );
        assert_eq!(
            resolve_windows_open_target(
                &unverified_without_aumid,
                |_| None,
                |_| PathBuf::new(),
                true,
            ),
            Err(SkydiveStatus::OpenFailed)
        );
    }

    #[tokio::test]
    async fn elevated_packaged_activation_delegates_to_desktop_shell_and_preserves_failure_diagnosis() {
        let aumid = "OpenAI.Codex_2p2nqsd0c76g0!App".to_string();
        assert_eq!(
            codex_plus_core::windows_build_shell_apps_folder_target(&aumid).unwrap(),
            "shell:AppsFolder\\OpenAI.Codex_2p2nqsd0c76g0!App"
        );

        // 1. 提权状态 + 桌面外壳处于普通权限且委托成功 → 返回 RequestedViaShell，且不触发直接激活。
        let delegated_ok = open_windows_target_with(
            WindowsOpenTarget::ElevatedPackagedAumid(aumid.clone()),
            || true,
            |_| async { panic!("elevated packaged target must not call direct ActivateApplication") },
            |id| async move {
                assert_eq!(id, "OpenAI.Codex_2p2nqsd0c76g0!App");
                Ok(())
            },
            |_| panic!("elevated packaged target must not spawn standalone executable"),
        )
        .await;
        assert_eq!(delegated_ok, Ok(SkydiveStatus::RequestedViaShell));

        // 2. 提权状态 + 桌面外壳同样提权或委托失败 → 保留准确诊断，返回 ElevatedProcess。
        let delegated_err = open_windows_target_with(
            WindowsOpenTarget::ElevatedPackagedAumid(aumid.clone()),
            || true,
            |_| async { panic!("elevated packaged target must not call direct ActivateApplication") },
            |_| async { Err("桌面外壳（explorer.exe）同样处于管理员权限".to_string()) },
            |_| panic!("elevated packaged target must not spawn standalone executable"),
        )
        .await;
        assert_eq!(delegated_err, Err(SkydiveStatus::ElevatedProcess));

        // 3. 普通权限直接激活成功 → 返回 Requested。
        let direct_ok = open_windows_target_with(
            WindowsOpenTarget::PackagedAumid(aumid.clone()),
            || false,
            |id| async move {
                assert_eq!(id, "OpenAI.Codex_2p2nqsd0c76g0!App");
                Ok(())
            },
            |_| async { panic!("non-elevated target must not use desktop shell delegation") },
            |_| panic!("packaged target must not spawn standalone executable"),
        )
        .await;
        assert_eq!(direct_ok, Ok(SkydiveStatus::Requested));

        // 4. 普通权限直接激活收到普通拒绝访问 → OpenFailed；收到提权错误码 → ElevatedProcess。
        let direct_acl_err = open_windows_target_with(
            WindowsOpenTarget::PackagedAumid(aumid.clone()),
            || false,
            |_| async { Err("0x80070005 Access is denied".to_string()) },
            |_| async { Ok(()) },
            |_| Ok(()),
        )
        .await;
        assert_eq!(direct_acl_err, Err(SkydiveStatus::OpenFailed));

        let direct_elev_err = open_windows_target_with(
            WindowsOpenTarget::PackagedAumid(aumid),
            || false,
            |_| async { Err("0x800702E4 ERROR_ELEVATION_REQUIRED".to_string()) },
            |_| async { Ok(()) },
            |_| Ok(()),
        )
        .await;
        assert_eq!(direct_elev_err, Err(SkydiveStatus::ElevatedProcess));
    }

    #[test]
    fn windows_standalone_chatgpt_install_paths_are_detected_for_skydive() {
        for kind in ["local_programs", "pf_chatgpt", "pf_openai"] {
            let dir = tempfile::tempdir().unwrap();
            let sub_local = dir.path().join("LocalAppData");
            let sub_pf = dir.path().join("ProgramFiles");
            let target = match kind {
                "local_programs" => sub_local.join("Programs").join("ChatGPT"),
                "pf_openai" => sub_pf.join("OpenAI").join("ChatGPT"),
                _ => sub_pf.join("ChatGPT"),
            };
            std::fs::create_dir_all(target.join("resources").join("skydive")).unwrap();
            std::fs::write(target.join("ChatGPT.exe"), "app").unwrap();
            std::fs::write(target.join("resources").join("app.asar"), "electron").unwrap();
            std::fs::write(
                target.join("resources").join("skydive").join("Skydive.exe"),
                "",
            )
            .unwrap();

            let discovered = codex_plus_core::app_paths::windows_standalone_chatgpt_app_dirs_from(
                Some(&sub_local),
                Some(&sub_pf),
                None,
            );
            assert_eq!(discovered, vec![target.clone()], "{kind}");

            let installation = choose_installation(
                None,
                discovered,
                false,
                None,
                companion_present,
                no_aumid,
            )
            .unwrap();
            assert_eq!(installation.root, target, "{kind}");
            assert_eq!(installation.status, SkydiveStatus::Ready, "{kind}");
        }
    }

    #[test]
    fn macos_renamed_and_subdirectory_chatgpt_bundles_are_discovered_via_bundle_id() {
        let temp = tempfile::tempdir().unwrap();
        let apps_root = temp.path().join("Applications");

        let make_bundle = |app: &Path, bundle_id: &str, with_skydive: bool| {
            let contents = app.join("Contents");
            std::fs::create_dir_all(&contents).unwrap();
            std::fs::write(
                contents.join("Info.plist"),
                format!(
                    r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0">
<dict>
  <key>CFBundleIdentifier</key>
  <string>{bundle_id}</string>
</dict>
</plist>
"#
                ),
            )
            .unwrap();
            if with_skydive {
                let helper = app.join("Contents/Resources/Skydive.app/Contents/MacOS/Skydive");
                std::fs::create_dir_all(helper.parent().unwrap()).unwrap();
                std::fs::write(helper, "").unwrap();
            }
        };

        let codex = apps_root.join("Codex.app");
        let renamed = apps_root.join("ChatGPT 2.app");
        let subdir = apps_root.join("AI").join("ChatGPT Work.app");
        let unrelated = apps_root.join("Other.app");
        make_bundle(&codex, "com.openai.codex", false);
        make_bundle(&renamed, "com.openai.chat", true);
        make_bundle(&subdir, "com.openai.chatgpt", true);
        make_bundle(&unrelated, "com.example.other", true);

        let candidates = macos_alternate_candidates(&[apps_root]);
        assert!(candidates.contains(&codex));
        assert!(candidates.contains(&renamed));
        assert!(candidates.contains(&subdir));
        assert!(!candidates.contains(&unrelated));

        let installation = choose_installation(
            Some(codex.clone()),
            candidates.clone(),
            true,
            Some(26),
            companion_present,
            no_aumid,
        )
        .unwrap();
        assert_eq!(installation.root, renamed);
        assert_eq!(installation.status, SkydiveStatus::AlternateAvailable);

        // 仅子目录安装含 Skydive 时也能选中子目录里的 bundle。
        let subdir_only = choose_installation(
            Some(codex),
            candidates,
            true,
            Some(26),
            |root, mac| {
                if root == renamed {
                    Some(false)
                } else {
                    companion_present(root, mac)
                }
            },
            no_aumid,
        )
        .unwrap();
        assert_eq!(subdir_only.root, subdir);
        assert_eq!(subdir_only.status, SkydiveStatus::AlternateAvailable);
    }
}
