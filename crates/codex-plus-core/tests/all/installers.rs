use codex_plus_core::install::{
    APP_BINARY, APP_BUNDLE_ID, InstallOptions, MANAGER_BINARY, MANAGER_BUNDLE_ID, SILENT_BINARY,
    SILENT_BUNDLE_ID, app_bundle_names, build_macos_app_bundle, build_windows_entrypoint_plan,
    companion_binary_path_from_exe, default_install_root_strategy,
    macos_companion_bundle_identifier_from_exe, shortcut_names,
};
use std::path::Path;

#[test]
fn windows_entrypoint_plan_has_one_gui_executable_and_shortcut() {
    let options = InstallOptions {
        install_root: Some("C:/Users/A/Desktop".into()),
        launcher_path: Some("C:/Tools/codex-plus-plus.exe".into()),
        manager_path: Some("C:/Tools/codex-plus-plus-manager.exe".into()),
        remove_owned_data: false,
    };
    let plan = build_windows_entrypoint_plan(&options);
    assert!(plan.silent_shortcut.ends_with("Codex++.lnk"));
    assert_eq!(plan.silent_shortcut, plan.manager_shortcut);
    assert_eq!(plan.launcher_path, "C:/Tools/codex-plus-plus.exe");
    assert_eq!(plan.launcher_path, plan.manager_path);
    assert_eq!(plan.silent_icon_path, plan.manager_icon_path);
    assert_eq!(plan.uninstall_key, "CodexPlusPlus");
    assert_eq!(plan.legacy_uninstall_key, "Codex++");
    assert_eq!(
        plan.uninstaller_path.replace('\\', "/"),
        "C:/Tools/uninstall.exe"
    );
    assert_eq!(
        plan.uninstall_command.replace('\\', "/"),
        "\"C:/Tools/uninstall.exe\""
    );
    assert_eq!(
        plan.quiet_uninstall_command.replace('\\', "/"),
        "\"C:/Tools/uninstall.exe\" /S"
    );
}

#[test]
fn windows_entrypoint_plan_keeps_owned_data_removal_option() {
    let options = InstallOptions {
        remove_owned_data: true,
        ..InstallOptions::default()
    };
    let plan = build_windows_entrypoint_plan(&options);
    assert!(plan.remove_owned_data);
    assert_eq!(plan.silent_shortcut, plan.manager_shortcut);
    assert_eq!(plan.launcher_path, plan.manager_path);
}

#[test]
fn macos_bundle_metadata_has_one_native_gui_app_with_url_protocols() {
    let options = InstallOptions {
        install_root: Some("/Applications".into()),
        launcher_path: Some("/opt/Codex++.app/Contents/MacOS/CodexPlusPlus".into()),
        manager_path: Some("/opt/old-manager".into()),
        remove_owned_data: false,
    };
    let app = build_macos_app_bundle(&options, false);
    assert_eq!(app, build_macos_app_bundle(&options, true));
    assert!(app.app_path.ends_with("Codex++.app"));
    assert!(app.info_plist.contains("<string>Codex++</string>"));
    assert!(
        app.info_plist
            .contains("<key>CodexPlusUnifiedApp</key>\n  <true/>")
    );
    assert!(
        app.info_plist
            .contains("<string>com.bigpizzav3.codexplusplus</string>")
    );
    assert!(app.info_plist.contains("<string>dreamskin</string>"));
    assert!(app.info_plist.contains("<string>codexplusplus</string>"));
    assert!(
        app.info_plist
            .contains("<key>LSUIElement</key>\n  <false/>")
    );
    assert_eq!(app.binary_target_name.as_deref(), Some("CodexPlusPlus"));
    assert!(app.launch_script.is_empty());
    assert_eq!(app.binary_source, options.launcher_path);
}

#[test]
fn installer_name_helpers_and_legacy_constants_keep_api_compatibility() {
    assert_eq!(shortcut_names(), ("Codex++.lnk", "Codex++.lnk"));
    assert_eq!(app_bundle_names(), ("Codex++.app", "Codex++.app"));
    assert_eq!(SILENT_BINARY, APP_BINARY);
    assert_eq!(SILENT_BUNDLE_ID, APP_BUNDLE_ID);
    assert_eq!(MANAGER_BINARY, "codex-plus-plus-manager");
    assert_eq!(MANAGER_BUNDLE_ID, "com.bigpizzav3.codexplusplus.manager");
}

#[test]
fn windows_workflows_verify_nsis_and_support_both_program_files_directories() {
    for workflow in ["pr-build.yml", "release-assets.yml"] {
        let text = std::fs::read_to_string(format!("../../.github/workflows/{workflow}"))
            .unwrap()
            .replace("\r\n", "\n");
        let install = text
            .split_once("      - name: Install NSIS\n")
            .unwrap()
            .1
            .split("      - name:")
            .next()
            .unwrap();
        let build = text
            .split_once("      - name: Build Windows installer\n")
            .unwrap()
            .1
            .split("      - name:")
            .next()
            .unwrap();
        for step in [install, build] {
            assert!(step.contains("shell: pwsh"), "{workflow}");
            assert!(
                step.contains(r"${env:ProgramFiles(x86)}\NSIS\makensis.exe"),
                "{workflow}"
            );
            assert!(
                step.contains(r"$env:ProgramFiles\NSIS\makensis.exe"),
                "{workflow}"
            );
            assert!(step.contains("Get-Command makensis.exe"), "{workflow}");
            assert!(
                step.contains("Test-Path -LiteralPath $_ -PathType Leaf"),
                "{workflow}"
            );
            assert!(step.contains("if (-not $makensis) {"), "{workflow}");
        }
        assert!(install.contains("& $makensis /VERSION"), "{workflow}");
        assert!(
            install.contains("if ($LASTEXITCODE -eq 0) { break }"),
            "{workflow}"
        );
        assert!(install.contains("$attempt -le 3"), "{workflow}");
        assert!(
            build.contains("if ($LASTEXITCODE -ne 0) { throw"),
            "{workflow}"
        );
        assert!(build.contains("} finally {"), "{workflow}");
    }
}

#[test]
fn windows_installer_carries_product_version_resource() {
    // #3148：按产品名放行的企业管控要求安装包带版本资源。
    let nsi = std::fs::read_to_string("../../scripts/installer/windows/CodexPlusPlus.nsi").unwrap();
    let languages = nsi.find("!insertmacro MUI_LANGUAGE \"English\"").unwrap();
    let product_version = nsi.find("VIProductVersion").unwrap();
    assert!(languages < product_version, "版本键要在语言加载之后");
    assert!(nsi.contains("VIProductVersion \"${VI_VERSION}\""), "{nsi}");
    assert!(nsi.contains("!define VI_VERSION \"0.0.0.0\""), "没传时要有兜底");
    for workflow in ["pr-build.yml", "release-assets.yml"] {
        let text =
            std::fs::read_to_string(format!("../../.github/workflows/{workflow}")).unwrap();
        assert!(text.contains("\"/DVI_VERSION=$viVersion\""), "{workflow} 要传数字版本");
    }
    for key in ["ProductName\" \"Codex++\"", "ProductVersion\" \"${VERSION}\"", "FileVersion\" \"${VERSION}\""] {
        assert!(nsi.contains(key), "{key}");
    }
    for language in ["${LANG_SIMPCHINESE}", "${LANG_ENGLISH}"] {
        assert!(nsi.contains(&format!("CODEX_PLUS_VERSION_KEYS {language}")), "{language}");
    }
}

#[test]
fn windows_installer_is_named_by_arch_and_refuses_the_wrong_arch() {
    // arm64 安装包装在 x64 上启动不了：装前按架构拦下，文件名带架构避免上传时互相覆盖。
    let nsi = std::fs::read_to_string("../../scripts/installer/windows/CodexPlusPlus.nsi").unwrap();
    assert!(nsi.contains("!define ARCH \"x64\""), "没传时默认 x64");
    assert!(nsi.contains("CodexPlusPlus-${VERSION}-windows-${ARCH}-setup.exe"));
    assert!(nsi.contains("!include \"x64.nsh\""));
    let on_init = nsi.split_once("Function .onInit").unwrap().1.split("FunctionEnd").next().unwrap();
    let (arm64, x64) = on_init.split_once("!else").unwrap();
    assert!(arm64.contains("!if \"${ARCH}\" == \"arm64\""));
    assert!(arm64.contains("${IfNot} ${IsNativeARM64}") && arm64.contains("Abort"));
    // x64 包在 ARM64 上可经模拟运行，不能拦。
    assert!(x64.contains("${AndIfNot} ${IsNativeARM64}") && x64.contains("Abort"));
    assert_eq!(on_init.matches("/SD IDOK").count(), 2, "静默安装不能卡在消息框");
    for workflow in ["pr-build.yml", "release-assets.yml"] {
        let text =
            std::fs::read_to_string(format!("../../.github/workflows/{workflow}")).unwrap();
        assert!(text.contains("\"/DARCH=${{ matrix.windows_arch }}\""), "{workflow} 要传架构");
    }
    // 2.9.0 之前的客户端取 latest.json 里第一个 setup.exe：arm64 附件必须排在最后，
    // 否则 x64 机器会拿到 arm64 安装包，被上面的架构检查中止，自动更新失败。
    let release = std::fs::read_to_string("../../.github/workflows/release-assets.yml").unwrap();
    assert!(release.contains("run: node scripts/release-assets.mjs"));
    let latest = std::fs::read_to_string("../../scripts/release-assets.mjs").unwrap();
    assert!(latest.contains("const isArm64 = (name) => /-arm64[-.]/i.test(name);"));
    assert!(latest.contains(".sort((a, b) => Number(isArm64(a)) - Number(isArm64(b)))"));
}

#[test]
fn windows_installer_writes_the_same_uninstall_key_as_the_runtime() {
    let nsi = std::fs::read_to_string("../../scripts/installer/windows/CodexPlusPlus.nsi").unwrap();
    assert!(nsi.contains(r"Uninstall\CodexPlusPlus"));
    assert!(nsi.contains(
        r#"DeleteRegKey HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\CodexPlusPlus""#
    ));
    assert!(nsi.contains(
        r#"DeleteRegKey HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\Codex++""#
    ));
    assert!(!nsi.contains(
        r#"WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\Codex++""#
    ));
}

#[test]
fn windows_installer_migrates_existing_shortcuts_without_reviving_deleted_ones() {
    let nsi = std::fs::read_to_string("../../scripts/installer/windows/CodexPlusPlus.nsi").unwrap();
    let lf = nsi.replace("\r\n", "\n");
    for text in [&lf, &lf.replace('\n', "\r\n")] {
        let text = text.replace("\r\n", "\n");
        for key in ["CodexPlusPlus", "Codex++"] {
            let read = format!(
                r#"ReadRegStr $ExistingInstall HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\{key}" "InstallLocation""#
            );
            assert!(text.find(&read).unwrap() < text.find("CreateShortcut").unwrap());
        }
        assert!(text.contains("StrCmp $ExistingInstall \"\" desktop_entry_create 0"));
        assert!(text.contains("StrCmp $HadDesktopEntry 1 desktop_entry_create desktop_entry_done"));
        assert!(
            text.contains(r#"IfFileExists "$DESKTOP\Codex++ 管理工具.lnk" desktop_entry_found 0"#)
        );
        assert!(
            text.contains(
                r#"CreateShortcut "$DESKTOP\Codex++.lnk" "$INSTDIR\codex-plus-plus.exe""#
            )
        );
        assert!(text.contains(r#"CreateShortcut "$SMPROGRAMS\Codex++\Codex++.lnk""#));
        assert!(!text.contains(r#"CreateShortcut "$DESKTOP\Codex++ 管理工具.lnk""#));
        assert!(!text.contains(r#"File "${ROOT}\dist\windows\app\codex-plus-plus-manager.exe""#));
    }
}

#[test]
fn windows_installer_waits_for_normal_exit_and_cancels_without_writing_apps() {
    let nsi = std::fs::read_to_string("../../scripts/installer/windows/CodexPlusPlus.nsi")
        .unwrap()
        .replace("\r\n", "\n");
    assert!(!nsi.contains("taskkill"));
    assert!(nsi.contains("IntCmp $2 20 wait_prompt 0 wait_prompt"));
    assert!(nsi.contains("MessageBox MB_RETRYCANCEL|MB_ICONEXCLAMATION"));
    assert!(nsi.contains("IDRETRY wait_retry IDCANCEL wait_cancel"));
    assert!(nsi.contains("wait_cancel:\n    Abort"));
    for (name, wait) in [
        ("Install", "Call WaitForProcessExit"),
        ("Uninstall", "Call un.WaitForProcessExit"),
    ] {
        let section = nsi
            .split_once(&format!("Section \"{name}\""))
            .unwrap()
            .1
            .split_once("SectionEnd")
            .unwrap()
            .0;
        let last_wait = section.rfind(wait).unwrap();
        let first_write = section.find("\n  Delete ").unwrap();
        assert!(last_wait < first_write);
        if let Some(file) = section.find("\n  File ") {
            assert!(last_wait < file);
        }
    }
}

#[test]
fn windows_installer_ignores_mcp_children_owned_by_other_apps() {
    // issue #3153：Codex / Claude 拉起的 `codex-plus-plus.exe --codex-plus-*-mcp` 子进程
    // 在 Codex++ 退出后仍在跑，按进程名等待会一直要求「从托盘退出」，取消就中止更新。
    let nsi = std::fs::read_to_string("../../scripts/installer/windows/CodexPlusPlus.nsi")
        .unwrap()
        .replace("\r\n", "\n");
    let wait = nsi
        .split_once("!macro WAIT_FOR_PROCESS_EXIT")
        .unwrap()
        .1
        .split_once("!macroend")
        .unwrap()
        .0;
    let probe = wait.find("powershell.exe").expect("先按命令行判断");
    assert!(wait.contains("Get-CimInstance Win32_Process -Filter 'Name=''$1'''"));
    assert!(wait.contains("-notmatch '--codex-plus-[a-z0-9-]*-mcp'"));
    // NSIS 里 $ 是变量前缀，PowerShell 的变量必须写成 $$。
    assert!(wait.contains("$$_.CommandLine") && !wait.contains(" $_.CommandLine"));
    // PowerShell 不可用（退出码非 0 / 没有标记）时退回原来的 tasklist 判断，不能直接当成已退出。
    assert!(wait.contains("StrCmp $0 \"0\" 0 wait_tasklist"));
    assert!(wait.contains("StrCmp $8 \"\" wait_tasklist 0"));
    assert!(wait.contains("IntCmp $8 0 wait_done wait_done wait_running"));
    let fallback = wait.find("wait_tasklist:\n").unwrap();
    assert!(probe < fallback);
    assert!(wait[fallback..].contains("tasklist.exe /FI \"IMAGENAME eq $1\" /NH"));

    // MCP 子进程可继续使用改名后的旧映像，提交新版后才尝试删除。
    let install = nsi
        .split_once("Section \"Install\"")
        .unwrap()
        .1
        .split_once("SectionEnd")
        .unwrap()
        .0;
    let (before, committed) = install.split_once("files_committed:\n").unwrap();
    assert!(
        before.contains(r#"Rename "$INSTDIR\codex-plus-plus.exe" "$StageDir\previous-app.exe""#)
    );
    assert!(committed.contains(r#"Delete "$INSTDIR\codex-plus-plus.exe.*.old""#));
    assert!(
        committed.contains(
            r#"Rename "$StageDir\previous-app.exe" "$INSTDIR\codex-plus-plus.exe.$0.old""#
        )
    );
    assert!(
        nsi.split_once("Section \"Uninstall\"")
            .unwrap()
            .1
            .contains(r#"Delete "$INSTDIR\codex-plus-plus.exe.*.old""#)
    );
}

#[test]
fn windows_installer_stages_both_files_and_can_restore_all_previous_programs() {
    let nsi = std::fs::read_to_string("../../scripts/installer/windows/CodexPlusPlus.nsi")
        .unwrap()
        .replace("\r\n", "\n");
    assert!(nsi.contains("CRCCheck force") && nsi.contains("AllowSkipFiles off"));
    let install = nsi.split_once("Section \"Install\"").unwrap().1;
    let (before, committed) = install.split_once("files_committed:\n").unwrap();
    let (stage, switch) = before.split_once("legacy_binary_backup_loop:").unwrap();
    assert!(stage.contains(r#"GetTempFileName $0 "$INSTDIR""#));
    let extract = stage.split_once(r#"SetOutPath "$StageDir""#).unwrap().1;
    for command in [
        r#"File "${ROOT}\dist\windows\app\codex-plus-plus.exe""#,
        r#"WriteUninstaller "$StageDir\uninstall.exe""#,
    ] {
        assert!(extract.contains(&format!("{command}\n  IfErrors stage_failed")));
    }
    assert!(!stage.contains(r#"Rename "$INSTDIR\"#));
    assert!(!before.contains(r#"Delete "$INSTDIR\"#));
    assert!(!before.contains("CreateShortcut") && !before.contains("WriteRegStr"));
    let (replace, rollback) = switch.split_once("restore_previous:\n").unwrap();
    assert!(replace.contains(
        "Rename \"$StageDir\\uninstall.exe\" \"$INSTDIR\\uninstall.exe\"\n  IfErrors restore_previous"
    ));
    assert!(replace.contains(
        "Rename \"$StageDir\\codex-plus-plus.exe\" \"$INSTDIR\\codex-plus-plus.exe\"\n  IfErrors 0 files_committed"
    ));
    for (exe, backup) in [
        ("codex-plus-plus.exe", "previous-app.exe"),
        ("codex-plus-plus-manager.exe", "previous-manager.exe"),
        ("uninstall.exe", "previous-uninstaller.exe"),
    ] {
        assert!(replace.contains(&format!(r#"Rename "$INSTDIR\{exe}" "$StageDir\{backup}""#)));
        assert!(rollback.contains(&format!(r#"Rename "$StageDir\{backup}" "$INSTDIR\{exe}""#)));
        assert!(rollback.contains(&format!(
            r#"IfFileExists "$StageDir\{backup}" rollback_incomplete"#
        )));
        assert!(committed.contains(&format!(r#"Delete "$StageDir\{backup}""#)));
    }
    let failed_cleanup = nsi.split_once("Function .onInstFailed").unwrap().1;
    let failed_cleanup = failed_cleanup.split_once("FunctionEnd").unwrap().0;
    assert!(!failed_cleanup.contains("previous-") && !failed_cleanup.contains("RMDir /r"));
    assert!(
        rollback
            .split_once("rollback_incomplete:")
            .unwrap()
            .1
            .contains("Abort")
    );
}

#[test]
fn windows_uninstaller_preserves_retry_entrypoints_while_an_executable_is_locked() {
    let nsi = std::fs::read_to_string("../../scripts/installer/windows/CodexPlusPlus.nsi")
        .unwrap()
        .replace("\r\n", "\n");
    let uninstall = nsi.split_once("Section \"Uninstall\"").unwrap().1;
    let (attempt, removed) = uninstall.split_once("uninstall_removed:\n").unwrap();
    assert!(!attempt.contains("DeleteReg") && !attempt.contains(".lnk"));
    let retry = attempt.split_once("uninstall_retry:\n").unwrap().1;
    let mut remaining = retry;
    for exe in [
        "codex-plus-plus.exe.*.old",
        "codex-plus-plus-manager.exe",
        "codex-plus-plus.exe",
        "uninstall.exe",
    ] {
        let deletion = format!(
            "Delete \"$INSTDIR\\{exe}\"\n  IfFileExists \"$INSTDIR\\{exe}\" uninstall_busy"
        );
        remaining = remaining.split_once(&deletion).unwrap().1;
    }
    assert!(remaining.contains("/SD IDCANCEL IDRETRY uninstall_retry IDCANCEL uninstall_cancel"));
    assert!(remaining.contains("uninstall_cancel:\n    SetErrorLevel 2\n    Abort"));
    assert!(removed.contains(r#"Delete "$SMPROGRAMS\Codex++\卸载 Codex++.lnk""#));
    assert!(removed.contains(
        r#"DeleteRegKey HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\CodexPlusPlus""#
    ));
}

#[test]
fn windows_uninstaller_restores_proxy_config_before_deleting_main_exe() {
    // issue #406：卸载后 config.toml 仍指向本机代理，官方 Codex 一直 502。
    // 卸载器必须在进程退出后、删除主程序前让主程序清理一次。
    let nsi = std::fs::read_to_string("../../scripts/installer/windows/CodexPlusPlus.nsi")
        .unwrap()
        .replace("\r\n", "\n");
    let section = nsi
        .split_once("Section \"Uninstall\"")
        .unwrap()
        .1
        .split_once("SectionEnd")
        .unwrap()
        .0;
    let cleanup = section
        .find(r#"ExecWait '"$INSTDIR\codex-plus-plus.exe" --codex-plus-uninstall-cleanup'"#)
        .expect("卸载器应调用主程序清理代理配置");
    let last_wait = section.rfind("Call un.WaitForProcessExit").unwrap();
    let delete_exe = section.find(r#"Delete "$INSTDIR\codex-plus-plus.exe""#).unwrap();
    assert!(last_wait < cleanup);
    assert!(cleanup < delete_exe);
}

#[test]
fn windows_installer_guards_protected_dirs_and_locked_main_binary() {
    // issue #3061：装到 Program Files 等系统目录时普通权限写不进 exe，报
    // “无权限操作”并要求提权。目录页离开时先拦截并提示改目录。
    let nsi = std::fs::read_to_string("../../scripts/installer/windows/CodexPlusPlus.nsi")
        .unwrap()
        .replace("\r\n", "\n");
    assert!(nsi.contains("!define MUI_PAGE_CUSTOMFUNCTION_LEAVE DirectoryPageLeave"));
    assert!(nsi.contains("StrCpy $4 \"$INSTDIR\" $3"));
    assert!(nsi.contains("StrCmp \"$4\" \"$PROGRAMFILES64\" 0 protected_dir_check_next"));
    assert!(nsi.contains("StrCmp \"$4\" \"$PROGRAMFILES\" 0 protected_dir_done"));
    assert!(nsi.contains("Call ProtectedDirWarn"));
    // 以管理员身份运行、确实要装到系统目录的用户仍可确认继续，不能一律拦死。
    assert!(nsi.contains("MB_YESNO|MB_ICONEXCLAMATION|MB_DEFBUTTON2"));
    assert!(nsi.contains("IDYES protected_dir_confirmed"));

    // 覆盖升级时主 exe 可能因残留文件锁无法改名。轮询备份并给出可重试的明确提示。
    let install = nsi
        .split_once("Section \"Install\"")
        .unwrap()
        .1
        .split_once("SectionEnd")
        .unwrap()
        .0;
    assert!(install.contains("IntCmp $BackupTries 20 main_binary_backup_failed"));
    assert!(install.contains("IDRETRY main_binary_backup_retry IDCANCEL restore_previous"));
    // 重试必须重新计数，否则计数越过 20 后不再弹窗、无提示地一直轮询。
    let retry = install.split_once("main_binary_backup_retry:\n").unwrap().1;
    let retry = retry.split_once("main_binary_ready:").unwrap().0;
    assert!(retry.contains("StrCpy $BackupTries 0"));
    assert!(retry.contains("Goto main_binary_backup_loop"));
}

#[test]
fn macos_dmg_includes_one_visible_app_and_hidden_legacy_updater() {
    let script = std::fs::read_to_string("../../scripts/installer/macos/package-dmg.sh").unwrap();
    assert!(script.contains("ln -s /Applications \"$STAGE/Applications\""));
    assert!(script.contains("Codex++.app"));
    // The legacy updater still looks up this exact companion path. It is
    // intentionally shipped as a hidden, self-exiting compatibility shim.
    assert!(script.contains("Codex++ 管理工具.app"));
    assert!(script.contains("codex-plus-legacy-shim"));
    let app_commands: Vec<_> = script
        .lines()
        .map(str::trim)
        .filter(|line| line.starts_with("create_app "))
        .collect();
    assert_eq!(
        app_commands,
        [
            r#"create_app "Codex++" "CodexPlusPlus" "$BINARY_DIR/codex-plus-plus" "com.bigpizzav3.codexplusplus" "false""#,
            r#"create_app "Codex++ 管理工具" "CodexPlusPlusManager" "$BINARY_DIR/codex-plus-legacy-shim" "com.bigpizzav3.codexplusplus.manager" "true""#,
        ]
    );
    assert!(script.contains("printf '%s\\n' \"Codex++ 管理工具.app\" > \"$STAGE/.hidden\""));
    assert!(script.contains("chflags hidden \"$STAGE/Codex++ 管理工具.app\""));
    assert!(script.contains("-format UDZO"));
    assert!(!script.contains("dmg-background"));
    assert!(!script.contains(".background"));
    assert!(!script.contains("osascript"));
}

#[test]
fn both_companion_names_resolve_to_current_unified_app() {
    let exe = Path::new("/Applications/Codex++.app/Contents/MacOS/CodexPlusPlus");
    for binary in [APP_BINARY, MANAGER_BINARY] {
        assert_eq!(companion_binary_path_from_exe(exe, binary), exe);
        assert_eq!(
            macos_companion_bundle_identifier_from_exe(exe, binary),
            Some(APP_BUNDLE_ID)
        );
    }
}

#[test]
fn legacy_macos_layout_redirects_companions_to_unified_app() {
    for old in [
        "/Applications/Codex++.app/Contents/MacOS/CodexPlusPlus",
        "/Applications/Codex++ 管理工具.app/Contents/MacOS/CodexPlusPlusManager",
    ] {
        for binary in [APP_BINARY, MANAGER_BINARY] {
            assert!(
                companion_binary_path_from_exe(Path::new(old), binary)
                    .to_string_lossy()
                    .replace('\\', "/")
                    .eq_ignore_ascii_case("/Applications/Codex++.app/Contents/MacOS/CodexPlusPlus")
            );
            assert_eq!(
                macos_companion_bundle_identifier_from_exe(Path::new(old), binary),
                Some(APP_BUNDLE_ID)
            );
        }
    }
}

#[test]
fn translocated_unified_app_uses_stable_bundle_id() {
    let exe = Path::new(
        "/private/var/folders/x/AppTranslocation/id/d/Codex++.app/Contents/MacOS/CodexPlusPlus",
    );
    assert_eq!(
        macos_companion_bundle_identifier_from_exe(exe, MANAGER_BINARY),
        Some(APP_BUNDLE_ID)
    );
}

#[test]
fn bare_unified_executable_resolves_both_roles_to_itself() {
    let exe = Path::new("/tmp/target/debug/codex-plus-plus");
    for binary in [APP_BINARY, MANAGER_BINARY] {
        assert_eq!(companion_binary_path_from_exe(exe, binary), exe);
        assert_eq!(
            macos_companion_bundle_identifier_from_exe(exe, binary),
            None
        );
    }
}

#[test]
fn default_install_root_uses_platform_strategy() {
    assert_eq!(
        default_install_root_strategy(),
        if cfg!(windows) {
            "windows-known-folder"
        } else if cfg!(target_os = "macos") {
            "macos-applications"
        } else {
            "user-dirs-desktop"
        }
    );
}

#[cfg(target_os = "macos")]
mod macos_install {
    use super::*;
    use std::path::PathBuf;

    fn write_native_app(root: &Path) -> Vec<PathBuf> {
        let contents = root.join("Codex++.app/Contents");
        let binary = contents.join("MacOS/CodexPlusPlus");
        std::fs::create_dir_all(binary.parent().unwrap()).unwrap();
        let mut bytes = vec![0_u8; 2048];
        bytes[..4].copy_from_slice(&[0xcf, 0xfa, 0xed, 0xfe]);
        std::fs::write(&binary, bytes).unwrap();
        std::fs::create_dir_all(contents.join("_CodeSignature")).unwrap();
        std::fs::create_dir_all(contents.join("Resources")).unwrap();
        let plist = contents.join("Info.plist");
        std::fs::write(&plist, "<plist><dict><key>CodexPlusUnifiedApp</key><true/><key>CFBundleName</key><string>Codex++</string><key>CFBundleIdentifier</key><string>com.bigpizzav3.codexplusplus</string><key>CFBundleExecutable</key><string>CodexPlusPlus</string><key>CFBundleIconFile</key><string>native.icns</string><key>LSUIElement</key><false/></dict></plist>").unwrap();
        let signature = contents.join("_CodeSignature/CodeResources");
        std::fs::write(&signature, b"sealed resource sentinel").unwrap();
        let icon = contents.join("Resources/native.icns");
        std::fs::write(&icon, b"native icon sentinel").unwrap();
        vec![plist, binary, signature, icon]
    }

    fn options(root: &Path, source: &Path) -> InstallOptions {
        InstallOptions {
            install_root: Some(root.to_path_buf()),
            launcher_path: Some(source.to_path_buf()),
            ..InstallOptions::default()
        }
    }

    fn snapshot(paths: &[PathBuf]) -> Vec<Vec<u8>> {
        paths
            .iter()
            .map(|path| std::fs::read(path).unwrap())
            .collect()
    }

    #[test]
    fn repair_preserves_native_app_and_sealed_files_without_a_manager() {
        let root = tempfile::tempdir().unwrap();
        let files = write_native_app(root.path());
        let before = snapshot(&files);
        let plan = options(root.path(), &files[1]);
        for _ in 0..2 {
            codex_plus_core::install::macos::install_app_bundles(&plan).unwrap();
            assert_eq!(snapshot(&files), before);
        }
        assert!(
            !root
                .path()
                .join("Codex++.app/Contents/MacOS/codex-plus-plus")
                .exists()
        );
        assert!(!root.path().join("Codex++ 管理工具.app").exists());
    }

    #[test]
    fn repair_preserves_native_app_through_symlink_and_hard_link_aliases() {
        let root = tempfile::tempdir().unwrap();
        let files = write_native_app(root.path());
        let before = snapshot(&files);
        let symlink = root.path().join("exe-symlink");
        let hard_link = root.path().join("exe-hard-link");
        std::os::unix::fs::symlink(&files[1], &symlink).unwrap();
        std::fs::hard_link(&files[1], &hard_link).unwrap();
        for alias in [symlink, hard_link] {
            codex_plus_core::install::macos::install_app_bundles(&options(root.path(), &alias))
                .unwrap();
            assert_eq!(snapshot(&files), before);
        }
    }

    #[test]
    fn install_copies_complete_native_app_without_rebuilding_its_files() {
        let source = tempfile::tempdir().unwrap();
        let target = tempfile::tempdir().unwrap();
        let files = write_native_app(source.path());
        let before = snapshot(&files);
        codex_plus_core::install::macos::install_app_bundles(&options(target.path(), &files[1]))
            .unwrap();
        let copied = files
            .iter()
            .map(|path| {
                target
                    .path()
                    .join(path.strip_prefix(source.path()).unwrap())
            })
            .collect::<Vec<_>>();
        assert_eq!(snapshot(&copied), before);
        assert_eq!(snapshot(&files), before);
        assert!(!target.path().join("Codex++ 管理工具.app").exists());
    }

    #[test]
    fn renamed_gui_bundle_wins_over_same_named_legacy_sibling() {
        let root = tempfile::tempdir().unwrap();
        let files = write_native_app(root.path());
        let before_gui = snapshot(&files);
        let original = root.path().join("Codex++.app");
        let renamed = root.path().join("Codex++ 2.app");
        std::fs::rename(root.path().join("Codex++.app"), &renamed).unwrap();
        let current = renamed.join("Contents/MacOS/CodexPlusPlus");
        let legacy = write_native_app(root.path());
        let plist = std::fs::read_to_string(&legacy[0]).unwrap().replace(
            "<key>CodexPlusUnifiedApp</key><true/>",
            "<key>CodexPlusUnifiedApp</key><false/>",
        );
        std::fs::write(&legacy[0], plist).unwrap();
        let before = snapshot(&legacy);
        assert_eq!(
            codex_plus_core::install::macos::native_application_bundle_from_executable(&current)
                .unwrap(),
            std::fs::canonicalize(&renamed).unwrap(),
        );
        for binary in [APP_BINARY, MANAGER_BINARY] {
            assert_eq!(companion_binary_path_from_exe(&current, binary), current);
        }
        assert!(
            codex_plus_core::install::macos::native_application_bundle_from_executable(&legacy[1])
                .is_err()
        );
        assert_eq!(snapshot(&legacy), before);
        let renamed_files = files
            .iter()
            .map(|path| renamed.join(path.strip_prefix(&original).unwrap()))
            .collect::<Vec<_>>();
        assert_eq!(snapshot(&renamed_files), before_gui);
    }

    #[test]
    fn native_gui_bundle_helper_rejects_auxiliary_executable_inside_the_bundle() {
        let root = tempfile::tempdir().unwrap();
        let files = write_native_app(root.path());
        let auxiliary = files[1].with_file_name("auxiliary");
        std::fs::copy(&files[1], &auxiliary).unwrap();
        let error =
            codex_plus_core::install::macos::native_application_bundle_from_executable(&auxiliary)
                .unwrap_err();
        assert!(error.to_string().contains("不是 Codex++ 原生界面的主程序"));
    }

    #[test]
    fn bare_binary_cannot_create_a_partial_or_unsigned_wrapper_app() {
        let root = tempfile::tempdir().unwrap();
        let binary = root.path().join("codex-plus-plus");
        std::fs::write(&binary, vec![0_u8; 2048]).unwrap();
        let target = root.path().join("apps");
        let error =
            codex_plus_core::install::macos::install_app_bundles(&options(&target, &binary))
                .unwrap_err();
        assert!(error.to_string().contains("完整的 Codex++.app"));
        assert!(!target.exists());
    }

    #[test]
    fn legacy_silent_app_with_same_bundle_id_cannot_be_installed_as_gui() {
        let root = tempfile::tempdir().unwrap();
        let files = write_native_app(root.path());
        let plist = std::fs::read_to_string(&files[0]).unwrap().replace(
            "<key>CodexPlusUnifiedApp</key><true/>",
            "<key>CodexPlusUnifiedApp</key><false/>",
        );
        std::fs::write(&files[0], plist).unwrap();
        let before = snapshot(&files);
        let error =
            codex_plus_core::install::macos::install_app_bundles(&options(root.path(), &files[1]))
                .unwrap_err();
        assert!(error.to_string().contains("Codex++ 原生界面包"));
        assert_eq!(snapshot(&files), before);
    }

    #[test]
    fn other_native_source_cannot_overwrite_installed_signed_app() {
        let root = tempfile::tempdir().unwrap();
        let source = tempfile::tempdir().unwrap();
        let files = write_native_app(root.path());
        let other = write_native_app(source.path());
        let before = snapshot(&files);
        let error =
            codex_plus_core::install::macos::install_app_bundles(&options(root.path(), &other[1]))
                .unwrap_err();
        assert!(error.to_string().contains("不会改写"));
        assert_eq!(snapshot(&files), before);
    }
}

#[test]
fn pacman_script_sets_epoch_and_workflows_cache_with_timeout() {
    let script =
        std::fs::read_to_string("../../scripts/installer/linux/build-pacman.sh").unwrap();
    assert!(script.contains("EPOCH=\"1\""), "默认应设 epoch=1 压过 AUR 旧包 1:1.2.47-2");
    assert!(script.contains("PKGREL=\"1\""), "pkgrel 保持标准默认值 1");
    assert!(script.contains("\"${DEPENDS[@]}\""), "系统依赖安装应覆盖全部运行时 DEPENDS");
    assert!(script.contains("epoch=${EPOCH}"), "PKGBUILD 应写入 epoch");
    assert!(script.contains("FULL_VER=\"${EPOCH}:${VERSION}-${PKGREL}\""));

    for workflow in ["pr-build.yml", "release-assets.yml"] {
        let text =
            std::fs::read_to_string(format!("../../.github/workflows/{workflow}")).unwrap();
        let job = text
            .split_once("  linux-pacman:\n")
            .expect("应包含 linux-pacman job")
            .1;
        assert!(job.contains("timeout-minutes:"), "{workflow} linux-pacman 必须设超时上限");
        assert!(job.contains("Swatinem/rust-cache@v2"), "{workflow} linux-pacman 必须启用 Rust 缓存");
        assert!(job.contains("shared-key: linux-pacman"), "{workflow} linux-pacman 缓存键应独立");
    }
    let release =
        std::fs::read_to_string("../../.github/workflows/release-assets.yml").unwrap();
    let latest_section = release.split_once("  latest-json:\n").unwrap().1;
    let latest_head = latest_section.split_once("    steps:\n").unwrap().0;
    assert!(latest_head.contains("- linux-pacman"));
    assert!(
        !latest_head.contains("needs.linux-pacman.result == 'success'"),
        "linux-pacman 失败不应阻塞 Windows/macOS 自动发布"
    );
}
