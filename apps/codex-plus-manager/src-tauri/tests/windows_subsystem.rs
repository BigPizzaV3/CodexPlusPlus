#[cfg(windows)]
#[test]
fn manager_binary_uses_windows_gui_subsystem_in_debug_and_release() {
    let main_rs = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/src/main.rs"))
        .expect("read manager main.rs");

    assert!(
        main_rs.contains("#![cfg_attr(windows, windows_subsystem = \"windows\")]"),
        "manager binary should not allocate a console window on Windows"
    );
}

#[test]
fn manager_release_binary_uses_embedded_frontend_assets() {
    let cargo_toml = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml"))
        .expect("read manager Cargo.toml");

    assert!(
        cargo_toml.contains("custom-protocol"),
        "release manager binary should use Tauri custom protocol instead of devUrl localhost"
    );
}

#[test]
fn manager_uses_single_instance_guard_before_starting_tauri() {
    let lib_rs = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/src/lib.rs"))
        .expect("read manager lib.rs");

    assert!(lib_rs.contains("acquire_single_instance_guard()"));
    assert!(lib_rs.contains("manager_guard_port"));
    assert!(lib_rs.contains("manager.already_running"));
}

#[test]
fn manager_repeated_launch_activates_existing_window() {
    let lib_rs = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/src/lib.rs"))
        .expect("read manager lib.rs");

    assert!(lib_rs.contains("focus_existing_manager_window();"));
    // 管理器二次启动只唤起可见窗口，隐藏/已销毁的主窗口交给请求文件，
    // 不能用会 ShowWindow 隐藏窗口的版本，否则会翻出托盘快捷面板（issue #3223）。
    assert!(lib_rs.contains("windows_activate_visible_process_window(process.process_id)"));
    assert!(!lib_rs.contains("windows_activate_process_window("));
    assert!(lib_rs.contains("window_activation_request_path()"));
    // 关窗的两个入口都要让此前的激活请求作废（#3955）。
    assert_eq!(
        lib_rs.matches("ACTIVATION_REQUESTS.note_hidden(").count(),
        2
    );

    // 启动器唤起 Codex 的行为不变：仍可显示隐藏的 Codex 窗口。
    let launcher_rs = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../codex-plus-launcher/src/main.rs"
    ))
    .expect("read launcher main.rs");
    assert!(launcher_rs.contains(".any(codex_plus_core::windows_activate_process_window)"));
    assert!(!launcher_rs.contains("windows_activate_visible_process_window"));
}

#[test]
fn manager_main_window_uses_default_window_icon_explicitly() {
    let lib_rs = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/src/lib.rs"))
        .expect("read manager lib.rs");

    assert!(lib_rs.contains("main_window_builder"));
    assert!(lib_rs.contains("app.default_window_icon().cloned()"));
    assert!(lib_rs.contains("main_window_builder = main_window_builder.icon(icon)?"));
}

#[test]
fn manager_close_minimizes_to_tray_without_confirmation() {
    let lib_rs = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/src/lib.rs"))
        .expect("read manager lib.rs");
    let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let app_tsx = read_manager_app_source(manifest_dir);

    assert!(!lib_rs.contains("MessageDialogButtons"));
    assert!(!lib_rs.contains(".dialog()"));
    assert!(!lib_rs.contains("manager://close-requested"));
    assert!(lib_rs.contains("let _ = close_event_window.hide();"));
    assert!(!lib_rs.contains("startup_is_transient()"));
    // 登录启动可以按已有设置隐藏窗口，手动打开仍保持可见。
    // #3794 / #3909：窗口先按隐藏创建，等前端就绪（或兜底超时）后再在主线程显示，避免闪一帧空白。
    assert!(lib_rs.contains("build_main_window(app.handle(), url, false)"));
    assert!(lib_rs.contains("main_window_wait_ready().await"));
    assert!(lib_rs.contains("schedule_show_main_window_when_ready"));
    assert!(lib_rs.contains("reveal_main_window_now(&ready_app, window, maximize)"));
    assert!(lib_rs.contains(".visible(visible)"));
    assert!(lib_rs.contains("codex_plus_launcher::shutdown()"));
    assert!(!app_tsx.contains("CloseConfirmDialog"));
    assert!(app_tsx.contains("manager_exit_app"));
    assert!(app_tsx.contains("manager_hide_to_tray"));
}

// issue #2677：轻量模式。关窗先隐藏、稍后销毁主窗口释放 WebView；所有打开入口按原配置重建；
// 最后一个窗口销毁触发的退出请求（不带退出码）不能把后台一起退掉。
#[test]
fn manager_lightweight_mode_destroys_and_rebuilds_the_main_window() {
    let lib_rs = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/src/lib.rs"))
        .expect("read manager lib.rs");
    let lightweight_rs =
        std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/src/lightweight.rs"))
            .expect("read manager lightweight.rs");
    let tray_panel_rs =
        std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/src/tray_panel.rs"))
            .expect("read manager tray_panel.rs");

    // 关窗：照旧隐藏，再按开关排期销毁。
    assert!(lib_rs.contains("lightweight::schedule_release(&close_event_app);"));
    assert!(lightweight_rs.contains("if !enabled() {"));
    assert!(lightweight_rs.contains("window.destroy()"));
    // 销毁只针对仍隐藏的窗口，重新打开或获得焦点会取消。
    assert!(lightweight_rs.contains("window.is_visible().unwrap_or(true)"));
    assert!(lib_rs.contains("lightweight::cancel_pending_release();"));
    // 打开入口统一走 show_main_window → ensure_main_window，窗口不在就按原配置重建。
    assert!(lib_rs.contains("fn ensure_main_window"));
    assert!(lib_rs.contains("build_main_window(app_handle, MAIN_WINDOW_URL, false)"));
    assert_eq!(
        lib_rs.matches("tauri::WebviewWindowBuilder::new(").count(),
        1
    );
    assert!(!lib_rs.contains("get_webview_window(\"main\")"));
    // 最后一个窗口销毁不等于退出。
    assert!(lib_rs.contains("if code.is_none() && !APP_EXITING.load(Ordering::SeqCst) {"));
    // 快捷面板的「打开」可能要建窗口，不能是同步命令（Windows 上会死锁）。
    assert!(tray_panel_rs.contains("pub async fn tray_panel_action"));
    assert!(lightweight_rs.contains("pub async fn main_window_prepare"));
}

#[test]
fn macos_tray_panel_is_shown_with_rounded_corners() {
    let panel_rs =
        std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/src/tray_panel.rs"))
            .expect("read tray_panel.rs");

    // 显示之后再裁圆角，阴影才会按圆角轮廓重算。
    let shown = panel_rs.find("let _ = window.show();").expect("panel shows the window");
    let rounded = panel_rs
        .find("round_corners(app, &window);")
        .expect("panel rounds its corners");
    assert!(shown < rounded);
    assert!(panel_rs.contains("codex_plus_core::macos_window::round_corners("));
    assert!(panel_rs.contains("app.run_on_main_thread("));
}

#[test]
fn manager_keeps_a_visible_brand_tray_and_click_menu_when_hiding_the_macos_dock_icon() {
    let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let lib_rs = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/src/lib.rs"))
        .expect("read manager lib.rs");
    let tray_panel_rs = std::fs::read_to_string(manifest_dir.join("src/tray_panel.rs"))
        .expect("read tray_panel.rs");

    assert!(lib_rs.contains("tauri::ActivationPolicy::Accessory"));
    assert!(lib_rs.contains("tauri::ActivationPolicy::Regular"));
    assert!(lib_rs.contains("set_manager_activation_policy(&close_event_app, false)"));
    assert!(lib_rs.contains("set_manager_activation_policy(app_handle, true)"));
    assert!(lib_rs.contains("set_manager_activation_policy(&app_handle, false)"));
    assert!(lib_rs.contains(".icon_as_template(true)"));
    assert!(lib_rs.contains("tauri::include_image!(\"icons/icon.png\")"));
    assert!(lib_rs.contains(".show_menu_on_left_click(!tray_panel::enabled())"));
    assert!(tray_panel_rs.contains("tray.set_show_menu_on_left_click(false)"));
    assert!(tray_panel_rs.contains("tray.set_show_menu_on_left_click(!cfg!(windows))"));
    assert!(lib_rs.contains(".tooltip(\"Codex++\")"));
}

// 返回 needle 之前文本最近的 #[cfg(...)] 属性。前提是设置语句与其平台门控
// 属性之间没有插入其他 #[cfg(（install_tray 内的布局保证了这一点）；
// 若日后重排语句，请同步调整这里的假设或改用语法解析。
fn nearest_cfg_before<'a>(source: &'a str, needle: &str) -> &'a str {
    let at = source.find(needle).expect(needle);
    let before = &source[..at];
    let start = before
        .rfind("#[cfg(")
        .expect("cfg attribute before the setting");
    let end = before[start..]
        .find(']')
        .map(|offset| start + offset)
        .expect("cfg attribute end");
    &before[start..=end]
}

// issue #2676：Windows 左键单击直接唤起主窗口（菜单只留给右键），
// 非 Windows 平台保持「点击弹出菜单」的原有行为不变。
#[test]
fn windows_tray_left_click_restores_the_window_and_keeps_the_menu_for_right_click() {
    let lib_rs = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/src/lib.rs"))
        .expect("read manager lib.rs");
    let tray_panel_rs = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/src/tray_panel.rs"))
        .expect("read tray_panel.rs");

    assert_eq!(
        nearest_cfg_before(&lib_rs, ".show_menu_on_left_click(!tray_panel::enabled())"),
        "#[cfg(not(windows))]"
    );
    assert!(tray_panel_rs.contains("tray.set_show_menu_on_left_click(false)"));
    assert!(tray_panel_rs.contains("tray.set_show_menu_on_left_click(!cfg!(windows))"));
    // 左键单击唤窗走统一的事件判定，不绕过 show_main_window。
    assert!(lib_rs.contains("tray_event_shows_main_window(&event)"));
    // CI 只在 Windows 跑 cargo test，谓词的平台门控靠这里文本守护：
    // 去掉 cfg!(windows) && 会让非 Windows 平台的左键单击也唤窗（#2676 回归）。
    assert!(lib_rs.contains("cfg!(windows) && left_click_up"));
}

#[test]
fn manager_reopens_hidden_window_when_macos_dock_requests_reopen() {
    let lib_rs = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/src/lib.rs"))
        .expect("read manager lib.rs");

    assert!(lib_rs.contains("tauri::RunEvent::Reopen"));
    assert!(lib_rs.contains("show_main_window(app_handle);"));
}

#[test]
fn manager_second_instance_activates_existing_macos_bundle() {
    let lib_rs = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/src/lib.rs"))
        .expect("read manager lib.rs");

    assert!(lib_rs.contains("native_application_bundle_from_executable"));
    assert!(!lib_rs.contains("codex_plus_core::install::MANAGER_BUNDLE_ID"));
    assert!(lib_rs.contains("std::process::Command::new(\"/usr/bin/open\")"));
}

#[test]
fn manager_queues_codexplusplus_provider_urls_for_confirmation_on_startup() {
    // 导入链接的处理抽成了 lib.rs 里的 handle_provider_import_url，启动参数与 macOS 的 Opened 事件共用。
    let main_rs = [
        std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/src/main.rs"))
            .expect("read manager main.rs"),
        std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/src/lib.rs"))
            .expect("read manager lib.rs"),
    ]
    .concat();

    assert!(main_rs.contains("codexplusplus://"));
    assert!(main_rs.contains("provider_import::save_pending_provider_import_from_url"));
    assert!(!main_rs.contains("provider_import::import_provider_from_url"));
    assert!(main_rs.contains("manager.provider_import_url.pending"));
}

#[test]
fn only_the_gui_binary_is_built_with_the_codex_icon() {
    let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let launcher_manifest = manifest_dir
        .parent()
        .and_then(std::path::Path::parent)
        .unwrap()
        .join("codex-plus-launcher/Cargo.toml");
    let launcher = std::fs::read_to_string(&launcher_manifest).expect("read runtime manifest");
    let manager = std::fs::read_to_string(manifest_dir.join("Cargo.toml")).unwrap();
    let config = std::fs::read_to_string(manifest_dir.join("tauri.conf.json")).unwrap();
    assert!(launcher.contains("autobins = false"));
    assert!(launcher.contains("build = false"));
    assert!(!launcher.contains("[[bin]]"));
    assert!(manager.contains("name = \"codex-plus-plus\""));
    assert!(config.contains("icons/icon.ico"));
}

#[test]
fn windows_binaries_run_as_invoker_without_administrator_privileges() {
    let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let manager_build =
        std::fs::read_to_string(manifest_dir.join("build.rs")).expect("read manager build.rs");
    let windows_manifest = std::fs::read_to_string(manifest_dir.join("windows-app-manifest.xml"))
        .expect("read windows app manifest");
    let launcher_build = manifest_dir
        .parent()
        .and_then(std::path::Path::parent)
        .unwrap()
        .join("codex-plus-launcher/build.rs");
    let launcher_build = std::fs::read_to_string(&launcher_build).expect("read launcher build.rs");
    let windows_installer = manifest_dir
        .parent()
        .and_then(std::path::Path::parent)
        .and_then(std::path::Path::parent)
        .unwrap()
        .join("scripts/installer/windows/CodexPlusPlus.nsi");
    let windows_installer =
        std::fs::read_to_string(&windows_installer).expect("read windows installer");
    let windows_integration = manifest_dir
        .parent()
        .and_then(std::path::Path::parent)
        .and_then(std::path::Path::parent)
        .unwrap()
        .join("crates/codex-plus-core/src/windows_integration.rs");
    let windows_integration =
        std::fs::read_to_string(&windows_integration).expect("read windows_integration.rs");

    assert!(manager_build.contains("windows-app-manifest.xml"));
    assert!(launcher_build.contains("windows-app-manifest.xml"));
    // Elevated launcher processes also elevate Codex, so Explorer file drops are blocked by UIPI.
    assert!(windows_manifest.contains("asInvoker"));
    assert!(!windows_manifest.contains("requireAdministrator"));
    assert!(!windows_manifest.contains("highestAvailable"));
    assert!(windows_manifest.contains("Microsoft.Windows.Common-Controls"));
    assert!(windows_installer.contains("RequestExecutionLevel user"));
    assert!(!windows_installer.contains("RequestExecutionLevel admin"));
    assert!(!windows_integration.contains("SLDF_RUNAS_USER"));
}

#[test]
fn windows_entrypoints_register_codexplusplus_url_protocol() {
    let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let windows_install = manifest_dir
        .parent()
        .and_then(std::path::Path::parent)
        .and_then(std::path::Path::parent)
        .unwrap()
        .join("crates/codex-plus-core/src/install/windows.rs");
    let windows_install =
        std::fs::read_to_string(&windows_install).expect("read windows install source");

    assert!(windows_install.contains("Software\\Classes\\codexplusplus"));
    assert!(windows_install.contains("URL Protocol"));
    assert!(windows_install.contains("%1"));
}

#[test]
fn manager_launch_button_uses_the_embedded_runtime() {
    let commands_rs =
        std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/src/commands.rs"))
            .expect("read manager commands.rs");

    let body = commands_rs
        .split("fn start_embedded_launcher(")
        .nth(1)
        .unwrap()
        .split("pub fn start_weixin_connect_from_saved_settings")
        .next()
        .unwrap();
    assert!(body.contains("codex_plus_launcher::start"));
    assert!(!body.contains("spawn_companion"));
    assert!(!body.contains("Command::new"));
}

#[test]
fn macos_packager_builds_one_visible_native_gui_with_legacy_update_shim() {
    let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let packager = manifest_dir
        .parent()
        .and_then(std::path::Path::parent)
        .and_then(std::path::Path::parent)
        .unwrap()
        .join("scripts/installer/macos/package-dmg.sh");
    let script = std::fs::read_to_string(&packager).expect("read macOS packager");

    assert!(script.contains("<key>LSUIElement</key>"));
    assert!(script.contains("ARCH=\"${2:-$(uname -m)}\""));
    assert!(script.contains("BINARY_DIR=\"${BINARY_DIR:-$ROOT/target/release}\""));
    assert!(script.contains("CodexPlusPlus-${VERSION}-macos-${ARCH}.dmg"));
    assert!(script.contains(
        "create_app \"Codex++\" \"CodexPlusPlus\" \"$BINARY_DIR/codex-plus-plus\" \"com.bigpizzav3.codexplusplus\" \"false\""
    ));
    assert!(script.contains(
        "create_app \"Codex++ 管理工具\" \"CodexPlusPlusManager\" \"$BINARY_DIR/codex-plus-legacy-shim\" \"com.bigpizzav3.codexplusplus.manager\" \"true\""
    ));
    assert!(script.contains("printf '%s\\n' \"Codex++ 管理工具.app\" > \"$STAGE/.hidden\""));
    assert!(script.contains("chflags hidden \"$STAGE/Codex++ 管理工具.app\""));
    assert!(script.contains("-format UDZO"));
    assert!(!script.contains("dmg-background"));
    assert!(!script.contains(".background"));
    assert!(!script.contains("osascript"));
    assert!(script.contains("<key>CodexPlusUnifiedApp</key>"));
}

#[test]
fn github_release_workflow_builds_one_universal_macos_dmg() {
    let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let workflow = manifest_dir
        .parent()
        .and_then(std::path::Path::parent)
        .and_then(std::path::Path::parent)
        .unwrap()
        .join(".github/workflows/release-assets.yml");
    let workflow = std::fs::read_to_string(&workflow).expect("read release assets workflow");

    // 两个 target 分别编译并上传，再由通用包 job 合并。
    assert!(workflow.contains("target: [x86_64-apple-darwin, aarch64-apple-darwin]"));
    assert!(workflow.contains("name: macos-bin-${{ matrix.target }}"));
    assert!(workflow.contains("needs: [prepare, macos-build]"));
    assert!(workflow.contains("name: macos-bin-x86_64-apple-darwin"));
    assert!(workflow.contains("name: macos-bin-aarch64-apple-darwin"));
    assert!(workflow.contains("UNIVERSAL_SKIP_BUILD: \"1\""));
    assert!(workflow.contains("build-universal.sh \"$VERSION\""));

    // 发布产物仍是单个通用包，不应恢复分架构安装包。
    assert!(!workflow.contains("matrix.arch"));
    assert!(!workflow.contains("macos-15-intel"));
}

#[test]
fn github_release_workflow_uploads_static_latest_json() {
    let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let root = manifest_dir
        .parent()
        .and_then(std::path::Path::parent)
        .and_then(std::path::Path::parent)
        .unwrap();
    let workflow = root.join(".github/workflows/release-assets.yml");
    let workflow = std::fs::read_to_string(&workflow).expect("read release assets workflow");

    let (_, job) = workflow.split_once("\n  latest-json:").unwrap();
    let (before_publish, _) = job.split_once("- name: Publish Release").unwrap();
    assert!(before_publish.contains("run: node scripts/release-assets.mjs"));
    let script = std::fs::read_to_string(root.join("scripts/release-assets.mjs")).unwrap();
    assert!(script.contains("const latest = \"latest.json\""));
    assert!(script.contains("return [sums, latest]"));
    assert!(script.contains("command(\"upload\", file,"));
    assert!(script.contains("await verifyRemote(changed, hashes, \"uploaded\")"));
}

#[test]
fn relay_settings_keeps_profile_config_and_auth_files_isolated() {
    let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let app_tsx = read_manager_app_source(manifest_dir);
    // 供应商编辑纯函数已从 App.tsx 抽到 relay-profile-editing.ts（管理器与 Codex 供应商页共用）。
    let editing_ts = manifest_dir.parent().unwrap().join("src/relay-profile-editing.ts");
    let editing_ts = std::fs::read_to_string(&editing_ts).expect("read relay-profile-editing.ts");
    let commands_rs = manifest_dir.join("src/commands.rs");
    let commands_rs = std::fs::read_to_string(&commands_rs).expect("read manager commands.rs");

    assert!(app_tsx.contains("snapshotActiveRelayFilesBeforeSwitch"));
    assert!(app_tsx.contains("backfill_relay_profile_from_live"));
    assert!(app_tsx.contains("relayProfileSwitchValidation(selectedBeforeSave, switchSettings)"));
    assert!(editing_ts.contains("缺少独立 config.toml"));
    assert!(app_tsx.contains("const command = relayProfileSwitchCommand(selectedAfterSave)"));
    assert!(app_tsx.contains("function relayProfileSwitchCommand"));
    assert!(app_tsx.contains("return \"apply_pure_api_injection\""));
    assert!(app_tsx.contains("return \"apply_relay_injection\""));
    assert!(app_tsx.contains("const createNewAggregateProfile = (mode: AggregateMode)"));
    assert!(app_tsx.contains("onClick={() => createNewAggregateProfile("));
    assert!(app_tsx.contains("再创建聚合供应商"));
    assert!(editing_ts.contains(
        "buildRelayConfigToml(profile, { includeBearerToken: !profile.noAuth, requiresOpenAiAuth: false })"
    ));
    assert!(
        editing_ts.contains(
            "`requires_openai_auth = ${options.requiresOpenAiAuth ? \"true\" : \"false\"}`"
        )
    );
    assert!(!commands_rs.contains("缺少独立 auth.json"));
    assert!(commands_rs.contains("backfill_relay_profile_from_live"));
    assert!(commands_rs.contains("apply_relay_profile_to_home_with_switch_rules"));
}

#[test]
fn relay_context_management_is_global_not_supplier_scoped() {
    let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let app_tsx = read_manager_app_source(manifest_dir);
    let commands_rs = manifest_dir.join("src/commands.rs");
    let commands_rs = std::fs::read_to_string(&commands_rs).expect("read manager commands.rs");

    // MCP 页（ManagementPages.tsx 的 McpPage）是全局配置，不挂在供应商下面。
    assert!(app_tsx.contains("label: \"MCP\"") || app_tsx.contains("label: t(\"MCP\")"));
    assert!(!app_tsx.contains("label: \"上下文配置\""));
    assert!(!app_tsx.contains("title=\"上下文配置\""));
    assert!(!app_tsx.contains("<strong>Codex 上下文</strong>"));
    assert!(app_tsx.contains("id: \"context\""));
    assert!(app_tsx.contains("route === \"context\""));
    assert!(app_tsx.contains("case \"context\":"));
    assert!(app_tsx.contains("read_live_context_entries"));
    assert!(app_tsx.contains("refreshLiveContextEntries"));
    // 保存 / 启停 / 删除都走 apply_context_entry：后端在同一次调用里改公共配置、保存设置、同步 live 配置。
    assert!(app_tsx.contains("\"apply_context_entry\""));
    let apply = commands_rs
        .split_once("fn apply_context_entry_blocking(")
        .and_then(|(_, body)| body.split_once("\n}"))
        .map(|(body, _)| body)
        .expect("apply_context_entry_blocking");
    let (before_sync, sync) = apply
        .split_once("sync_live_context_entries_blocking(")
        .expect("apply_context_entry must sync live settings");
    assert!(before_sync.contains("save_settings_impl("));
    assert!(sync.contains("settings: saved.payload.settings.clone()"));
    // JSON 导入也只能把已经保存成功的快照同步到 live。
    assert!(app_tsx.contains("syncLiveContextEntries(saved.settings, true)"));
    assert!(app_tsx.contains("function contextEntriesWithLiveEntries"));
    assert!(app_tsx.contains("liveByKind"));
    assert!(app_tsx.contains("mergeLiveContextEntries"));
    assert!(app_tsx.contains("withLiveEntryState"));
    // live 里没有该条目时必须保留它自身的启停意图，不能强制 false——否则供应商
    // 关掉「应用通用配置」或条目刚新增时，面板会把所有 MCP 显示成已停用（#1928）。
    // 后端 context_entry_enabled 的默认同样是「没有 enabled 键即启用」。
    assert!(!app_tsx.contains("live.enabled } : { ...entry, enabled: false }"));
    assert!(!app_tsx.contains("切换供应商时只合并勾选项"));
    assert!(!app_tsx.contains("未勾选的条目不会写入"));
}

#[test]
fn manager_window_and_relay_detail_header_stay_usable() {
    let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let app_tsx = read_manager_app_source(manifest_dir);
    let lib_rs =
        std::fs::read_to_string(manifest_dir.join("src/lib.rs")).expect("read manager lib.rs");
    let tauri_conf =
        std::fs::read_to_string(manifest_dir.join("tauri.conf.json")).expect("read tauri config");

    // 供应商详情的头部要始终可见、正文自己滚动。
    //
    // 详情从整页改成了弹窗（.pf-modal.relay-edit-modal）：外框纵向 flex、overflow: hidden，
    // 头部 .pf-head 在正文外面不跟着滚，正文 .pf-body 自己 overflow-y: auto。
    // 断言真正保证该行为的结构与属性，而不是某一版的类名。
    let dialog_css = std::fs::read_to_string(manifest_dir.parent().unwrap().join("src/ProviderFormDialog.css"))
        .expect("read ProviderFormDialog.css");
    assert!(app_tsx.contains("className=\"pf-modal relay-edit-modal\""));
    assert!(app_tsx.contains("<header className=\"pf-head\">"));
    assert!(!app_tsx.contains("CardHead title=\"供应商详情\""));
    let rule = |selector: &str| {
        let start = dialog_css.find(&format!("{selector} {{")).unwrap_or_else(|| panic!("{selector} rule"));
        let end = start + dialog_css[start..].find('}').expect("rule end");
        dialog_css[start..end].to_string()
    };
    let modal = rule(".pf-modal");
    assert!(modal.contains("flex-direction: column") && modal.contains("overflow: hidden"), "{modal}");
    assert!(rule(".pf-body").contains("overflow-y: auto"));
    assert!(lib_rs.contains(".inner_size(1180.0, 820.0)"));
    assert!(lib_rs.contains(".min_inner_size(960.0, 720.0)"));
    assert!(tauri_conf.contains("\"width\": 1180"));
    assert!(tauri_conf.contains("\"height\": 820"));
    assert!(tauri_conf.contains("\"minWidth\": 960"));
    assert!(tauri_conf.contains("\"minHeight\": 720"));
}

#[test]
fn relay_preview_deduplicates_root_keys_when_merging_common_config() {
    let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let app_tsx = read_manager_app_source(manifest_dir);

    assert!(app_tsx.contains("dedupeTomlRootLines"));
    assert!(app_tsx.contains("rootSeen.add(key)"));
    assert!(app_tsx.contains("joinTomlSectionsRootFirst"));
}

#[test]
fn manager_no_longer_exposes_mobile_control() {
    let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let app_tsx = read_manager_app_source(manifest_dir);

    assert!(!app_tsx.contains("mobileControl"));
    assert!(!app_tsx.contains("手机控制"));
    assert!(!app_tsx.contains("mobileRelayServers"));
    assert!(!app_tsx.contains("MobileControlScreen"));
}

#[test]
fn manager_ui_no_longer_exposes_command_wrapper_or_startup_marketplace_prompt() {
    let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let app_tsx = read_manager_app_source(manifest_dir);

    assert!(!app_tsx.contains("启用 Codex 命令包装器"));
    assert!(!app_tsx.contains("修复后端"));
    assert!(!app_tsx.contains("repairBackend"));
    assert!(!app_tsx.contains("await checkPluginMarketplacePrompt()"));
}

#[test]
fn manager_update_install_keeps_visible_progress_bar() {
    let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let app_tsx = read_manager_app_source(manifest_dir);

    // 有可用更新时后台先下好安装包：按钮按是否下好写「安装 / 下载并安装」，弹窗里写「立即安装 / 立即更新」。
    assert!(app_tsx.contains("t(\"下载并安装\")"));
    assert!(app_tsx.contains("t(\"立即安装\")"));
    assert!(app_tsx.contains("updateInstallProgress"));
    assert!(app_tsx.contains("安装包更新进度"));
    assert!(app_tsx.contains("completedTitle={t(\"上次更新结果\")}"));
    assert!(app_tsx.contains("progress={updateInstallProgress}"));
    assert!(app_tsx.contains("listen<UpdateProgressEvent>(\"update-progress\""));
    assert!(app_tsx.contains("data-indeterminate"));
    assert!(app_tsx.contains("正在写入安装包并准备安装"));
    assert!(app_tsx.contains("正在启动安装器"));
    assert!(!app_tsx.contains("current.percent + 0.2"));
    assert!(!app_tsx.contains("下载或启动耗时较长"));
}

/// 管理器主界面按页面拆成了多个文件，清单登记在 `src/app-source.test-helper.ts` 的 `APP_SOURCE_FILES`
/// （前端源码测试共用这一份）；这里按清单读出来拼在一起，断言不用关心代码落在哪个文件。
fn read_manager_app_source(manifest_dir: &std::path::Path) -> String {
    let src = manifest_dir.parent().unwrap().join("src");
    let helper = std::fs::read_to_string(src.join("app-source.test-helper.ts"))
        .expect("read app-source.test-helper.ts");
    let list = helper
        .split_once("APP_SOURCE_FILES = [")
        .and_then(|(_, rest)| rest.split_once(']'))
        .map(|(list, _)| list)
        .expect("APP_SOURCE_FILES list");
    let files: Vec<&str> = list.split('"').skip(1).step_by(2).collect();
    assert!(files.contains(&"App.tsx"), "APP_SOURCE_FILES should list App.tsx");
    files
        .iter()
        .map(|name| {
            std::fs::read_to_string(src.join(name)).unwrap_or_else(|_| panic!("read manager {name}"))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// 测试不许碰用户的真实目录：main 之前进家目录沙箱（见 `codex_plus_core::test_sandbox`）。
#[ctor::ctor]
fn enter_test_sandbox() {
    codex_plus_core::test_sandbox::enter();
}
