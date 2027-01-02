use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use codex_plus_core::app_paths::{
    build_codex_executable, codex_app_version, derive_packaged_app_user_model_id,
    find_bundled_codex_cli, find_latest_codex_app_dir, find_latest_codex_app_dir_from_roots,
    find_macos_codex_app, normalize_codex_app_path,
    resolve_codex_app_dir_with_saved, user_data_candidates_from,
};
use codex_plus_core::launcher::{
    CodexLaunch, DefaultLaunchHooks, LaunchHooks, LaunchOptions, MacosCleanupPolicy,
    MacosDebugLaunchAction, browser_identity_changed, build_codex_arguments,
    build_codex_arguments_for_settings, build_codex_command,
    build_macos_open_command, build_packaged_activation, launch_and_inject_with_hooks,
    select_macos_debug_launch_action,
};
#[cfg(windows)]
use codex_plus_core::launcher::{WindowsProcessControlStrategy, windows_process_control_strategy};
use codex_plus_core::ports::{
    select_packaged_codex_debug_port_with, select_platform_loopback_port_with,
};
use codex_plus_core::settings::{
    BackendSettings, RelayMode, RelayModelRoute, RelayProfile, RelayProtocol,
};
use codex_plus_core::status::StatusStore;

#[test]
fn browser_identity_change_requires_two_distinct_observations() {
    assert!(!browser_identity_changed(None, "browser-a"));
    assert!(!browser_identity_changed(Some("browser-a"), "browser-a"));
    assert!(browser_identity_changed(Some("browser-a"), "browser-b"));
}

#[tokio::test]
async fn fake_launch_does_not_connect_to_cdp_after_successful_injection() {
    let _state = crate::common::IsolatedTestState::new();
    let temp = tempfile::tempdir().unwrap();
    let app_dir = temp.path().join("Codex.app");
    std::fs::create_dir(&app_dir).unwrap();
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let hooks = FakeHooks::new(Arc::new(Mutex::new(Vec::new())));
    let handle = launch_and_inject_with_hooks(
        LaunchOptions {
            app_dir: Some(app_dir),
            debug_port: listener.local_addr().unwrap().port(),
            status_store: StatusStore::new(temp.path().join("status.json")),
            ..LaunchOptions::default()
        },
        &hooks,
    )
    .await
    .unwrap();
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(100), listener.accept())
            .await
            .is_err()
    );
    handle.wait_for_codex_exit().await.unwrap();
}

#[tokio::test]
async fn launch_receipt_status_and_injection_follow_final_wrapper_port() {
    let _state = crate::common::IsolatedTestState::new();
    let temp = tempfile::tempdir().unwrap();
    let app = temp.path().join("Codex.app");
    std::fs::create_dir(&app).unwrap();
    let events = Arc::new(Mutex::new(Vec::new()));
    let hooks = FakeHooks::new(events.clone()).with_launch_result(CodexLaunch::Process {
        command: vec!["ChatGPT.exe".into(), "--remote-debugging-port=19451".into()],
        wait_strategy: codex_plus_core::launcher::ProcessWaitStrategy::ExternalWaitCommand,
        macos_cleanup_policy: None,
    });
    let handle = launch_and_inject_with_hooks(
        LaunchOptions {
            app_dir: Some(app),
            debug_port: 19450,
            helper_port: 19452,
            status_store: StatusStore::new(temp.path().join("status.json")),
            codex_home: Some(temp.path().join("codex-home")),
            sqlite_home: Some(temp.path().join("sqlite-home")),
            state_dir: Some(temp.path().join("state")),
            replace_blocking_main_instance: false,
        },
        &hooks,
    )
    .await
    .unwrap();
    assert_eq!(handle.debug_port, 19451);
    let status = handle.status_store.load_latest().unwrap().unwrap();
    assert_eq!(status.debug_port, Some(19451));
    assert_eq!(status.helper_port, Some(19452));
    assert!(
        events
            .lock()
            .unwrap()
            .contains(&"inject:19451:19452".into())
    );
    assert!(
        !events
            .lock()
            .unwrap()
            .contains(&"inject:19450:19452".into())
    );
}

#[test]
fn app_paths_find_latest_windows_package_prefers_highest_version_app_dir() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(temp.path().join("OpenAI.Codex_1.2.3.0_x64__abc/app")).unwrap();
    std::fs::create_dir_all(temp.path().join("OpenAI.Codex_26.429.8261.0_x64__abc/app")).unwrap();
    std::fs::create_dir_all(temp.path().join("OpenAI.Codex_not-a-version_x64__abc")).unwrap();

    let latest = find_latest_codex_app_dir(temp.path()).unwrap();

    assert_eq!(
        latest,
        temp.path().join("OpenAI.Codex_26.429.8261.0_x64__abc/app")
    );
}

#[test]
fn app_paths_find_latest_windows_package_prefers_codex_over_chatgpt_desktop() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(temp.path().join("OpenAI.Codex_26.707.3748.0_x64__abc/app")).unwrap();
    std::fs::create_dir_all(
        temp.path()
            .join("OpenAI.ChatGPT-Desktop_1.2026.133.0_x64__abc/app"),
    )
    .unwrap();
    std::fs::create_dir_all(
        temp.path()
            .join("OpenAI.ChatGPT-Desktop_2026.514.421.0_neutral_~_abc/app"),
    )
    .unwrap();

    let latest = find_latest_codex_app_dir(temp.path()).unwrap();

    assert_eq!(
        latest,
        temp.path()
            .join("OpenAI.Codex_26.707.3748.0_x64__abc")
            .join("app")
    );
    assert_eq!(codex_app_version(&latest).as_deref(), Some("26.707.3748.0"));
    assert_eq!(
        derive_packaged_app_user_model_id(&latest).as_deref(),
        Some("OpenAI.Codex_abc!App")
    );
}

#[test]
fn app_paths_find_latest_windows_package_keeps_non_classic_chatgpt_desktop_fallback() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(
        temp.path()
            .join("OpenAI.ChatGPT-Desktop_1.2026.133.0_x64__abc/app"),
    )
    .unwrap();
    std::fs::create_dir_all(
        temp.path()
            .join("OpenAI.ChatGPT-Desktop_2026.514.421.0_neutral_~_abc/app"),
    )
    .unwrap();

    let latest = find_latest_codex_app_dir(temp.path()).unwrap();

    assert_eq!(
        latest,
        temp.path()
            .join("OpenAI.ChatGPT-Desktop_2026.514.421.0_neutral_~_abc")
            .join("app")
    );
    assert_eq!(
        codex_app_version(&latest).as_deref(),
        Some("2026.514.421.0")
    );
    assert_eq!(
        derive_packaged_app_user_model_id(&latest).as_deref(),
        Some("OpenAI.ChatGPT-Desktop_abc!App")
    );
}

#[test]
fn app_paths_find_latest_windows_package_detects_beta_package() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(
        temp.path()
            .join("OpenAI.CodexBeta_26.527.7698.0_x64__2p2nqsd0c76g0/app"),
    )
    .unwrap();

    let latest = find_latest_codex_app_dir(temp.path()).unwrap();

    assert_eq!(
        latest,
        temp.path()
            .join("OpenAI.CodexBeta_26.527.7698.0_x64__2p2nqsd0c76g0/app")
    );
    assert_eq!(codex_app_version(&latest).as_deref(), Some("26.527.7698.0"));
    assert_eq!(
        derive_packaged_app_user_model_id(&latest).as_deref(),
        Some("OpenAI.CodexBeta_2p2nqsd0c76g0!App")
    );
}

#[test]
fn app_paths_find_latest_windows_package_returns_package_when_app_dir_missing() {
    let temp = tempfile::tempdir().unwrap();
    let package = temp.path().join("OpenAI.Codex_26.429.8261.0_x64__abc");
    std::fs::create_dir_all(&package).unwrap();
    std::fs::write(package.join("ChatGPT.exe"), "").unwrap();

    assert_eq!(find_latest_codex_app_dir(temp.path()).unwrap(), package);
}

#[test]
fn app_paths_find_latest_windows_package_checks_roots_before_fallback() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("WindowsApps");
    std::fs::create_dir_all(root.join("OpenAI.Codex_1.0.0.0_x64__abc/app")).unwrap();
    std::fs::create_dir_all(root.join("OpenAI.Codex_26.513.3673.0_x64__abc/app")).unwrap();

    let latest = find_latest_codex_app_dir_from_roots(&[root]).unwrap();

    assert!(latest.ends_with("OpenAI.Codex_26.513.3673.0_x64__abc/app"));
}

#[cfg(windows)]
#[test]
fn app_paths_keep_explicit_store_path_override_without_re_resolving() {
    let temp = tempfile::tempdir().unwrap();
    let explicit = temp
        .path()
        .join("OpenAI.Codex_26.707.3748.0_x64__abc")
        .join("app");
    std::fs::create_dir_all(&explicit).unwrap();

    let resolved = resolve_codex_app_dir_with_saved(Some(&explicit), None);

    assert_eq!(resolved.as_deref(), Some(explicit.as_path()));
}

#[test]
fn app_paths_find_latest_windows_package_prefers_codex_over_chatgpt_desktop_across_roots() {
    let temp = tempfile::tempdir().unwrap();
    let root_a = temp.path().join("WindowsAppsA");
    let root_b = temp.path().join("WindowsAppsB");
    std::fs::create_dir_all(root_a.join("OpenAI.Codex_26.999.0.0_x64__abc/app")).unwrap();
    std::fs::create_dir_all(root_b.join("OpenAI.ChatGPT-Desktop_1.2026.133.0_x64__abc/app"))
        .unwrap();

    let latest = find_latest_codex_app_dir_from_roots(&[root_a, root_b]).unwrap();

    assert!(latest.ends_with("OpenAI.Codex_26.999.0.0_x64__abc/app"));
}

#[test]
fn app_paths_extracts_codex_version_from_windows_package_app_dir() {
    let app_dir =
        PathBuf::from(r"C:\Program Files\WindowsApps\OpenAI.Codex_26.513.3673.0_x64__abc\app");

    assert_eq!(
        codex_app_version(&app_dir).as_deref(),
        Some("26.513.3673.0")
    );
}

#[test]
fn app_paths_extracts_codex_version_from_portable_version_file() {
    let temp = tempfile::tempdir().unwrap();
    let app_dir = temp.path().join("versions").join("current");
    std::fs::create_dir_all(&app_dir).unwrap();
    std::fs::write(app_dir.join("Codex.exe"), "").unwrap();
    std::fs::write(app_dir.join("version"), "42.1.0\n").unwrap();

    assert_eq!(codex_app_version(&app_dir).as_deref(), Some("42.1.0"));
}

#[test]
fn app_paths_prefers_portable_directory_version_over_internal_version_file() {
    let temp = tempfile::tempdir().unwrap();
    let app_dir = temp.path().join("versions").join("26.519.2736.0");
    std::fs::create_dir_all(&app_dir).unwrap();
    std::fs::write(app_dir.join("Codex.exe"), "").unwrap();
    std::fs::write(app_dir.join("version"), "42.1.0\n").unwrap();

    assert_eq!(
        codex_app_version(&app_dir).as_deref(),
        Some("26.519.2736.0")
    );
}

#[cfg(windows)]
#[test]
fn app_paths_resolves_portable_current_link_to_directory_version() {
    let temp = tempfile::tempdir().unwrap();
    let versions = temp.path().join("versions");
    let target = versions.join("26.519.2736.0");
    let current = versions.join("current");
    std::fs::create_dir_all(&target).unwrap();
    std::fs::write(target.join("Codex.exe"), "").unwrap();
    std::fs::write(target.join("version"), "42.1.0\n").unwrap();
    // Windows 创建目录符号链接需要额外特权；无权限的机器跳过这个环境专用回归。
    if std::os::windows::fs::symlink_dir(&target, &current).is_err() {
        return;
    }

    assert_eq!(
        codex_app_version(&current).as_deref(),
        Some("26.519.2736.0")
    );
}

#[test]
fn app_paths_extracts_codex_version_from_macos_bundle_plist() {
    let temp = tempfile::tempdir().unwrap();
    let app = temp.path().join("OpenAI Codex.app");
    let contents = app.join("Contents");
    std::fs::create_dir_all(&contents).unwrap();
    std::fs::write(
        contents.join("Info.plist"),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0">
<dict>
  <key>CFBundleVersion</key>
  <string>26.500.0</string>
  <key>CFBundleShortVersionString</key>
  <string>26.513.3673</string>
</dict>
</plist>
"#,
    )
    .unwrap();

    assert_eq!(codex_app_version(&app).as_deref(), Some("26.513.3673"));
}

#[test]
fn app_paths_user_data_candidates_include_local_and_roaming_variants() {
    let local = PathBuf::from(r"C:\Users\me\AppData\Local");
    let roaming = PathBuf::from(r"C:\Users\me\AppData\Roaming");

    let candidates = user_data_candidates_from(Some(&local), Some(&roaming));

    assert_eq!(
        candidates,
        vec![
            local.join("OpenAI").join("ChatGPT"),
            local.join("OpenAI.ChatGPT-Desktop"),
            local.join("ChatGPT"),
            local.join("OpenAI").join("Codex"),
            local.join("OpenAI.Codex"),
            local.join("Codex"),
            roaming.join("OpenAI").join("ChatGPT"),
            roaming.join("OpenAI.ChatGPT-Desktop"),
            roaming.join("ChatGPT"),
            roaming.join("OpenAI").join("Codex"),
            roaming.join("OpenAI.Codex"),
            roaming.join("Codex"),
        ]
    );
}

#[test]
fn app_paths_find_macos_codex_app_prefers_first_search_root_and_known_names() {
    let temp = tempfile::tempdir().unwrap();
    let system_root = temp.path().join("Applications");
    let user_root = temp.path().join("Users/me/Applications");
    let system_app = system_root.join("OpenAI Codex.app");
    let user_app = user_root.join("Codex.app");
    std::fs::create_dir_all(&system_app).unwrap();
    std::fs::create_dir_all(&user_app).unwrap();

    assert_eq!(
        find_macos_codex_app(&[system_root, user_root]).unwrap(),
        system_app
    );
}

#[test]
fn app_paths_prefers_codex_app_over_chatgpt_app() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("Applications");
    let codex = root.join("Codex.app");
    let chatgpt = root.join("ChatGPT.app");
    std::fs::create_dir_all(&codex).unwrap();
    std::fs::create_dir_all(&chatgpt).unwrap();

    assert_eq!(
        find_macos_codex_app(&[root]).as_deref(),
        Some(codex.as_path())
    );
}

#[test]
fn app_paths_preserves_legacy_macos_candidates_before_chatgpt_app() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("Applications");
    let legacy = root.join("OpenAI Codex.app");
    let chatgpt = root.join("ChatGPT.app");
    std::fs::create_dir_all(&legacy).unwrap();
    std::fs::create_dir_all(&chatgpt).unwrap();

    assert_eq!(
        find_macos_codex_app(&[root]).as_deref(),
        Some(legacy.as_path())
    );
}

#[test]
fn app_paths_build_macos_bundle_executable() {
    let app = PathBuf::from("/Applications/OpenAI Codex.app");

    assert_eq!(
        build_codex_executable(&app),
        PathBuf::from("/Applications/OpenAI Codex.app/Contents/MacOS/Codex")
    );
}

#[test]
fn app_paths_finds_macos_bundled_codex_cli() {
    let temp = tempfile::tempdir().unwrap();
    let app = temp.path().join("ChatGPT.app");
    let cli = app.join("Contents/Resources/codex");
    std::fs::create_dir_all(cli.parent().unwrap()).unwrap();
    std::fs::write(&cli, "").unwrap();

    assert_eq!(find_bundled_codex_cli(&app).as_deref(), Some(cli.as_path()));

    let current_cli = app.join("Contents/Resources/codex-cli/bin/codex");
    std::fs::create_dir_all(current_cli.parent().unwrap()).unwrap();
    std::fs::write(&current_cli, "").unwrap();
    assert_eq!(find_bundled_codex_cli(&app).as_deref(), Some(current_cli.as_path()));
}

#[test]
fn app_paths_finds_windows_bundled_codex_cli() {
    let temp = tempfile::tempdir().unwrap();
    let app = temp.path().join("OpenAI.Codex_1.0.0.0_x64__abc/app");
    let cli = app.join("resources/codex.exe");
    std::fs::create_dir_all(cli.parent().unwrap()).unwrap();
    std::fs::write(&cli, "").unwrap();

    assert_eq!(find_bundled_codex_cli(&app).as_deref(), Some(cli.as_path()));
}

#[test]
fn app_paths_returns_none_when_bundled_codex_cli_is_missing() {
    let temp = tempfile::tempdir().unwrap();
    let app = temp.path().join("ChatGPT.app");
    std::fs::create_dir_all(app.join("Contents/Resources")).unwrap();

    assert_eq!(find_bundled_codex_cli(&app), None);
}

#[test]
fn app_paths_finds_chatgpt_bundle_and_uses_its_declared_executable() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("Applications");
    let app = root.join("ChatGPT.app");
    let contents = app.join("Contents");
    let macos = contents.join("MacOS");
    std::fs::create_dir_all(&macos).unwrap();
    std::fs::write(
        contents.join("Info.plist"),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0">
<dict>
  <key>CFBundleIdentifier</key>
  <string>com.openai.codex</string>
  <key>CFBundleExecutable</key>
  <string>ChatGPT</string>
</dict>
</plist>
"#,
    )
    .unwrap();
    std::fs::write(macos.join("ChatGPT"), "").unwrap();

    assert_eq!(
        find_macos_codex_app(&[root]).as_deref(),
        Some(app.as_path())
    );
    assert_eq!(build_codex_executable(&app), macos.join("ChatGPT"));
}

#[test]
fn app_paths_normalizes_executable_and_package_paths() {
    let temp = tempfile::tempdir().unwrap();
    let portable = temp.path().join("CodexPortable");
    let app = portable.join("app");
    std::fs::create_dir_all(&app).unwrap();
    std::fs::write(app.join("Codex.exe"), "").unwrap();
    std::fs::create_dir(app.join("resources")).unwrap();
    std::fs::write(app.join("resources/app.asar"), "electron").unwrap();

    assert_eq!(
        normalize_codex_app_path(&app.join("Codex.exe")).as_deref(),
        Some(app.as_path())
    );
    assert_eq!(
        normalize_codex_app_path(&portable).as_deref(),
        Some(app.as_path())
    );
}

#[test]
fn app_paths_prefers_chatgpt_entrypoint_when_portable_bundle_contains_codex_shim() {
    let temp = tempfile::tempdir().unwrap();
    let app = temp.path().join("current");
    std::fs::create_dir_all(&app).unwrap();
    std::fs::write(app.join("Codex.exe"), "").unwrap();
    std::fs::write(app.join("ChatGPT.exe"), "").unwrap();

    assert_eq!(build_codex_executable(&app), app.join("ChatGPT.exe"));
}

#[test]
fn app_paths_normalizes_chatgpt_desktop_executable_and_builds_it() {
    let temp = tempfile::tempdir().unwrap();
    let app = temp
        .path()
        .join("OpenAI.Codex_1.2026.133.0_x64__abc")
        .join("app");
    std::fs::create_dir_all(&app).unwrap();
    std::fs::write(app.join("ChatGPT.exe"), "").unwrap();

    assert_eq!(
        normalize_codex_app_path(&app.join("ChatGPT.exe")).as_deref(),
        Some(app.as_path())
    );
    assert_eq!(build_codex_executable(&app), app.join("ChatGPT.exe"));
    assert_eq!(
        derive_packaged_app_user_model_id(&app).as_deref(),
        Some("OpenAI.Codex_abc!App")
    );
}

#[test]
fn app_paths_saved_path_is_used_when_no_explicit_path_is_provided() {
    let temp = tempfile::tempdir().unwrap();
    let app = temp.path().join("Codex.app");
    std::fs::create_dir_all(&app).unwrap();

    assert_eq!(
        resolve_codex_app_dir_with_saved(None, Some(&app.to_string_lossy())).as_deref(),
        Some(app.as_path())
    );
}

#[test]
fn app_paths_rejects_codex_plus_plus_install_dir_as_codex_app() {
    let temp = tempfile::tempdir().unwrap();
    let manager = temp.path().join("Programs").join("Codex++");
    std::fs::create_dir_all(&manager).unwrap();
    // 真实安装根里是产品自己的文件：管理工具二进制 + 卸载器（见 install/windows.rs）。
    std::fs::write(manager.join("codex-plus-plus-manager.exe"), "").unwrap();
    std::fs::write(manager.join("uninstall.exe"), "").unwrap();

    assert_eq!(normalize_codex_app_path(&manager), None);
    assert_eq!(
        normalize_codex_app_path(&manager.join("codex-plus-plus-manager.exe")),
        None
    );

    let resolved = resolve_codex_app_dir_with_saved(None, Some(&manager.to_string_lossy()));
    assert_ne!(resolved.as_deref(), Some(manager.as_path()));
}

#[test]
fn app_paths_accepts_real_codex_inside_a_codex_plus_plus_named_directory() {
    // issue #1036：用户把真正的 Codex 放在 C:\codex++ 下，按目录名一刀切会连真
    // Codex 一起拒掉（版本为 null、启动报 failed to launch）。目录名只是线索，
    // 没有本产品文件时应当放行。
    let temp = tempfile::tempdir().unwrap();
    let app_dir = temp.path().join("codex++");
    std::fs::create_dir_all(&app_dir).unwrap();
    std::fs::write(app_dir.join("Codex.exe"), "").unwrap();
    std::fs::create_dir(app_dir.join("resources")).unwrap();
    std::fs::write(app_dir.join("resources/app.asar"), "electron").unwrap();

    assert_eq!(
        normalize_codex_app_path(&app_dir).as_deref(),
        Some(app_dir.as_path())
    );
    assert_eq!(
        normalize_codex_app_path(&app_dir.join("Codex.exe")).as_deref(),
        Some(app_dir.as_path())
    );
}

#[test]
fn app_paths_rejects_codex_plus_plus_app_bundle_by_its_macos_executable() {
    // macOS 布局：安装根下是 Codex++.app，Contents/MacOS 里是 bundle 可执行文件名。
    let temp = tempfile::tempdir().unwrap();
    let bundle = temp.path().join("Applications").join("Codex++.app");
    let macos_dir = bundle.join("Contents").join("MacOS");
    std::fs::create_dir_all(&macos_dir).unwrap();
    std::fs::write(macos_dir.join("CodexPlusPlusManager"), "").unwrap();

    assert_eq!(normalize_codex_app_path(&bundle), None);
    assert_eq!(
        normalize_codex_app_path(&macos_dir.join("CodexPlusPlusManager")),
        None
    );
}

#[test]
fn app_paths_reads_version_from_unpacked_manifest_file_name() {
    // issue #1160：免安装/自解包目录（…\Codex\app）没有 MSIX 包目录名也没有
    // version 文件，只有以版本号命名的清单文件。
    let temp = tempfile::tempdir().unwrap();
    let app_dir = temp.path().join("Codex").join("app");
    std::fs::create_dir_all(&app_dir).unwrap();
    std::fs::write(app_dir.join("Codex.exe"), "").unwrap();
    std::fs::write(app_dir.join("149.0.7827.115.manifest"), "").unwrap();

    assert_eq!(
        codex_app_version(&app_dir).as_deref(),
        Some("149.0.7827.115")
    );
}

#[test]
fn app_paths_manifest_version_picks_numerically_highest_and_ignores_noise() {
    let temp = tempfile::tempdir().unwrap();
    let app_dir = temp.path().join("Codex").join("app");
    std::fs::create_dir_all(&app_dir).unwrap();
    std::fs::write(app_dir.join("Codex.exe"), "").unwrap();
    // 字符串比较会把 "115" 判成小于 "20"，必须按数值比较。
    std::fs::write(app_dir.join("149.0.7827.20.manifest"), "").unwrap();
    std::fs::write(app_dir.join("149.0.7827.115.manifest"), "").unwrap();
    // 非版本号命名的清单不能吞进来。
    std::fs::write(app_dir.join("app.manifest"), "").unwrap();
    std::fs::write(app_dir.join("uninstall.manifest"), "").unwrap();

    assert_eq!(
        codex_app_version(&app_dir).as_deref(),
        Some("149.0.7827.115")
    );
}

#[test]
fn app_paths_manifest_version_does_not_override_explicit_version_file() {
    // version 文件是更明确的信号，manifest 只是兜底。
    let temp = tempfile::tempdir().unwrap();
    let app_dir = temp.path().join("versions").join("current");
    std::fs::create_dir_all(&app_dir).unwrap();
    std::fs::write(app_dir.join("Codex.exe"), "").unwrap();
    std::fs::write(app_dir.join("version"), "42.1.0\n").unwrap();
    std::fs::write(app_dir.join("149.0.7827.115.manifest"), "").unwrap();

    assert_eq!(codex_app_version(&app_dir).as_deref(), Some("42.1.0"));
}

#[test]
fn app_paths_rejects_plain_directory_without_codex_executable() {
    let temp = tempfile::tempdir().unwrap();
    let plain = temp.path().join("not-a-codex-app");
    std::fs::create_dir_all(&plain).unwrap();
    std::fs::write(plain.join("readme.txt"), "nope").unwrap();

    assert_eq!(normalize_codex_app_path(&plain), None);
    assert_eq!(normalize_codex_app_path(&plain.join("readme.txt")), None);
}

#[test]
fn app_paths_empty_saved_path_matches_no_saved_path() {
    assert_eq!(
        resolve_codex_app_dir_with_saved(None, Some("")),
        resolve_codex_app_dir_with_saved(None, None)
    );
    assert_eq!(
        resolve_codex_app_dir_with_saved(None, Some("   ")),
        resolve_codex_app_dir_with_saved(None, None)
    );
}

#[test]
fn app_paths_invalid_saved_path_falls_back_instead_of_sticking() {
    let temp = tempfile::tempdir().unwrap();
    let junk = temp.path().join("Codex++");
    std::fs::create_dir_all(&junk).unwrap();

    // 合法独立安装：即使 saved 指向 Codex++，规范化失败后应能落到该候选
    // （通过显式 app_dir 验证回退链之外的合法路径仍可用）
    let standalone = temp.path().join("Programs").join("OpenAI").join("Codex");
    std::fs::create_dir_all(&standalone).unwrap();
    std::fs::write(standalone.join("codex.exe"), "").unwrap();
    std::fs::create_dir(standalone.join("resources")).unwrap();
    std::fs::write(standalone.join("resources/app.asar"), "electron").unwrap();

    assert_eq!(normalize_codex_app_path(&junk), None);
    assert_eq!(
        normalize_codex_app_path(&standalone).as_deref(),
        Some(standalone.as_path())
    );
    assert_eq!(
        resolve_codex_app_dir_with_saved(Some(&standalone), Some(&junk.to_string_lossy()))
            .as_deref(),
        Some(standalone.as_path())
    );
}

#[test]
fn app_paths_rejects_nonexistent_and_empty_directories() {
    let temp = tempfile::tempdir().unwrap();
    // 根本不存在的路径（例如探测生成的候选）不能被误认成应用目录或退回父目录
    let nonexistent = temp.path().join("Codex");
    assert_eq!(normalize_codex_app_path(&nonexistent), None);

    // 即使存在名为 Codex 或 ChatGPT 的空目录，若无有效可执行文件也应拒绝
    let empty_codex = temp.path().join("empty-dir").join("Codex");
    std::fs::create_dir_all(&empty_codex).unwrap();
    assert_eq!(normalize_codex_app_path(&empty_codex), None);
}

/// Linux 的可执行文件名是无扩展名的 `ChatGPT` / `Codex`，而这两个名字只在
/// Linux 构建里被 `is_supported_app_executable_name` / `executable_in_dir`
/// 认作有效，`linux_app_candidates` 的目录扫描也在 `cfg(target_os = "linux")` 内。
/// 因此本测试只在 Linux 上有意义——其他平台上 `normalize_codex_app_path`
/// 正确地返回 None，断言必然失败。
#[cfg(target_os = "linux")]
#[test]
fn app_paths_linux_detects_chatgpt_executable_and_builds_it() {
    let temp = tempfile::tempdir().unwrap();
    let app = temp.path().join("usr").join("lib").join("chatgpt");
    std::fs::create_dir_all(&app).unwrap();
    let bin = app.join("ChatGPT");
    std::fs::write(&bin, "").unwrap();
    std::fs::create_dir(app.join("resources")).unwrap();
    std::fs::write(app.join("resources/app.asar"), "electron").unwrap();
    std::fs::write(app.join("version"), "42.3.0").unwrap();

    // 传入目录
    assert_eq!(
        normalize_codex_app_path(&app).as_deref(),
        Some(app.as_path())
    );
    // 传入可执行文件本身
    assert_eq!(
        normalize_codex_app_path(&bin).as_deref(),
        Some(app.as_path())
    );
    // 版本读取
    assert_eq!(codex_app_version(&app).as_deref(), Some("42.3.0"));
    assert_eq!(build_codex_executable(&app), bin);
}

#[cfg(target_os = "linux")]
#[test]
fn app_paths_linux_finds_codex_app_from_search_roots_avoiding_empty_opt() {
    let temp = tempfile::tempdir().unwrap();
    // 模拟 /opt（空目录）
    let opt = temp.path().join("opt");
    std::fs::create_dir_all(&opt).unwrap();

    // 模拟 /usr/lib/chatgpt/ChatGPT
    let usr_lib = temp.path().join("usr").join("lib");
    let chatgpt_dir = usr_lib.join("chatgpt");
    std::fs::create_dir_all(&chatgpt_dir).unwrap();
    std::fs::write(chatgpt_dir.join("ChatGPT"), "").unwrap();
    std::fs::create_dir(chatgpt_dir.join("resources")).unwrap();
    std::fs::write(chatgpt_dir.join("resources/app.asar"), "electron").unwrap();

    let roots = vec![opt, usr_lib];
    assert_eq!(
        codex_plus_core::app_paths::find_linux_codex_app(&roots).as_deref(),
        Some(chatgpt_dir.as_path())
    );
}

#[test]
#[cfg(target_os = "linux")]
fn live_system_resolves_chatgpt_on_linux_when_installed() {
    let resolved = codex_plus_core::app_paths::resolve_codex_app_dir(None);
    if Path::new("/usr/lib/chatgpt").is_dir() {
        assert_eq!(resolved.as_deref(), Some(Path::new("/usr/lib/chatgpt")));
        let exe = codex_plus_core::app_paths::build_codex_executable(&resolved.unwrap());
        assert_eq!(exe, PathBuf::from("/usr/lib/chatgpt/ChatGPT"));
    }
}

#[test]
fn launcher_builds_debug_arguments_and_commands() {
    let app_dir = PathBuf::from(r"C:\Codex\app");

    assert_eq!(
        build_codex_arguments(9229, &[]),
        vec![
            "--remote-debugging-port=9229".to_string(),
            "--remote-allow-origins=http://127.0.0.1:9229".to_string(),
        ]
    );
    let command = build_codex_command(&app_dir, 9229, &[]);
    assert_eq!(command[1], "--remote-debugging-port=9229");
    assert_eq!(command[2], "--remote-allow-origins=http://127.0.0.1:9229");
}

#[test]
fn launcher_does_not_override_codex_app_environment() {
    let source = include_str!("../../src/launcher.rs");

    assert!(!source.contains(".envs(codex_process_environment())"));
    assert!(!source.contains("activate_packaged_app_with_environment"));
    assert!(!source.contains("with_temporary_proxy_environment"));
}

#[test]
fn launcher_uses_all_com_server_contexts_for_packaged_app_activation() {
    let source = include_str!("../../src/launcher.rs");

    assert!(source.contains("CoCreateInstance(&ApplicationActivationManager, None, CLSCTX_ALL)?"));
    assert!(!source.contains("CLSCTX_LOCAL_SERVER"));
}

#[test]
fn launcher_does_not_prepare_projectless_main_window() {
    let source = include_str!("../../src/launcher.rs");

    assert!(!source.contains("prepare_projectless_main_window_nonfatal"));
    assert!(!source.contains("launcher.prelaunch"));
}

#[test]
fn launcher_appends_extra_codex_arguments_after_debug_arguments() {
    let app_dir = PathBuf::from(r"C:\Codex\app");
    let extra_args = vec![
        "--force_high_performance_gpu".to_string(),
        "  ".to_string(),
        "--enable-features=UseOzonePlatform".to_string(),
    ];

    assert_eq!(
        build_codex_arguments(9229, &extra_args),
        vec![
            "--remote-debugging-port=9229".to_string(),
            "--remote-allow-origins=http://127.0.0.1:9229".to_string(),
            "--force_high_performance_gpu".to_string(),
            "--enable-features=UseOzonePlatform".to_string(),
        ]
    );
    let command = build_codex_command(&app_dir, 9229, &extra_args);
    assert_eq!(command[1], "--remote-debugging-port=9229");
    assert_eq!(command[2], "--remote-allow-origins=http://127.0.0.1:9229");
    assert_eq!(command[3], "--force_high_performance_gpu");
    assert_eq!(command[4], "--enable-features=UseOzonePlatform");
}

#[test]
fn launcher_ignores_retired_fast_startup_and_preserves_manual_extra_arguments() {
    for old_value in [
        serde_json::json!(true),
        serde_json::json!(false),
        serde_json::json!("legacy"),
    ] {
        let settings: BackendSettings = serde_json::from_value(serde_json::json!({
            "codexAppFastStartup": old_value,
        }))
        .unwrap();
        let args = build_codex_arguments_for_settings(9229, &settings);
        assert_eq!(args, build_codex_arguments(9229, &[]));
        assert!(
            serde_json::to_value(&settings)
                .unwrap()
                .get("codexAppFastStartup")
                .is_none()
        );
    }

    let manual_argument = "--host-resolver-rules=MAP example.test 127.0.0.1";
    let settings: BackendSettings = serde_json::from_value(serde_json::json!({
        "codexAppFastStartup": true,
        "codexExtraArgs": [manual_argument],
    }))
    .unwrap();
    assert_eq!(
        build_codex_arguments_for_settings(9229, &settings),
        build_codex_arguments(9229, &[manual_argument.to_string()])
    );
}

#[test]
fn launcher_constructs_windows_packaged_activation_without_real_app() {
    let app_dir = PathBuf::from(
        r"C:\Program Files\WindowsApps\OpenAI.Codex_26.506.2212.0_x64__2p2nqsd0c76g0\app",
    );

    // 这里验证的是「目录名 → AUMID」这条推导规则；包是否已在系统注册属于另一层
    // （packaged_app_user_model_id，见 app_paths.rs 的单元测试），测试机上无从构造。
    let aumid = derive_packaged_app_user_model_id(&app_dir).unwrap();
    assert_eq!(aumid, "OpenAI.Codex_2p2nqsd0c76g0!App");
    assert_eq!(
        build_packaged_activation(&aumid, 9229, &[]),
        CodexLaunch::PackagedActivation {
            app_user_model_id: "OpenAI.Codex_2p2nqsd0c76g0!App".to_string(),
            arguments: "--remote-debugging-port=9229 --remote-allow-origins=http://127.0.0.1:9229"
                .to_string(),
            process_id: None,
        }
    );
}

#[test]
fn derive_packaged_app_user_model_id_reads_application_id_from_manifest() {
    // 新版 ChatGPT Desktop 可能调整 manifest 中的 Application Id（见 issue #2148）。
    // 这段校验曾被 #2202 的 799ef0c9 静默回退掉，导致 #2308/#2310 的「该进程没有
    // 程序包标识符」；恢复实现时一并恢复测试，避免再次无声丢失。
    let temp = tempfile::tempdir().unwrap();
    let package_dir = temp
        .path()
        .join("OpenAI.ChatGPT-Desktop_1.2026.190.0_x64__2p2nqsd0c76g0");
    let app_dir = package_dir.join("app");
    std::fs::create_dir_all(&app_dir).unwrap();
    std::fs::write(
        package_dir.join("AppxManifest.xml"),
        concat!(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?>",
            "<Package xmlns=\"http://schemas.microsoft.com/appx/manifest/foundation/windows10\"> ",
            "<Applications><Application Id=\"ChatGPTDesktop\" ",
            "Executable=\"app\\ChatGPT.exe\" EntryPoint=\"Windows.FullTrustApplication\"/>",
            "</Applications></Package>"
        ),
    )
    .unwrap();

    assert_eq!(
        derive_packaged_app_user_model_id(&app_dir).as_deref(),
        Some("OpenAI.ChatGPT-Desktop_2p2nqsd0c76g0!ChatGPTDesktop")
    );
}

#[test]
fn derive_packaged_app_user_model_id_falls_back_to_default_id_without_manifest() {
    // manifest 缺失/不可读时保持旧行为（仍使用历史默认值 "App"）。
    let temp = tempfile::tempdir().unwrap();
    let package_dir = temp
        .path()
        .join("OpenAI.Codex_26.506.2212.0_x64__2p2nqsd0c76g0");
    let app_dir = package_dir.join("app");
    std::fs::create_dir_all(&app_dir).unwrap();

    assert_eq!(
        derive_packaged_app_user_model_id(&app_dir).as_deref(),
        Some("OpenAI.Codex_2p2nqsd0c76g0!App")
    );
}

#[test]
fn launcher_packaged_activation_appends_extra_codex_arguments() {
    let app_dir = PathBuf::from(
        r"C:\Program Files\WindowsApps\OpenAI.Codex_26.506.2212.0_x64__2p2nqsd0c76g0\app",
    );
    let extra_args = vec!["--force_high_performance_gpu".to_string()];
    let aumid = derive_packaged_app_user_model_id(&app_dir).unwrap();

    assert_eq!(
        build_packaged_activation(&aumid, 9229, &extra_args),
        CodexLaunch::PackagedActivation {
            app_user_model_id: "OpenAI.Codex_2p2nqsd0c76g0!App".to_string(),
            arguments:
                "--remote-debugging-port=9229 --remote-allow-origins=http://127.0.0.1:9229 --force_high_performance_gpu"
                    .to_string(),
            process_id: None,
        }
    );
}

#[test]
fn launcher_packaged_activation_can_preserve_process_id() {
    let launch = CodexLaunch::PackagedActivation {
        app_user_model_id: "OpenAI.Codex_2p2nqsd0c76g0!App".to_string(),
        arguments: "--remote-debugging-port=9229".to_string(),
        process_id: Some(4242),
    };

    assert_eq!(launch.process_id(), Some(4242));
}

#[test]
fn launcher_keeps_packaged_codex_taskbar_identity_and_icons() {
    let source = include_str!("../../src/launcher.rs");
    // 打包版 Codex 必须保留包自身的 AppUserModelID，否则任务栏白图标且不与原应用合并（#2499、#2668）。
    for forbidden in [
        "apply_codexplusplus_taskbar_after_launch",
        "apply_codexplusplus_taskbar_to_process_window",
        "apply_codexplusplus_window_icon",
        "apply_native_codex_taskbar",
        "apply_codexplusplus_icon",
        "windows_apply_codexplusplus_icon",
        "WM_SETICON",
        "PKEY_AppUserModel",
        "ImplicitAppShortcuts",
    ] {
        assert!(!source.contains(forbidden), "launcher must not override Codex icons: {forbidden}");
    }
    for production in [
        include_str!("../../src/windows_integration.rs"),
        include_str!("../../src/windows_taskbar.rs"),
    ] {
        for forbidden in ["PKEY_AppUserModel_RelaunchIconResource", "WM_SETICON", "ImplicitAppShortcuts"] {
            assert!(!production.contains(forbidden), "integration must not override Codex icons: {forbidden}");
        }
    }
}

#[test]
fn local_relaunch_only_targets_the_fixed_manager() {
    let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../scripts/local-build-processes.mjs");
    let fixture = r#"
import assert from 'node:assert/strict';
import { pathToFileURL } from 'node:url';
const { isManagerCommand } = await import(pathToFileURL(process.argv[1]));
const binary = '/tmp/work +[fixture]/Codex++.app/Contents/MacOS/CodexPlusPlus';
for (const args of ['', ' --autostart', ' --show-update', ' -psn_0_42']) {
    assert.ok(isManagerCommand(binary, binary + args));
}
for (const command of [
    '/Applications/Codex++.app/Contents/MacOS/CodexPlusPlus',
    binary.replace('Codex++.', 'Codexxx.'),
    binary + '.other',
    '/usr/bin/file ' + binary,
    binary + ' --codex-plus-image-mcp --agent fixture',
    binary + ' --codex-plus-deepseek-mcp',
    binary + ' --codex-plus-jiajia-mcp',
    binary + ' --codex-plus-hook',
    binary + ' --unknown-role',
]) {
    assert.ok(!isManagerCommand(binary, command), command);
}
"#;
    let output = std::process::Command::new("node")
        .args(["--input-type=module", "-e", fixture]).arg(script).output().unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
}

#[test]
fn launcher_no_longer_contains_mobile_control_runtime() {
    let launcher_source = include_str!("../../src/launcher.rs");
    let settings_source = include_str!("../../src/settings.rs");
    let workspace_toml = include_str!("../../../../Cargo.toml");

    assert!(!workspace_toml.contains("apps/codex-plus-mobile-relay"));
    assert!(!launcher_source.contains("MobileRelay"));
    assert!(!launcher_source.contains("mobile_relay"));
    assert!(!launcher_source.contains("\"/mobile\""));
    assert!(!launcher_source.contains("CODEX_PLUS_MOBILE"));
    assert!(!settings_source.contains("mobileControl"));
}

#[test]
fn retired_plugin_cache_features_have_no_command_or_startup_entrypoints() {
    let launcher_source = include_str!("../../src/launcher.rs");
    let core_source = include_str!("../../src/lib.rs");
    let launcher_binary_source = include_str!("../../../../apps/codex-plus-launcher/src/main.rs");
    let relay_source = include_str!("../../src/relay_config.rs");
    let command_source = include_str!("../../../../apps/codex-plus-manager/src-tauri/src/commands.rs");
    let command_registry = include_str!("../../../../apps/codex-plus-manager/src-tauri/src/lib.rs");

    assert!(!core_source.contains("pub mod plugin_marketplace;"));
    assert!(!launcher_source.contains("ensure_plugin_marketplace_config"));
    assert!(!launcher_binary_source.contains("ensure_plugin_marketplace_config"));
    assert!(!launcher_source.contains("plugin_marketplace::"));
    assert!(!relay_source.contains("plugin_marketplace::"));
    for command in [
        "plugin_marketplace_status",
        "repair_plugin_marketplace",
        "remote_plugin_marketplace_status",
        "repair_remote_plugin_marketplace",
    ] {
        assert!(!command_source.contains(command));
        assert!(!command_registry.contains(command));
    }
    assert!(core_source.contains("pub mod skills;"));
    assert!(relay_source.contains("preserve_live_marketplace_configs"));
}

#[test]
fn app_paths_uses_native_windows_package_api_without_powershell() {
    let source =
        std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/src/app_paths.rs")).unwrap();

    assert!(source.contains("GetPackagesByPackageFamily"));
    assert!(source.contains("GetPackagePathByFullName"));
    assert!(!source.contains("Command::new(\"powershell\")"));
}

#[test]
fn launcher_packaged_activation_does_not_directly_fallback_to_windowsapps_exe() {
    let source = include_str!("../../src/launcher.rs");

    assert!(!source.contains("launcher.packaged_activation_cdp_unready_direct_fallback"));
    assert!(!source.contains("terminate_windows_process_id(process_id).await"));
}

#[cfg(windows)]
#[test]
fn launcher_windows_packaged_process_management_uses_native_api() {
    assert_eq!(
        windows_process_control_strategy(),
        WindowsProcessControlStrategy::NativeWindowsApi
    );
}

#[test]
fn launcher_macos_open_command_waits_for_app_exit() {
    let command = build_macos_open_command(Path::new("/Applications/Codex.app"), 9229, &[]);

    assert_eq!(command[0], "open");
    assert!(command.contains(&"-n".to_string()));
    assert!(command.contains(&"-W".to_string()));
    assert!(command.contains(&"-a".to_string()));
    assert!(command.contains(&"--args".to_string()));
    assert!(command.contains(&"--remote-debugging-port=9229".to_string()));
}

#[test]
fn launcher_macos_open_command_appends_extra_codex_arguments_after_args() {
    let extra_args = vec!["--force_high_performance_gpu".to_string()];
    let command = build_macos_open_command(Path::new("/Applications/Codex.app"), 9229, &extra_args);
    let args_index = command
        .iter()
        .position(|part| part == "--args")
        .expect("macOS command should contain --args");

    assert_eq!(
        &command[args_index + 1..],
        &[
            "--remote-debugging-port=9229".to_string(),
            "--remote-allow-origins=http://127.0.0.1:9229".to_string(),
            "--force_high_performance_gpu".to_string(),
        ]
    );
}

#[test]
fn ports_windows_falls_back_to_ephemeral_when_requested_is_busy() {
    let selected = select_platform_loopback_port_with(9229, true, |_| false, || 43001);

    assert_eq!(selected, 43001);
}

#[test]
fn ports_packaged_debug_keeps_requested_when_existing_cdp_is_available() {
    let selected = select_packaged_codex_debug_port_with(9229, |_| false, |_| true, || 43001);

    assert_eq!(selected, 9229);
}

#[test]
fn ports_packaged_debug_keeps_requested_when_bindable() {
    let selected = select_packaged_codex_debug_port_with(9229, |_| true, |_| false, || 43001);

    assert_eq!(selected, 9229);
}

/// #247：调试端口被第三方进程（如 macOS 上的 SkyComputerUseService）占用时，
/// 非 Windows 平台也必须改用空闲端口，而不是把请求端口原样交给 Codex。
#[test]
fn ports_packaged_debug_falls_back_even_on_non_windows() {
    let selected = select_packaged_codex_debug_port_with(9229, |_| false, |_| false, || 43001);

    assert_eq!(selected, 43001);
}

#[test]
fn ports_non_windows_keeps_requested_even_when_busy() {
    let selected = select_platform_loopback_port_with(9229, false, |_| false, || 43001);

    assert_eq!(selected, 9229);
}

#[tokio::test]
async fn default_helper_serves_backend_status_over_http() {
    let _state = crate::common::IsolatedTestState::new();
    let hooks = DefaultLaunchHooks::default();
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);

    hooks.start_helper(port).await.unwrap();
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let response = client
        .post(format!("http://127.0.0.1:{port}/backend/status"))
        .json(&serde_json::json!({}))
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success());
    let payload: serde_json::Value = response.json().await.unwrap();
    assert_eq!(payload["status"], "ok");
    assert_eq!(payload["transport"], "http-helper");
    assert!(payload["hideOfficialUsageAlert"].is_boolean());

    let repair_response = client
        .post(format!("http://127.0.0.1:{port}/backend/repair"))
        .json(&serde_json::json!({}))
        .send()
        .await
        .unwrap();
    assert!(!repair_response.status().is_success());

    hooks.shutdown_helper(port).await;
}

#[tokio::test]
async fn default_helper_accepts_diagnostic_log_events_over_http() {
    // 诊断日志路径是进程级状态，与其它测试模块串行。
    let _state = crate::common::global_state_lock();
    let temp = tempfile::tempdir().unwrap();
    let log_path = temp.path().join("codex-plus.log");
    codex_plus_core::diagnostic_log::set_diagnostic_log_path_for_tests(Some(log_path.clone()));
    let hooks = DefaultLaunchHooks::default();
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);

    hooks.start_helper(port).await.unwrap();
    let response = reqwest::Client::builder()
        .no_proxy()
        .build()
        .unwrap()
        .post(format!("http://127.0.0.1:{port}/diagnostics/log"))
        .json(&serde_json::json!({
            "event": "backend_check_failed",
            "message": "fetch failed",
            "helperBase": format!("http://127.0.0.1:{port}")
        }))
        .send()
        .await
        .unwrap();

    assert!(response.status().is_success());
    let payload: serde_json::Value = response.json().await.unwrap();
    assert_eq!(payload["status"], "ok");
    hooks.shutdown_helper(port).await;

    let contents = std::fs::read_to_string(&log_path).unwrap();
    assert!(contents.contains("renderer.backend_check_failed"));
    assert!(contents.contains("fetch failed"));
    codex_plus_core::diagnostic_log::set_diagnostic_log_path_for_tests(None);
}

#[tokio::test]
async fn launch_lifecycle_runs_enabled_maintenance_without_applying_relay_profile() {
    let _state = crate::common::IsolatedTestState::new();
    let temp = tempfile::tempdir().unwrap();
    let app_dir = temp.path().join("Codex.app");
    std::fs::create_dir_all(&app_dir).unwrap();
    let status_store = StatusStore::new(temp.path().join("latest-status.json"));
    let events = Arc::new(Mutex::new(Vec::<String>::new()));
    let hooks = FakeHooks::new(events.clone())
        .with_settings(BackendSettings {
            provider_sync_enabled: true,
            relay_profiles_enabled: true,
            codex_app_plugin_marketplace_unlock: true,
            ..BackendSettings::default()
        })
        .with_launch_result(CodexLaunch::Process {
            command: vec!["codex".to_string()],
            wait_strategy: codex_plus_core::launcher::ProcessWaitStrategy::TrackedChild,
            macos_cleanup_policy: None,
        });

    let handle = launch_and_inject_with_hooks(
        LaunchOptions {
            app_dir: Some(app_dir.clone()),
            debug_port: 9229,
            helper_port: 57321,
            status_store,
            ..Default::default()
        },
        &hooks,
    )
    .await
    .unwrap();
    handle.wait_for_codex_exit().await.unwrap();

    assert_eq!(
        *events.lock().unwrap(),
        vec![
            "select-debug:9229",
            "select-helper:57321",
            "load-settings",
            "provider-sync",
            "start-helper:57321",
            "launch:9229",
            "inject:9229:57321",
            "status:running",
            "wait-codex",
            "shutdown-helper:57321",
        ]
    );
    let events = events.lock().unwrap().clone();
    assert!(!events.contains(&"apply-relay".to_string()));
    assert!(events.contains(&"provider-sync".to_string()));
    assert_eq!(
        handle
            .status_store
            .load_latest()
            .unwrap()
            .unwrap()
            .codex_app
            .as_deref(),
        Some(app_dir.to_string_lossy().as_ref())
    );
}

#[tokio::test]
async fn native_module_reload_runs_only_after_successful_opt_in_launch_injection() {
    let _state = crate::common::IsolatedTestState::new();
    // Fast 与输入预测共用一次启动重载；任一开启都要重载，两者都关时不碰页面。
    for (enhancements, native_fast, native_predictions, injection_ok) in [
        (true, true, false, true),
        (true, false, false, true),
        (false, true, false, true),
        (true, true, false, false),
        (true, false, true, true),
        (false, false, true, true),
        (true, true, true, true),
        (true, false, true, false),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let app_dir = temp.path().join("Codex.app");
        std::fs::create_dir_all(&app_dir).unwrap();
        let events = Arc::new(Mutex::new(Vec::<String>::new()));
        let mut hooks = FakeHooks::new(events.clone()).with_settings(BackendSettings {
            enhancements_enabled: enhancements,
            codex_app_native_fast_unlock: native_fast,
            codex_app_native_predictions: native_predictions,
            relay_profiles_enabled: false,
            ..BackendSettings::default()
        });
        if !injection_ok {
            hooks = hooks.with_inject_error("fixture injection unavailable");
        }
        let handle = launch_and_inject_with_hooks(
            LaunchOptions {
                app_dir: Some(app_dir),
                debug_port: 9229,
                helper_port: 57321,
                status_store: StatusStore::new(temp.path().join("status.json")),
                ..Default::default()
            },
            &hooks,
        )
        .await
        .unwrap();
        handle.wait_for_codex_exit().await.unwrap();
        let events = events.lock().unwrap();
        let reload = events.iter().position(|event| event == "native-modules:9229");
        assert_eq!(
            reload.is_some(),
            enhancements && (native_fast || native_predictions) && injection_ok
        );
        if let Some(reload) = reload {
            let injection = events
                .iter()
                .position(|event| event == "inject:9229:57321")
                .unwrap();
            assert!(injection < reload);
            assert_eq!(
                events
                    .iter()
                    .filter(|event| *event == "native-modules:9229")
                    .count(),
                1
            );
        }
    }
}

#[tokio::test]
async fn launch_lifecycle_passes_configured_extra_args_to_codex_launch() {
    let _state = crate::common::IsolatedTestState::new();
    let temp = tempfile::tempdir().unwrap();
    let app_dir = temp.path().join("Codex.app");
    std::fs::create_dir_all(&app_dir).unwrap();
    let status_store = StatusStore::new(temp.path().join("latest-status.json"));
    let events = Arc::new(Mutex::new(Vec::<String>::new()));
    let hooks = FakeHooks::new(events.clone()).with_settings(BackendSettings {
        codex_extra_args: vec!["--force_high_performance_gpu".to_string()],
        ..BackendSettings::default()
    });

    let handle = launch_and_inject_with_hooks(
        LaunchOptions {
            app_dir: Some(app_dir),
            debug_port: 9229,
            helper_port: 57321,
            status_store,
            ..Default::default()
        },
        &hooks,
    )
    .await
    .unwrap();
    handle.wait_for_codex_exit().await.unwrap();

    assert!(
        events
            .lock()
            .unwrap()
            .contains(&"launch:9229:--force_high_performance_gpu".to_string())
    );
}

#[tokio::test]
async fn launch_lifecycle_keeps_js_injection_with_legacy_launch_mode() {
    let _state = crate::common::IsolatedTestState::new();
    let temp = tempfile::tempdir().unwrap();
    let app_dir = temp.path().join("Codex.app");
    std::fs::create_dir_all(&app_dir).unwrap();
    let status_store = StatusStore::new(temp.path().join("latest-status.json"));
    let events = Arc::new(Mutex::new(Vec::<String>::new()));
    let legacy_settings: BackendSettings = serde_json::from_value(serde_json::json!({
        "launchMode": "relay",
        "enhancementsEnabled": true,
    }))
    .unwrap();
    let hooks = FakeHooks::new(events.clone()).with_settings(legacy_settings);

    let handle = launch_and_inject_with_hooks(
        LaunchOptions {
            app_dir: Some(app_dir),
            debug_port: 9229,
            helper_port: 57321,
            status_store,
            ..Default::default()
        },
        &hooks,
    )
    .await
    .unwrap();
    handle.wait_for_codex_exit().await.unwrap();

    assert_eq!(
        *events.lock().unwrap(),
        vec![
            "select-debug:9229",
            "select-helper:57321",
            "load-settings",
            "start-helper:57321",
            "launch:9229",
            "inject:9229:57321",
            "status:running",
            "wait-codex",
            "shutdown-helper:57321",
        ]
    );
}

#[tokio::test]
async fn launch_lifecycle_skips_helper_and_injection_when_enhancements_disabled() {
    let _state = crate::common::IsolatedTestState::new();
    let temp = tempfile::tempdir().unwrap();
    let app_dir = temp.path().join("Codex.app");
    std::fs::create_dir_all(&app_dir).unwrap();
    let status_store = StatusStore::new(temp.path().join("latest-status.json"));
    let events = Arc::new(Mutex::new(Vec::<String>::new()));
    let hooks = FakeHooks::new(events.clone()).with_settings(BackendSettings {
        enhancements_enabled: false,
        ..BackendSettings::default()
    });

    let handle = launch_and_inject_with_hooks(
        LaunchOptions {
            app_dir: Some(app_dir),
            debug_port: 9229,
            helper_port: 57321,
            status_store,
            ..Default::default()
        },
        &hooks,
    )
    .await
    .unwrap();
    handle.wait_for_codex_exit().await.unwrap();

    assert_eq!(
        *events.lock().unwrap(),
        vec![
            "select-debug:9229",
            "select-helper:57321",
            "load-settings",
            "launch:9229",
            "status:running",
            "wait-codex",
        ]
    );
}

#[tokio::test]
async fn official_mix_responses_profile_starts_fixed_protocol_proxy_without_enhancements() {
    let _state = crate::common::IsolatedTestState::new();
    let temp = tempfile::tempdir().unwrap();
    let app_dir = temp.path().join("Codex.app");
    std::fs::create_dir_all(&app_dir).unwrap();
    let status_store = StatusStore::new(temp.path().join("latest-status.json"));
    let events = Arc::new(Mutex::new(Vec::<String>::new()));
    let hooks = FakeHooks::new(events.clone()).with_settings(BackendSettings {
        enhancements_enabled: false,
        relay_profiles_enabled: true,
        active_relay_id: "official-mix".to_string(),
        relay_profiles: vec![RelayProfile {
            id: "official-mix".to_string(),
            relay_mode: RelayMode::Official,
            official_mix_api_key: true,
            hide_official_usage_alert: false,
            protocol: RelayProtocol::Responses,
            ..RelayProfile::default()
        }],
        ..BackendSettings::default()
    });

    let handle = launch_and_inject_with_hooks(
        LaunchOptions {
            app_dir: Some(app_dir),
            debug_port: 9229,
            helper_port: 58123,
            status_store,
            ..Default::default()
        },
        &hooks,
    )
    .await
    .unwrap();
    handle.wait_for_codex_exit().await.unwrap();

    let events = events.lock().unwrap().clone();
    assert!(!events.contains(&"remote-control-session-recovery".to_string()));
    assert!(!events.contains(&"provider-sync".to_string()));
    assert!(events.contains(&"select-helper:58123".to_string()));
    assert!(events.contains(&"start-helper:57321".to_string()));
    assert!(events.contains(&"shutdown-helper:57321".to_string()));
    assert!(!events.iter().any(|event| event.starts_with("inject:")));
}

fn official_mix_responses_settings() -> BackendSettings {
    BackendSettings {
        enhancements_enabled: false,
        relay_profiles_enabled: true,
        active_relay_id: "official-mix".to_string(),
        relay_profiles: vec![RelayProfile {
            id: "official-mix".to_string(),
            relay_mode: RelayMode::Official,
            official_mix_api_key: true,
            hide_official_usage_alert: false,
            protocol: RelayProtocol::Responses,
            ..RelayProfile::default()
        }],
        ..BackendSettings::default()
    }
}

/// issue #1933：管理器「重启」先强杀旧 launcher 再拉新的，旧 helper 交还 57321 要一小会儿。
/// 该端口写死在 config.toml 的 base_url 里换不了，所以必须等前任让位，
/// 而不是像过去那样一次 bind 失败就中止整个启动。
#[tokio::test]
async fn fixed_protocol_proxy_port_waits_for_the_previous_helper_to_release_it() {
    let _state = crate::common::IsolatedTestState::new();
    let temp = tempfile::tempdir().unwrap();
    let app_dir = temp.path().join("Codex.app");
    std::fs::create_dir_all(&app_dir).unwrap();
    let status_store = StatusStore::new(temp.path().join("latest-status.json"));
    let events = Arc::new(Mutex::new(Vec::<String>::new()));
    let hooks = FakeHooks::new(events.clone())
        .with_settings(official_mix_responses_settings())
        .with_helper_bind_conflicts(3);

    let handle = launch_and_inject_with_hooks(
        LaunchOptions {
            app_dir: Some(app_dir),
            debug_port: 9229,
            helper_port: 58123,
            status_store,
            ..Default::default()
        },
        &hooks,
    )
    .await
    .unwrap();
    handle.wait_for_codex_exit().await.unwrap();

    let events = events.lock().unwrap().clone();
    assert_eq!(
        events
            .iter()
            .filter(|event| event.as_str() == "start-helper-busy:57321")
            .count(),
        3
    );
    assert!(events.contains(&"start-helper:57321".to_string()));
    assert!(events.contains(&"launch:9229".to_string()));
}

/// 等不到就得给出能照着做的说明，而不是裸的 bind 失败。
#[tokio::test]
async fn a_permanently_busy_protocol_proxy_port_reports_what_the_user_should_do() {
    let _state = crate::common::IsolatedTestState::new();
    let temp = tempfile::tempdir().unwrap();
    let app_dir = temp.path().join("Codex.app");
    std::fs::create_dir_all(&app_dir).unwrap();
    let status_store = StatusStore::new(temp.path().join("latest-status.json"));
    let events = Arc::new(Mutex::new(Vec::<String>::new()));
    let hooks = FakeHooks::new(events.clone())
        .with_settings(official_mix_responses_settings())
        .with_helper_bind_conflicts(u32::MAX);

    let error = launch_and_inject_with_hooks(
        LaunchOptions {
            app_dir: Some(app_dir),
            debug_port: 9229,
            helper_port: 58123,
            status_store,
            ..Default::default()
        },
        &hooks,
    )
    .await
    .unwrap_err();

    let message = format!("{error:#}");
    assert!(message.contains("57321"), "unexpected message: {message}");
    assert!(
        message.contains("base_url"),
        "unexpected message: {message}"
    );
    // 端口没起来就不该继续把 Codex 拉起来，否则它会连到没人监听的地址。
    assert!(
        !events
            .lock()
            .unwrap()
            .iter()
            .any(|event| event.starts_with("launch:"))
    );
}

/// issue #2189：Windows 上 57321 被划进 Hyper-V/WSL 的动态端口排除区间（os error 10013）。
/// 重启瞬间同一个错误也可能只是旧套接字还没放开，所以要先等完固定端口的窗口；
/// 窗口结束后仍然失败，才给出保留端口的指引，并且不能把 Codex 拉起来。
#[tokio::test]
async fn a_persistently_forbidden_protocol_proxy_port_fails_after_the_wait_with_actionable_advice()
{
    let _state = crate::common::IsolatedTestState::new();
    let temp = tempfile::tempdir().unwrap();
    let app_dir = temp.path().join("Codex.app");
    std::fs::create_dir_all(&app_dir).unwrap();
    let status_store = StatusStore::new(temp.path().join("latest-status.json"));
    let events = Arc::new(Mutex::new(Vec::<String>::new()));
    let hooks = FakeHooks::new(events.clone())
        .with_settings(official_mix_responses_settings())
        .with_helper_bind_forbidden();

    let error = launch_and_inject_with_hooks(
        LaunchOptions {
            app_dir: Some(app_dir),
            debug_port: 9229,
            helper_port: 58123,
            status_store,
            ..Default::default()
        },
        &hooks,
    )
    .await
    .unwrap_err();

    let message = format!("{error:#}");
    // 核心契约：这是「被系统禁止绑定」而不是「被占用」——两者要走的处理路径不同。
    // 只断言与平台无关的部分，对症文案按平台各自不同，不作为断言目标。
    assert!(
        message.contains("os error 10013"),
        "raw bind error must survive into the message: {message}"
    );
    assert!(
        !message.contains("被其他进程占用"),
        "reserved port must not be reported as busy: {message}"
    );
    assert!(
        !message.contains("被 Windows 保留") || cfg!(windows),
        "Windows-only guidance must not leak onto other platforms: {message}"
    );
    // 永久 10013 要烧完整段等待，而不是第一次就失败，也不是无限重试。
    let expected_attempts = (codex_plus_core::launcher::protocol_proxy_bind_retry_timeout_ms()
        / codex_plus_core::launcher::helper_bind_retry_interval_ms())
        + 1;
    assert_eq!(
        events
            .lock()
            .unwrap()
            .iter()
            .filter(|event| *event == "start-helper-forbidden:57321")
            .count(),
        usize::try_from(expected_attempts).unwrap()
    );
    // 端口没起来就不该继续把 Codex 拉起来，否则它会连到没人监听的地址。
    assert!(
        !events
            .lock()
            .unwrap()
            .iter()
            .any(|event| event.starts_with("launch:"))
    );
}

/// 重启瞬间旧套接字还没放开时，Windows 可能暂时返回 os error 10013。
/// 这不是 Hyper-V 把端口永久划走，短窗口内重试成功后应照常启动。
#[tokio::test]
async fn a_transient_forbidden_protocol_proxy_port_retries_until_it_can_bind() {
    let _state = crate::common::IsolatedTestState::new();
    let temp = tempfile::tempdir().unwrap();
    let app_dir = temp.path().join("Codex.app");
    std::fs::create_dir_all(&app_dir).unwrap();
    let status_store = StatusStore::new(temp.path().join("latest-status.json"));
    let events = Arc::new(Mutex::new(Vec::<String>::new()));
    let hooks = FakeHooks::new(events.clone())
        .with_settings(official_mix_responses_settings())
        .with_helper_bind_forbidden_conflicts(3);

    let handle = launch_and_inject_with_hooks(
        LaunchOptions {
            app_dir: Some(app_dir),
            debug_port: 9229,
            helper_port: 58123,
            status_store,
            ..Default::default()
        },
        &hooks,
    )
    .await
    .unwrap();
    handle.wait_for_codex_exit().await.unwrap();

    let events = events.lock().unwrap().clone();
    assert_eq!(
        events
            .iter()
            .filter(|event| event.as_str() == "start-helper-forbidden:57321")
            .count(),
        3
    );
    assert!(events.contains(&"start-helper:57321".to_string()));
    assert!(events.contains(&"launch:9229".to_string()));
    assert!(
        !events
            .iter()
            .any(|event| event.starts_with("start-helper:58123"))
    );
}

#[tokio::test]
async fn helper_bind_failure_rolls_back_migrated_sessions_and_preserves_the_retry() {
    use codex_plus_core::codex_sqlite::{
        apply_pending_thread_model_migration, peek_pending_thread_model_migration_to,
        record_pending_thread_model_migration,
    };

    let _state = crate::common::IsolatedTestState::new();
    let mut settings = official_mix_responses_settings();
    settings.thread_model_follow_switch_enabled = true;
    let hooks = FakeHooks::new(Arc::new(Mutex::new(Vec::new())))
        .with_settings(settings)
        .with_helper_bind_other_error("fixture bind failure");
    let home = hooks.codex_home_dir();
    let app = home.join("Codex.app");
    std::fs::create_dir(&app).unwrap();
    std::fs::write(home.join("config.toml"), "model = 'new'\n").unwrap();
    let db = rusqlite::Connection::open(home.join("state_5.sqlite")).unwrap();
    db.execute_batch(
        "CREATE TABLE threads(id TEXT PRIMARY KEY, model TEXT);
         INSERT INTO threads VALUES ('one','old'), ('two','new');
         CREATE TABLE changes(id TEXT, model TEXT);
         CREATE TRIGGER track_changes AFTER UPDATE OF model ON threads
         BEGIN INSERT INTO changes VALUES (NEW.id, NEW.model); END;",
    ).unwrap();
    record_pending_thread_model_migration(&home, "old", "new").unwrap();
    let error = launch_and_inject_with_hooks(
        LaunchOptions {
            app_dir: Some(app),
            status_store: StatusStore::new(home.join("status.json")),
            ..Default::default()
        },
        &hooks,
    ).await.unwrap_err();
    assert!(format!("{error:#}").contains("fixture bind failure"), "{error:#}");
    let changes = db.prepare("SELECT id, model FROM changes ORDER BY rowid").unwrap()
        .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))).unwrap()
        .collect::<rusqlite::Result<Vec<_>>>().unwrap();
    assert_eq!(changes, [
        ("one".to_string(), "new".to_string()),
        ("one".to_string(), "old".to_string()),
    ]);
    assert_eq!(peek_pending_thread_model_migration_to(&home).as_deref(), Some("new"));
    assert_eq!(apply_pending_thread_model_migration(&home, true).unwrap(), 1);
    assert!(peek_pending_thread_model_migration_to(&home).is_none());
}

/// 与占用/保留都无关的其他 bind 失败：错误原样冒泡，不误贴「被占用」「被保留」的标签。
#[tokio::test]
async fn an_unrelated_helper_bind_error_is_reported_as_is() {
    let _state = crate::common::IsolatedTestState::new();
    let temp = tempfile::tempdir().unwrap();
    let app_dir = temp.path().join("Codex.app");
    std::fs::create_dir_all(&app_dir).unwrap();
    let status_store = StatusStore::new(temp.path().join("latest-status.json"));
    let events = Arc::new(Mutex::new(Vec::<String>::new()));
    let hooks = FakeHooks::new(events.clone())
        .with_settings(official_mix_responses_settings())
        .with_helper_bind_other_error("simulated unrelated failure");

    let error = launch_and_inject_with_hooks(
        LaunchOptions {
            app_dir: Some(app_dir),
            debug_port: 9229,
            helper_port: 58123,
            status_store,
            ..Default::default()
        },
        &hooks,
    )
    .await
    .unwrap_err();

    let message = format!("{error:#}");
    assert!(
        message.contains("failed to bind helper runtime"),
        "unexpected message: {message}"
    );
    assert!(
        message.contains("simulated unrelated failure"),
        "unexpected message: {message}"
    );
    assert!(!message.contains("被 Windows 保留"));
    assert!(!message.contains("被其他进程占用"));
    assert_eq!(
        events
            .lock()
            .unwrap()
            .iter()
            .filter(|event| *event == "start-helper-error:57321")
            .count(),
        1
    );
}

/// macOS 允许端口释放竞态的六秒重试；其他平台的浮动端口仍立即失败。
#[tokio::test]
async fn a_busy_floating_helper_port_respects_the_platform_retry_budget() {
    let _state = crate::common::IsolatedTestState::new();
    let temp = tempfile::tempdir().unwrap();
    let app_dir = temp.path().join("Codex.app");
    std::fs::create_dir_all(&app_dir).unwrap();
    let status_store = StatusStore::new(temp.path().join("latest-status.json"));
    let events = Arc::new(Mutex::new(Vec::<String>::new()));
    let hooks = FakeHooks::new(events.clone()).with_helper_bind_conflicts(u32::MAX);

    let error = launch_and_inject_with_hooks(
        LaunchOptions {
            app_dir: Some(app_dir),
            debug_port: 9229,
            helper_port: 58123,
            status_store,
            ..Default::default()
        },
        &hooks,
    )
    .await
    .unwrap_err();

    assert!(format!("{error:#}").contains("failed to bind helper runtime"));
    assert_eq!(
        events
            .lock()
            .unwrap()
            .iter()
            .filter(|event| event.starts_with("start-helper-busy:"))
            .count(),
        if cfg!(target_os = "macos") { 31 } else { 1 }
    );
    assert!(
        !events
            .lock()
            .unwrap()
            .iter()
            .any(|event| event.starts_with("launch:"))
    );
}

#[tokio::test]
async fn pending_remote_control_recovery_runs_without_an_official_mix_profile() {
    let _state = crate::common::IsolatedTestState::new();
    let temp = tempfile::tempdir().unwrap();
    let app_dir = temp.path().join("Codex.app");
    std::fs::create_dir_all(&app_dir).unwrap();
    let status_store = StatusStore::new(temp.path().join("latest-status.json"));
    let events = Arc::new(Mutex::new(Vec::<String>::new()));
    let hooks = FakeHooks::new(events.clone()).with_pending_remote_control_session_recoveries();

    let handle = launch_and_inject_with_hooks(
        LaunchOptions {
            app_dir: Some(app_dir),
            debug_port: 9229,
            helper_port: 58123,
            status_store,
            ..Default::default()
        },
        &hooks,
    )
    .await
    .unwrap();
    handle.wait_for_codex_exit().await.unwrap();

    assert!(
        events
            .lock()
            .unwrap()
            .contains(&"remote-control-session-recovery".to_string())
    );
}

#[tokio::test]
async fn official_mix_responses_profile_keeps_proxy_when_profile_switching_is_disabled() {
    let _state = crate::common::IsolatedTestState::new();
    let temp = tempfile::tempdir().unwrap();
    let app_dir = temp.path().join("Codex.app");
    std::fs::create_dir_all(&app_dir).unwrap();
    let status_store = StatusStore::new(temp.path().join("latest-status.json"));
    let events = Arc::new(Mutex::new(Vec::<String>::new()));
    let hooks = FakeHooks::new(events.clone()).with_settings(BackendSettings {
        enhancements_enabled: false,
        relay_profiles_enabled: false,
        active_relay_id: "official-mix".to_string(),
        relay_profiles: vec![RelayProfile {
            id: "official-mix".to_string(),
            relay_mode: RelayMode::Official,
            official_mix_api_key: true,
            hide_official_usage_alert: false,
            protocol: RelayProtocol::Responses,
            ..RelayProfile::default()
        }],
        ..BackendSettings::default()
    });

    let handle = launch_and_inject_with_hooks(
        LaunchOptions {
            app_dir: Some(app_dir),
            debug_port: 9229,
            helper_port: 58123,
            status_store,
            ..Default::default()
        },
        &hooks,
    )
    .await
    .unwrap();
    handle.wait_for_codex_exit().await.unwrap();

    let events = events.lock().unwrap().clone();
    assert!(events.contains(&"select-helper:58123".to_string()));
    assert!(events.contains(&"start-helper:57321".to_string()));
    assert!(events.contains(&"shutdown-helper:57321".to_string()));
    assert!(!events.iter().any(|event| event.starts_with("inject:")));
}

#[tokio::test]
async fn launch_lifecycle_does_not_apply_relay_profile_before_launching_codex() {
    let _state = crate::common::IsolatedTestState::new();
    let temp = tempfile::tempdir().unwrap();
    let app_dir = temp.path().join("Codex.app");
    std::fs::create_dir_all(&app_dir).unwrap();
    let status_store = StatusStore::new(temp.path().join("latest-status.json"));
    let events = Arc::new(Mutex::new(Vec::<String>::new()));
    let hooks = FakeHooks::new(events.clone()).with_settings(BackendSettings {
        relay_profiles_enabled: true,
        ..BackendSettings::default()
    });

    let handle = launch_and_inject_with_hooks(
        LaunchOptions {
            app_dir: Some(app_dir),
            debug_port: 9229,
            helper_port: 57321,
            status_store,
            ..Default::default()
        },
        &hooks,
    )
    .await
    .unwrap();
    handle.wait_for_codex_exit().await.unwrap();

    let events = events.lock().unwrap().clone();
    assert!(!events.contains(&"apply-relay".to_string()));
    assert!(events.contains(&"launch:9229".to_string()));
}

#[tokio::test]
async fn launch_upgrades_legacy_context_catalog_before_starting_codex() {
    let _state = crate::common::IsolatedTestState::new();
    for invalid in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let app_dir = temp.path().join("Codex.app");
        std::fs::create_dir(&app_dir).unwrap();
        let events = Arc::new(Mutex::new(Vec::new()));
        let hooks = FakeHooks::new(events.clone());
        let home = hooks.codex_home_dir();
        std::fs::create_dir(home.join("model-catalogs")).unwrap();
        let catalog_path = home.join("model-catalogs/legacy.json");
        let original = if invalid { "{bad" } else {
            r#"{"models":[{"slug":"chosen","context_window":131072,"max_context_window":131072}]}"#
        };
        std::fs::write(&catalog_path, original).unwrap();
        let original_config =
            "model = 'chosen'\nmodel_catalog_json = 'model-catalogs/legacy.json'\n";
        std::fs::write(home.join("config.toml"), original_config).unwrap();
        let result = launch_and_inject_with_hooks(
            LaunchOptions {
                app_dir: Some(app_dir),
                status_store: StatusStore::new(temp.path().join("latest-status.json")),
                ..Default::default()
            },
            &hooks,
        ).await;
        let handle = result.unwrap();
        if invalid {
            assert!(events.lock().unwrap().iter().any(|event| event.starts_with("launch:")));
            assert_eq!(
                std::fs::read_to_string(home.join("config.toml")).unwrap(),
                original_config
            );
            assert_eq!(std::fs::read_to_string(&catalog_path).unwrap(), original);
            let log =
                std::fs::read_to_string(codex_plus_core::diagnostic_log::diagnostic_log_path())
                    .unwrap();
            assert!(log.contains("launcher.model_catalog_pointer_migration_failed"));
            assert!(log.contains("解析待升级模型目录失败"));
        } else {
            let config: toml_edit::DocumentMut =
                std::fs::read_to_string(home.join("config.toml")).unwrap().parse().unwrap();
            assert_eq!(config["model"].as_str(), Some("chosen"));
            let migrated = Path::new(config["model_catalog_json"].as_str().unwrap());
            assert_ne!(migrated, catalog_path);
            let catalog: serde_json::Value =
                serde_json::from_slice(&std::fs::read(migrated).unwrap()).unwrap();
            assert!(catalog["models"][0]["max_context_window"].is_null());
            assert_eq!(std::fs::read_to_string(&catalog_path).unwrap(), original);
        }
        handle.wait_for_codex_exit().await.unwrap();
    }
}

#[tokio::test]
async fn launch_lifecycle_skips_active_relay_profile_when_supplier_config_disabled() {
    let _state = crate::common::IsolatedTestState::new();
    let temp = tempfile::tempdir().unwrap();
    let app_dir = temp.path().join("Codex.app");
    std::fs::create_dir_all(&app_dir).unwrap();
    let status_store = StatusStore::new(temp.path().join("latest-status.json"));
    let events = Arc::new(Mutex::new(Vec::<String>::new()));
    let hooks = FakeHooks::new(events.clone()).with_settings(BackendSettings {
        relay_profiles_enabled: false,
        ..BackendSettings::default()
    });

    let handle = launch_and_inject_with_hooks(
        LaunchOptions {
            app_dir: Some(app_dir),
            debug_port: 9229,
            helper_port: 57321,
            status_store,
            ..Default::default()
        },
        &hooks,
    )
    .await
    .unwrap();
    handle.wait_for_codex_exit().await.unwrap();

    let events = events.lock().unwrap().clone();
    assert!(!events.contains(&"apply-relay".to_string()));
    assert!(events.contains(&"launch:9229".to_string()));
}

#[tokio::test]
async fn launch_lifecycle_tolerates_duplicate_context_parent_tables_without_applying_relay() {
    let _state = crate::common::IsolatedTestState::new();
    let temp = tempfile::tempdir().unwrap();
    let app_dir = temp.path().join("Codex.app");
    std::fs::create_dir_all(&app_dir).unwrap();
    let status_store = StatusStore::new(temp.path().join("latest-status.json"));
    let events = Arc::new(Mutex::new(Vec::<String>::new()));
    let hooks = FakeHooks::new(events.clone()).with_settings(BackendSettings {
        relay_common_config_contents: "[mcp_servers]\n".to_string(),
        relay_context_config_contents: "[mcp_servers]\n\n[mcp_servers.ida]\ncommand = \"python\"\n"
            .to_string(),
        relay_profiles: vec![RelayProfile {
            id: "relay-a".to_string(),
            name: "Relay A".to_string(),
            relay_mode: codex_plus_core::settings::RelayMode::PureApi,
            config_contents: r#"model = "gpt-5.5"
model_provider = "custom"

[model_providers.custom]
name = "custom"
wire_api = "responses"
requires_openai_auth = true
base_url = "https://relay.example/v1"
experimental_bearer_token = "sk-test"
"#
            .to_string(),
            auth_contents: r#"{"OPENAI_API_KEY":"sk-test"}"#.to_string(),
            ..RelayProfile::default()
        }],
        active_relay_id: "relay-a".to_string(),
        ..BackendSettings::default()
    });

    let handle = launch_and_inject_with_hooks(
        LaunchOptions {
            app_dir: Some(app_dir),
            debug_port: 9229,
            helper_port: 57321,
            status_store,
            ..Default::default()
        },
        &hooks,
    )
    .await
    .unwrap();
    handle.wait_for_codex_exit().await.unwrap();

    let events = events.lock().unwrap().clone();
    assert!(!events.contains(&"apply-relay".to_string()));
    assert!(events.contains(&"launch:9229".to_string()));
}

#[tokio::test]
async fn launch_lifecycle_enters_degraded_mode_and_retries_when_injection_fails() {
    let _state = crate::common::IsolatedTestState::new();
    let temp = tempfile::tempdir().unwrap();
    let app_dir = temp.path().join("Codex.app");
    std::fs::create_dir_all(&app_dir).unwrap();
    let status_store = StatusStore::new(temp.path().join("latest-status.json"));
    let events = Arc::new(Mutex::new(Vec::<String>::new()));
    let hooks = FakeHooks::new(events.clone()).with_inject_error("inject failed");

    let handle = launch_and_inject_with_hooks(
        LaunchOptions {
            app_dir: Some(app_dir),
            debug_port: 9229,
            helper_port: 57321,
            status_store: status_store.clone(),
            ..Default::default()
        },
        &hooks,
    )
    .await
    .unwrap();

    assert_eq!(
        *events.lock().unwrap(),
        vec![
            "select-debug:9229",
            "select-helper:57321",
            "load-settings",
            "start-helper:57321",
            "launch:9229",
            "inject:9229:57321",
            "status:running_degraded",
        ]
    );
    let status = status_store.load_latest().unwrap().unwrap();
    assert_eq!(status.status, "running_degraded");
    assert!(status.message.contains("Codex launched"));

    handle.wait_for_codex_exit().await.unwrap();
    let events = events.lock().unwrap().clone();
    assert!(events.contains(&"wait-codex".to_string()));
    assert!(events.contains(&"shutdown-helper:57321".to_string()));
    assert!(!events.contains(&"terminate-codex".to_string()));
}

#[tokio::test]
async fn launch_lifecycle_cleans_helper_when_launch_fails_after_helper_started() {
    let _state = crate::common::IsolatedTestState::new();
    let temp = tempfile::tempdir().unwrap();
    let app_dir = temp.path().join("Codex.app");
    std::fs::create_dir_all(&app_dir).unwrap();
    let status_store = StatusStore::new(temp.path().join("latest-status.json"));
    let events = Arc::new(Mutex::new(Vec::<String>::new()));
    let hooks = FakeHooks::new(events.clone()).with_launch_error("launch failed");

    let error = launch_and_inject_with_hooks(
        LaunchOptions {
            app_dir: Some(app_dir),
            debug_port: 9229,
            helper_port: 57321,
            status_store: status_store.clone(),
            ..Default::default()
        },
        &hooks,
    )
    .await
    .unwrap_err();

    assert!(error.to_string().contains("launch failed"));
    assert_eq!(
        *events.lock().unwrap(),
        vec![
            "select-debug:9229",
            "select-helper:57321",
            "load-settings",
            "start-helper:57321",
            "launch:9229",
            "shutdown-helper:57321",
            "status:failed",
        ]
    );
}

#[tokio::test]
async fn launch_starts_helper_when_chat_protocol_proxy_is_enabled() {
    let _state = crate::common::IsolatedTestState::new();
    let temp = tempfile::tempdir().unwrap();
    let app_dir = temp.path().join("Codex.app");
    std::fs::create_dir_all(&app_dir).unwrap();
    let status_store = StatusStore::new(temp.path().join("latest-status.json"));
    let events = Arc::new(Mutex::new(Vec::<String>::new()));
    let settings = BackendSettings {
        enhancements_enabled: false,
        relay_profiles: vec![RelayProfile {
            id: "relay-chat".to_string(),
            name: "Chat".to_string(),
            model: String::new(),
            base_url: "https://chat-only.example.test/v1".to_string(),
            upstream_base_url: "https://chat-only.example.test/v1".to_string(),
            api_key: "sk-test".to_string(),
            api_keys: Vec::new(),
            active_api_key_id: String::new(),
            protocol: RelayProtocol::ChatCompletions,
            relay_mode: codex_plus_core::settings::RelayMode::MixedApi,
            official_mix_api_key: false,
            inactive_mixed_api: None,
            official_account_ref: String::new(),
            no_auth: false,
            hide_official_usage_alert: false,
            test_model: String::new(),
            config_contents: String::new(),
            auth_contents: String::new(),
            use_common_config: true,
            context_window: String::new(),
            auto_compact_limit: String::new(),
            model_insert_mode: codex_plus_core::settings::RelayModelInsertMode::default(),
            model_list: String::new(),
            model_windows: String::new(),
            model_auto_compact: String::new(),
            model_metadata: String::new(),
            model_vlm: String::new(),
            vlm_api_key: String::new(),
            vlm_model: String::new(),
            vlm_base_url: String::new(),
            vlm_provider_id: String::new(),
            vlm_protocol: String::new(),
            vlm_image_encoding: String::new(),
            user_agent: String::new(),
            sub2api_enabled: false,
            sub2api_multiplier: String::new(),
            model_routes: Vec::new(),
            custom_headers: Vec::new(),
            standard_openai_protocol: false,
            web_search_history_compat: false,
            local_compaction_prompt_at_end: false,
            text_compaction: false,
            trust_upstream_catalog_lite: false,
            strict_responses_reasoning: false,
            strip_image_generation_tool: false,
            strip_responses_image_detail: false,
            strip_responses_output_encrypted_content: false,
            image_compress: Default::default(),
            zstd_request_compression: false,
            compaction_model: String::new(),
            disable_tool_search: false,
            pure_api_image_generation: false,
            auto_review_model: String::new(),
            multi_agent: String::new(),
            anthropic_auth_header: String::new(),
            anthropic_max_tokens: 0,
            anthropic_prompt_cache: true,
            anthropic_impersonate_claude_code: false,
            anthropic_thinking_mode: String::new(),
            gateway_proxy: None,
            gateway_proxy_no_proxy: None,
            accounts: Vec::new(),
            account_id: String::new(),
            ..RelayProfile::default()
        }],
        active_relay_id: "relay-chat".to_string(),
        ..BackendSettings::default()
    };
    let hooks = FakeHooks::new(events.clone()).with_settings(settings);

    let handle = launch_and_inject_with_hooks(
        LaunchOptions {
            app_dir: Some(app_dir),
            debug_port: 9229,
            helper_port: 58000,
            status_store,
            ..Default::default()
        },
        &hooks,
    )
    .await
    .unwrap();

    let before_stop = events.lock().unwrap().clone();
    assert!(before_stop.contains(&"select-helper:58000".to_string()));
    assert!(before_stop.contains(&"start-helper:57321".to_string()));
    assert!(!before_stop.contains(&"inject:9229:57321".to_string()));

    handle.wait_for_codex_exit().await.unwrap();

    let after_stop = events.lock().unwrap().clone();
    assert!(after_stop.contains(&"wait-codex".to_string()));
    assert!(after_stop.contains(&"shutdown-helper:57321".to_string()));
}

#[tokio::test]
async fn launch_starts_helper_when_model_routing_is_enabled() {
    let _state = crate::common::IsolatedTestState::new();
    let temp = tempfile::tempdir().unwrap();
    let app_dir = temp.path().join("Codex.app");
    std::fs::create_dir_all(&app_dir).unwrap();
    let status_store = StatusStore::new(temp.path().join("latest-status.json"));
    let events = Arc::new(Mutex::new(Vec::<String>::new()));
    let settings = BackendSettings {
        enhancements_enabled: false,
        active_relay_id: "source".to_string(),
        relay_profiles: vec![
            RelayProfile {
                id: "source".to_string(),
                name: "Source".to_string(),
                base_url: "https://source.example.test/v1".to_string(),
                api_key: "sk-source".to_string(),
                model_routes: vec![RelayModelRoute {
                    model: "gpt-5.6-luna".to_string(),
                    target_relay_id: "target".to_string(),
                    target_model: String::new(),
                }],
                ..RelayProfile::default()
            },
            RelayProfile {
                id: "target".to_string(),
                name: "Target".to_string(),
                base_url: "https://target.example.test/v1".to_string(),
                api_key: "sk-target".to_string(),
                ..RelayProfile::default()
            },
        ],
        ..BackendSettings::default()
    };
    let hooks = FakeHooks::new(events.clone()).with_settings(settings);

    let handle = launch_and_inject_with_hooks(
        LaunchOptions {
            app_dir: Some(app_dir),
            debug_port: 9229,
            helper_port: 58000,
            status_store,
            ..Default::default()
        },
        &hooks,
    )
    .await
    .unwrap();

    let before_stop = events.lock().unwrap().clone();
    assert!(before_stop.contains(&"select-helper:58000".to_string()));
    assert!(before_stop.contains(&"ensure-protocol-proxy-config".to_string()));
    assert!(before_stop.contains(&"start-helper:57321".to_string()));
    let ensure = before_stop
        .iter()
        .position(|event| event == "ensure-protocol-proxy-config")
        .unwrap();
    let start = before_stop
        .iter()
        .position(|event| event == "start-helper:57321")
        .unwrap();
    assert!(ensure < start);
    assert!(!before_stop.contains(&"inject:9229:57321".to_string()));

    handle.wait_for_codex_exit().await.unwrap();
    let after_stop = events.lock().unwrap().clone();
    assert!(after_stop.contains(&"shutdown-helper:57321".to_string()));
}

#[tokio::test]
async fn launch_starts_helper_when_web_search_history_compat_is_enabled() {
    let _state = crate::common::IsolatedTestState::new();
    let temp = tempfile::tempdir().unwrap();
    let app_dir = temp.path().join("Codex.app");
    std::fs::create_dir_all(&app_dir).unwrap();
    let events = Arc::new(Mutex::new(Vec::<String>::new()));
    let settings = BackendSettings {
        enhancements_enabled: false,
        active_relay_id: "search-compat".to_string(),
        relay_profiles: vec![RelayProfile {
            id: "search-compat".to_string(),
            relay_mode: codex_plus_core::settings::RelayMode::PureApi,
            web_search_history_compat: true,
            ..RelayProfile::default()
        }],
        ..BackendSettings::default()
    };
    let hooks = FakeHooks::new(events.clone()).with_settings(settings);
    let handle = launch_and_inject_with_hooks(
        LaunchOptions {
            app_dir: Some(app_dir),
            debug_port: 9229,
            helper_port: 58000,
            status_store: StatusStore::new(temp.path().join("latest-status.json")),
            ..Default::default()
        },
        &hooks,
    )
    .await
    .unwrap();
    assert!(
        events
            .lock()
            .unwrap()
            .contains(&"start-helper:57321".to_string())
    );
    handle.wait_for_codex_exit().await.unwrap();
    assert!(
        events
            .lock()
            .unwrap()
            .contains(&"shutdown-helper:57321".to_string())
    );
}

#[tokio::test]
async fn launch_lifecycle_cleans_helper_and_codex_when_status_save_fails() {
    let _state = crate::common::IsolatedTestState::new();
    let temp = tempfile::tempdir().unwrap();
    let app_dir = temp.path().join("Codex.app");
    std::fs::create_dir_all(&app_dir).unwrap();
    std::fs::write(temp.path().join("status-parent-file"), "not a directory").unwrap();
    let status_store = StatusStore::new(
        temp.path()
            .join("status-parent-file")
            .join("latest-status.json"),
    );
    let events = Arc::new(Mutex::new(Vec::<String>::new()));
    let hooks =
        FakeHooks::new(events.clone()).with_launch_result(CodexLaunch::PackagedActivation {
            app_user_model_id: "OpenAI.Codex_2p2nqsd0c76g0!App".to_string(),
            arguments: "--remote-debugging-port=9229".to_string(),
            process_id: Some(4242),
        });

    let error = launch_and_inject_with_hooks(
        LaunchOptions {
            app_dir: Some(app_dir),
            debug_port: 9229,
            helper_port: 57321,
            status_store,
            ..Default::default()
        },
        &hooks,
    )
    .await
    .unwrap_err();

    assert!(error.to_string().contains("failed to create directory"));
    assert_eq!(
        *events.lock().unwrap(),
        vec![
            "select-debug:9229",
            "select-helper:57321",
            "load-settings",
            "start-helper:57321",
            "launch:9229",
            "inject:9229:57321",
            "shutdown-helper:57321",
            "terminate-packaged:4242",
            "status:failed",
        ]
    );
}

#[tokio::test]
async fn launch_lifecycle_keeps_packaged_process_id_running_and_retries_when_injection_fails() {
    let _state = crate::common::IsolatedTestState::new();
    let temp = tempfile::tempdir().unwrap();
    let app_dir = temp.path().join("Codex.app");
    std::fs::create_dir_all(&app_dir).unwrap();
    let status_store = StatusStore::new(temp.path().join("latest-status.json"));
    let events = Arc::new(Mutex::new(Vec::<String>::new()));
    let hooks = FakeHooks::new(events.clone())
        .with_launch_result(CodexLaunch::PackagedActivation {
            app_user_model_id: "OpenAI.Codex_2p2nqsd0c76g0!App".to_string(),
            arguments: "--remote-debugging-port=9229".to_string(),
            process_id: Some(4242),
        })
        .with_inject_error("inject failed");

    let handle = launch_and_inject_with_hooks(
        LaunchOptions {
            app_dir: Some(app_dir),
            debug_port: 9229,
            helper_port: 57321,
            status_store,
            ..Default::default()
        },
        &hooks,
    )
    .await
    .unwrap();

    assert!(
        !events
            .lock()
            .unwrap()
            .contains(&"terminate-packaged:4242".to_string())
    );
    handle.wait_for_codex_exit().await.unwrap();
}

#[tokio::test]
async fn degraded_packaged_launch_captures_identity_before_monitoring_and_keeps_helper_until_exit()
{
    let _state = crate::common::IsolatedTestState::new();
    let temp = tempfile::tempdir().unwrap();
    let app_dir = temp.path().join("Codex.app");
    std::fs::create_dir_all(&app_dir).unwrap();
    let events = Arc::new(Mutex::new(Vec::<String>::new()));
    let exit = Arc::new(tokio::sync::Notify::new());
    let mut hooks = FakeHooks::new(events.clone())
        .with_launch_result(CodexLaunch::PackagedActivation {
            app_user_model_id: "OpenAI.Codex_2p2nqsd0c76g0!App".to_string(),
            arguments: "--remote-debugging-port=9229".to_string(),
            process_id: None,
        })
        .with_inject_error("renderer is not ready");
    hooks.record_identity_capture = true;
    hooks.wait_until_exit = Some(exit.clone());
    let handle = launch_and_inject_with_hooks(
        LaunchOptions {
            app_dir: Some(app_dir),
            debug_port: 9229,
            helper_port: 57321,
            status_store: StatusStore::new(temp.path().join("latest-status.json")),
            ..Default::default()
        },
        &hooks,
    )
    .await
    .unwrap();
    assert_eq!(
        events
            .lock()
            .unwrap()
            .iter()
            .filter(|event| *event == "capture-identity:9229")
            .count(),
        1,
    );
    assert_eq!(
        handle.status_store.load_latest().unwrap().unwrap().status,
        "running_degraded"
    );
    let mut waiting = std::pin::pin!(handle.wait_for_codex_exit());
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(10), &mut waiting)
            .await
            .is_err()
    );
    let current = events.lock().unwrap().clone();
    let captured = current
        .iter()
        .position(|event| event == "capture-identity:9229")
        .unwrap();
    let monitor = current
        .iter()
        .position(|event| event == "wait-codex")
        .unwrap();
    assert!(captured < monitor);
    assert!(
        !current
            .iter()
            .any(|event| event.starts_with("shutdown-helper:"))
    );
    exit.notify_one();
    waiting.await.unwrap();
    assert!(
        events
            .lock()
            .unwrap()
            .iter()
            .any(|event| event == "shutdown-helper:57321")
    );
    assert_eq!(
        handle.status_store.load_latest().unwrap().unwrap().status,
        "stopped"
    );
}

#[tokio::test]
async fn standalone_quota_unlock_disabled_does_not_connect_to_cdp() {
    let _state = crate::common::IsolatedTestState::new();
    let temp = tempfile::tempdir().unwrap();
    let app_dir = temp.path().join("Codex.app");
    std::fs::create_dir_all(&app_dir).unwrap();
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let hooks = FakeHooks::new(Arc::new(Mutex::new(Vec::new()))).with_settings(BackendSettings {
        enhancements_enabled: false,
        codex_app_standalone_quota_unlock: false,
        provider_sync_enabled: false,
        ..BackendSettings::default()
    });
    let handle = launch_and_inject_with_hooks(
        LaunchOptions {
            app_dir: Some(app_dir),
            debug_port: listener.local_addr().unwrap().port(),
            status_store: StatusStore::new(temp.path().join("status.json")),
            ..LaunchOptions::default()
        },
        &hooks,
    )
    .await
    .unwrap();
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(100), listener.accept())
            .await
            .is_err()
    );
    handle.wait_for_codex_exit().await.unwrap();
}

#[tokio::test]
async fn isolated_quota_gate_is_not_started_when_status_save_fails() {
    let _state = crate::common::IsolatedTestState::new();
    let temp = tempfile::tempdir().unwrap();
    let app_dir = temp.path().join("Codex.app");
    std::fs::create_dir_all(&app_dir).unwrap();
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let hooks = FakeHooks::new(Arc::new(Mutex::new(Vec::new()))).with_settings(BackendSettings {
        enhancements_enabled: false,
        codex_app_standalone_quota_unlock: true,
        provider_sync_enabled: false,
        ..BackendSettings::default()
    });
    let result = launch_and_inject_with_hooks(
        LaunchOptions {
            app_dir: Some(app_dir),
            debug_port: listener.local_addr().unwrap().port(),
            status_store: StatusStore::new(temp.path().join("unwritable/status.json")),
            ..LaunchOptions::default()
        },
        &hooks,
    );
    std::fs::write(temp.path().join("unwritable"), "not a directory").unwrap();
    assert!(result.await.is_err());
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(100), listener.accept(),)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn isolated_quota_gate_stops_on_exit_monitor_error_and_explicit_restart() {
    let _state = crate::common::IsolatedTestState::new();
    use tokio::io::AsyncReadExt;
    for (wait_error, explicit_stop) in [(false, false), (true, false), (false, true)] {
        let temp = tempfile::tempdir().unwrap();
        let app_dir = temp.path().join("Codex.app");
        std::fs::create_dir_all(&app_dir).unwrap();
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let debug_port = listener.local_addr().unwrap().port();
        let events = Arc::new(Mutex::new(Vec::new()));
        let mut hooks = FakeHooks::new(events).with_settings(BackendSettings {
            enhancements_enabled: false,
            codex_app_standalone_quota_unlock: true,
            provider_sync_enabled: false,
            ..BackendSettings::default()
        });
        hooks.wait_error = wait_error;
        let handle = launch_and_inject_with_hooks(
            LaunchOptions {
                app_dir: Some(app_dir),
                debug_port,
                status_store: StatusStore::new(temp.path().join("latest-status.json")),
                ..LaunchOptions::default()
            },
            &hooks,
        )
        .await
        .unwrap();
        let (mut stream, _) =
            tokio::time::timeout(std::time::Duration::from_secs(2), listener.accept())
                .await
                .unwrap()
                .unwrap();
        let mut buffer = [0; 2048];
        stream.read(&mut buffer).await.unwrap();
        if explicit_stop {
            handle.stop_isolated_api_quota_gate().await;
        } else {
            assert_eq!(handle.wait_for_codex_exit().await.is_err(), wait_error);
        }
        // 同一端口仍被保留，旧会话不允许再探测或注入它。
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(1), stream.read(&mut buffer),)
                .await
                .unwrap()
                .unwrap(),
            0
        );
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(550), listener.accept(),)
                .await
                .is_err()
        );
    }
}

#[tokio::test]
async fn proxy_only_packaged_launch_captures_identity_without_attempting_renderer_injection() {
    let _state = crate::common::IsolatedTestState::new();
    let temp = tempfile::tempdir().unwrap();
    let app_dir = temp.path().join("Codex.app");
    std::fs::create_dir_all(&app_dir).unwrap();
    let events = Arc::new(Mutex::new(Vec::<String>::new()));
    let mut hooks = FakeHooks::new(events.clone())
        .with_settings(official_mix_responses_settings())
        .with_launch_result(CodexLaunch::PackagedActivation {
            app_user_model_id: "OpenAI.Codex_2p2nqsd0c76g0!App".to_string(),
            arguments: "--remote-debugging-port=9229".to_string(),
            process_id: None,
        });
    hooks.record_identity_capture = true;
    let handle = launch_and_inject_with_hooks(
        LaunchOptions {
            app_dir: Some(app_dir),
            debug_port: 9229,
            helper_port: 57321,
            status_store: StatusStore::new(temp.path().join("latest-status.json")),
            ..Default::default()
        },
        &hooks,
    )
    .await
    .unwrap();
    let current = events.lock().unwrap().clone();
    assert_eq!(
        current
            .iter()
            .filter(|event| *event == "capture-identity:9229")
            .count(),
        1
    );
    assert!(!current.iter().any(|event| event.starts_with("inject:")));
    assert!(current.iter().any(|event| event == "start-helper:57321"));
    assert!(
        !current
            .iter()
            .any(|event| event.starts_with("shutdown-helper:"))
    );
    handle.wait_for_codex_exit().await.unwrap();
}

#[tokio::test]
async fn default_provider_sync_enabled_fails_instead_of_silently_skipping() {
    let _state = crate::common::IsolatedTestState::new();
    let hooks = FakeHooks::new(Arc::new(Mutex::new(Vec::new()))).with_provider_sync_unsupported();

    let error = hooks
        .run_provider_sync()
        .await
        .expect_err("default-style provider sync should be explicit");

    assert!(
        error
            .to_string()
            .contains("provider sync requires launcher hooks")
    );
}

#[test]
fn launcher_macos_cleanup_requires_the_captured_process_generation() {
    let policy = MacosCleanupPolicy::QuitIfNotPreviouslyRunning;
    assert!(policy.permits_quit(Some((15, 100)), (15, 100)));
    assert!(!policy.permits_quit(Some((15, 100)), (16, 100)));
    assert!(!policy.permits_quit(Some((15, 100)), (15, 101)));
    assert!(!policy.permits_quit(None, (15, 100)));
    assert!(!policy.permits_quit(Some((15, 0)), (15, 0)));
}

#[test]
fn launcher_macos_cleanup_is_skipped_when_app_was_already_running() {
    let policy = MacosCleanupPolicy::SkipQuitBecauseAlreadyRunning;
    assert!(!policy.permits_quit(Some((15, 100)), (15, 100)));
}

#[test]
fn launcher_macos_debug_launch_starts_when_app_is_not_running() {
    assert_eq!(
        select_macos_debug_launch_action(false, false),
        MacosDebugLaunchAction::LaunchNew
    );
}

#[test]
fn launcher_macos_debug_launch_reuses_existing_codex_cdp_instance() {
    assert_eq!(
        select_macos_debug_launch_action(true, true),
        MacosDebugLaunchAction::ReuseRunningDebugApp
    );
}

#[test]
fn launcher_macos_debug_launch_restarts_existing_non_cdp_instance() {
    assert_eq!(
        select_macos_debug_launch_action(true, false),
        MacosDebugLaunchAction::RestartRunningApp
    );
}

#[tokio::test]
async fn default_launch_hooks_provider_sync_enabled_returns_explicit_error() {
    let _state = crate::common::IsolatedTestState::new();
    let error = DefaultLaunchHooks::default()
        .run_provider_sync()
        .await
        .expect_err("default provider sync should not silently skip");

    assert!(
        error
            .to_string()
            .contains("provider sync requires launcher hooks")
    );
}

#[test]
fn paused_dream_skin_does_not_reapply_the_native_base_theme_on_launch() {
    let source =
        std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/src/launcher.rs")).unwrap();

    assert!(source.contains("!settings.codex_app_dream_skin_paused"));
}

#[tokio::test]
async fn native_browser_lifecycle_uses_one_settings_snapshot_and_stops_on_success_or_failure() {
    let _state = crate::common::IsolatedTestState::new();
    for fail in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let app_dir = temp.path().join("Codex.app");
        std::fs::create_dir(&app_dir).unwrap();
        let events = Arc::new(Mutex::new(Vec::new()));
        let settings = BackendSettings {
            codex_app_native_browser_require_identification: true,
            provider_sync_enabled: false,
            ..BackendSettings::default()
        };
        let mut hooks = FakeHooks::new(events.clone()).with_settings(settings);
        if fail {
            hooks = hooks.with_launch_error("fixture launch failure");
        }
        let result = launch_and_inject_with_hooks(
            LaunchOptions {
                app_dir: Some(app_dir),
                status_store: StatusStore::new(temp.path().join("status.json")),
                ..LaunchOptions::default()
            },
            &hooks,
        )
        .await;
        if fail {
            assert!(result.is_err());
        } else {
            result.unwrap().wait_for_codex_exit().await.unwrap();
        }
        let events = events.lock().unwrap();
        assert_eq!(
            events
                .iter()
                .filter(|event| *event == "load-settings")
                .count(),
            1
        );
        let start = events
            .iter()
            .position(|event| event == "native-browser:start:true")
            .unwrap();
        let launch = events
            .iter()
            .position(|event| event == "launch:9229")
            .unwrap();
        let stop = events
            .iter()
            .position(|event| event == "native-browser:stop")
            .unwrap();
        assert!(start < launch && launch < stop);
    }
}

#[tokio::test]
async fn confirmed_exit_runs_extension_after_once_across_monitor_cancellation_and_clones() {
    if codex_plus_core::dsh_plugins::locate_node().is_none() {
        eprintln!("跳过：本机没有 Node");
        return;
    }
    let _state = crate::common::IsolatedTestState::new();
    let mut hooks = FakeHooks::new(Arc::new(Mutex::new(Vec::new())));
    let root = hooks.directory.path();
    let app = root.join("Codex.app");
    std::fs::create_dir(&app).unwrap();
    let script = root.join("after.mjs");
    std::fs::write(&script, r#"
        import { appendFileSync } from "node:fs";
        import { join } from "node:path";
        export default ({ event, codexHome }) => appendFileSync(join(codexHome, "ran"), event + "\n");
    "#).unwrap();
    hooks.extension_after = Some(script);
    hooks.settings.enhancements_enabled = true;
    let exit = Arc::new(tokio::sync::Notify::new());
    hooks.wait_until_exit = Some(exit.clone());
    let handle = launch_and_inject_with_hooks(
        LaunchOptions {
            app_dir: Some(app),
            status_store: StatusStore::new(root.join("latest-status.json")),
            ..Default::default()
        },
        &hooks,
    ).await.unwrap();
    assert!(tokio::time::timeout(std::time::Duration::from_millis(10), handle.monitor_codex_exit()).await.is_err());
    assert!(!root.join("ran").exists());
    handle.finish_codex_exit(Err(anyhow::anyhow!("monitor error"))).await.unwrap_err();
    assert!(!root.join("ran").exists());
    let clone = handle.clone();
    exit.notify_one();
    let (confirmed, natural) = tokio::join!(
        handle.finish_codex_exit(Ok(codex_plus_core::launcher::CodexExitKind::Stopped)),
        clone.wait_for_codex_exit()
    );
    confirmed.unwrap();
    natural.unwrap();
    assert_eq!(std::fs::read_to_string(root.join("ran")).unwrap(), "after\n");
}

#[tokio::test]
async fn launch_exit_saves_failed_terminal_state_with_complete_error_chain() {
    let _state = crate::common::IsolatedTestState::new();
    let temp = tempfile::tempdir().unwrap();
    let app_dir = temp.path().join("Codex.app");
    std::fs::create_dir_all(&app_dir).unwrap();
    let mut hooks = FakeHooks::new(Arc::new(Mutex::new(Vec::new())));
    hooks.wait_error = true;
    let handle = launch_and_inject_with_hooks(
        LaunchOptions {
            app_dir: Some(app_dir),
            debug_port: 9229,
            helper_port: 57321,
            status_store: StatusStore::new(temp.path().join("latest-status.json")),
            ..Default::default()
        },
        &hooks,
    )
    .await
    .unwrap();
    assert!(handle.wait_for_codex_exit().await.is_err());
    let terminal = handle.status_store.load_latest().unwrap().unwrap();
    assert_eq!(terminal.status, "failed");
    assert!(terminal.message.contains("monitoring Codex process"));
    assert!(terminal.message.contains("native process handle failed"));
    assert_eq!(terminal.phase, None);
}

#[tokio::test]
async fn updated_handover_exit_records_phase_in_status_store() {
    let _state = crate::common::IsolatedTestState::new();
    let temp = tempfile::tempdir().unwrap();
    let app_dir = temp.path().join("Codex.app");
    std::fs::create_dir_all(&app_dir).unwrap();
    let events = Arc::new(Mutex::new(Vec::new()));
    let mut hooks = FakeHooks::new(events);
    hooks.wait_exit_kind = codex_plus_core::launcher::CodexExitKind::UpdatedHandover;
    let handle = launch_and_inject_with_hooks(
        LaunchOptions {
            app_dir: Some(app_dir),
            debug_port: 9229,
            helper_port: 57321,
            status_store: StatusStore::new(temp.path().join("latest-status.json")),
            ..Default::default()
        },
        &hooks,
    )
    .await
    .unwrap();
    handle.wait_for_codex_exit().await.unwrap();
    let terminal = handle.status_store.load_latest().unwrap().unwrap();
    assert_eq!(terminal.status, "stopped");
    assert_eq!(
        terminal.phase.as_deref(),
        Some(codex_plus_core::launcher::UPDATED_HANDOVER_PHASE)
    );
    assert!(terminal.message.contains("updating to a new process"));
}

#[derive(Clone)]
struct FakeHooks {
    directory: Arc<tempfile::TempDir>,
    events: Arc<Mutex<Vec<String>>>,
    settings: BackendSettings,
    launch_result: CodexLaunch,
    launch_error: Option<String>,
    inject_error: Option<String>,
    provider_sync_unsupported: bool,
    has_pending_remote_control_session_recoveries: bool,
    /// 还需要让 `start_helper` 报几次「端口被占用」，用来模拟旧 helper 尚未交还监听。
    remaining_helper_bind_conflicts: Arc<Mutex<u32>>,
    /// 还需要让 `start_helper` 报几次 os error 10013。
    /// 用完次数后绑定成功，用来模拟重启瞬间的暂时拒绝；u32::MAX 则一直拒绝。
    remaining_helper_bind_forbidden: Arc<Mutex<u32>>,
    /// 模拟与占用/保留都无关的其他 bind 失败，验证错误原样冒泡。
    helper_bind_other_error: Option<String>,
    wait_error: bool,
    wait_exit_kind: codex_plus_core::launcher::CodexExitKind,
    captured_launch_identity: Arc<Mutex<bool>>,
    record_identity_capture: bool,
    wait_until_exit: Option<Arc<tokio::sync::Notify>>,
    extension_after: Option<PathBuf>,
}

impl FakeHooks {
    fn new(events: Arc<Mutex<Vec<String>>>) -> Self {
        Self {
            directory: Arc::new(tempfile::tempdir().unwrap()),
            events,
            settings: BackendSettings::default(),
            launch_result: CodexLaunch::Process {
                command: vec!["codex".to_string()],
                wait_strategy: codex_plus_core::launcher::ProcessWaitStrategy::TrackedChild,
                macos_cleanup_policy: None,
            },
            launch_error: None,
            inject_error: None,
            provider_sync_unsupported: false,
            has_pending_remote_control_session_recoveries: false,
            remaining_helper_bind_conflicts: Arc::new(Mutex::new(0)),
            remaining_helper_bind_forbidden: Arc::new(Mutex::new(0)),
            helper_bind_other_error: None,
            wait_error: false,
            wait_exit_kind: codex_plus_core::launcher::CodexExitKind::Stopped,
            captured_launch_identity: Arc::new(Mutex::new(false)),
            record_identity_capture: false,
            wait_until_exit: None,
            extension_after: None,
        }
    }

    fn with_helper_bind_conflicts(self, conflicts: u32) -> Self {
        *self.remaining_helper_bind_conflicts.lock().unwrap() = conflicts;
        self
    }

    fn with_helper_bind_forbidden(self) -> Self {
        self.with_helper_bind_forbidden_conflicts(u32::MAX)
    }

    fn with_helper_bind_forbidden_conflicts(self, conflicts: u32) -> Self {
        *self.remaining_helper_bind_forbidden.lock().unwrap() = conflicts;
        self
    }

    fn with_helper_bind_other_error(mut self, message: &str) -> Self {
        self.helper_bind_other_error = Some(message.to_string());
        self
    }

    fn with_settings(mut self, settings: BackendSettings) -> Self {
        self.settings = settings;
        self
    }

    fn with_launch_result(mut self, launch_result: CodexLaunch) -> Self {
        self.launch_result = launch_result;
        self
    }

    fn with_inject_error(mut self, message: &str) -> Self {
        self.inject_error = Some(message.to_string());
        self
    }

    fn with_launch_error(mut self, message: &str) -> Self {
        self.launch_error = Some(message.to_string());
        self
    }

    fn with_provider_sync_unsupported(mut self) -> Self {
        self.provider_sync_unsupported = true;
        self
    }

    fn with_pending_remote_control_session_recoveries(mut self) -> Self {
        self.has_pending_remote_control_session_recoveries = true;
        self
    }

    fn event(&self, event: impl Into<String>) {
        self.events.lock().unwrap().push(event.into());
    }
}

#[async_trait::async_trait(?Send)]
impl LaunchHooks for FakeHooks {
    fn codex_home_dir(&self) -> PathBuf {
        self.directory.path().to_path_buf()
    }

    fn state_dir(&self) -> PathBuf {
        self.directory.path().join("state")
    }

    fn extension_launches(&self) -> Vec<(String, serde_json::Value, codex_plus_core::extension_launch::ExtensionLaunch)> {
        self.extension_after.iter().map(|script| (
            "test".to_owned(),
            serde_json::json!({}),
            codex_plus_core::extension_launch::ExtensionLaunch {
                after: Some(script.clone()),
                timeout_secs: 5,
                ..Default::default()
            },
        )).collect()
    }

    fn select_protocol_proxy_port(&self) -> u16 {
        57321
    }

    async fn sanitize_local_storage_model_suffixes(&self, _debug_port: u16) {}

    fn resolve_app_dir(
        &self,
        app_dir: Option<&Path>,
        _settings: &BackendSettings,
    ) -> anyhow::Result<PathBuf> {
        app_dir
            .map(Path::to_path_buf)
            .ok_or_else(|| anyhow::anyhow!("missing app dir"))
    }

    fn select_debug_port(&self, requested: u16) -> u16 {
        self.event(format!("select-debug:{requested}"));
        requested
    }

    fn select_helper_port(&self, requested: u16) -> u16 {
        self.event(format!("select-helper:{requested}"));
        requested
    }

    async fn load_settings(&self) -> anyhow::Result<BackendSettings> {
        self.event("load-settings");
        Ok(self.settings.clone())
    }

    async fn start_native_browser_compatibility(&self, settings: &BackendSettings) {
        if settings.codex_app_native_browser_require_identification {
            self.event(format!(
                "native-browser:start:{}",
                settings.enhancements_enabled
            ));
        }
    }

    async fn stop_native_browser_compatibility(&self) {
        if self
            .settings
            .codex_app_native_browser_require_identification
        {
            self.event("native-browser:stop");
        }
    }

    async fn run_provider_sync(&self) -> anyhow::Result<()> {
        self.event("provider-sync");
        if self.provider_sync_unsupported {
            anyhow::bail!("provider sync requires launcher hooks");
        }
        Ok(())
    }

    fn has_pending_remote_control_session_recoveries(&self) -> bool {
        self.has_pending_remote_control_session_recoveries
    }

    async fn run_remote_control_session_recovery(&self) -> anyhow::Result<()> {
        self.event("remote-control-session-recovery");
        Ok(())
    }

    async fn apply_active_relay_profile(&self, settings: &BackendSettings) -> anyhow::Result<()> {
        if !settings.relay_profiles_enabled {
            return Ok(());
        }
        self.event("apply-relay");
        Ok(())
    }

    async fn ensure_active_protocol_proxy_config(
        &self,
        _settings: &BackendSettings,
    ) -> anyhow::Result<()> {
        self.event("ensure-protocol-proxy-config");
        Ok(())
    }

    async fn start_helper(&self, helper_port: u16) -> anyhow::Result<()> {
        {
            let mut remaining = self.remaining_helper_bind_conflicts.lock().unwrap();
            if *remaining > 0 {
                *remaining -= 1;
                self.event(format!("start-helper-busy:{helper_port}"));
                // 与真实 `start_helper` 一样把 io::Error 包在 context 下面，
                // 这样重试逻辑对错误链的判定也一并被测到。
                return Err(anyhow::Error::new(std::io::Error::new(
                    std::io::ErrorKind::AddrInUse,
                    "address already in use",
                ))
                .context(format!(
                    "failed to bind helper runtime on 127.0.0.1:{helper_port}"
                )));
            }
        }
        {
            let mut remaining = self.remaining_helper_bind_forbidden.lock().unwrap();
            if *remaining > 0 {
                *remaining -= 1;
                self.event(format!("start-helper-forbidden:{helper_port}"));
                // raw_os_error(10013) 在 Windows 上是 WSAEACCES，跨平台都能命中
                // `port_bind_forbidden` 的判定，测试行为一致。
                return Err(
                    anyhow::Error::new(std::io::Error::from_raw_os_error(10013)).context(format!(
                        "failed to bind helper runtime on 127.0.0.1:{helper_port}"
                    )),
                );
            }
        }
        if let Some(message) = &self.helper_bind_other_error {
            self.event(format!("start-helper-error:{helper_port}"));
            return Err(
                anyhow::Error::new(std::io::Error::other(message.clone())).context(format!(
                    "failed to bind helper runtime on 127.0.0.1:{helper_port}"
                )),
            );
        }
        self.event(format!("start-helper:{helper_port}"));
        Ok(())
    }

    async fn launch_codex(
        &self,
        app_dir: &Path,
        debug_port: u16,
        _settings: &BackendSettings,
        extra_args: &[String],
        _instance: &codex_plus_core::launcher::LaunchInstance,
    ) -> anyhow::Result<CodexLaunch> {
        assert!(app_dir.ends_with("Codex.app"));
        let launch_detail = if extra_args.is_empty() {
            format!("launch:{debug_port}")
        } else {
            format!("launch:{debug_port}:{}", extra_args.join(","))
        };
        self.event(launch_detail);
        if let Some(message) = &self.launch_error {
            anyhow::bail!(message.clone());
        }
        Ok(self.launch_result.clone())
    }

    async fn inject(&self, debug_port: u16, helper_port: u16) -> anyhow::Result<()> {
        self.event(format!("inject:{debug_port}:{helper_port}"));
        if let Some(message) = &self.inject_error {
            anyhow::bail!(message.clone());
        }
        Ok(())
    }

    async fn ensure_injection(&self, debug_port: u16, helper_port: u16, _app_dir: &Path) -> bool {
        self.event(format!("inject:{debug_port}:{helper_port}"));
        self.inject_error.is_none()
    }

    async fn apply_native_module_patches_on_launch(&self, debug_port: u16) -> anyhow::Result<()> {
        self.event(format!("native-modules:{debug_port}"));
        Ok(())
    }

    async fn capture_injected_launch_identity(&self, debug_port: u16) {
        *self.captured_launch_identity.lock().unwrap() = true;
        if self.record_identity_capture {
            self.event(format!("capture-identity:{debug_port}"));
        }
    }

    async fn start_bridge_watchdog(
        &self,
        _debug_port: u16,
        _helper_port: u16,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    async fn write_status(&self, status: &str) {
        self.event(format!("status:{status}"));
    }

    async fn wait_for_codex_exit(
        &self,
        _launch: &CodexLaunch,
        _debug_port: u16,
    ) -> anyhow::Result<()> {
        self.event("wait-codex");
        if self.record_identity_capture {
            assert!(
                *self.captured_launch_identity.lock().unwrap(),
                "monitoring must use the launch identity even after injection failure"
            );
        }
        if let Some(exit) = &self.wait_until_exit {
            exit.notified().await;
        }
        if self.wait_error {
            return Err(
                anyhow::anyhow!("native process handle failed").context("monitoring Codex process")
            );
        }
        Ok(())
    }

    async fn wait_for_codex_exit_outcome(
        &self,
        launch: &CodexLaunch,
        debug_port: u16,
    ) -> anyhow::Result<codex_plus_core::launcher::CodexExitKind> {
        self.wait_for_codex_exit(launch, debug_port).await?;
        Ok(self.wait_exit_kind)
    }

    async fn shutdown_helper(&self, helper_port: u16) {
        self.event(format!("shutdown-helper:{helper_port}"));
    }

    async fn terminate_codex(&self, launch: &CodexLaunch) {
        if let Some(process_id) = launch.process_id() {
            self.event(format!("terminate-packaged:{process_id}"));
        } else {
            self.event("terminate-codex");
        }
    }
}
